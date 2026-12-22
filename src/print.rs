//! Printing from a session to the user's own computer.
//!
//! The session gets a printer named "Portal printer" that uses Windows' built-in
//! "Microsoft Print To PDF" driver, so a print job arrives here as a PDF. It is
//! saved in the user's transfer folder (the `\\tsclient\P` drive) and the browser
//! opens its print window for it. A job that did not arrive whole is not saved;
//! the browser is told why. Saved jobs are never deleted by the portal.
//!
//! The printer rides on the same redirection channel as the shared drive: this
//! backend passes everything about the drive to the drive backend unchanged and
//! handles only the printer.

use std::collections::HashMap;
use std::path::PathBuf;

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
use ironrdp_rdpdr::{Rdpdr, RdpdrBackend};
use ironrdp_svc::SvcMessage;

/// Device id of the printer (the drive uses its own ids).
pub const PRINTER_DEVICE_ID: u32 = 0x5052_4e54; // "PRNT"
pub const PRINTER_NAME: &str = "Portal printer";
pub const PRINTER_DRIVER: &str = "Microsoft Print To PDF";
/// Largest print job kept.
const MAX_JOB_BYTES: usize = 200 * 1024 * 1024;

/// A print job that ended: saved in the user's folder, or lost.
pub struct PrintedFile {
    pub name: String,
    pub size: usize,
    /// Why nothing was saved, in words for the user.
    pub error: Option<&'static str>,
}

#[derive(Debug)]
enum Job {
    Open(Vec<u8>),
    /// Past `MAX_JOB_BYTES`, or a write was refused: nothing more is kept.
    TooLarge,
}

#[derive(Debug)]
pub struct Backend {
    inner: Box<dyn RdpdrBackend>,
    dir: PathBuf,
    jobs: HashMap<u32, Job>,
    next_file_id: u32,
    done: std::sync::mpsc::Sender<PrintedFile>,
}

impl_as_any!(Backend);

impl Backend {
    pub fn new(inner: Box<dyn RdpdrBackend>, dir: PathBuf, done: std::sync::mpsc::Sender<PrintedFile>) -> Self {
        Self { inner, dir, jobs: HashMap::new(), next_file_id: 1, done }
    }

    /// Check a finished job and write it to the user's folder.
    fn finish(&self, job: Job) {
        let data = match job {
            Job::Open(data) => data,
            Job::TooLarge => return self.fail("Print job too large"),
        };
        // Apps sometimes open the printer and close it without printing.
        if data.is_empty() {
            return;
        }
        // A job cancelled while it was being sent is closed like a finished one.
        if !is_whole_pdf(&data) {
            tracing::warn!("print job dropped: not a whole PDF ({} bytes)", data.len());
            return self.fail("Printing was cancelled or cut off");
        }
        let stamp = chrono_like_stamp();
        let stem = match document_name(&data) {
            Some(document) => format!("{document} {stamp}"),
            None => format!("Printed {stamp}"),
        };
        match write_new(&self.dir, &stem, &data) {
            Ok(name) => {
                tracing::info!("print job saved: {name} ({} bytes)", data.len());
                let _ = self.done.send(PrintedFile { name, size: data.len(), error: None });
            }
            Err(e) => {
                tracing::warn!("could not save a print job: {e}");
                self.fail("Could not save the print job");
            }
        }
    }

