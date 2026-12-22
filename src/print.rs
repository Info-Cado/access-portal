//! Printing from a session to the user's own computer.
//!
//! The session gets a printer named "Portal printer" that uses Windows' built-in
//! "Microsoft Print To PDF" driver, so a print job arrives here as a PDF (a
//! dot-matrix program's plain text is made into one, see `textprint.rs`). It is
//! saved in the user's transfer folder (the `\\tsclient\P` drive) and noted
//! in a list of jobs the browser has not dealt with yet; the browser opens its
//! print window for it and then strikes it off. A job that did not arrive whole
//! is not saved; the browser is told why. Saved jobs are never deleted by the
//! portal.
//!
//! The printer starts on A4. What the user chooses on purpose (another paper
//! size, or another default printer) is remembered per Windows account.
//!
//! The printer rides on the same redirection channel as the shared drive: this
//! backend passes everything about the drive to the drive backend unchanged and
//! handles only the printer.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::{
    AnyIoCtlCode, DecodedDeviceControlRequest, DeviceCloseResponse, DeviceControlRequest, DeviceCreateResponse,
    DeviceIoRequest, DeviceIoResponse, DeviceWriteResponse, Information, NtStatus, PrinterIoRequest,
    ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::pdu::esp::PortIoRequest;
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::{
    Rdpdr, RdpdrBackend, RdpdrPrinter, RdpdrPrinterCacheEntry, RdpdrPrinterCacheResult, RdpdrPrinterCacheStore,
};
use ironrdp_svc::SvcMessage;

use crate::print_session::{self, Seen};
use crate::fit;
use crate::textprint::{self, Converted};

/// Device id of the printer (the drive uses its own ids).
pub const PRINTER_DEVICE_ID: u32 = 0x5052_4e54; // "PRNT"
pub const PRINTER_NAME: &str = "Portal printer";
pub const PRINTER_DRIVER: &str = "Microsoft Print To PDF";
/// Largest print job kept, and most held in memory over all jobs of all users.
const MAX_JOB_BYTES: usize = 200 * 1024 * 1024;
const MAX_HELD_BYTES: usize = 400 * 1024 * 1024;
/// Jobs the browser never struck off are forgotten after this long (the files
/// stay), and the list is never longer than `MAX_LISTED`.
const LISTED_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_LISTED: usize = 50;
/// DMPAPER_A4.
const A4: u16 = 9;

const BUSY: &str = "Printing is busy, try again";
/// Errors that could not be written to the list (a full disk), by connection.
static UNLISTED: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static HELD: AtomicUsize = AtomicUsize::new(0);
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
/// Browser connections open now.
static LIVE: Mutex<Option<HashSet<u64>>> = Mutex::new(None);

fn live<R>(f: impl FnOnce(&mut HashSet<u64>) -> R) -> R {
    f(LIVE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

fn millis() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

// ---------------------------------------------------------------------------
// The list of jobs the browser has not dealt with: one small file each, beside
// the users' folders (not inside, where a session could see it).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    pub id: String,
    /// The connection that printed it.
    owner: u64,
    /// Written to the activity log already.
    logged: bool,
    pub name: String,
    pub size: usize,
    /// Why nothing was saved, in words for the user.
    pub error: Option<String>,
}

fn list_dir(user_dir: &Path) -> PathBuf {
    let parent = user_dir.parent().unwrap_or(user_dir);
    parent.join(".print-jobs").join(user_dir.file_name().unwrap_or_default())
}

fn write_entry(dir: &Path, entry: &Entry) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let part = dir.join(format!("{}.part", entry.id));
    std::fs::write(&part, serde_json::to_vec(entry)?)?;
    std::fs::rename(part, dir.join(format!("{}.json", entry.id)))
}

/// Oldest first.
fn entries(dir: &Path) -> Vec<Entry> {
    let Ok(read) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut list: Vec<Entry> = read
        .flatten()
        .filter(|f| f.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|f| serde_json::from_slice(&std::fs::read(f.path()).ok()?).ok())
        .collect();
    list.sort_by(|a, b| a.id.cmp(&b.id));
    let oldest = millis().saturating_sub(LISTED_FOR.as_millis() as u64);
    let extra = list.len().saturating_sub(MAX_LISTED);
    let mut kept = Vec::with_capacity(list.len());
    for (i, e) in list.into_iter().enumerate() {
        if i < extra || e.id.split('-').next().and_then(|t| t.parse::<u64>().ok()).is_none_or(|t| t < oldest) {
            strike(dir, &e.id);
        } else {
            kept.push(e);
        }
    }
    kept
}

fn strike(dir: &Path, id: &str) {
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
    }
}

/// The browser has dealt with a job of the user whose folder this is.
pub fn done(user_dir: &Path, id: &str) {
    strike(&list_dir(user_dir), id);
}