    fn fail(&self, why: &'static str) {
        let _ = self.done.send(PrintedFile { name: String::new(), size: 0, error: Some(why) });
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
        self.jobs.clear();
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
            PrinterIoRequest::Create(create) => {
                let file_id = self.next_file_id;
                self.next_file_id = self.next_file_id.wrapping_add(1).max(1);
                self.jobs.insert(file_id, Job::Open(Vec::new()));
                RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                    device_io_reply: reply(create.device_io_request, NtStatus::SUCCESS),
                    file_id,
                    information: Information::FILE_OPENED,
                })
            }
            PrinterIoRequest::Write(write) => {
                let length = write.write_data.len();
                let file_id = write.device_io_request.file_id;
                let ok = match self.jobs.get_mut(&file_id) {
                    Some(Job::Open(job)) if job.len() + length <= MAX_JOB_BYTES => {
                        job.extend_from_slice(&write.write_data);
                        true
                    }
                    Some(slot) => {
                        *slot = Job::TooLarge;
                        false
                    }
                    None => false,
                };
                RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                    device_io_reply: reply(write.device_io_request, if ok { NtStatus::SUCCESS } else { NtStatus::UNSUCCESSFUL }),
                    length: if ok { length as u32 } else { 0 },
                })
            }
            PrinterIoRequest::Close(close) => {
                if let Some(job) = self.jobs.remove(&close.device_io_request.file_id) {
                    self.finish(job);
                }
                RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
                    device_io_response: reply(close.device_io_request, NtStatus::SUCCESS),
                })
            }
        };
        Ok(vec![SvcMessage::from(pdu)])
    }

    fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
        if let Some(slot) = self.jobs.get_mut(&req.file_id) {
            *slot = Job::TooLarge;
        }
        Ok(vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
            device_io_reply: reply(req, NtStatus::UNSUCCESSFUL),
            length: 0,
        }))])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_pdfs_pass() {
        assert!(is_whole_pdf(b"%PDF-1.7\n...\nstartxref\n9\n%%EOF\r\n"));
        assert!(!is_whole_pdf(b"%PDF-1.7\n1 0 obj << half a"));
        assert!(!is_whole_pdf(b"%!PS-Adobe %%EOF"));
        assert!(!is_whole_pdf(b""));
    }

    /// Send jobs through the printer requests Windows sends: open, write in
    /// pieces, close. Returns what the browser would be told, in order.
    fn print(dir: &std::path::Path, jobs: &[&[u8]]) -> Vec<PrintedFile> {
        use ironrdp_rdpdr::pdu::efs::{DeviceCloseRequest, DeviceWriteRequest, MajorFunction, MinorFunction};
        let (tx, rx) = std::sync::mpsc::channel();
        let mut backend = Backend::new(Box::new(ironrdp_rdpdr::NoopRdpdrBackend), dir.to_path_buf(), tx);
        let io = |file_id, major_function| DeviceIoRequest {
            device_id: PRINTER_DEVICE_ID,
            file_id,
            completion_id: 0,
            major_function,
            minor_function: MinorFunction::from(0),
        };
        for data in jobs {
            // What `PrinterIoRequest::Create` does, without its many unused fields.
            let id = backend.next_file_id;
            backend.next_file_id += 1;
            backend.jobs.insert(id, Job::Open(Vec::new()));
            for piece in data.chunks(64 * 1024) {
                let write = DeviceWriteRequest { device_io_request: io(id, MajorFunction::Write), offset: 0, write_data: piece.to_vec() };
                backend.handle_printer_io_request(PrinterIoRequest::Write(write)).unwrap();
            }
            let close = DeviceCloseRequest { device_io_request: io(id, MajorFunction::Close) };
            backend.handle_printer_io_request(PrinterIoRequest::Close(close)).unwrap();
        }
        rx.try_iter().collect()
    }

    #[test]
    fn every_job_is_saved_whole_or_reported() {
        let dir = std::env::temp_dir().join(format!("portal-print-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let body = vec![b'x'; 3 * 1024 * 1024];
        let good = [b"%PDF-1.7\n".as_slice(), &body, b"\n%%EOF\n"].concat();
        let cut = &good[..good.len() / 2];
        let got = print(&dir, &[&good, cut, b"", &good, &good]);
        assert_eq!(got.len(), 4, "an empty job says nothing");
        assert_eq!(got[1].error, Some("Printing was cancelled or cut off"));
        let saved: Vec<_> = got.iter().filter(|f| f.error.is_none()).collect();
        assert_eq!(saved.len(), 3);
        for f in &saved {
            assert_eq!(std::fs::read(dir.join(&f.name)).unwrap(), good);
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_job_past_the_limit_is_reported() {
        let dir = std::env::temp_dir().join(format!("portal-print-big-{}", std::process::id()));
        let big = vec![b'x'; MAX_JOB_BYTES + 1];
        let got = print(&dir, &[&big]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].error, Some("Print job too large"));
        assert!(!dir.exists());
    }

    /// With `PRINT_SAMPLES` set to a folder of PDFs made by the Windows driver,
    /// run each one through and show what it would be called.
    #[test]
    fn real_driver_output() {
        let Ok(samples) = std::env::var("PRINT_SAMPLES") else { return };
        let dir = std::env::temp_dir().join(format!("portal-print-real-{}", std::process::id()));
        for entry in std::fs::read_dir(samples).unwrap() {
            let path = entry.unwrap().path();
            let data = std::fs::read(&path).unwrap();
            let got = print(&dir, &[&data]);
            assert_eq!(got[0].error, None, "{path:?}");
            println!("{:?} -> {:?}", path.file_name().unwrap(), got[0].name);
            assert_eq!(std::fs::read(dir.join(&got[0].name)).unwrap(), data);
        }
        std::fs::remove_dir_all(&dir).unwrap();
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
}