/// One browser connection to a session: what it should be told.
#[derive(Debug)]
pub struct Connection {
    id: u64,
    dir: PathBuf,
    list: PathBuf,
    sent: HashSet<String>,
    checked: Option<Instant>,
}

/// A job to tell the browser about.
pub struct Offer {
    pub entry: Entry,
    /// From an earlier connection (a reload, or printed while away): the
    /// browser asks before opening a print window for it.
    pub again: bool,
    /// Not yet in the activity log.
    pub log: bool,
}

impl Connection {
    /// `user_dir` is the user's transfer folder.
    pub fn new(user_dir: &Path) -> Self {
        let id = (millis() << 16) | (SEQUENCE.fetch_add(1, Ordering::Relaxed) & 0xffff);
        live(|l| l.insert(id));
        Self { id, dir: user_dir.to_path_buf(), list: list_dir(user_dir), sent: HashSet::new(), checked: None }
    }

    /// Jobs not yet told to this browser: its own, and those left by
    /// connections that are gone. Looks at most twice a second.
    pub fn due(&mut self) -> Vec<Offer> {
        if self.checked.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return Vec::new();
        }
        self.checked = Some(Instant::now());
        let mut offers = Vec::new();
        UNLISTED.lock().unwrap_or_else(|e| e.into_inner()).retain(|entry| {
            let mine = entry.owner == self.id;
            if mine {
                offers.push(Offer { entry: entry.clone(), again: false, log: false });
            }
            !mine
        });
        for mut entry in entries(&self.list) {
            let again = entry.owner != self.id;
            if self.sent.contains(&entry.id) || (again && live(|l| l.contains(&entry.owner))) {
                continue;
            }
            self.sent.insert(entry.id.clone());
            let log = !entry.logged && entry.error.is_none();
            if log {
                entry.logged = true;
                let _ = write_entry(&self.list, &entry);
            }
            offers.push(Offer { entry, again, log });
        }
        offers
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        live(|l| l.remove(&self.id));
    }
}

// ---------------------------------------------------------------------------
// What the user chose, per Windows account.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Account {
    name: String,
    dir: PathBuf,
}

impl Account {
    fn new(user_dir: &Path, name: &str) -> Self {
        let parent = user_dir.parent().unwrap_or(user_dir);
        let safe = crate::web::safe_file_name(name).unwrap_or_else(|| "account".into());
        Self { name: name.to_string(), dir: parent.join(".print").join(safe) }
    }

    fn set(&self, file: &str, value: &[u8]) {
        if std::fs::read(self.dir.join(file)).is_ok_and(|v| v == value) {
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&self.dir).and_then(|_| std::fs::write(self.dir.join(file), value)) {
            tracing::warn!("could not remember a printer setting of {}: {e}", self.name);
        }
    }

    fn paper(&self) -> u16 {
        std::fs::read_to_string(self.dir.join("paper")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(A4)
    }

    fn chose_other_printer(&self) -> bool {
        self.dir.join("other-printer").exists()
    }

    /// Note what the user's settings say. `last` is the default printer seen
    /// before in this connection: a change from it is the user's doing.
    fn note(&self, seen: Seen, last: &mut Option<String>) {
        if seen.present && !seen.default.is_empty() {
            if last.as_ref().is_some_and(|before| *before != seen.default) {
                if seen.ours {
                    let _ = std::fs::remove_file(self.dir.join("other-printer"));
                } else {
                    self.set("other-printer", b"");
                }
            }
            *last = Some(seen.default);
        }
        if let Some(paper) = seen.paper.filter(|&p| print_session::paper_name(p).is_some()) {
            self.set("paper", paper.to_string().as_bytes());
        }
    }

    /// Set the paper once Windows has made the printer, then watch for the
    /// user's own choices until the connection ends.
    fn watch(self, alive: Arc<AtomicBool>) {
        let on = || alive.load(Ordering::Relaxed);
        let mut printer = None;
        for _ in 0..30 {
            if !on() {
                return;
            }
            match print_session::printer(&self.name) {
                Ok(Some(name)) => {
                    printer = Some(name);
                    break;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("could not find the printer of {}: {e:#}", self.name),
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        let Some(printer) = printer else {
            return tracing::warn!("the paper size of {}'s printer was not set: no printer yet, or two sessions have one", self.name);
        };
        // Each try starts PowerShell in the user's session: three, then leave it.
        for _ in 0..3 {
            if !on() {
                return;
            }
            match print_session::set_paper(&self.name, &printer, self.paper(), !self.chose_other_printer()) {
                Ok(()) => break,
                Err(e) => tracing::warn!("could not set the paper size for {}: {e:#}", self.name),
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        let mut last = None;
        while on() {
            match print_session::look(&self.name, &printer) {
                Ok(Some(seen)) if on() => self.note(seen, &mut last),
                Ok(_) => {}
                Err(e) => tracing::debug!("reading {}'s printer settings: {e:#}", self.name),
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    }
}

/// Windows' own settings for the printer, which it hands back to be replayed on
/// the next connection.
#[derive(Debug)]
struct Settings(Account);

impl RdpdrPrinterCacheStore for Settings {
    fn load(&self, _printer: &str) -> RdpdrPrinterCacheResult<Option<RdpdrPrinterCacheEntry>> {
        let Ok(data) = std::fs::read(self.0.dir.join("settings.json")) else { return Ok(None) };
        let (printer_name, driver_name, config_driver_name, config_data) = serde_json::from_slice(&data)?;
        Ok(Some(RdpdrPrinterCacheEntry { printer_name, driver_name, config_driver_name, config_data }))
    }

    fn save(&self, _printer: &str, e: &RdpdrPrinterCacheEntry) -> RdpdrPrinterCacheResult<()> {
        let data = serde_json::to_vec(&(&e.printer_name, &e.driver_name, &e.config_driver_name, &e.config_data))?;
        self.0.set("settings.json", &data);
        Ok(())
    }

    fn delete(&self, _printer: &str) -> RdpdrPrinterCacheResult<()> {
        let _ = std::fs::remove_file(self.0.dir.join("settings.json"));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Receiving jobs.
// ---------------------------------------------------------------------------

/// Memory counted against the limit over all jobs, given back when dropped.
#[derive(Debug, Default)]
struct Share(usize);

impl Share {
    /// False when all jobs together would grow too large.
    fn grow(&mut self, more: usize) -> bool {
        if HELD.fetch_add(more, Ordering::Relaxed) + more > MAX_HELD_BYTES {
            HELD.fetch_sub(more, Ordering::Relaxed);
            return false;
        }
        self.0 += more;
        true
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        HELD.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// A job's bytes and the share of memory they take.
#[derive(Debug, Default)]
struct Held(Vec<u8>, Share);

impl Held {
    /// Why not, when the job or all jobs together would grow too large.
    fn take(&mut self, more: &[u8]) -> Result<(), &'static str> {
        if self.0.len() + more.len() > MAX_JOB_BYTES {
            return Err("Print job too large");
        }
        if !self.1.grow(more.len()) {
            return Err(BUSY);
        }
        self.0.extend_from_slice(more);
        Ok(())
    }
}

#[derive(Debug)]
enum Job {
    Open(Held),
    /// Already reported: the rest is taken and thrown away, so that Windows
    /// finishes the job and goes on to the next.
    Dropped,
}

#[derive(Debug)]
enum Work {
    Save(Held),
    Fail(&'static str),
}

/// Checks and writes finished jobs, in order, away from the session's screen.
fn worker(dir: PathBuf, owner: u64, work: std::sync::mpsc::Receiver<Work>) {
    let list = list_dir(&dir);
    let note = |name: String, size: usize, error: Option<&str>| {
        let id = format!("{:013}-{:06}", millis(), SEQUENCE.fetch_add(1, Ordering::Relaxed));
        let entry = Entry { id, owner, logged: false, name, size, error: error.map(str::to_string) };
        if let Err(e) = write_entry(&list, &entry) {
            tracing::warn!("could not list a print job: {e}");
            // Still tell the user, while their browser is here.
            let why = entry.error.clone().unwrap_or_else(|| "Could not save the print job".into());
            UNLISTED.lock().unwrap_or_else(|e| e.into_inner()).push(Entry { id: String::new(), error: Some(why), ..entry });
        }
    };
    for item in work {
        let data = match item {
            Work::Save(data) => data,
            Work::Fail(why) => {
                note(String::new(), 0, Some(why));
                continue;
            }
        };
        match prepare(&data.0) {
            Ok(None) => {}
            Ok(Some((stem, pdf))) => {
                let pdf = pdf.as_deref().unwrap_or(&data.0);
                match write_new(&dir, &stem, pdf) {
                    Ok(name) => {
                        tracing::info!("print job saved: {name} ({} bytes)", pdf.len());
                        note(name, pdf.len(), None);
                    }
                    Err(e) => {
                        tracing::warn!("could not save a print job: {e}");
                        note(String::new(), 0, Some("Could not save the print job"));
                    }
                }
            }
            Err(why) => {
                tracing::warn!("print job dropped ({} bytes): {why}", data.0.len());
                note(String::new(), 0, Some(why));
            }
        }
    }
}

/// The file name (without extension) for a finished job, and the PDF made from
/// it when it did not arrive as one. `None`: there was nothing to print.
fn prepare(data: &[u8]) -> Result<Option<(String, Option<Vec<u8>>)>, &'static str> {
    // Apps sometimes open the printer and close it without printing.
    if data.is_empty() {
        return Ok(None);
    }
    let stamp = chrono_like_stamp();
    if data.starts_with(b"%PDF") {
        // A job cancelled while it was being sent is closed like a finished one.
        if !is_whole_pdf(data) {
            return Err("Printing was cancelled or cut off");
        }
        let stem = match document_name(data) {
            Some(document) => format!("{document} {stamp}"),
            None => format!("Printed {stamp}"),
        };
        // Without room for the work the document is saved as it came.
        let mut work = Share::default();
        let fitted = fit::inside_border(data, &mut |bytes| work.grow(bytes));
        return Ok(Some((stem, fitted)));
    }
    // PostScript and XPS are not what this driver writes, nor text.
    if data.starts_with(b"%!") || data.starts_with(b"PK\x03\x04") {
        return Err("This print job can't be shown");
    }
    // Turning text into pages takes more than its size.
    let mut work = Share::default();
    if data.len() <= textprint::MAX_TEXT_BYTES && !work.grow(textprint::memory(data.len())) {
        return Err(BUSY);
    }
    match textprint::to_pdf(data) {
        Converted::Pdf(pdf) => Ok(Some((format!("Text print {stamp}"), Some(pdf)))),
        Converted::Empty => Ok(None),
        Converted::Unreadable => Err("This print job can't be shown"),
        Converted::Script => Err("This text can't be shown. Print in Windows mode"),
        Converted::TooLarge => Err("Print job too large"),
    }
}

#[derive(Debug)]
pub struct Backend {
    inner: Box<dyn RdpdrBackend>,
    jobs: HashMap<u32, Job>,
    next_file_id: u32,
    work: std::sync::mpsc::Sender<Work>,
    /// Waited for only by the tests.
    #[cfg_attr(not(test), allow(dead_code))]
    worker: Option<std::thread::JoinHandle<()>>,
    account: Account,
    /// Cleared when the connection ends.
    alive: Option<Arc<AtomicBool>>,
}

impl_as_any!(Backend);

impl Backend {
    /// `account` is the Windows account the session signs in as.
    pub fn new(inner: Box<dyn RdpdrBackend>, connection: &Connection, account: &str) -> Self {
        let (work, rx) = std::sync::mpsc::channel();
        let (dir, owner) = (connection.dir.clone(), connection.id);
        let worker = std::thread::spawn(move || worker(dir, owner, rx));
        Self {
            inner,
            jobs: HashMap::new(),
            next_file_id: 1,
            work,
            worker: Some(worker),
            account: Account::new(&connection.dir, account),
            alive: None,
        }
    }

    /// The redirection channel with the drives' backend wrapped in this one and
    /// the printer announced.
    pub fn channel(self) -> Rdpdr {
        let settings = Arc::new(Settings(self.account.clone()));
        let printer = RdpdrPrinter::new(PRINTER_DEVICE_ID, PRINTER_NAME.to_owned(), PRINTER_DRIVER.to_owned())
            .with_network(true)
            // Not the default once the user has chosen another printer.
            .with_default(!self.account.chose_other_printer());
        Rdpdr::new(Box::new(self), "access-portal".to_owned())
            .with_printer_cache_store(settings)
            .with_redirected_printer(printer)
    }

    fn fail(&self, why: &'static str) {
        let _ = self.work.send(Work::Fail(why));
    }

    /// The link is going: jobs still arriving will never be whole.
    fn cut_off(&mut self) {
        for (_, job) in std::mem::take(&mut self.jobs) {
            if matches!(job, Job::Open(data) if !data.0.is_empty()) {
                self.fail("A print job was cut off");
            }
        }
    }

    fn open_job(&mut self) -> u32 {
        let id = self.next_file_id;
        self.next_file_id = self.next_file_id.wrapping_add(1).max(1);
        self.jobs.insert(id, Job::Open(Held::default()));
        id
    }

    fn drop_job(&mut self, file_id: u32, why: &'static str) {
        if let Some(job @ Job::Open(_)) = self.jobs.get_mut(&file_id) {
            *job = Job::Dropped;
            self.fail(why);
        }
    }

    fn write_job(&mut self, file_id: u32, data: &[u8]) -> bool {
        match self.jobs.get_mut(&file_id) {
            Some(Job::Open(job)) => {
                if let Err(why) = job.take(data) {
                    self.drop_job(file_id, why);
                }
                true
            }
            Some(Job::Dropped) => true,
            None => false,
        }
    }

    fn close_job(&mut self, file_id: u32) {
        if let Some(Job::Open(data)) = self.jobs.remove(&file_id) {
            let _ = self.work.send(Work::Save(data));
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if let Some(alive) = &self.alive {
            alive.store(false, Ordering::Relaxed);
        }
        self.cut_off();
    }
}

/// The driver writes PDFs that end with the `%%EOF` marker.
fn is_whole_pdf(data: &[u8]) -> bool {
    data.starts_with(b"%PDF") && data[data.len().saturating_sub(1024)..].windows(5).any(|w| w == b"%%EOF")
}

/// Longest document name kept in a file name, in bytes.
const MAX_DOCUMENT_BYTES: usize = 100;

/// The document's name as the app gave it to Windows, which the driver writes
/// as the PDF's title, made safe for a file name.
fn document_name(pdf: &[u8]) -> Option<String> {
    let at = pdf.windows(6).rposition(|w| w == b"/Title")? + 6;
    let rest = &pdf[at..pdf.len().min(at + 2048)];
    let rest = &rest[rest.iter().position(|b| !b.is_ascii_whitespace())?..];
    let raw = match rest.first()? {
        b'(' => literal_string(&rest[1..])?,
        b'<' => {
            let digits: Vec<u8> = rest[1..].iter().take_while(|&&b| b != b'>').filter(|b| b.is_ascii_hexdigit()).copied().collect();
            digits.chunks(2).filter_map(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok()).collect()
        }
        _ => return None,
    };
    let text = match raw.strip_prefix(&[0xfe, 0xff]) {
        Some(wide) => String::from_utf16_lossy(&wide.chunks_exact(2).map(|p| u16::from_be_bytes([p[0], p[1]])).collect::<Vec<_>>()),
        None => raw.iter().map(|&b| b as char).collect(),
    };
    // "report.txt - Notepad" is about the report, not Notepad.
    let text = text.trim_end_matches('\0').trim();
    let text = text.strip_suffix(" - Notepad").unwrap_or(text);
    let mut end = text.len().min(MAX_DOCUMENT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // Slashes would otherwise cut a name such as "Invoice 12/2026" short.
    let flat = text[..end].replace(['/', '\\'], "-");
    let name = crate::web::safe_file_name(flat.trim_start_matches('.'))?;
    (name != "_").then_some(name)
}

/// A PDF "(...)" string: nested brackets and backslash escapes.
fn literal_string(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut depth = 0;
    let mut bytes = data.iter().copied().peekable();
    while let Some(b) = bytes.next() {
        match b {
            b'\\' => match bytes.next()? {
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                d @ b'0'..=b'7' => {
                    let mut value = u32::from(d - b'0');
                    for _ in 0..2 {
                        let Some(next) = bytes.next_if(|c| (b'0'..=b'7').contains(c)) else { break };
                        value = value * 8 + u32::from(next - b'0');
                    }
                    out.push(value as u8);
                }
                other => out.push(other),
            },
            b'(' => {
                depth += 1;
                out.push(b);
            }
            b')' if depth == 0 => return Some(out),
            b')' => {
                depth -= 1;
                out.push(b);
            }
            _ => out.push(b),
        }
    }
    None
}

/// Save under a name that is not taken. Two sessions of one account share the
/// folder, so the name is claimed by creating the file, and the job appears
/// under it only once it is all there.
fn write_new(dir: &std::path::Path, stem: &str, data: &[u8]) -> std::io::Result<String> {
    use std::io::Write as _;
    std::fs::create_dir_all(dir)?;
    for n in 0..1000 {
        let name = if n == 0 { format!("{stem}.pdf") } else { format!("{stem} ({n}).pdf") };
        // Hidden (dot) files are not listed while they are being written.
        let part = dir.join(format!(".{name}.part"));
        let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).open(&part) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if dir.join(&name).exists() {
            drop(file);
            std::fs::remove_file(&part)?;
            continue;
        }
        let written = file.write_all(data);
        drop(file);
        let result = written.and_then(|_| std::fs::rename(&part, dir.join(&name)));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        return Ok(name);
    }
    Err(std::io::Error::other("no free file name"))
}

/// "2026-11-13 18-05-42" in local time, without pulling in a date library.
fn chrono_like_stamp() -> String {
    #[cfg(windows)]
    {
        let t = crate::clock::now();
        format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second)
    }
    #[cfg(not(windows))]
    {
        format!("{}", crate::db::now())
    }
}

fn reply(req: DeviceIoRequest, status: NtStatus) -> DeviceIoResponse {
    DeviceIoResponse::new(req, status)
}

impl RdpdrBackend for Backend {
    fn supports_drive_security(&self) -> bool {
        self.inner.supports_drive_security()
    }
    fn reset(&mut self) -> PduResult<()> {
        self.cut_off();
        self.inner.reset()
    }
    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.inner.restore_drive(device_id)
    }
    fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.inner.add_drive(device_id)
    }
    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        self.inner.remove_drive(device_id)
    }
    fn handle_server_device_announce_response(&mut self, pdu: ServerDeviceAnnounceResponse) -> PduResult<()> {
        if pdu.device_id == PRINTER_DEVICE_ID {
            tracing::debug!("printer announce answered: {:?}", pdu.result_code);
            if pdu.result_code == NtStatus::SUCCESS && self.alive.is_none() {
                let alive = Arc::new(AtomicBool::new(true));
                let (account, flag) = (self.account.clone(), alive.clone());
                std::thread::spawn(move || account.watch(flag));
                self.alive = Some(alive);
            }
            return Ok(());
        }
        self.inner.handle_server_device_announce_response(pdu)
    }
    fn handle_scard_call(&mut self, req: DeviceControlRequest<ScardIoCtlCode>, call: ScardCall) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_scard_call(req, call)
    }
    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_drive_io_request(req)
    }
    fn handle_drive_device_control(&mut self, req: DecodedDeviceControlRequest<AnyIoCtlCode>) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_drive_device_control(req)
    }
    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.inner.poll_deferred_messages()
    }
    fn handle_user_logged_on(&mut self, rdpdr: &mut Rdpdr) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_user_logged_on(rdpdr)
    }
    fn handle_port_io_request(&mut self, req: PortIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_port_io_request(req)
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        let pdu = match req {
            PrinterIoRequest::Create(create) => RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                file_id: self.open_job(),
                device_io_reply: reply(create.device_io_request, NtStatus::SUCCESS),
                information: Information::FILE_OPENED,
            }),
            PrinterIoRequest::Write(write) => {
                let ok = self.write_job(write.device_io_request.file_id, &write.write_data);
                RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                    device_io_reply: reply(write.device_io_request, if ok { NtStatus::SUCCESS } else { NtStatus::UNSUCCESSFUL }),
                    length: if ok { write.write_data.len() as u32 } else { 0 },
                })
            }
            PrinterIoRequest::Close(close) => {
                self.close_job(close.device_io_request.file_id);
                RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
                    device_io_response: reply(close.device_io_request, NtStatus::SUCCESS),
                })
            }
        };
        Ok(vec![SvcMessage::from(pdu)])
    }

    /// A single write too large for the channel: its bytes never arrived.
    fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.drop_job(req.file_id, "Print job too large");
        Ok(vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
            device_io_reply: reply(req, NtStatus::UNSUCCESSFUL),
            length: 0,
        }))])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_rdpdr::pdu::efs::{DeviceCloseRequest, DeviceWriteRequest, MajorFunction, MinorFunction};

    /// A transfer folder of its own, inside a folder of its own.
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("portal-print-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("user")).unwrap();
            Self(root)
        }
        fn user(&self) -> PathBuf {
            self.0.join("user")
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn io(file_id: u32, major_function: MajorFunction) -> DeviceIoRequest {
        DeviceIoRequest {
            device_id: PRINTER_DEVICE_ID,
            file_id,
            completion_id: 0,
            major_function,
            minor_function: MinorFunction::from(0),
        }
    }

    fn backend(connection: &Connection) -> Backend {
        Backend::new(Box::new(ironrdp_rdpdr::NoopRdpdrBackend), connection, "account")
    }

    fn write(backend: &mut Backend, id: u32, data: &[u8]) {
        for piece in data.chunks(64 * 1024) {
            let write = DeviceWriteRequest { device_io_request: io(id, MajorFunction::Write), offset: 0, write_data: piece.to_vec() };
            backend.handle_printer_io_request(PrinterIoRequest::Write(write)).unwrap();
        }
    }

    fn close(backend: &mut Backend, id: u32) {
        let close = DeviceCloseRequest { device_io_request: io(id, MajorFunction::Close) };
        backend.handle_printer_io_request(PrinterIoRequest::Close(close)).unwrap();
    }

    /// End the connection's printer and wait for its jobs to be written.
    fn end(mut backend: Backend) {
        let worker = backend.worker.take().unwrap();
        drop(backend);
        worker.join().unwrap();
    }

    fn print(connection: &Connection, jobs: &[&[u8]]) {
        let mut b = backend(connection);
        for data in jobs {
            let id = b.open_job();
            write(&mut b, id, data);
            close(&mut b, id);
        }
        end(b);
    }

    fn due(connection: &mut Connection) -> Vec<Offer> {
        connection.checked = None;
        connection.due()
    }

    fn pdf(size: usize) -> Vec<u8> {
        [b"%PDF-1.7\n".as_slice(), &vec![b'x'; size], b"\n%%EOF\n"].concat()
    }

    #[test]
    fn only_whole_pdfs_pass() {
        assert!(is_whole_pdf(b"%PDF-1.7\n...\nstartxref\n9\n%%EOF\r\n"));
        assert!(!is_whole_pdf(b"%PDF-1.7\n1 0 obj << half a"));
        assert!(!is_whole_pdf(b"%!PS-Adobe %%EOF"));
        assert!(!is_whole_pdf(b""));
    }

    #[test]
    fn files_are_named_after_the_document() {
        let title = |t: &[u8]| document_name(&[b"%PDF /Title (".as_slice(), t, b") >> %%EOF"].concat());
        let wide = |t: &str| [vec![0xfe, 0xff], t.encode_utf16().flat_map(u16::to_be_bytes).collect()].concat();
        assert_eq!(title(&wide("Invoice 12/2026")).as_deref(), Some("Invoice 12-2026"));
        assert_eq!(title(&wide("bill.txt - Notepad")).as_deref(), Some("bill.txt"));
        assert_eq!(title(&wide("બિલ")).as_deref(), Some("બિલ"));
        assert_eq!(title(br"a \(1\) (2)").as_deref(), Some("a (1) (2)"));
        assert_eq!(document_name(b"%PDF /Title <FEFF00410042> %%EOF").as_deref(), Some("AB"));
        assert_eq!(title(b""), None);
        assert!(title(&wide(&"ક".repeat(200))).unwrap().len() <= MAX_DOCUMENT_BYTES);
    }

    #[test]
    fn jobs_with_the_same_time_keep_their_own_files() {
        let dir = std::env::temp_dir().join(format!("portal-print-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = write_new(&dir, "Printed t", b"one").unwrap();
        let second = write_new(&dir, "Printed t", b"two").unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("Printed t.pdf", "Printed t (1).pdf"));
        assert_eq!(std::fs::read(dir.join(&first)).unwrap(), b"one");
        assert_eq!(std::fs::read(dir.join(&second)).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "no part files left");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_job_is_saved_whole_or_reported_in_order() {
        let temp = Temp::new("jobs");
        let mut connection = Connection::new(&temp.user());
        let good = pdf(3 * 1024 * 1024);
        let cut = &good[..good.len() / 2];
        print(&connection, &[&good, cut, b"", &good, b"Bill\r\ntotal 10\x0c", b"PK\x03\x04junk"]);
        let got = due(&mut connection);
        let errors: Vec<_> = got.iter().map(|o| o.entry.error.as_deref()).collect();
        assert_eq!(errors, [None, Some("Printing was cancelled or cut off"), None, None, Some("This print job can't be shown")]);
        assert!(got.iter().all(|o| !o.again));
        assert!(got[3].entry.name.starts_with("Text print ") && got[3].log);
        for o in got.iter().filter(|o| o.entry.error.is_none()) {
            let saved = std::fs::read(temp.user().join(&o.entry.name)).unwrap();
            assert_eq!(saved.len(), o.entry.size);
            assert!(saved.starts_with(b"%PDF"));
        }
        assert_eq!(std::fs::read_dir(temp.user()).unwrap().count(), 3, "only the files are in the user's folder");
        assert!(due(&mut connection).is_empty(), "nothing is offered twice");
    }

    #[test]
    fn a_job_past_the_limit_is_reported_at_once_and_the_next_still_prints() {
        let temp = Temp::new("big");
        let mut connection = Connection::new(&temp.user());
        let mut b = backend(&connection);
        let id = b.open_job();
        write(&mut b, id, &vec![b'x'; MAX_JOB_BYTES + 1]);
        // Reported before Windows closes the job.
        let mut got = Vec::new();
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(20));
            got = due(&mut connection);
            if !got.is_empty() {
                break;
            }
        }
        assert_eq!(got[0].entry.error.as_deref(), Some("Print job too large"));
        // The rest is accepted and thrown away.
        assert!(b.write_job(id, b"more"));
        close(&mut b, id);
        let next = b.open_job();
        write(&mut b, next, &pdf(10));
        close(&mut b, next);
        end(b);
        let got = due(&mut connection);
        assert_eq!((got.len(), got[0].entry.error.clone()), (1, None));
        // Other tests hold a little at the same time.
        assert!(HELD.load(Ordering::Relaxed) < MAX_JOB_BYTES, "memory is given back");
    }

    #[test]
    fn jobs_left_behind_are_offered_to_the_next_connection_until_struck_off() {
        let temp = Temp::new("again");
        let mut first = Connection::new(&temp.user());
        let mut b = backend(&first);
        let whole = b.open_job();
        write(&mut b, whole, &pdf(10));
        close(&mut b, whole);
        // Still arriving when the link drops.
        let half = b.open_job();
        write(&mut b, half, b"%PDF-1.7\nhalf");
        let mut second = Connection::new(&temp.user());
        end(b);
        assert!(due(&mut second).is_empty(), "the first connection is still open");
        assert_eq!(due(&mut first).len(), 2);
        drop(first);
        let got = due(&mut second);
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|o| o.again));
        assert!(!got[0].log, "already in the activity log");
        assert_eq!(got[1].entry.error.as_deref(), Some("A print job was cut off"));
        drop(second);
        // A reload: still there until the browser says it dealt with them.
        let mut third = Connection::new(&temp.user());
        let got = due(&mut third);
        assert_eq!(got.len(), 2);
        done(&temp.user(), &got[0].entry.id);
        done(&temp.user(), "../../user");
        drop(third);
        assert_eq!(due(&mut Connection::new(&temp.user())).len(), 1);
    }

    #[test]
    fn a4_unless_the_user_chose_and_their_printer_is_left_alone() {
        let temp = Temp::new("choice");
        let account = Account::new(&temp.user(), "account");
        assert_eq!((account.paper(), account.chose_other_printer()), (A4, false));
        let seen = |default: &str, present, paper| Seen { default: default.into(), ours: default == "ours", present, paper };
        // What the account's default already was is not a choice.
        let mut last = None;
        account.note(seen("older", true, None), &mut last);
        account.note(seen("older", true, Some(999)), &mut last);
        assert!(!account.chose_other_printer());
        assert_eq!(account.paper(), A4, "unknown sizes are not remembered");
        // Our printer is gone, as at disconnect.
        account.note(seen("elsewhere", false, None), &mut last);
        assert!(!account.chose_other_printer());
        // The user picks another default, and A5.
        account.note(seen("other", true, Some(11)), &mut last);
        assert!(account.chose_other_printer());
        assert_eq!(Account::new(&temp.user(), "account").paper(), 11);
        // The user picks the portal printer again.
        account.note(seen("ours", true, Some(A4)), &mut last);
        assert_eq!((account.paper(), account.chose_other_printer()), (A4, false));
    }

    #[test]
    fn printing_works_in_the_wire_format() {
        use ironrdp_svc::SvcProcessor as _;
        let temp = Temp::new("wire");
        let mut connection = Connection::new(&temp.user());
        let mut channel = backend(&connection).channel();
        // DR_DEVICE_IOREQUEST: "rD" "RI", device, file, completion, major, minor.
        let request = |file: u32, major: u32, rest: &[u8]| {
            let head = [PRINTER_DEVICE_ID, file, 7, major, 0].map(u32::to_le_bytes).concat();
            [&0x4472u16.to_le_bytes()[..], &0x4952u16.to_le_bytes(), &head, rest].concat()
        };
        let data = pdf(100);
        let write = [&(data.len() as u32).to_le_bytes()[..], &[0; 28], &data].concat();
        // The server's side of the start: announce, confirm, signed in, printer accepted.
        let hello = |packet: u16, fields: &[u32]| {
            let body: Vec<u8> = fields.iter().flat_map(|f| f.to_le_bytes()).collect();
            [&0x4472u16.to_le_bytes()[..], &packet.to_le_bytes(), &body].concat()
        };
        let version = 1 | (12 << 16);
        channel.process(&hello(0x496e, &[version, 3])).unwrap();
        // One capability set: printers, version 1.
        channel.process(&hello(0x5350, &[1, 2 | (8 << 16), 1])).unwrap();
        channel.process(&hello(0x4343, &[version, 3])).unwrap();
        channel.process(&hello(0x554c, &[])).unwrap();
        channel.process(&hello(0x6472, &[PRINTER_DEVICE_ID, 0])).unwrap();
        assert_eq!(channel.process(&request(0, 0, &[0; 32])).unwrap().len(), 1);
        assert_eq!(channel.process(&request(1, 4, &write)).unwrap().len(), 1);
        assert_eq!(channel.process(&request(1, 2, &[0; 32])).unwrap().len(), 1);
        let mut got = Vec::new();
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(20));
            got = due(&mut connection);
            if !got.is_empty() {
                break;
            }
        }
        assert_eq!(got[0].entry.error, None);
        assert_eq!(std::fs::read(temp.user().join(&got[0].entry.name)).unwrap(), data);
    }

    #[test]
    fn windows_printer_settings_come_back() {
        let temp = Temp::new("settings");
        let store = Settings(Account::new(&temp.user(), "account"));
        assert!(store.load(PRINTER_NAME).unwrap().is_none());
        let entry = RdpdrPrinterCacheEntry { config_data: vec![1, 2, 3], driver_name: Some("d".into()), ..Default::default() };
        store.save(PRINTER_NAME, &entry).unwrap();
        assert_eq!(store.load(PRINTER_NAME).unwrap(), Some(entry));
        store.delete(PRINTER_NAME).unwrap();
        assert!(store.load(PRINTER_NAME).unwrap().is_none());
    }

    /// With `PRINT_SAMPLES` set to a folder of PDFs made by the Windows driver,
    /// run each one through and show what it would be called.
    #[test]
    fn real_driver_output() {
        let Ok(samples) = std::env::var("PRINT_SAMPLES") else { return };
        let temp = Temp::new("real");
        for entry in std::fs::read_dir(samples).unwrap() {
            let path = entry.unwrap().path();
            let data = std::fs::read(&path).unwrap();
            let mut connection = Connection::new(&temp.user());
            print(&connection, &[&data]);
            let got = due(&mut connection).into_iter().find(|o| !o.again).unwrap();
            assert_eq!(got.entry.error, None, "{path:?}");
            println!("{:?} -> {:?}", path.file_name().unwrap(), got.entry.name);
            assert_eq!(std::fs::read(temp.user().join(&got.entry.name)).unwrap(), data);
            done(&temp.user(), &got.entry.id);
        }
    }
}
