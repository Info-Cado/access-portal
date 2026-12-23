//! Built-in browser RDP client.
//!
//! The portal itself is the RDP client: it connects to the host, signs in with
//! the stored Windows credentials (NLA), decodes the screen, and streams changed
//! regions to the browser (see transport.rs and tiles.rs). Mouse and keyboard come
//! back over the same socket. The Windows password never leaves the server.
//!
//! Wire format, server -> browser:
//!   binary  a batch of changed tiles, see `tiles.rs`
//!   text    {"t":"size","w":..,"h":..}       session resolution
//!   text    {"t":"cur", ...}                 pointer shape (png/default/hidden)
//!   text    {"t":"closed","m":".."}          session ended
//!   binary  [7][channels u8][rate u32][16-bit PCM]   sound
//!   binary  [9][channels u8][rate u32][AAC frames]   sound, compressed
//!   binary  [8][PNG]                         a picture copied in the session
//!   text    {"t":"clipfiles","files":[..]}   files copied in the session
//!   text    {"t":"idle","s":..}              disconnecting soon for inactivity
//! Browser -> server: small JSON objects, see `ClientMsg`.

use std::time::Duration;

use anyhow::{anyhow, bail, Context};
use base64::{engine::general_purpose::STANDARD, Engine};
use ironrdp_connector::connection_activation::ConnectionActivationState;
use ironrdp_connector::{
    ClientConnector, Config, ConnectionResult, ConnectorError, ConnectorErrorExt as _,
    ConnectorResult, Credentials, DesktopSize, ServerName,
};
use ironrdp_cliprdr::backend::CliprdrBackend;
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags,
    FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp_cliprdr::CliprdrClient;
use ironrdp_core::{impl_as_any, WriteBuf};
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_pdu::fast_path::{FastPathHeader, FastPathUpdate, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_pdu::surface_commands::{FrameAction, SurfaceCommand};
use ironrdp_pdu::Action;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::{FramedWrite as _, MovableTokioFramed, NetworkClient};
use serde::Deserialize;
use ironrdp_svc::{SvcProcessor, SvcProcessorMessages};
use serde_json::json;

use crate::activity::Actor;
use crate::tiles::Tiles;
use crate::transport::{Incoming, Transport};
use crate::video::{packet_message, Video, VideoEvent};
use tokio::net::TcpStream;

type TlsFramed = MovableTokioFramed<ironrdp_tls::TlsStream<TcpStream>>;

/// Where to connect and as whom.
pub struct Target {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub width: u16,
    pub height: u16,
    /// Windows desktop scale factor in percent (100..=500), matching the viewer's display density.
    pub scale: Option<u32>,
    /// Tell the browser why a session failed (admins only).
    pub show_errors: bool,
    /// Whether the session follows the browser window's size.
    pub resizable: bool,
    /// Whether the browser can decode H.264 (WebCodecs), enabling the video path.
    pub video_ok: bool,
    /// Folder shared with the session as a redirected drive (absolute path).
    pub files_dir: Option<std::path::PathBuf>,
    /// Ask Windows for its graphics pipeline (H.264 from the host).
    pub egfx: bool,
    /// Ask Windows for its lossless graphics pipeline (`ImageQuality = 1` + Planar)
    /// when connecting to the local host.
    pub egfx_lossless: bool,
    /// True when the Windows account is in Full desktop mode (uses `main`'s H.264
    /// path over the internet and never runs openh264).
    pub full_desktop: bool,
    /// True when the browser advertised H.264 High profile (`?vd=2`).
    pub vd_high: bool,
    /// Signalled when an administrator disconnects this session.
    pub kick: Option<std::sync::Arc<crate::presence::Kick>>,
    /// Messages for the browser from the app (an administrator's message, ...).
    pub notices: Option<crate::presence::Notices>,
    /// Disconnect after this long without keyboard or mouse input.
    pub idle: Option<Duration>,
    /// The user's allowed hours: the session ends when they are over.
    pub rules: Option<crate::access::AccessRules>,
    /// Who is using the session, for the activity log.
    pub actor: Option<crate::activity::Actor>,
    /// Where files pasted from the browser wait for Windows to read them.
    pub clip_dir: Option<std::path::PathBuf>,
    /// The browser can decode AAC sound (much smaller than PCM).
    pub sound_aac: bool,
    /// The browser is on the local network: send the screen as lossless
    /// pictures, whole, instead of H.264 (see `tiles.rs`).
    pub lan: bool,
}

/// What a session needs besides the connection itself.
struct Extras {
    /// Print jobs to tell the browser about.
    prints: Option<crate::print::Connection>,
    /// Sound from the session.
    sound: std::sync::mpsc::Receiver<crate::sound::Block>,
    /// The user's microphone and camera.
    devices: crate::devices::SharedRef,
    kick: Option<std::sync::Arc<crate::presence::Kick>>,
    notices: Option<crate::presence::Notices>,
    /// The Windows account, for signing it out on request.
    win_username: String,
    idle: Option<Duration>,
    rules: Option<crate::access::AccessRules>,
    actor: Option<crate::activity::Actor>,
    clip_dir: Option<std::path::PathBuf>,
    files_dir: Option<std::path::PathBuf>,
}

/// Name of the redirected drive inside the session: `\\tsclient\P`.
/// Windows currently shows only the first character of a longer name sent by
/// the RDP library, so a one-letter name keeps the path predictable.
pub const DRIVE_NAME: &str = "P";
/// Soft cap on one batch of screen updates over the internet. Large enough that
/// a typical UI frame (Page Down, dialog open) fits in one batch (one RTT),
/// while still capping huge full-screen photo changes.
const BATCH_BYTES: usize = 256 * 1024;
/// Smaller batch cap on slow internet / mobile links (< 2 Mbit/s).
const SLOW_BATCH_BYTES: usize = 128 * 1024;
/// On the local network the link is never the bottleneck: send everything
/// that changed at once, so the browser paints the whole change in one go
/// instead of a strip at a time.
const LAN_BATCH_BYTES: usize = 64 * 1024 * 1024;
/// Lossless refreshes of photo areas sent as JPEG go in pieces of about this
/// size, one at a time, so a new change never waits long behind one.
const LAN_REFINE_BYTES: usize = 128 * 1024;
/// Photo areas are made lossless once the screen has been still this long
/// (sooner would resend areas that are still moving).
const REFINE_AFTER: Duration = Duration::from_millis(150);
/// Bounded strip-burst coalescing for legacy hosts that send 64-pixel bitmap
/// strips without FrameMarker: waits up to `STRIP_QUIET` for sibling strips
/// (capped at `STRIP_MAX_HOLD` from the first strip) and flushes immediately
/// whenever a scanline wrap (`min_top < prev_top`) signals a new frame or the
/// bottom of the screen is reached. Small typing rects flush at once (0 ms).
const STRIP_QUIET: Duration = Duration::from_millis(8);
const STRIP_MAX_HOLD: Duration = Duration::from_millis(30);
/// Local network: measured link speeds (bytes a second, including the
/// browser's unpacking) at which photo areas go lossless straight away, and
/// below which they go back to JPEG first. Wired gigabit is well above the
/// first; Wi-Fi is usually below the second.
const LOSSLESS_ON_RATE: f64 = 40e6;
const LOSSLESS_OFF_RATE: f64 = 20e6;
/// Internet: measured link speeds (bytes a second) below which we switch to
/// higher PNG compression (`High` + `NoFilter`) and smaller batches.
const SLOW_ON_RATE: f64 = 250_000.0;  // 2 Mbit/s
const SLOW_OFF_RATE: f64 = 375_000.0; // 3 Mbit/s
/// Batches smaller than this say more about the round trip than the speed.
const RATE_SAMPLE_BYTES: usize = 128 * 1024;
const WAN_RATE_SAMPLE_BYTES: usize = 32 * 1024;
/// How many batches may be on their way to the browser at once. Keeping a few
/// in flight keeps a high-latency link busy without bloating queues.
const MAX_IN_FLIGHT: u32 = 4;

/// Largest clipboard text carried in either direction.
const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;
/// Largest copied picture taken from the host (a 4K screenshot is ~33 MB as a bitmap).
const MAX_CLIPBOARD_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// Copied files are read from the host in pieces of this size.
const FILE_CHUNK: u32 = 256 * 1024;
/// Largest file copied out of the session.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Maximum single-session dimensions that stay within both MS-RDPEDISP and
/// H.264 High Profile Level 5.2 (4096x2400 and <= 36,864 macroblocks, covering
/// 4K 3840x2160, 4K 16:10 3840x2400, DCI 4K 4096x2160, and portrait phones).
const MAX_WIDTH: u32 = 4096;
const MAX_HEIGHT: u32 = 2400;
const MAX_MACROBLOCKS: u64 = 36_864;
const MAX_AREA: u64 = MAX_MACROBLOCKS * 256;
/// Maximum combined multi-monitor desktop width and area (two 4K screens).
const MAX_TOTAL_WIDTH: u32 = 8192;
const MAX_TOTAL_AREA: u64 = 2 * MAX_AREA;
const MIN_DIM: u32 = 320;

/// Valid Windows Remote Desktop DPI scale steps (percent).
const WINDOWS_SCALES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// Snap any percentage to the closest Windows DPI scale step (`100..=500`).
pub fn snap_scale_factor(scale: u32) -> u32 {
    let clamped = scale.clamp(100, 500);
    WINDOWS_SCALES
        .into_iter()
        .min_by_key(|&step| step.abs_diff(clamped))
        .unwrap_or(100)
}

/// Companion `deviceScaleFactor` (100, 140 or 180) required alongside
/// `desktopScaleFactor` by MS-RDPBCGR 2.2.1.3.2 / MS-RDPEDISP 2.2.2.2.1.
pub fn device_scale_factor(desktop_scale: u32) -> u32 {
    if desktop_scale >= 180 {
        180
    } else if desktop_scale >= 140 {
        140
    } else {
        100
    }
}

/// Approximate physical display dimensions in millimetres matching `(w, h)` at
/// `desktop_scale`% (at 96 logical DPI), clamped to MS-RDPEDISP's `10..=10000` mm.
pub fn physical_dims_mm(w: u32, h: u32, desktop_scale: u32) -> (u32, u32) {
    let dpi = 96.0 * (f64::from(desktop_scale.clamp(100, 500)) / 100.0);
    let pw = ((f64::from(w) / dpi) * 25.4).round() as u32;
    let ph = ((f64::from(h) / dpi) * 25.4).round() as u32;
    (pw.clamp(10, 10_000), ph.clamp(10, 10_000))
}

/// Clamp a browser-reported viewport to something Windows RDP and H.264 accept,
/// scaling both axes proportionally when over protocol/encoder limits so the
/// aspect ratio is never distorted.
pub fn sane_size(w: u32, h: u32) -> (u16, u16) {
    let (w, h, _) = sane_size_and_scale(w, h, None);
    (w, h)
}

/// Like [`sane_size`], and scales the requested Windows DPI factor down
/// proportionally if the dimensions had to be reduced to fit protocol limits.
pub fn sane_size_and_scale(w: u32, h: u32, scale: Option<u32>) -> (u16, u16, Option<u32>) {
    let mut fw = f64::from(w.max(MIN_DIM));
    let mut fh = f64::from(h.max(MIN_DIM));
    let mut ratio = 1.0f64;
    if fw > f64::from(MAX_WIDTH) {
        ratio = ratio.min(f64::from(MAX_WIDTH) / fw);
    }
    if fh > f64::from(MAX_HEIGHT) {
        ratio = ratio.min(f64::from(MAX_HEIGHT) / fh);
    }
    if fw * fh * ratio * ratio > MAX_AREA as f64 {
        ratio = ratio.min((MAX_AREA as f64 / (fw * fh)).sqrt());
    }
    fw *= ratio;
    fh *= ratio;
    let cw = (fw.round() as u32).clamp(MIN_DIM, MAX_WIDTH);
    let ch = (fh.round() as u32).clamp(MIN_DIM, MAX_HEIGHT);
    let mut out_w = (cw & !3).max(MIN_DIM);
    let mut out_h = (ch & !1).max(MIN_DIM);
    let mut mb_ratio = ratio;
    while u64::from(out_w.div_ceil(16)) * u64::from(out_h.div_ceil(16)) > MAX_MACROBLOCKS {
        let mbs = u64::from(out_w.div_ceil(16)) * u64::from(out_h.div_ceil(16));
        let shrink = (MAX_MACROBLOCKS as f64 / mbs as f64).sqrt();
        let mut nw = ((f64::from(out_w) * shrink).floor() as u32 & !3).max(MIN_DIM);
        let mut nh = ((f64::from(out_h) * shrink).floor() as u32 & !1).max(MIN_DIM);
        if nw == out_w && nh == out_h {
            if out_w >= out_h && out_w > MIN_DIM {
                nw -= 4;
            } else if out_h > MIN_DIM {
                nh -= 2;
            } else {
                break;
            }
        }
        out_w = nw;
        out_h = nh;
        mb_ratio *= shrink;
    }
    let out_scale = scale.map(|s| snap_scale_factor((f64::from(s) * mb_ratio).round() as u32));
    (out_w as u16, out_h as u16, out_scale)
}

/// Clamp a list of side-by-side monitors so each stays within Level 5.2
/// macroblocks and the combined desktop fits within `MAX_TOTAL_WIDTH` and
/// `MAX_TOTAL_AREA`.
fn clamp_monitors(raw: Vec<(u32, u32)>, scales: &[u32], default_scale: u32) -> Vec<(u32, u32, u32)> {
    let mut monitors: Vec<(u32, u32, u32)> = raw
        .into_iter()
        .take(4)
        .enumerate()
        .map(|(i, (w, h))| {
            let req_sc = scales.get(i).copied().unwrap_or(default_scale);
            let (w, h, out_sc) = sane_size_and_scale(w, h, Some(req_sc));
            (u32::from(w), u32::from(h), out_sc.unwrap_or(100))
        })
        .collect();
    if monitors.len() <= 1 {
        return monitors;
    }
    let tot_w: u32 = monitors.iter().map(|m| m.0).sum();
    let tot_h: u32 = monitors.iter().map(|m| m.1).max().unwrap_or(MIN_DIM);
    let mut cap = 1.0f64;
    if tot_w > MAX_TOTAL_WIDTH {
        cap = cap.min(f64::from(MAX_TOTAL_WIDTH) / f64::from(tot_w));
    }
    let area = u64::from(tot_w) * u64::from(tot_h);
    if area > MAX_TOTAL_AREA {
        cap = cap.min((MAX_TOTAL_AREA as f64 / area as f64).sqrt());
    }
    if cap < 1.0 {
        for m in &mut monitors {
            let nw = ((f64::from(m.0) * cap).floor() as u32).max(MIN_DIM);
            let nh = ((f64::from(m.1) * cap).floor() as u32).max(MIN_DIM);
            let nsc = (f64::from(m.2) * cap).round() as u32;
            let (w, h, s) = sane_size_and_scale(nw, nh, Some(nsc));
            *m = (u32::from(w), u32::from(h), s.unwrap_or(100));
        }
    }
    monitors
}

#[derive(Deserialize)]
#[serde(tag = "t")]
enum ClientMsg {
    /// mouse move
    #[serde(rename = "m")]
    Move { x: i32, y: i32 },
    /// mouse button: b = 0 left, 1 middle, 2 right (DOM numbering)
    #[serde(rename = "b")]
    Button { b: u8, d: bool },
    /// wheel, in notches (positive = away from the user / right)
    #[serde(rename = "w")]
    Wheel { v: i32, h: i32 },
    /// key by DOM `KeyboardEvent.code`
    #[serde(rename = "k")]
    Key { c: String, d: bool },
    /// lock-key state, sent when the browser regains focus
    #[serde(rename = "sync")]
    Sync { caps: bool, num: bool, scroll: bool },
    /// focus lost: release everything that is held down
    #[serde(rename = "rel")]
    ReleaseAll,
    /// the browser window changed size (or display scale factor)
    #[serde(rename = "resize")]
    Resize { w: u32, h: u32, #[serde(default)] sc: Option<u32> },
    /// text the user copied on their own computer
    #[serde(rename = "clip")]
    Clip { s: String },
    /// the browser has drawn screen batch `n` (`bad != 0` requests cache reset + full repaint)
    #[serde(rename = "ack")]
    Ack {
        n: u32,
        #[serde(default)]
        bad: u8,
    },
    /// the browser has drawn graphics-pipeline frame `id`
    #[serde(rename = "fa")]
    FrameAck { id: u32 },
    /// the user chose "Sign out of Windows" (closes their apps)
    #[serde(rename = "signout")]
    SignOut,
    /// text typed on an on-screen keyboard, which reports characters, not keys
    #[serde(rename = "txt")]
    Text { s: String },
    /// sound on or off for this browser
    #[serde(rename = "snd")]
    Sound { on: bool },
    /// the session's screens: one entry per monitor, left to right, with optional per-monitor scale factors
    #[serde(rename = "monitors")]
    Monitors { m: Vec<(u32, u32)>, #[serde(default)] sc: Option<Vec<u32>> },
    /// measuring the link: answered at once with {"t":"pong","n":n}
    #[serde(rename = "ping")]
    Ping { n: f64 },
    /// a picture copied on the user's computer, uploaded as PNG to the
    /// clipboard folder `b` as `f`
    #[serde(rename = "clipimg")]
    ClipImage { b: String, f: String },
    /// files copied on the user's computer, uploaded to clipboard folder `b`
    #[serde(rename = "clipfiles")]
    ClipFiles { b: String, f: Vec<String> },
    /// save the files copied in the session to the user's folder
    #[serde(rename = "fetch")]
    Fetch,
}

/// What the clipboard channel tells the session loop. The channel calls its
/// backend synchronously while a PDU is processed, so events are queued and
/// handled once processing returns.
enum ClipEvent {
    /// The host wants to know what is on our clipboard.
    RequestFormatList,
    /// Something was copied on the host: text, a picture, files (the format
    /// that lists them).
    RemoteCopy { text: bool, image: bool, files: Option<ClipboardFormatId> },
    /// The host is pasting and asks for our data in this format.
    DataRequest(ClipboardFormatId),
    /// The host's answer to our last paste request; `None` if it failed.
    RemoteData(Option<Vec<u8>>),
    /// The files copied on the host, and the lock that keeps them readable.
    RemoteFiles(Vec<FileDescriptor>, Option<u32>),
    /// The host is pasting our files and wants (part of) one.
    FileRequest(FileContentsRequest),
    /// Part of a host file we asked for; `None` if it failed.
    FileData { stream_id: u32, data: Option<Vec<u8>> },
}

/// What is on the user's own clipboard, offered to the host.
enum LocalClip {
    Text(String),
    /// A picture as a Windows bitmap (CF_DIB).
    Image(Vec<u8>),
    /// Files waiting in the clipboard folder.
    Files(Vec<std::path::PathBuf>),
}

/// What our pending paste requests to the host were for, oldest first.
#[derive(Clone, Copy)]
enum Paste {
    Text,
    Image,
}

/// Copying files out of the session into the user's folder, one at a time.
struct Fetch {
    /// (index in the host's list, file name, size if known)
    queue: std::collections::VecDeque<(i32, String, Option<u64>)>,
    current: Option<FetchFile>,
    data_id: Option<u32>,
    next_stream: u32,
    saved: Vec<String>,
    last_progress: std::time::Instant,
}

struct FetchFile {
    index: i32,
    name: String,
    size: Option<u64>,
    stream_id: u32,
    file: tokio::fs::File,
    part: std::path::PathBuf,
    got: u64,
}

fn utf16_text(data: &[u8]) -> String {
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// Windows FILETIME (100 ns since 1601) from a file's modification time.
fn filetime(meta: &std::fs::Metadata) -> Option<u64> {
    let since = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since.as_secs() * 10_000_000 + u64::from(since.subsec_nanos() / 100) + 116_444_736_000_000_000)
}

fn describe_files(paths: &[std::path::PathBuf]) -> Vec<FileDescriptor> {
    paths
        .iter()
        .filter_map(|p| {
            let meta = std::fs::metadata(p).ok()?;
            let name = p.file_name()?.to_string_lossy().into_owned();
            let mut d = FileDescriptor::new(name)
                .with_attributes(ClipboardFileAttributes::NORMAL)
                .with_file_size(meta.len());
            if let Some(t) = filetime(&meta) {
                d = d.with_last_write_time(t);
            }
            Some(d)
        })
        .collect()
}

/// A plain file name that can't point outside its folder.
fn plain_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', ':']) && name != "." && name != ".." && !name.starts_with('.')
}

/// A file name that is free in `dir`: "report.pdf", then "report (1).pdf", ...
async fn free_name(dir: &std::path::Path, name: &str) -> String {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
        _ => (name.to_string(), String::new()),
    };
    let mut candidate = name.to_string();
    let mut n = 1;
    while tokio::fs::try_exists(dir.join(&candidate)).await.unwrap_or(false) {
        candidate = format!("{stem} ({n}){ext}");
        n += 1;
    }
    candidate
}

#[derive(Debug)]
struct ClipBackend {
    tx: std::sync::mpsc::Sender<ClipEvent>,
}

impl_as_any!(ClipBackend);

impl CliprdrBackend for ClipBackend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    // Text, pictures and files (streamed on request, with locking so a copy
    // stays readable while it is being read).
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
    }

    fn on_ready(&mut self) {}

    fn on_request_format_list(&mut self) {
        let _ = self.tx.send(ClipEvent::RequestFormatList);
    }

    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let has = |id: ClipboardFormatId| available_formats.iter().any(|f| f.id() == id);
        let files = available_formats
            .iter()
            .find(|f| f.name().is_some_and(|n| n.value() == "FileGroupDescriptorW"))
            .map(|f| f.id());
        let _ = self.tx.send(ClipEvent::RemoteCopy {
            text: has(ClipboardFormatId::CF_UNICODETEXT),
            image: has(ClipboardFormatId::CF_DIB),
            files,
        });
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let _ = self.tx.send(ClipEvent::DataRequest(request.format));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let ok = !response.is_error() && response.data().len() <= MAX_CLIPBOARD_IMAGE_BYTES;
        let _ = self.tx.send(ClipEvent::RemoteData(ok.then(|| response.data().to_vec())));
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        let _ = self.tx.send(ClipEvent::RemoteFiles(files.to_vec(), clip_data_id));
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let _ = self.tx.send(ClipEvent::FileRequest(request));
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let _ = self.tx.send(ClipEvent::FileData {
            stream_id: response.stream_id(),
            data: (!response.is_error()).then(|| response.data().to_vec()),
        });
    }

    fn on_lock(&mut self, _data_id: LockDataId) {}
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

/// The shared drive: one folder on the portal host, shown inside the session.
#[cfg(windows)]
fn drive_channel(
    dir: &std::path::Path,
    prints: &crate::print::Connection,
    account: &str,
) -> anyhow::Result<ironrdp_rdpdr::Rdpdr> {
    use ironrdp_rdpdr::{RdpdrBackendFactory as _, RdpdrDrive};
    use ironrdp_rdpdr_native::{RedirectedDrive, WindowsRdpdrBackendFactory, FIRST_NAMED_DRIVE_DEVICE_ID};

    let drive = RedirectedDrive::new(FIRST_NAMED_DRIVE_DEVICE_ID, DRIVE_NAME, dir, false).map_err(|e| anyhow!("drive setup: {e}"))?;
    let product = WindowsRdpdrBackendFactory::new(drive)
        .build_rdpdr_backend()
        .map_err(|e| anyhow!("drive backend: {e}"))?;
    let (backend, drives) = product.into_parts();
    let drives = drives.into_iter().map(RdpdrDrive::into_parts).collect();
    // Printing rides on the same channel: jobs land in the same folder as PDFs.
    Ok(crate::print::Backend::new(backend, prints, account).channel().with_drives(Some(drives)))
}

/// Encode queued messages of one static channel into a frame for the host.
fn svc_frame<P: SvcProcessor + 'static>(
    stage: &ActiveStage,
    messages: SvcProcessorMessages<P>,
) -> anyhow::Result<Vec<u8>> {
    stage
        .process_svc_processor_messages(messages)
        .map_err(|e| anyhow!("encoding channel data: {e:#}"))
}

/// NTLM needs no outbound network calls; Kerberos would, and is not configured.
struct NoNetwork;

impl NetworkClient for NoNetwork {
    async fn send(
        &mut self,
        _request: &ironrdp_connector::sspi::generator::NetworkRequest,
    ) -> ConnectorResult<Vec<u8>> {
        Err(ConnectorError::general("Kerberos network requests are not supported"))
    }
}

/// True when the RDP target is the local machine (`127.0.0.1` / `localhost` / `::1`).
fn is_local_rdp_host(host: &str) -> bool {
    matches!(host.trim().to_ascii_lowercase().as_str(), "127.0.0.1" | "localhost" | "::1")
}

/// Maximum time a connection waits at the per-connection `ImageQuality` gate
/// behind an opposite-mode startup.
const GATE_WAIT_TIMEOUT: Duration = Duration::from_secs(12);
/// Maximum time a connection may hold the `ImageQuality` gate while waiting for
/// RDP sign-in + graphics `CapabilitiesConfirm`, so a hanging start cannot stall
/// other users.
const GATE_HOLD_TIMEOUT: Duration = Duration::from_secs(10);

/// Why [`session`] returned to [`run`].
enum SessionEnd {
    /// Normal end (user closed tab, signed out, host terminated, idle/hours).
    Closed(String),
    /// Exact lossless mode received a lossy codec (`Avc420`, `Avc444`,
    /// `RemoteFx`, or `WireToSurface2`), requesting a reconnect or fallback.
    LossyCodec(&'static str),
}

/// Use MS-RDPEGFX with H.264 disabled (`AVC_DISABLED`) feeding `Tiles` when
/// requested for a restricted local-host account and permitted by `EGFX_LOSSLESS`.
fn want_egfx_lossless(target: &Target) -> bool {
    if target.egfx || !target.egfx_lossless || !is_local_rdp_host(&target.host) {
        return false;
    }
    if let Ok(v) = std::env::var("EGFX_LOSSLESS") {
        if matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no") {
            return false;
        }
    }
    cfg!(windows) && crate::host::egfx_lossless_policy_enabled()
}

fn config(target: &Target, egfx_lossless: bool) -> Config {
    let use_egfx = target.egfx || egfx_lossless;
    let scale = snap_scale_factor(target.scale.unwrap_or(100));
    Config {
        desktop_size: DesktopSize { width: target.width, height: target.height },
        monitor_layout: None,
        desktop_scale_factor: scale,
        desktop_physical_size: Some(physical_dims_mm(u32::from(target.width), u32::from(target.height), scale)),
        desktop_orientation: None,
        device_scale_factor: Some(device_scale_factor(scale)),
        monitor_extended_layout: None,
        relative_mouse_input: false,
        // NLA only: never fall back to the graphical logon screen.
        enable_tls: false,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username: target.username.clone(),
            password: target.password.clone(),
        },
        domain: None,
        // A current client build: Windows only offers newer features (microphone,
        // camera) to clients that report one.
        client_build: 22621,
        client_name: "access-portal".to_owned(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        // A black-screen single-program session is done with the account's shell
        // (see host::set_desktop_mode), not the RDP alternate shell: Windows Home
        // delivers an alternate shell but refuses to launch it ("Access is
        // denied"), the same way it refuses RemoteApp.
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: if cfg!(windows) { MajorPlatformType::WINDOWS } else { MajorPlatformType::UNIX },
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: true,
        enable_audio_capture: true,
        // Always keep ClearType font smoothing and desktop composition on so
        // text stays as sharp as a local monitor on every link.
        performance_flags: PerformanceFlags::ENABLE_FONT_SMOOTHING | PerformanceFlags::ENABLE_DESKTOP_COMPOSITION,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        compression_type: None,
        // Pointer shapes are forwarded to the browser, which draws the cursor itself.
        enable_server_pointer: true,
        pointer_software_rendering: false,
        multitransport_flags: None,
        // Enable MS-RDPEGFX for both H.264 passthrough (`target.egfx`) and
        // lossless Planar -> Tiles (`egfx_lossless`, when host has ImageQuality=1).
        support_dyn_vc_gfx_protocol: use_egfx,
    }
}

#[allow(clippy::type_complexity)]
async fn connect(
    target: &Target,
    egfx_lossless: bool,
    #[cfg_attr(not(windows), allow(unused_variables))] prints: Option<&crate::print::Connection>,
) -> anyhow::Result<(
    ConnectionResult,
    TlsFramed,
    std::sync::mpsc::Receiver<ClipEvent>,
    Option<crate::gfx::SharedRef>,
    std::sync::mpsc::Receiver<crate::sound::Block>,
    crate::devices::SharedRef,
)> {
    let addr = format!("{}:{}", target.host, target.port);
    let tcp = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&addr))
        .await
        .map_err(|_| anyhow!("timed out connecting to {addr}"))?
        .with_context(|| format!("connecting to {addr}"))?;
    tcp.set_nodelay(true).ok();
    let client_addr = tcp.local_addr().context("local address")?;

    let mut framed = MovableTokioFramed::new(tcp);
    let (clip_tx, clip_rx) = std::sync::mpsc::channel();
    #[allow(unused_mut)]
    let (sound_tx, sound_rx) = std::sync::mpsc::channel();
    // Display control lets the session follow the browser window's size.
    // Sound: Windows prefers the dynamic audio channels, and sends AAC only on
    // the "lossy" one; both share one negotiation.
    let audio = ironrdp_rdpsnd::client::RdpsndDvcState::new(Box::new(crate::sound::Backend::new(sound_tx.clone(), target.sound_aac)));
    // The user's microphone and camera, for apps in the session.
    let devices = crate::devices::SharedRef::default();
    let mut dvc = DrdynvcClient::new()
        .with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new())))
        .with_dynamic_channel(audio.channel())
        .with_dynamic_channel(audio.lossy_channel())
        .with_dynamic_channel(crate::devices::microphone(devices.clone()))
        .with_dynamic_channel(crate::devices::camera_enumerator(devices.clone()))
        .with_dynamic_channel(crate::devices::camera_device(devices.clone()));
    let mut gfx_shared = None;
    if target.egfx {
        let (gfx, shared) = crate::gfx::channel();
        dvc = dvc.with_dynamic_channel(gfx);
        gfx_shared = Some(shared);
    } else if egfx_lossless {
        let (gfx, shared) = crate::gfx::channel_lossless();
        dvc = dvc.with_dynamic_channel(gfx);
        gfx_shared = Some(shared);
    }
    let mut connector = ClientConnector::new(config(target, egfx_lossless), client_addr)
        .with_static_channel(dvc)
        .with_static_channel(CliprdrClient::new(Box::new(ClipBackend { tx: clip_tx })))
        // The older sound channel: used when the dynamic ones aren't, and Windows
        // only starts device redirection when it is there.
        .with_static_channel(ironrdp_rdpsnd::client::Rdpsnd::new(Box::new(crate::sound::Backend::new(sound_tx, false))));
    #[cfg(windows)]
    if let (Some(dir), Some(prints)) = (&target.files_dir, prints) {
        match drive_channel(dir, prints, &target.username) {
            Ok(rdpdr) => connector.attach_static_channel(rdpdr),
            Err(e) => tracing::warn!("file sharing disabled for {}: {e:#}", target.username),
        }
    }

    let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector)
        .await
        .map_err(|e| anyhow!("RDP negotiation failed: {e:#}"))?;

    // The host's certificate is self-signed; the channel is bound to it by CredSSP.
    let tcp = framed.into_inner_no_leftover();
    let (tls, cert) = ironrdp_tls::upgrade(tcp, &target.host).await.context("TLS upgrade")?;
    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&cert)
        .ok_or_else(|| anyhow!("host certificate has no public key"))?
        .to_owned();

    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = MovableTokioFramed::new(tls);

    let outcome = ironrdp_tokio::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut NoNetwork,
        ServerName::new(target.host.clone()),
        server_public_key,
        None,
    )
    .await
    .map_err(|e| anyhow!("RDP sign-in failed: {e:#}"))?;

    let result = outcome.into_connected().map_err(|e| anyhow!("{e:#}"))?;
    Ok((result, framed, clip_rx, gfx_shared, sound_rx, devices))
}

/// Compute the remaining `connect()` timeout under the `ImageQuality` gate:
/// only exact-mode starts (`egfx_lossless == true`) set `ImageQuality = 1` and
/// are bounded to `GATE_HOLD_TIMEOUT`; Full desktop H.264 starts keep `main`'s
/// unbounded connect once past `enter_h264`.
fn connect_gate_limit(egfx_lossless: bool, hold_elapsed: Option<Duration>) -> Option<Duration> {
    if egfx_lossless {
        hold_elapsed.map(|elapsed| GATE_HOLD_TIMEOUT.saturating_sub(elapsed))
    } else {
        None
    }
}

/// Run `fut` bounded by the remaining `ImageQuality` gate hold duration when an
/// exact-mode gate guard is held, so a hanging TLS/CredSSP/RDP connect always
/// drops the guard and removes `ImageQuality = 1` within `GATE_HOLD_TIMEOUT`.
async fn run_under_gate_hold<T, F>(
    remaining: Option<Duration>,
    username: &str,
    fut: F,
) -> anyhow::Result<T>
where
    F: std::future::Future<Output = anyhow::Result<T>>,
{
    match remaining {
        Some(limit) => match tokio::time::timeout(limit, fut).await {
            Ok(res) => res,
            Err(_) => {
                tracing::warn!(
                    "rdp connect for {username} exceeded {} s mode gate hold limit; aborting connect and releasing gate",
                    GATE_HOLD_TIMEOUT.as_secs()
                );
                Err(anyhow!(
                    "Remote Desktop sign-in took longer than {} s. Please try again.",
                    GATE_HOLD_TIMEOUT.as_secs()
                ))
            }
        },
        None => fut.await,
    }
}

/// Run one RDP session for one browser tab. Returns when either side closes,
/// with what the user was told about why it ended, and whether it failed
/// (could not be opened or broke) rather than ended normally.
pub async fn run(mut target: Target, mut io: Box<dyn Transport>) -> (String, Option<String>) {
    if target.lan {
        // No H.264 at all on the local network: restricted accounts still use
        // exact lossless frames (zero tearing), while Full desktop accounts use
        // classic lossless bitmaps just like `main`.
        target.egfx = false;
        target.video_ok = false;
    }

    let mut want_exact = want_egfx_lossless(&target);
    let mut exact_retries = 0u8;
    let outcome: anyhow::Result<String> = loop {
        let mut egfx_lossless = false;
        let mut start_guard: Option<crate::host::ImageQualityGuard> = None;

        if want_exact {
            let gate = crate::host::image_quality_gate();
            match gate.enter_exact(GATE_WAIT_TIMEOUT).await {
                Some(guard) => {
                    tracing::debug!(
                        "mode gate (exact) for {}: waited {:.1} ms (max {:.1} ms), enabled={}",
                        target.username,
                        guard.waited.as_secs_f64() * 1000.0,
                        gate.max_wait_ms(),
                        guard.exact_enabled
                    );
                    if guard.exact_enabled {
                        egfx_lossless = true;
                        start_guard = Some(guard);
                    } else {
                        tracing::warn!(
                            "exact mode unavailable for {} (administrator ImageQuality or rights); falling back to main path",
                            target.username
                        );
                        drop(guard);
                        want_exact = false;
                        if !target.lan && target.vd_high {
                            target.egfx = true;
                        }
                    }
                }
                None => {
                    tracing::warn!(
                        "mode gate (exact) timed out for {} after {} s; falling back to main path",
                        target.username,
                        GATE_WAIT_TIMEOUT.as_secs()
                    );
                    want_exact = false;
                    if !target.lan && target.vd_high {
                        target.egfx = true;
                    }
                }
            }
        } else if target.egfx && cfg!(windows) && is_local_rdp_host(&target.host) {
            // Wait until any concurrent exact start has finished and deleted ImageQuality=1.
            let gate = crate::host::image_quality_gate();
            match gate.enter_h264(GATE_WAIT_TIMEOUT).await {
                Some(guard) => {
                    tracing::debug!(
                        "mode gate (h264) for {}: waited {:.1} ms (max {:.1} ms)",
                        target.username,
                        guard.waited.as_secs_f64() * 1000.0,
                        gate.max_wait_ms()
                    );
                    start_guard = Some(guard);
                }
                None => {
                    tracing::warn!(
                        "mode gate (h264) timed out for {} after {} s; refusing to connect while ImageQuality=1 may still be set",
                        target.username,
                        GATE_WAIT_TIMEOUT.as_secs()
                    );
                    break Err(anyhow!(
                        "Another session is still starting; please try again in a moment."
                    ));
                }
            }
        }

        tracing::debug!(
            "session for {}: local network {}, full_desktop {}, egfx {}, egfx_lossless {}",
            target.username,
            target.lan,
            target.full_desktop,
            target.egfx,
            egfx_lossless
        );
        let prints = target.files_dir.as_deref().map(crate::print::Connection::new);
        let connect_limit = connect_gate_limit(
            egfx_lossless,
            start_guard.as_ref().map(|g| g.hold_elapsed()),
        );
        let connected = run_under_gate_hold(
            connect_limit,
            &target.username,
            connect(&target, egfx_lossless, prints.as_ref()),
        )
        .await;
        let connected = connected.map(|(result, framed, clip_rx, gfx, sound, devices)| {
            let extras = Extras {
                prints,
                sound,
                devices,
                kick: target.kick.clone(),
                notices: target.notices.take(),
                win_username: target.username.clone(),
                idle: target.idle,
                rules: target.rules.clone(),
                actor: target.actor.clone(),
                clip_dir: target.clip_dir.clone(),
                files_dir: target.files_dir.clone(),
            };
            (result, framed, clip_rx, gfx, extras)
        });
        let step = match connected {
            Ok((result, framed, clip_rx, gfx, extras)) => {
                let initial_scale = snap_scale_factor(target.scale.unwrap_or(100));
                session(
                    result,
                    framed,
                    clip_rx,
                    target.resizable,
                    initial_scale,
                    target.video_ok && !target.egfx && !egfx_lossless,
                    target.lan,
                    gfx,
                    start_guard,
                    extras,
                    io.as_mut(),
                )
                .await
            }
            Err(e) => {
                drop(start_guard);
                Err(e)
            }
        };
        match step {
            Ok(SessionEnd::Closed(reason)) => break Ok(reason),
            Ok(SessionEnd::LossyCodec(codec)) => {
                if exact_retries == 0 {
                    exact_retries += 1;
                    tracing::warn!(
                        "exact mode for {} received lossy codec {codec}; reconnecting once",
                        target.username
                    );
                    continue;
                }
                tracing::warn!(
                    "exact mode for {} still received lossy codec {codec} after retry; falling back to main path",
                    target.username
                );
                want_exact = false;
                if !target.lan && target.vd_high {
                    target.egfx = true;
                }
                continue;
            }
            Err(e) => break Err(e),
        }
    };
    let mut failure = None;
    let message = match outcome {
        Ok(reason) => reason,
        Err(e) => {
            tracing::warn!("rdp session for {} ended with error: {e:#}", target.username);
            failure = Some(format!("{e:#}"));
            if target.show_errors {
                format!("{e:#}")
            } else {
                "The app could not be opened. Please try again or contact your administrator.".to_owned()
            }
        }
    };
    let _ = io.send_text(json!({"t": "closed", "m": message}).to_string()).await;
    // Let the message leave before the link closes: a data channel drops
    // whatever is still queued when it closes, and the page would then
    // reconnect instead of showing why the session ended.
    tokio::time::sleep(Duration::from_millis(600)).await;
    io.close().await;
    (message, failure)
}

fn png(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() / 8 + 256);
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header()?;
        writer.write_image_data(data)?;
    }
    Ok(out)
}

/// Encode one graphics-pipeline H.264 picture message (binary kind `5`).
///
/// Format (little endian):
///   `[5][surface u16][flags u8][rects u16][frame_id u32 if flags & 4]`
///   `[x, y, w, h u16 each rect][Annex B bytes]`
///   flags: `1` = draw, `2` = keyframe, `4` = fused EndFrame follows immediately
fn encode_gfx_video(
    surface: u16,
    draw: bool,
    key: bool,
    rects: &[crate::gfx::Rect],
    data: &[u8],
    end_frame: Option<u32>,
) -> Vec<u8> {
    let mut flags = u8::from(draw) | (u8::from(key) << 1);
    let extra = if end_frame.is_some() {
        flags |= 4;
        4
    } else {
        0
    };
    let mut msg = Vec::with_capacity(6 + extra + rects.len() * 8 + data.len());
    msg.push(5);
    msg.extend_from_slice(&surface.to_le_bytes());
    msg.push(flags);
    msg.extend_from_slice(&(rects.len() as u16).to_le_bytes());
    if let Some(id) = end_frame {
        msg.extend_from_slice(&id.to_le_bytes());
    }
    for &(x, y, w, h) in rects {
        for v in [x, y, w, h] {
            msg.extend_from_slice(&v.to_le_bytes());
        }
    }
    msg.extend_from_slice(data);
    msg
}

/// Graphics-pipeline operations to the browser. Consecutive commands go as one
/// JSON message; pictures and pixels as binary messages between them, so the
/// browser sees everything in Windows' order. When an `EndFrame` immediately
/// follows a video picture, its frame id is fused into the binary header so
/// every video frame saves one JSON message and transport round-trip.
///
/// Binary formats (little endian):
///   H.264 picture: `[5][surface u16][flags u8: 1 = draw, 2 = keyframe, 4 = fused EndFrame]`
///                  `[rects u16][frame_id u32 if flags & 4][x, y, w, h u16 each rect][Annex B bytes]`
///   pixels:        `[6][surface u16][x u16][y u16][w u16][h u16][PNG]`
async fn send_gfx_ops(io: &mut dyn Transport, ops: Vec<crate::gfx::Op>) -> anyhow::Result<()> {
    use crate::gfx::Op;
    let mut batch: Vec<serde_json::Value> = Vec::new();
    let mut iter = ops.into_iter().peekable();
    while let Some(op) = iter.next() {
        let json = match op {
            Op::Reset { width, height } => json!({"o": "reset", "w": width, "h": height}),
            Op::CreateSurface { id, width, height } => json!({"o": "cs", "id": id, "w": width, "h": height}),
            Op::DeleteSurface { id } => json!({"o": "ds", "id": id}),
            Op::MapSurface { id, x, y, target_w, target_h } => match (target_w, target_h) {
                (Some(tw), Some(th)) => json!({"o": "ms", "id": id, "x": x, "y": y, "tw": tw, "th": th}),
                _ => json!({"o": "ms", "id": id, "x": x, "y": y}),
            },
            Op::Fill { surface, rgb, rects } => json!({"o": "fill", "s": surface, "c": rgb, "r": rects}),
            Op::Copy { from, to, rect, points } => json!({"o": "copy", "f": from, "s": to, "r": rect, "p": points}),
            Op::ToCache { surface, slot, rect } => json!({"o": "tc", "s": surface, "slot": slot, "r": rect}),
            Op::FromCache { slot, surface, points } => json!({"o": "fc", "s": surface, "slot": slot, "p": points}),
            Op::Evict { slot } => json!({"o": "ev", "slot": slot}),
            Op::EndFrame { id } => json!({"o": "ef", "id": id}),
            Op::Video { surface, draw, key, rects, data } => {
                if !batch.is_empty() {
                    send_json(io, json!({"t": "g", "ops": std::mem::take(&mut batch)})).await?;
                }
                let fused_end = if matches!(iter.peek(), Some(Op::EndFrame { .. })) {
                    match iter.next() {
                        Some(Op::EndFrame { id }) => Some(id),
                        _ => None,
                    }
                } else {
                    None
                };
                let msg = encode_gfx_video(surface, draw, key, &rects, &data, fused_end);
                io.send_binary(msg).await?;
                continue;
            }
            Op::Pixels { surface, rect: (x, y, w, h), rgb } => {
                if !batch.is_empty() {
                    send_json(io, json!({"t": "g", "ops": std::mem::take(&mut batch)})).await?;
                }
                if w == 0 || h == 0 {
                    continue;
                }
                let Some(image) = crate::tiles::encode_lossless_png(&rgb, usize::from(w), usize::from(h)) else {
                    tracing::warn!(
                        "graphics Op::Pixels PNG encode failed for surface {surface} ({w}x{h}, {} bytes)",
                        rgb.len()
                    );
                    anyhow::bail!(
                        "graphics pixel update had invalid dimensions ({w}x{h}, {} bytes)",
                        rgb.len()
                    );
                };
                let mut msg = Vec::with_capacity(11 + image.len());
                msg.push(6);
                for v in [surface, x, y, w, h] {
                    msg.extend_from_slice(&v.to_le_bytes());
                }
                msg.extend_from_slice(&image);
                io.send_binary(msg).await?;
                continue;
            }
        };
        batch.push(json);
    }
    if !batch.is_empty() {
        send_json(io, json!({"t": "g", "ops": batch})).await?;
    }
    Ok(())
}

async fn send_json(io: &mut dyn Transport, value: serde_json::Value) -> anyhow::Result<()> {
    io.send_text(value.to_string()).await
}

/// Answer the host reading (part of) one of the files the user pasted.
async fn file_contents(paths: &[std::path::PathBuf], req: &FileContentsRequest) -> FileContentsResponse<'static> {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    let Some(path) = usize::try_from(req.index).ok().and_then(|i| paths.get(i)) else {
        return FileContentsResponse::new_error(req.stream_id);
    };
    if req.flags.contains(FileContentsFlags::SIZE) {
        return match tokio::fs::metadata(path).await {
            Ok(meta) => FileContentsResponse::new_size_response(req.stream_id, meta.len()),
            Err(_) => FileContentsResponse::new_error(req.stream_id),
        };
    }
    let read = async {
        let mut file = tokio::fs::File::open(path).await?;
        file.seek(std::io::SeekFrom::Start(req.position)).await?;
        let want = (req.requested_size as usize).min(8 * 1024 * 1024);
        let mut buf = vec![0u8; want];
        let mut got = 0;
        while got < want {
            let n = file.read(&mut buf[got..]).await?;
            if n == 0 {
                break;
            }
            got += n;
        }
        buf.truncate(got);
        std::io::Result::Ok(buf)
    };
    match read.await {
        Ok(data) => FileContentsResponse::new_data_response(req.stream_id, data),
        Err(_) => FileContentsResponse::new_error(req.stream_id),
    }
}

/// Where a file the browser put on the clipboard waits: `<clipboard>/<batch>/<name>`.
fn clip_path(dir: &Option<std::path::PathBuf>, batch: &str, name: &str) -> Option<std::path::PathBuf> {
    let dir = dir.as_ref()?;
    let batch_ok = (8..=64).contains(&batch.len()) && batch.bytes().all(|b| b.is_ascii_hexdigit());
    (batch_ok && plain_name(name)).then(|| dir.join(batch).join(name))
}

/// Remove clipboard batches older than an hour, except `keep`.
fn prune_clipboard(dir: &Option<std::path::PathBuf>, keep: &str) {
    let Some(dir) = dir else { return };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(3600));
        if old && entry.file_name() != keep {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

enum ClipAction {
    Event(ClipEvent),
    RequestFile(FileContentsRequest),
}

enum FetchStep {
    Ignore,
    Progress { name: String, got: u64, size: u64 },
    Saved { name: String, size: u64 },
    Failed { name: String },
}

impl Fetch {
    /// The next piece to ask the host for, opening the next file when needed.
    async fn next_request(&mut self, dir: &std::path::Path) -> anyhow::Result<Option<FileContentsRequest>> {
        loop {
            if let Some(cur) = &self.current {
                let (flags, position, requested_size) = match cur.size {
                    None => (FileContentsFlags::SIZE, 0, 8),
                    Some(total) => (FileContentsFlags::RANGE, cur.got, (total - cur.got).min(u64::from(FILE_CHUNK)) as u32),
                };
                return Ok(Some(FileContentsRequest {
                    stream_id: cur.stream_id,
                    index: cur.index,
                    flags,
                    position,
                    requested_size,
                    data_id: self.data_id,
                }));
            }
            let Some((index, name, size)) = self.queue.pop_front() else { return Ok(None) };
            self.next_stream = self.next_stream.wrapping_add(1);
            let part = dir.join(format!(".clip-{}-{}.part", std::process::id(), self.next_stream));
            let file = tokio::fs::File::create(&part).await.context("saving a copied file")?;
            self.current = Some(FetchFile { index, name, size, stream_id: self.next_stream, file, part, got: 0 });
            if size == Some(0) {
                // Nothing to read: save it empty straight away.
                let _ = self.finish(dir).await?;
            }
        }
    }

    async fn finish(&mut self, dir: &std::path::Path) -> anyhow::Result<FetchStep> {
        use tokio::io::AsyncWriteExt as _;
        let Some(mut cur) = self.current.take() else { return Ok(FetchStep::Ignore) };
        cur.file.flush().await?;
        drop(cur.file);
        let name = free_name(dir, &cur.name).await;
        tokio::fs::rename(&cur.part, dir.join(&name)).await.context("saving a copied file")?;
        self.saved.push(name.clone());
        Ok(FetchStep::Saved { name, size: cur.got })
    }

    async fn on_data(&mut self, dir: &std::path::Path, stream_id: u32, data: Option<Vec<u8>>) -> anyhow::Result<FetchStep> {
        use tokio::io::AsyncWriteExt as _;
        let Some(cur) = &mut self.current else { return Ok(FetchStep::Ignore) };
        if cur.stream_id != stream_id {
            return Ok(FetchStep::Ignore);
        }
        let Some(data) = data else {
            let cur = self.current.take().unwrap();
            drop(cur.file);
            let _ = tokio::fs::remove_file(&cur.part).await;
            return Ok(FetchStep::Failed { name: cur.name });
        };
        match cur.size {
            None => {
                let size = data.get(..8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).unwrap_or(0);
                if size > MAX_FILE_BYTES {
                    let cur = self.current.take().unwrap();
                    drop(cur.file);
                    let _ = tokio::fs::remove_file(&cur.part).await;
                    return Ok(FetchStep::Failed { name: cur.name });
                }
                cur.size = Some(size);
                if size == 0 {
                    return self.finish(dir).await;
                }
                Ok(FetchStep::Progress { name: cur.name.clone(), got: 0, size })
            }
            Some(size) => {
                cur.file.write_all(&data).await.context("saving a copied file")?;
                cur.got += data.len() as u64;
                if data.is_empty() || cur.got >= size {
                    self.finish(dir).await
                } else {
                    Ok(FetchStep::Progress { name: cur.name.clone(), got: cur.got, size })
                }
            }
        }
    }
}

fn size_text(n: u64) -> String {
    match n {
        n if n < 1024 => format!("{n} B"),
        n if n < 1024 * 1024 => format!("{:.1} KB", n as f64 / 1024.0),
        n if n < 1024 * 1024 * 1024 => format!("{:.1} MB", n as f64 / 1048576.0),
        n => format!("{:.2} GB", n as f64 / 1073741824.0),
    }
}

/// Inspect a raw Fast-Path output PDU for SurfaceCommands `FrameMarker`
/// boundaries (`Begin` / `End`) so the portal can hold flushing until Windows
/// finishes composing a complete frame.
fn fastpath_frame_markers(payload: &[u8]) -> (bool, bool) {
    let mut cursor = ironrdp_core::ReadCursor::new(payload);
    let Ok(header) = ironrdp_core::decode_cursor::<FastPathHeader>(&mut cursor) else {
        return (false, false);
    };
    if !header.flags.is_empty() {
        return (false, false);
    }
    let (mut saw_begin, mut saw_end) = (false, false);
    while !cursor.is_empty() {
        let Ok(update) = ironrdp_core::decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor) else {
            break;
        };
        if update.update_code != UpdateCode::SurfaceCommands
            || update.fragmentation != Fragmentation::Single
            || update.compression_flags.is_some()
        {
            continue;
        }
        if let Ok(FastPathUpdate::SurfaceCommands(cmds)) =
            FastPathUpdate::decode_with_code(update.data, UpdateCode::SurfaceCommands)
        {
            for cmd in cmds {
                if let SurfaceCommand::FrameMarker(marker) = cmd {
                    match marker.frame_action {
                        FrameAction::Begin => saw_begin = true,
                        FrameAction::End => saw_end = true,
                    }
                }
            }
        }
    }
    (saw_begin, saw_end)
}

/// Peek the `(min_top, max_top)` of rectangles in a raw Fast-Path `Bitmap` PDU
/// before `stage.process` writes them into `image`. Windows sends legacy 64px
/// bands top-to-bottom within one frame; when `min_top < prev_top`, a new frame
/// sweep just started and we can flush the previous frame before overwriting it.
fn fastpath_bitmap_tops(payload: &[u8]) -> Option<(u16, u16)> {
    let mut cursor = ironrdp_core::ReadCursor::new(payload);
    let header = ironrdp_core::decode_cursor::<FastPathHeader>(&mut cursor).ok()?;
    if !header.flags.is_empty() {
        return None;
    }
    let mut bounds: Option<(u16, u16)> = None;
    while !cursor.is_empty() {
        let Ok(update) = ironrdp_core::decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor) else {
            break;
        };
        if update.update_code != UpdateCode::Bitmap || update.compression_flags.is_some() {
            continue;
        }
        if update.fragmentation == Fragmentation::Single {
            if let Ok(FastPathUpdate::Bitmap(data)) =
                FastPathUpdate::decode_with_code(update.data, UpdateCode::Bitmap)
            {
                for r in data.rectangles {
                    let t = r.rectangle.top;
                    bounds = Some(match bounds {
                        Some((lo, hi)) => (lo.min(t), hi.max(t)),
                        None => (t, t),
                    });
                }
            }
        } else if update.fragmentation == Fragmentation::First && update.data.len() >= 8 {
            let utype = u16::from_le_bytes([update.data[0], update.data[1]]);
            let n = u16::from_le_bytes([update.data[2], update.data[3]]);
            if utype == 1 && n >= 1 {
                let t = u16::from_le_bytes([update.data[6], update.data[7]]);
                bounds = Some(match bounds {
                    Some((lo, hi)) => (lo.min(t), hi.max(t)),
                    None => (t, t),
                });
            }
        }
    }
    bounds
}

/// True when a legacy bitmap update looks like one horizontal band of a taller
/// Windows frame (64-pixel strips), so a brief coalesce window should collect
/// sibling strips before flushing. Small typing/caret rects return `false` and
/// flush immediately with zero added delay.
fn is_likely_strip(r: &ironrdp_pdu::geometry::InclusiveRectangle) -> bool {
    let h = u32::from(r.bottom).saturating_sub(u32::from(r.top)) + 1;
    let w = u32::from(r.right).saturating_sub(u32::from(r.left)) + 1;
    h >= 48 || (w >= 96 && ((u32::from(r.bottom) + 1) % 64 == 0 || u32::from(r.top) % 64 == 0))
}

/// High-resolution sleep for strip-burst coalescing (~0.5 ms precision on
/// Windows via `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`, without changing the
/// global system timer period).
#[cfg(windows)]
async fn sleep_hires(d: Duration) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
    };
    let ticks = -((d.as_nanos() / 100).max(1) as i64);
    let _ = tokio::task::spawn_blocking(move || unsafe {
        let h = CreateWaitableTimerExW(
            std::ptr::null(),
            std::ptr::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS,
        );
        if !h.is_null() {
            if SetWaitableTimer(h, &ticks, 0, None, std::ptr::null(), 0) != 0 {
                WaitForSingleObject(h, INFINITE);
            }
            CloseHandle(h);
        } else {
            std::thread::sleep(d);
        }
    })
    .await;
}

#[cfg(not(windows))]
async fn sleep_hires(d: Duration) {
    tokio::time::sleep(d).await;
}

fn spawn_strip_timer(wait: Duration) -> tokio::sync::oneshot::Receiver<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        sleep_hires(wait).await;
        let _ = tx.send(());
    });
    rx
}

#[allow(clippy::too_many_arguments)]
async fn session(
    result: ConnectionResult,
    mut framed: TlsFramed,
    clip_rx: std::sync::mpsc::Receiver<ClipEvent>,
    resizable: bool,
    initial_scale: u32,
    video_ok: bool,
    lan: bool,
    gfx: Option<crate::gfx::SharedRef>,
    mut start_guard: Option<crate::host::ImageQualityGuard>,
    mut extras: Extras,
    io: &mut dyn Transport,
) -> anyhow::Result<SessionEnd> {
    let start_guard_deadline = std::time::Instant::now()
        + start_guard
            .as_ref()
            .map_or(GATE_HOLD_TIMEOUT, |g| GATE_HOLD_TIMEOUT.saturating_sub(g.hold_elapsed()));
    let mut current_scale = initial_scale;
    // If a resize arrives before Display Control capabilities are received from
    // Windows, remember it and apply it as soon as the channel is ready.
    let mut pending_resize: Option<(u16, u16, u32)> = None;
    let mut notices = extras.notices.take();
    let mut sound_on = true;
    // Clipboard: what the user copied on their computer, what we asked the host
    // for, the host's copied files, and a copy of them in progress.
    let mut local_clip: Option<LocalClip> = None;
    let mut pending_paste: std::collections::VecDeque<Paste> = std::collections::VecDeque::new();
    let mut remote_files: Option<(Vec<FileDescriptor>, Option<u32>)> = None;
    let mut fetch: Option<Fetch> = None;
    // Inactivity and allowed hours.
    let mut last_input = std::time::Instant::now();
    let mut idle_warned = false;
    let mut slow_checks_at = std::time::Instant::now();
    let kicked = async {
        match &extras.kick {
            Some(k) => k.wait().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(kicked);
    let ConnectionResult {
        io_channel_id,
        user_channel_id,
        message_channel_id,
        share_id,
        static_channels,
        desktop_size,
        enable_server_pointer,
        pointer_software_rendering,
        activation_factory,
        compression_type,
        ..
    } = result;

    let gfx_lossless = gfx.as_ref().is_some_and(|g| g.lock().unwrap().lossless);
    // In lossless EGFX mode, `LosslessCompositor` owns the authoritative output
    // framebuffer; keep the legacy `DecodedImage` at 1x1 (4 bytes instead of
    // 8–33 MB) so it never wastes RAM per session.
    let (legacy_w, legacy_h) = if gfx_lossless { (1, 1) } else { (desktop_size.width, desktop_size.height) };
    let mut image = DecodedImage::new(PixelFormat::RgbA32, legacy_w, legacy_h);
    let mut fb_w = desktop_size.width;
    let mut fb_h = desktop_size.height;
    let mut stage = ActiveStageBuilder {
        static_channels,
        user_channel_id,
        io_channel_id,
        message_channel_id,
        share_id,
        compression_type,
        enable_server_pointer,
        pointer_software_rendering,
    }
    .build();

    send_json(io, json!({"t": "size", "w": fb_w, "h": fb_h})).await?;

    let mut input = Database::new();
    // Allocate the tile shadow framebuffer and motion-hybrid encoders lazily,
    // only when legacy GraphicsUpdate bitmaps actually arrive (EGFX sessions
    // never use them, saving ~33 MB RAM at 4K on connect and resize).
    let mut tiles: Option<Tiles> = None;
    let mut video: Option<Video> = None;
    // A whole screen change goes as one batch on the local network; on the
    // internet the cap adapts to measured link speed.
    let mut batch_bytes = if lan { LAN_BATCH_BYTES } else { BATCH_BYTES };
    let mut slow_wan = false;
    tracing::debug!("session start: video_ok={video_ok}");
    // Graphics pipeline: frames Windows sent so far, acknowledged as the browser draws them.
    let mut unacked_gfx_ids: std::collections::VecDeque<u32> = Default::default();
    let mut gfx_refresh = GfxRefreshBackoff::default();
    let mut gfx_frames_drawn: u32 = 0;
    // Diagnostics: when each frame's end reached the browser, and per-second counts.
    let mut gfx_sent_at: std::collections::HashMap<u32, std::time::Instant> = std::collections::HashMap::new();
    let (mut gfx_in, mut gfx_acked, mut gfx_ack_ms, mut gfx_bytes) = (0u32, 0u32, 0f64, 0usize);
    let mut moves_in = 0u32;
    // Input -> the next frame from Windows (how fast the host reacts, plus the portal).
    let mut gfx_input_at: Option<std::time::Instant> = None;
    let mut gfx_react: Vec<f64> = Vec::new();
    let mut gfx_report_at = std::time::Instant::now();
    // Screen batches sent, and the last one the browser reported drawing.
    let (mut sent_seq, mut acked_seq) = (0u32, 0u32);
    // Host frame-boundary tracking (SurfaceCommands FrameMarker Begin/End).
    // While `in_frame` is true, dirty rects accumulate without flushing so the
    // browser never receives half of a Windows frame.
    let mut saw_frame_markers = false;
    let mut in_frame = false;
    let mut frame_started_at = std::time::Instant::now();
    // Bounded strip-burst coalescing when the host sends legacy 64px strips
    // without FrameMarker: tracks scanline progression (`strip_last_top`) so a
    // top-to-bottom wrap flushes the finished frame before the next overwrites it.
    let mut strip_deadline: Option<std::time::Instant> = None;
    let mut strip_burst_start: Option<std::time::Instant> = None;
    let mut strip_wait: Option<tokio::sync::oneshot::Receiver<()>> = None;
    let mut strip_last_top: u16 = 0;
    // Something is waiting to be sent. The host draws one frame as a burst of
    // updates; the loop below takes everything the host has already delivered
    // first and sends the moment nothing more is queued. No timer is involved,
    // because short timers are only accurate to about 15 ms on Windows.
    let mut flush_due = false;
    // Timing probes: input sent to host -> host's first redraw -> batch sent.
    let mut input_at: Option<std::time::Instant> = None;
    let mut redraw_at: Option<std::time::Instant> = None;
    let (mut host_ms, mut portal_ms): (Vec<f32>, Vec<f32>) = (Vec::new(), Vec::new());
    let mut last_cursor = String::new();
    let mut cursor_cache = CursorCache::new(32);
    // Diagnostics for the tile path, reported once a second.
    let mut tstat = TileStats::default();
    // Batches on their way (number, when sent, batch bytes, cumulative bytes
    // queued on the wire ahead of + including this batch), the link speed
    // measured from them, and when the host last drew something.
    let mut in_flight: std::collections::VecDeque<(u32, std::time::Instant, usize, usize)> = Default::default();
    let mut stall_wd = StallWatchdog::default();
    let mut link = LinkMeter::default();
    let mut wan_rtt_s: Option<f64> = None;
    let mut last_update = std::time::Instant::now();
    let text_format = [ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)];
    let image_format = [ClipboardFormat::new(ClipboardFormatId::CF_DIB)];
    // Housekeeping only (shared-drive replies, and a safety net for pending tiles):
    // runs every 50 ms while the session is active, slowing to 500 ms once idle
    // so idle sessions stay near 0% CPU.
    let mut next_tick = tokio::time::Instant::now() + Duration::from_millis(50);
    // A still screen sends nothing; ping the browser so proxies keep the link open.
    const KEEPALIVE: Duration = Duration::from_secs(20);
    let mut last_keepalive = std::time::Instant::now();

    // Send what changed. Busy areas go out as H.264 (the video layer); still
    // areas go out as tiles, skipping whatever the video layer is covering.
    // Tiles are held back while the browser is still busy with earlier batches.
    // Sharpening JPEG areas is due: nothing new to send, and on the local
    // network the screen has been still for a moment and no batch is on its way.
    macro_rules! refine_due {
        () => {
            tiles.as_ref().is_some_and(|t| {
                refine_due(
                    lan,
                    t.has_dirty() || t.needs_present(),
                    t.has_lossy(),
                    last_update.elapsed(),
                    sent_seq.wrapping_sub(acked_seq),
                )
            })
        };
    }
    // Whether a batch can go right now.
    // - Draining remaining pieces of an already-frozen multi-batch frame (or an
    //   empty present / tiny typing burst under 16 KB) may pipeline up to
    //   `MAX_IN_FLIGHT` so slow links stay full without extra RTT stalls.
    // - Starting a brand-new frame waits while the browser or link is already
    //   busy with an earlier frame, skipping intermediate encodes and encoding
    //   only the newest pixels when ready (saves CPU without losing FPS).
    macro_rules! sendable {
        () => {{
            let inflight = sent_seq.wrapping_sub(acked_seq);
            let inflight_bytes: usize = in_flight.iter().map(|&(_, _, b, _)| b).sum();
            let frozen = tiles.as_ref().is_some_and(|t| t.is_frozen());
            let need_present = tiles.as_ref().is_some_and(|t| t.needs_present());
            let limit = if frozen || need_present || inflight_bytes < 16 * 1024 {
                MAX_IN_FLIGHT
            } else if slow_wan {
                1
            } else if gfx_lossless {
                3
            } else {
                2
            };
            inflight < limit
                && (tiles.as_ref().is_some_and(|t| t.has_dirty() || t.needs_present()) || refine_due!())
        }};
    }

    // Unconditionally flush all pending lossless EGFX acknowledgements (used before
    // resize / reactivation clears local state so Windows' queue depth never stalls).
    macro_rules! force_flush_lossless_gfx_acks {
        () => {{
            if gfx_lossless && !unacked_gfx_ids.is_empty() {
                let channel_id = gfx.as_ref().and_then(|g| g.lock().unwrap().channel_id);
                if let Some(channel_id) = channel_id {
                    let mut msgs = Vec::with_capacity(unacked_gfx_ids.len());
                    while let Some(fid) = unacked_gfx_ids.pop_front() {
                        gfx_frames_drawn = gfx_frames_drawn.wrapping_add(1);
                        msgs.push(crate::gfx::frame_ack(fid, gfx_frames_drawn));
                    }
                    if !msgs.is_empty() {
                        let encoded = ironrdp_dvc::encode_dvc_messages(
                            channel_id,
                            msgs,
                            ironrdp_svc::ChannelFlags::empty(),
                        )
                        .map_err(|e| anyhow!("graphics acknowledgement: {e}"))?;
                        let frame = svc_frame(&stage, SvcProcessorMessages::<DrdynvcClient>::new(encoded))?;
                        framed.write_all(&frame).await.context("writing to the host")?;
                    }
                }
            }
        }};
    }

    // Flow control for lossless EGFX -> Tiles: acknowledge completed Windows
    // frames only once their dirty tiles have been sent/consumed and the link has
    // headroom, holding acknowledgements while saturated so Windows throttles cleanly.
    macro_rules! flush_lossless_gfx_acks {
        () => {{
            if gfx_lossless && !unacked_gfx_ids.is_empty() {
                let frozen = tiles.as_ref().is_some_and(|t| t.is_frozen());
                let dirty = tiles.as_ref().is_some_and(|t| t.has_dirty());
                let ack_limit = if slow_wan { 1 } else { 3 };
                let ready = (in_flight.is_empty() && !dirty && !frozen)
                    || (!frozen && !dirty && in_flight.len() < ack_limit);
                if ready {
                    force_flush_lossless_gfx_acks!();
                }
            }
        }};
    }

    macro_rules! send_pending {
        () => {{
            let refine = refine_due!();
            let can_send = sendable!();
            let (vid_events, tile_batch) = {
                // Borrow the authoritative framebuffer synchronously (never across
                // `.await`) from the lossless EGFX compositor when active, or from
                // the legacy `DecodedImage` otherwise. In lossless mode, NEVER fall
                // back to the legacy `image.data()` (e.g. between ResetGraphics and
                // the first EndFrame).
                let gfx_guard = if gfx_lossless {
                    gfx.as_ref().map(|g| g.lock().unwrap())
                } else {
                    None
                };
                let fb_opt = if gfx_lossless {
                    gfx_guard.as_ref().and_then(|g| g.compositor.frame_slice()).map(|(data, stride, _, _)| (data, stride, 4usize))
                } else {
                    Some((image.data(), image.stride(), image.bytes_per_pixel()))
                };
                if let Some((fb_data, fb_stride, fb_bpp)) = fb_opt {
                    let vid_events = if !gfx_lossless {
                        video.as_mut().map_or_else(Vec::new, |vid| vid.step(&image))
                    } else {
                        Vec::new()
                    };
                    for event in &vid_events {
                        if let VideoEvent::Stop { rect, .. } = event {
                            // The browser's video pixels linger there; redraw it crisply.
                            if let Some(t) = tiles.as_mut() {
                                t.invalidate(rect);
                            }
                        }
                    }
                    let skip = if !gfx_lossless {
                        video.as_ref().map_or_else(Vec::new, |v| v.active_rects())
                    } else {
                        Vec::new()
                    };
                    let tile_batch = if can_send || (!vid_events.is_empty() && sendable!()) {
                        let budget = if refine { LAN_REFINE_BYTES.min(batch_bytes) } else { batch_bytes };
                        tiles.as_mut().and_then(|t| {
                            t.next_batch(
                                fb_data,
                                fb_stride,
                                fb_bpp,
                                sent_seq.wrapping_add(1),
                                budget,
                                refine,
                                &skip,
                            )
                        })
                    } else {
                        None
                    };
                    (vid_events, tile_batch)
                } else {
                    (Vec::new(), None)
                }
            };
            for event in vid_events {
                match event {
                    VideoEvent::Start { block, gen, x, y, w, h } => {
                        tracing::debug!("video start block {block} gen {gen} at {x},{y} {w}x{h}");
                        send_json(io, json!({"t": "vstart", "b": block, "g": gen, "x": x, "y": y, "w": w, "h": h})).await?;
                    }
                    VideoEvent::Packet { block, gen, keyframe, seq, data } => {
                        io.send_binary(packet_message(block, gen, keyframe, seq, &data)).await?;
                    }
                    VideoEvent::Stop { block, .. } => {
                        send_json(io, json!({"t": "vstop", "b": block})).await?;
                    }
                }
            }
            let mut sent_batch = false;
            if let Some(batch) = tile_batch {
                sent_seq = sent_seq.wrapping_add(1);
                tstat.batches += 1;
                tstat.bytes_out += batch.len();
                let batch_len = batch.len();
                let queued_bytes: usize =
                    in_flight.iter().map(|&(_, _, b, _)| b).sum::<usize>() + batch_len;
                let send_t0 = std::time::Instant::now();
                in_flight.push_back((sent_seq, send_t0, batch_len, queued_bytes));
                if let Some(t) = redraw_at.take() {
                    portal_ms.push(t.elapsed().as_secs_f32() * 1000.0);
                }
                io.send_binary(batch).await?;
                tstat.send_us += send_t0.elapsed().as_micros() as u64;
                sent_batch = true;
            }
            // More to send (budget reached, or tiles to sharpen) and room for it:
            // come straight back. If `next_batch` emitted nothing (e.g. skipped
            // behind an active video block), stop immediately to avoid spinning.
            flush_due = sent_batch && sendable!();
            flush_lossless_gfx_acks!();
        }};
    }

    loop {
        if host_ms.len() >= 20 {
            let median = |v: &mut Vec<f32>| {
                v.sort_by(|a, b| a.total_cmp(b));
                v.get(v.len() / 2).copied().unwrap_or(0.0)
            };
            tracing::debug!(
                "timing: input -> host redraw {:.0} ms, redraw -> sent {:.1} ms (medians of {})",
                median(&mut host_ms),
                median(&mut portal_ms),
                host_ms.len()
            );
            host_ms.clear();
            portal_ms.clear();
        }
        // Sound that arrived since the last turn.
        while let Ok(block) = extras.sound.try_recv() {
            if sound_on {
                let mut msg = Vec::with_capacity(6 + block.data.len());
                msg.push(if block.aac { 9 } else { 7 });
                msg.push(block.channels);
                msg.extend_from_slice(&block.rate.to_le_bytes());
                msg.extend_from_slice(&block.data);
                io.send_binary(msg).await?;
            }
        }
        // Apps in the session started or stopped the microphone or camera.
        let device_events = std::mem::take(&mut extras.devices.lock().unwrap().events);
        for event in device_events {
            use crate::devices::Event;
            let msg = match event {
                Event::MicOn { rate, channels } => json!({"t": "mic", "on": true, "rate": rate, "ch": channels}),
                Event::MicOff => json!({"t": "mic", "on": false}),
                Event::CameraOn { width, height } => json!({"t": "cam", "on": true, "w": width, "h": height}),
                Event::CameraOff => json!({"t": "cam", "on": false}),
            };
            send_json(io, msg).await?;
        }
        // Print jobs finished since the last turn, and any left from before.
        for offer in extras.prints.iter_mut().flat_map(|p| p.due()) {
            let job = offer.entry;
            if let Some(actor) = extras.actor.as_ref().filter(|_| offer.log) {
                actor.spawn("print", format!("{} ({})", job.name, size_text(job.size as u64)));
            }
            send_json(io, json!({"t": "print", "id": job.id, "name": job.name, "size": job.size, "error": job.error, "again": offer.again})).await?;
        }
        // Clipboard events queued while the last PDU was processed.
        while let Ok(event) = clip_rx.try_recv() {
            tracing::debug!("clipboard: {}", match &event {
                ClipEvent::RequestFormatList => "host asks for our formats".to_string(),
                ClipEvent::RemoteCopy { text, image, files } => format!("host copied: text={text} image={image} files={files:?}"),
                ClipEvent::DataRequest(f) => format!("host pastes our format {f:?}"),
                ClipEvent::RemoteData(d) => format!("host data: {:?} bytes", d.as_ref().map(Vec::len)),
                ClipEvent::RemoteFiles(f, id) => format!("host file list: {} files, lock {id:?}", f.len()),
                ClipEvent::FileRequest(r) => format!("host reads our file {} ({:?} at {} len {})", r.index, r.flags, r.position, r.requested_size),
                ClipEvent::FileData { stream_id, data } => format!("host file data on {stream_id}: {:?} bytes", data.as_ref().map(Vec::len)),
            });
            // Events that only need the browser (or a file read) first.
            let action = match event {
                ClipEvent::RemoteData(data) => {
                    match (pending_paste.pop_front(), data) {
                        (Some(Paste::Text), Some(data)) => {
                            let text = utf16_text(&data);
                            if text.len() <= MAX_CLIPBOARD_BYTES {
                                send_json(io, json!({"t": "clip", "s": text.replace("\r\n", "\n")})).await?;
                            }
                        }
                        (Some(Paste::Image), Some(data)) => match crate::clipimage::dib_to_png(&data) {
                            Ok(png) => {
                                let mut msg = Vec::with_capacity(1 + png.len());
                                msg.push(8);
                                msg.extend_from_slice(&png);
                                io.send_binary(msg).await?;
                            }
                            Err(e) => tracing::debug!("copied picture not passed on: {e:#}"),
                        },
                        _ => {}
                    }
                    continue;
                }
                ClipEvent::RemoteFiles(files, data_id) => {
                    let list: Vec<_> = files
                        .iter()
                        .filter(|f| !f.attributes.is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY)))
                        .take(500)
                        .map(|f| json!({"name": f.name, "size": f.file_size}))
                        .collect();
                    remote_files = Some((files, data_id));
                    if !list.is_empty() {
                        send_json(io, json!({"t": "clipfiles", "files": list})).await?;
                    }
                    continue;
                }
                ClipEvent::FileData { stream_id, data } => {
                    let (Some(f), Some(dir)) = (fetch.as_mut(), extras.files_dir.as_deref()) else { continue };
                    match f.on_data(dir, stream_id, data).await? {
                        FetchStep::Ignore => continue,
                        FetchStep::Progress { name, got, size } => {
                            if f.last_progress.elapsed() >= Duration::from_millis(300) {
                                f.last_progress = std::time::Instant::now();
                                send_json(io, json!({"t": "fetching", "name": name, "got": got, "size": size})).await?;
                            }
                        }
                        FetchStep::Saved { name, size } => {
                            if let Some(actor) = &extras.actor {
                                actor.spawn("clipboard", format!("Copied {name} ({}) out of the session", size_text(size)));
                            }
                        }
                        FetchStep::Failed { name } => {
                            send_json(io, json!({"t": "fetchfail", "name": name})).await?;
                        }
                    }
                    match f.next_request(dir).await? {
                        Some(request) => ClipAction::RequestFile(request),
                        None => {
                            let saved = std::mem::take(&mut f.saved);
                            fetch = None;
                            send_json(io, json!({"t": "fetched", "names": saved})).await?;
                            continue;
                        }
                    }
                }
                ClipEvent::FileRequest(req) => {
                    let response = match &local_clip {
                        Some(LocalClip::Files(paths)) => file_contents(paths, &req).await,
                        _ => FileContentsResponse::new_error(req.stream_id),
                    };
                    let Some(clip) = stage.get_svc_processor_mut::<CliprdrClient>() else { continue };
                    let messages = clip.submit_file_contents(response).map_err(|e| anyhow!("clipboard error: {e:#}"))?;
                    let frame = svc_frame(&stage, messages)?;
                    if !frame.is_empty() {
                        framed.write_all(&frame).await.context("writing to the host")?;
                    }
                    continue;
                }
                other => ClipAction::Event(other),
            };
            let Some(clip) = stage.get_svc_processor_mut::<CliprdrClient>() else {
                continue;
            };
            let event = match action {
                // The next piece of a file being copied out of the session.
                ClipAction::RequestFile(request) => {
                    let messages = clip.request_file_contents(request).map_err(|e| anyhow!("clipboard error: {e:#}"))?;
                    let frame = svc_frame(&stage, messages)?;
                    if !frame.is_empty() {
                        framed.write_all(&frame).await.context("writing to the host")?;
                    }
                    continue;
                }
                ClipAction::Event(event) => event,
            };
            let messages = match event {
                ClipEvent::RequestFormatList => match &local_clip {
                    Some(LocalClip::Text(_)) => clip.initiate_copy(&text_format),
                    Some(LocalClip::Image(_)) => clip.initiate_copy(&image_format),
                    Some(LocalClip::Files(paths)) => clip.initiate_file_copy(describe_files(paths)),
                    None => clip.initiate_copy(&[]),
                },
                ClipEvent::RemoteCopy { text, image, files } => {
                    remote_files = None;
                    if text {
                        pending_paste.push_back(Paste::Text);
                        clip.initiate_paste(ClipboardFormatId::CF_UNICODETEXT)
                    } else if image {
                        pending_paste.push_back(Paste::Image);
                        clip.initiate_paste(ClipboardFormatId::CF_DIB)
                    } else if let Some(format) = files {
                        clip.initiate_paste(format)
                    } else {
                        continue;
                    }
                }
                ClipEvent::DataRequest(format) => {
                    let response = match &local_clip {
                        Some(LocalClip::Text(text)) if format == ClipboardFormatId::CF_UNICODETEXT => {
                            FormatDataResponse::new_unicode_string(text)
                        }
                        Some(LocalClip::Image(dib)) if format == ClipboardFormatId::CF_DIB => {
                            FormatDataResponse::new_data(dib.clone())
                        }
                        _ => FormatDataResponse::new_error(),
                    };
                    clip.submit_format_data(response)
                }
                _ => continue,
            }
            .map_err(|e| anyhow!("clipboard error: {e:#}"))?;
            let frame = svc_frame(&stage, messages)?;
            if !frame.is_empty() {
                framed.write_all(&frame).await.context("writing to the host")?;
            }
        }

        // Release the per-connection ImageQuality gate as soon as Windows
        // confirms graphics capabilities (or the bounded hold deadline passes).
        if start_guard.is_some() {
            let confirmed = gfx.as_ref().is_some_and(|g| g.lock().unwrap().active);
            if confirmed || std::time::Instant::now() >= start_guard_deadline {
                if let Some(guard) = start_guard.take() {
                    let hold_ms = guard.hold_elapsed().as_secs_f64() * 1000.0;
                    if confirmed {
                        tracing::debug!(
                            "mode gate released for {} on CapabilitiesConfirm (held {:.1} ms)",
                            extras.win_username,
                            hold_ms
                        );
                    } else {
                        tracing::warn!(
                            "mode gate hold timed out for {} after {:.1} ms before CapabilitiesConfirm; releasing",
                            extras.win_username,
                            hold_ms
                        );
                    }
                }
            }
        }

        let (from_fastpath, fp_begin, fp_end, fp_tops, outputs) = tokio::select! {
            biased;
            reason = &mut kicked => {
                return Ok(SessionEnd::Closed(reason));
            }
            // A message from the app for this browser.
            note = async {
                match notices.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match note {
                    Some(note) => send_json(io, note).await?,
                    None => notices = None,
                }
                continue;
            }
            // The browser first: input and frame acknowledgements are tiny, and
            // must never wait behind a stream of screen updates from the host
            // (that adds input lag, and holds back acknowledgements Windows waits for).
            msg = io.recv() => {
                let msg = match msg {
                    Incoming::Binary(data) => {
                        // [1][JPEG] a camera frame, [2][PCM] microphone sound.
                        let (messages, channel) = {
                            let devices = &extras.devices;
                            match data.split_first() {
                                Some((1, jpeg)) => (crate::devices::camera_frame(devices, jpeg.to_vec()), devices.lock().unwrap().camera_channel),
                                Some((2, pcm)) => (crate::devices::mic_packets(devices, pcm), devices.lock().unwrap().mic_channel),
                                _ => (Vec::new(), None),
                            }
                        };
                        if let (false, Some(channel_id)) = (messages.is_empty(), channel) {
                            let messages = ironrdp_dvc::encode_dvc_messages(channel_id, messages, ironrdp_svc::ChannelFlags::empty())
                                .map_err(|e| anyhow!("device data: {e}"))?;
                            let frame = svc_frame(&stage, SvcProcessorMessages::<DrdynvcClient>::new(messages))?;
                            framed.write_all(&frame).await.context("writing to the host")?;
                        }
                        continue;
                    }
                    Incoming::Text(text) => serde_json::from_str::<ClientMsg>(&text).ok(),
                    Incoming::Closed => {
                        // Tab closed: drop the connection. Windows keeps the session
                        // (and the app) running, disconnected, for the next sign-in.
                        return Ok(SessionEnd::Closed("browser closed".to_owned()));
                    }
                };
                // If the browser had stalled (e.g. a 15 s main-thread freeze)
                // and just spoke again, recover immediately so the picture
                // updates within < 2 s. Healthy slow links with bytes still on
                // the wire never trigger because `stall_limit` accounts for
                // measured link rate, RTT, and queued bytes.
                if let Some(ref m) = msg {
                    if !matches!(m, ClientMsg::Ack { .. } | ClientMsg::SignOut) {
                        let now = std::time::Instant::now();
                        let inflight_blocked = !sendable!() && !in_flight.is_empty();
                        let rtt = Duration::from_secs_f64(wan_rtt_s.unwrap_or(if lan { 0.05 } else { 0.30 }));
                        if let Some(act) = stall_wd.check(
                            now,
                            in_flight.front().map(|x| (x.1, x.3)),
                            link.rate,
                            rtt,
                            inflight_blocked,
                            !unacked_gfx_ids.is_empty(),
                            last_update,
                            true,
                        ) {
                            tracing::warn!(
                                "session for {}: stalled in_flight ({} pending) when browser resumed; forcing full repair",
                                extras.win_username,
                                in_flight.len()
                            );
                            if act.clear_in_flight {
                                let cleared_bytes: usize = in_flight.iter().map(|x| x.2).sum();
                                stall_wd.note_cleared_bytes(now, cleared_bytes, sent_seq, link.rate, false);
                                in_flight.clear();
                                acked_seq = sent_seq;
                            }
                            if act.reset_cache_and_repaint {
                                if let Some(t) = tiles.as_mut() {
                                    t.reset_cache_and_repaint();
                                }
                            }
                            if act.flush_gfx_acks {
                                force_flush_lossless_gfx_acks!();
                            }
                            if act.request_host_redraw && fb_w > 0 && fb_h > 0 {
                                if let Ok(pkts) = stage.request_full_redraw(fb_w, fb_h, true, true) {
                                    for pkt in pkts {
                                        framed.write_all(&pkt).await.context("writing redraw request to host")?;
                                    }
                                }
                            }
                            flush_due = true;
                        }
                    }
                }
                let events = match msg {
                    None => continue,
                    Some(ClientMsg::SignOut) => {
                        // A black-screen program is closed the safe way and never
                        // forced; a desktop is signed out as before.
                        let user = extras.win_username.clone();
                        let outcome = match crate::host::close_safely(&user, "your app", Duration::from_secs(40)).await {
                            crate::host::SafeClose::NotKiosk => {
                                tokio::task::spawn_blocking(move || crate::host::sign_out_blocking(&user)).await.ok();
                                crate::host::SafeClose::Closed
                            }
                            other => other,
                        };
                        if outcome == crate::host::SafeClose::Busy {
                            return Ok(SessionEnd::Closed(
                                "Your app still has a window with unsaved work open, so it was left running. \
                                 Sign in again, save and close that window, then sign out."
                                    .to_owned(),
                            ));
                        }
                        return Ok(SessionEnd::Closed("You signed out of Windows. Your apps were closed.".to_owned()));
                    }
                    Some(ClientMsg::FrameAck { id }) => {
                        if let Some(t) = gfx_sent_at.remove(&id) {
                            gfx_acked += 1;
                            gfx_ack_ms += t.elapsed().as_secs_f64() * 1000.0;
                        }
                        let channel_id = gfx.as_ref().and_then(|g| g.lock().unwrap().channel_id);
                        if let Some(channel_id) = channel_id {
                            gfx_frames_drawn = gfx_frames_drawn.wrapping_add(1);
                            let messages = ironrdp_dvc::encode_dvc_messages(
                                channel_id,
                                vec![crate::gfx::frame_ack(id, gfx_frames_drawn)],
                                ironrdp_svc::ChannelFlags::empty(),
                            )
                            .map_err(|e| anyhow!("graphics acknowledgement: {e}"))?;
                            let frame = svc_frame(&stage, SvcProcessorMessages::<DrdynvcClient>::new(messages))?;
                            framed.write_all(&frame).await.context("writing to the host")?;
                        }
                        continue;
                    }
                    Some(ClientMsg::Ack { n, bad }) => {
                        while let Some(&(seq, at, bytes, queued_bytes)) = in_flight.front() {
                            if seq.wrapping_sub(n) as i32 > 0 {
                                break;
                            }
                            in_flight.pop_front();
                            let secs = at.elapsed().as_secs_f64();
                            let ms = secs as f32 * 1000.0;
                            tstat.ack_ms += ms;
                            tstat.acks += 1;
                            tstat.ack_max = tstat.ack_max.max(ms);
                            // Link speed: a big batch's size over the time it took
                            // to arrive and be unpacked (smoothed).
                            if lan {
                                if let Some(fast) = link.sample(bytes, secs) {
                                    if let Some(t) = tiles.as_mut() {
                                        t.set_lossless_link(fast);
                                    }
                                    tracing::debug!(
                                        "local link measured at {:.0} Mbit/s: photo areas {}",
                                        link.rate.unwrap_or(0.0) * 8.0 / 1e6,
                                        if fast { "lossless at once" } else { "as JPEG first" }
                                    );
                                }
                            } else if secs > 0.0 {
                                // Track baseline round-trip time from small/minimum acks
                                // so WAN throughput divides total pipelined bytes on the
                                // wire by actual serialization time rather than RTT +
                                // queueing behind earlier batches (which otherwise
                                // misclassifies a 5 Mbit/s 80 ms link as < 2 Mbit/s).
                                // Never initialize `wan_rtt_s` from a large batch (>= 8 KB),
                                // or its serialization time gets subtracted as RTT and
                                // overestimates a 0.5 Mbit/s link by ~6x.
                                if bytes < 8 * 1024 {
                                    wan_rtt_s = Some(match wan_rtt_s {
                                        None => secs,
                                        Some(r) if secs < r => secs,
                                        Some(r) => r * 0.9 + secs * 0.1,
                                    });
                                } else if let Some(r) = wan_rtt_s {
                                    if secs < r {
                                        wan_rtt_s = Some(secs);
                                    }
                                }
                                if bytes >= WAN_RATE_SAMPLE_BYTES {
                                    let rtt_sub = wan_rtt_s.unwrap_or(0.0).min(secs * 0.5);
                                    let wire_s = (secs - rtt_sub * 0.85).max(0.005);
                                    let sample = queued_bytes as f64 / wire_s;
                                    let rate = link.rate.map_or(sample, |r| r * 0.7 + sample * 0.3);
                                    link.rate = Some(rate);
                                    let next_slow = if slow_wan { rate < SLOW_OFF_RATE } else { rate < SLOW_ON_RATE };
                                    if next_slow != slow_wan {
                                        slow_wan = next_slow;
                                        batch_bytes = if slow_wan { SLOW_BATCH_BYTES } else { BATCH_BYTES };
                                        if let Some(t) = tiles.as_mut() {
                                            t.set_slow_link(slow_wan);
                                        }
                                        tracing::debug!(
                                            "internet link measured at {:.1} Mbit/s (rtt {:.0} ms): {}",
                                            rate * 8.0 / 1e6,
                                            wan_rtt_s.unwrap_or(0.0) * 1000.0,
                                            if slow_wan { "slow link" } else { "normal link" }
                                        );
                                    }
                                }
                            }
                        }
                        let ack_now = std::time::Instant::now();
                        if n <= sent_seq && n > acked_seq {
                            acked_seq = n;
                            stall_wd.note_progress(ack_now, acked_seq, in_flight.is_empty());
                        } else if bad == 0 && in_flight.is_empty() {
                            stall_wd.note_progress(ack_now, acked_seq, true);
                        }
                        if bad != 0 {
                            let cleared_bytes: usize = in_flight.iter().map(|x| x.2).sum();
                            if stall_wd.accept_bad_ack(ack_now, n, cleared_bytes, sent_seq, link.rate) {
                                tracing::warn!(
                                    "browser reported tile decode/cache error on batch {n}; resetting cache and repainting"
                                );
                                // Make sure a stale in_flight window cannot block the repair batch.
                                in_flight.clear();
                                acked_seq = sent_seq;
                                if let Some(t) = tiles.as_mut() {
                                    t.reset_cache_and_repaint();
                                }
                            } else {
                                tracing::debug!(
                                    "ignoring duplicate pre-repair bad:1 for batch {n} (repair already sent after seq {})",
                                    stall_wd.recovery_seq
                                );
                            }
                        }
                        // Room for another batch: send what has been waiting.
                        if sendable!() {
                            flush_due = true;
                        } else {
                            flush_lossless_gfx_acks!();
                        }
                        continue;
                    }
                    Some(ClientMsg::Resize { w, h, sc }) => {
                        // The host answers with a Deactivation-Reactivation at the new size/scale.
                        let (w, h, sc) = sane_size_and_scale(w, h, sc.or(Some(current_scale)));
                        let scale = sc.unwrap_or(current_scale);
                        if resizable && ((w, h) != (fb_w, fb_h) || scale != current_scale) {
                            let phys = Some(physical_dims_mm(u32::from(w), u32::from(h), scale));
                            match stage.encode_resize(u32::from(w), u32::from(h), Some(scale), phys) {
                                Some(frame) => {
                                    let frame = frame.map_err(|e| anyhow!("RDP resize error: {e:#}"))?;
                                    framed.write_all(&frame).await.context("writing to the host")?;
                                    current_scale = scale;
                                    pending_resize = None;
                                }
                                None => {
                                    // DisplayControl channel not ready yet: apply once capabilities arrive.
                                    pending_resize = Some((w, h, scale));
                                }
                            }
                        }
                        continue;
                    }
                    Some(ClientMsg::Clip { s }) => {
                        // Windows clipboard text uses CRLF line endings.
                        let text = s.replace("\r\n", "\n").replace('\n', "\r\n");
                        let same = matches!(&local_clip, Some(LocalClip::Text(t)) if *t == text);
                        if text.len() <= MAX_CLIPBOARD_BYTES && !same {
                            local_clip = Some(LocalClip::Text(text));
                            if let Some(clip) = stage.get_svc_processor_mut::<CliprdrClient>() {
                                if clip.is_ready() {
                                    let messages = clip
                                        .initiate_copy(&text_format)
                                        .map_err(|e| anyhow!("clipboard error: {e:#}"))?;
                                    let frame = svc_frame(&stage, messages)?;
                                    framed.write_all(&frame).await.context("writing to the host")?;
                                }
                            }
                        }
                        continue;
                    }
                    Some(ClientMsg::ClipImage { b, f }) => {
                        tracing::debug!("clipboard: browser pasted a picture {b}/{f}");
                        last_input = std::time::Instant::now();
                        prune_clipboard(&extras.clip_dir, &b);
                        let Some(path) = clip_path(&extras.clip_dir, &b, &f) else { continue };
                        let dib = match tokio::fs::read(&path).await {
                            Ok(png) => crate::clipimage::png_to_dib(&png),
                            Err(e) => Err(e.into()),
                        };
                        match dib {
                            Ok(dib) => {
                                local_clip = Some(LocalClip::Image(dib));
                                if let Some(clip) = stage.get_svc_processor_mut::<CliprdrClient>() {
                                    if clip.is_ready() {
                                        let messages = clip
                                            .initiate_copy(&image_format)
                                            .map_err(|e| anyhow!("clipboard error: {e:#}"))?;
                                        let frame = svc_frame(&stage, messages)?;
                                        framed.write_all(&frame).await.context("writing to the host")?;
                                    }
                                }
                            }
                            Err(e) => tracing::debug!("pasted picture not usable: {e:#}"),
                        }
                        continue;
                    }
                    Some(ClientMsg::ClipFiles { b, f }) => {
                        tracing::debug!("clipboard: browser pasted files {b}/{f:?}");
                        last_input = std::time::Instant::now();
                        prune_clipboard(&extras.clip_dir, &b);
                        let paths: Vec<_> = f
                            .iter()
                            .take(500)
                            .filter_map(|name| clip_path(&extras.clip_dir, &b, name))
                            .filter(|p| p.is_file())
                            .collect();
                        if paths.is_empty() {
                            continue;
                        }
                        if let Some(actor) = &extras.actor {
                            let names: Vec<_> = paths.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy()).collect();
                            actor.spawn("clipboard", format!("Pasted {} into the session", names.join(", ")));
                        }
                        let files = describe_files(&paths);
                        local_clip = Some(LocalClip::Files(paths));
                        if let Some(clip) = stage.get_svc_processor_mut::<CliprdrClient>() {
                            if clip.is_ready() {
                                let messages = clip
                                    .initiate_file_copy(files)
                                    .map_err(|e| anyhow!("clipboard error: {e:#}"))?;
                                let frame = svc_frame(&stage, messages)?;
                                framed.write_all(&frame).await.context("writing to the host")?;
                            }
                        }
                        continue;
                    }
                    Some(ClientMsg::Fetch) => {
                        let (Some((files, data_id)), Some(dir), None) = (&remote_files, extras.files_dir.as_deref(), &fetch) else {
                            continue;
                        };
                        let queue = files
                            .iter()
                            .enumerate()
                            .filter(|(_, f)| !f.attributes.is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY)))
                            .take(500)
                            .map(|(i, f)| {
                                let name = crate::web::safe_file_name(&f.name).unwrap_or_else(|| "file".to_owned());
                                (i as i32, name, f.file_size)
                            })
                            .collect();
                        let mut job = Fetch {
                            queue,
                            current: None,
                            data_id: *data_id,
                            next_stream: 0x4150_0000,
                            saved: Vec::new(),
                            last_progress: std::time::Instant::now(),
                        };
                        let request = job.next_request(dir).await?;
                        fetch = Some(job);
                        if let (Some(request), Some(clip)) = (request, stage.get_svc_processor_mut::<CliprdrClient>()) {
                            let messages = clip
                                .request_file_contents(request)
                                .map_err(|e| anyhow!("clipboard error: {e:#}"))?;
                            let frame = svc_frame(&stage, messages)?;
                            framed.write_all(&frame).await.context("writing to the host")?;
                        }
                        continue;
                    }
                    Some(ClientMsg::Sound { on }) => {
                        sound_on = on;
                        continue;
                    }
                    Some(ClientMsg::Monitors { m, sc }) => {
                        // Two (or more) monitors side by side; one goes back to a plain resize.
                        let scales = sc.unwrap_or_default();
                        let monitors = clamp_monitors(m, &scales, current_scale);
                        let frame = if monitors.len() <= 1 {
                            let (w, h, s) = monitors
                                .first()
                                .copied()
                                .unwrap_or((u32::from(fb_w), u32::from(fb_h), current_scale));
                            current_scale = s;
                            stage.encode_resize(w, h, Some(s), Some(physical_dims_mm(w, h, s)))
                        } else {
                            match monitor_layout(&monitors) {
                                Ok(layout) => {
                                    current_scale = monitors[0].2;
                                    stage.encode_monitor_layout(&layout)
                                }
                                Err(e) => {
                                    tracing::warn!("monitor layout: {e:#}");
                                    None
                                }
                            }
                        };
                        if let Some(frame) = frame {
                            let frame = frame.map_err(|e| anyhow!("RDP monitor layout error: {e:#}"))?;
                            framed.write_all(&frame).await.context("writing to the host")?;
                        }
                        continue;
                    }
                    Some(ClientMsg::Ping { n }) => {
                        send_json(io, json!({"t": "pong", "n": n})).await?;
                        continue;
                    }
                    Some(other) => {
                        if matches!(other, ClientMsg::Move { .. }) {
                            moves_in += 1;
                        }
                        if !matches!(other, ClientMsg::Sync { .. } | ClientMsg::ReleaseAll) {
                            last_input = std::time::Instant::now();
                        }
                        gfx_input_at.get_or_insert_with(std::time::Instant::now);
                        input_events(&mut input, other, fb_w, fb_h)
                    }
                };
                if events.is_empty() {
                    continue;
                }
                input_at.get_or_insert_with(std::time::Instant::now);
                let out = stage
                    .process_fastpath_input(&mut image, &events)
                    .map_err(|e| anyhow!("RDP input error: {e:#}"))?;
                (false, false, false, None, out)
            }
            pdu = framed.read_pdu() => {
                let (action, payload) = pdu.context("connection to the host was lost")?;
                // When the frame arrived: Windows measures the link's bandwidth from
                // these, and without them it is told nothing arrived and throttles.
                let received_at = framed.last_read_at();
                tstat.bytes_in += payload.len();
                let is_fp = matches!(action, Action::FastPath);
                let (b, e) = if is_fp { fastpath_frame_markers(&payload) } else { (false, false) };
                let fp_tops = if is_fp && !saw_frame_markers { fastpath_bitmap_tops(&payload) } else { None };
                // Scanline wrap: Windows started a new top-to-bottom frame sweep
                // (`min_top < strip_last_top`). Flush the completed previous frame
                // BEFORE `stage.process` writes the new frame's top band into `image`.
                if let Some((min_top, _)) = fp_tops {
                    if strip_burst_start.is_some() && min_top < strip_last_top {
                        strip_last_top = 0;
                        if flush_due && !in_frame && sendable!() {
                            strip_deadline = None;
                            strip_burst_start = None;
                            strip_wait = None;
                            send_pending!();
                        } else {
                            // Link/browser busy: keep strip hold active so an Ack
                            // cannot flush the upcoming frame mid-sweep.
                            strip_burst_start = Some(std::time::Instant::now());
                        }
                    }
                }
                let t_proc = std::time::Instant::now();
                let out = stage
                    .process(&mut image, action, &payload, received_at)
                    .map_err(|e| anyhow!("RDP protocol error: {e:#}"))?;
                if !gfx_lossless {
                    tstat.win_dec_us += t_proc.elapsed().as_micros() as u64;
                }
                (is_fp, b, e, fp_tops, out)
            }
            // Reached only when neither the host nor the browser has anything
            // waiting (the branches above are tried first).
            _ = std::future::ready(()), if flush_due && !in_frame && strip_deadline.is_none() => {
                send_pending!();
                continue;
            }
            _ = async {
                match strip_wait.as_mut() {
                    Some(rx) => { let _ = rx.await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                strip_wait = None;
                if let Some(dl) = strip_deadline {
                    let now = std::time::Instant::now();
                    if now < dl {
                        strip_wait = Some(spawn_strip_timer(dl - now));
                        continue;
                    }
                }
                strip_deadline = None;
                strip_burst_start = None;
                strip_last_top = 0;
                if flush_due && !in_frame {
                    send_pending!();
                }
                continue;
            }
            _ = tokio::time::sleep_until(next_tick) => {
                let active = in_frame
                    || strip_deadline.is_some()
                    || !in_flight.is_empty()
                    || !unacked_gfx_ids.is_empty()
                    || tiles.as_ref().is_some_and(|t| t.has_dirty() || t.needs_present() || t.has_lossy())
                    || video.is_some()
                    || last_update.elapsed() < Duration::from_secs(2)
                    || last_input.elapsed() < Duration::from_secs(2);
                next_tick = tokio::time::Instant::now()
                    + Duration::from_millis(if active { 50 } else { 500 });
                if in_frame && frame_started_at.elapsed() >= Duration::from_millis(80) {
                    in_frame = false;
                }
                if !in_flight.is_empty() {
                    let now = std::time::Instant::now();
                    let inflight_blocked = !sendable!();
                    let rtt = Duration::from_secs_f64(wan_rtt_s.unwrap_or(if lan { 0.05 } else { 0.30 }));
                    if let Some(act) = stall_wd.check(
                        now,
                        in_flight.front().map(|x| (x.1, x.3)),
                        link.rate,
                        rtt,
                        inflight_blocked,
                        !unacked_gfx_ids.is_empty(),
                        last_update,
                        false,
                    ) {
                        tracing::warn!(
                            "session for {}: in_flight stalled ({} pending); forcing full repair",
                            extras.win_username,
                            in_flight.len()
                        );
                        if act.clear_in_flight {
                            let cleared_bytes: usize = in_flight.iter().map(|x| x.2).sum();
                            stall_wd.note_cleared_bytes(now, cleared_bytes, sent_seq, link.rate, false);
                            in_flight.clear();
                            acked_seq = sent_seq;
                        }
                        if act.reset_cache_and_repaint {
                            if let Some(t) = tiles.as_mut() {
                                t.reset_cache_and_repaint();
                            }
                        }
                        if act.flush_gfx_acks {
                            force_flush_lossless_gfx_acks!();
                        }
                        if act.request_host_redraw && fb_w > 0 && fb_h > 0 {
                            if let Ok(pkts) = stage.request_full_redraw(fb_w, fb_h, true, true) {
                                for pkt in pkts {
                                    framed.write_all(&pkt).await.context("writing redraw request to host")?;
                                }
                            }
                        }
                        flush_due = true;
                    }
                }
                if !in_frame
                    && strip_deadline.is_none()
                    && (video.is_some() || sendable!())
                {
                    send_pending!();
                } else {
                    flush_lossless_gfx_acks!();
                }
                if last_keepalive.elapsed() >= KEEPALIVE {
                    io.keepalive().await?;
                    last_keepalive = std::time::Instant::now();
                }
                // Nobody at the keyboard: warn a minute ahead, then disconnect.
                if let Some(limit) = extras.idle {
                    let quiet = last_input.elapsed();
                    if quiet >= limit {
                        return Ok(SessionEnd::Closed(format!(
                            "Disconnected after {} without activity. Your apps are still running.",
                            crate::activity::duration(limit.as_secs() as i64)
                        )));
                    }
                    let warn_at = limit.saturating_sub(Duration::from_secs(60));
                    if !idle_warned && quiet >= warn_at {
                        idle_warned = true;
                        send_json(io, json!({"t": "idle", "s": (limit - quiet).as_secs()})).await?;
                    } else if idle_warned && quiet < warn_at {
                        idle_warned = false;
                    }
                }
                if slow_checks_at.elapsed() >= Duration::from_secs(15) {
                    slow_checks_at = std::time::Instant::now();
                    // The user's allowed hours are over (read fresh: the admin may
                    // have changed them while the session is open).
                    let rules = match &extras.actor {
                        Some(Actor { pool, user_id: Some(id), .. }) => {
                            crate::db::user_by_id(pool, *id).await.ok().flatten().map(|u| u.rules())
                        }
                        _ => extras.rules.clone(),
                    };
                    if let Some(rules) = rules {
                        if let Err(why) = rules.check_time(crate::clock::now()) {
                            return Ok(SessionEnd::Closed(format!(
                                "Your time is up. {why} Your apps are still running."
                            )));
                        }
                    }
                    // Release clipboard locks the host no longer needs.
                    if let Some(clip) = stage.get_svc_processor_mut::<CliprdrClient>() {
                        if clip.is_ready() {
                            let messages = clip.drive_timeouts().map_err(|e| anyhow!("clipboard error: {e:#}"))?;
                            let frame = svc_frame(&stage, messages)?;
                            if !frame.is_empty() {
                                framed.write_all(&frame).await.context("writing to the host")?;
                            }
                        }
                    }
                }
                // File operations on the shared drive finish on worker threads;
                // collect their replies for the host.
                #[cfg(windows)]
                {
                    let deferred = match stage.get_svc_processor_mut::<ironrdp_rdpdr::Rdpdr>() {
                        Some(rdpdr) => rdpdr
                            .poll_deferred_messages()
                            .map_err(|e| anyhow!("shared drive error: {e:#}"))?,
                        None => Vec::new(),
                    };
                    if !deferred.is_empty() {
                        let frame = svc_frame(&stage, SvcProcessorMessages::<ironrdp_rdpdr::Rdpdr>::new(deferred))?;
                        framed.write_all(&frame).await.context("writing to the host")?;
                    }
                }
                continue;
            }
        };

        let fp_ack = from_fastpath
            && outputs
                .iter()
                .any(|o| matches!(o, ActiveStageOutput::ResponseFrame(f) if !f.is_empty()));
        let frame_end = fp_end || fp_ack;
        if fp_begin || frame_end {
            if !saw_frame_markers {
                saw_frame_markers = true;
                tracing::debug!("host frame markers active (SurfaceCommands)");
            }
            if fp_begin && !frame_end {
                if !in_frame {
                    frame_started_at = std::time::Instant::now();
                }
                in_frame = true;
                strip_deadline = None;
                strip_burst_start = None;
                strip_wait = None;
                strip_last_top = 0;
            }
            if frame_end {
                in_frame = false;
            }
        }

        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(frame) => {
                    if !frame.is_empty() {
                        framed.write_all(&frame).await.context("writing to the host")?;
                    }
                }
                ActiveStageOutput::GraphicsUpdate(rect) => {
                    tstat.updates += 1;
                    last_update = std::time::Instant::now();
                    let t = tiles.get_or_insert_with(|| {
                        let mut t = Tiles::new(image.width(), image.height(), image.data().len(), lan);
                        t.set_lossless_link(link.lossless);
                        t.set_slow_link(slow_wan);
                        t
                    });
                    t.mark(&rect);
                    if video_ok && !gfx_lossless {
                        video
                            .get_or_insert_with(|| Video::new(image.width(), image.height(), true))
                            .mark(&rect);
                    }
                    if !in_frame {
                        flush_due = true;
                        let reached_bottom = rect.bottom.saturating_add(1) >= fb_h;
                        if !saw_frame_markers && !reached_bottom && (strip_burst_start.is_some() || is_likely_strip(&rect)) {
                            let max_top = fp_tops.map(|(_, hi)| hi).unwrap_or(rect.top);
                            strip_last_top = strip_last_top.max(max_top);
                            let now = std::time::Instant::now();
                            let start = *strip_burst_start.get_or_insert(now);
                            let dl = (now + STRIP_QUIET).min(start + STRIP_MAX_HOLD);
                            strip_deadline = Some(dl);
                            if strip_wait.is_none() {
                                strip_wait = Some(spawn_strip_timer(dl.saturating_duration_since(now)));
                            }
                        } else if reached_bottom {
                            strip_deadline = None;
                            strip_burst_start = None;
                            strip_wait = None;
                            strip_last_top = 0;
                        }
                    }
                    if let Some(t) = input_at.take() {
                        host_ms.push(t.elapsed().as_secs_f32() * 1000.0);
                        redraw_at = Some(std::time::Instant::now());
                    }
                }
                ActiveStageOutput::PointerDefault
                | ActiveStageOutput::PointerHidden
                | ActiveStageOutput::PointerBitmap(_) => {
                    let msg = match &output {
                        ActiveStageOutput::PointerDefault => Some(json!({"t": "cur", "k": "default"}).to_string()),
                        ActiveStageOutput::PointerHidden => Some(json!({"t": "cur", "k": "none"}).to_string()),
                        ActiveStageOutput::PointerBitmap(p) if p.width > 0 && p.height > 0 => {
                            cursor_cache.message(p.width, p.height, p.hotspot_x, p.hotspot_y, &p.bitmap_data)
                        }
                        _ => None,
                    };
                    // The host re-sends the same shape constantly; only forward changes.
                    if let Some(msg) = msg {
                        if msg != last_cursor {
                            io.send_text(msg.clone()).await?;
                            last_cursor = msg;
                        }
                    }
                }
                ActiveStageOutput::DeactivateAll => {
                    // Deactivation-Reactivation: the server renegotiates capabilities
                    // (and possibly the resolution) mid-session.
                    let mut sequence = activation_factory.create();
                    let mut buf = WriteBuf::new();
                    loop {
                        ironrdp_tokio::single_sequence_step(&mut framed, &mut sequence, &mut buf)
                            .await
                            .map_err(|e| anyhow!("RDP reactivation failed: {e:#}"))?;
                        match sequence.connection_activation_state() {
                            ConnectionActivationState::Finalized {
                                desktop_size,
                                share_id,
                                static_channel_chunk_size,
                                enable_server_pointer,
                                pointer_software_rendering,
                                ..
                            } => {
                                let (lw, lh) = if gfx_lossless {
                                    (1, 1)
                                } else {
                                    (desktop_size.width, desktop_size.height)
                                };
                                image = DecodedImage::new(PixelFormat::RgbA32, lw, lh);
                                stage.reactivate(
                                    io_channel_id,
                                    user_channel_id,
                                    share_id,
                                    enable_server_pointer,
                                    pointer_software_rendering,
                                    static_channel_chunk_size,
                                );
                                fb_w = desktop_size.width;
                                fb_h = desktop_size.height;
                                send_json(io, json!({"t": "size", "w": fb_w, "h": fb_h})).await?;
                                // New framebuffer, blank on both sides: start over lazily.
                                tiles = None;
                                video = None;
                                in_frame = false;
                                strip_deadline = None;
                                strip_burst_start = None;
                                strip_wait = None;
                                strip_last_top = 0;
                                (sent_seq, acked_seq) = (0, 0);
                                // Numbering starts over: batches still on their way are forgotten.
                                // Acknowledge any pending lossless EGFX frames before clearing so
                                // Windows' queue depth never stalls across reactivation.
                                in_flight.clear();
                                force_flush_lossless_gfx_acks!();
                                unacked_gfx_ids.clear();
                                break;
                            }
                            ConnectionActivationState::Redirected { .. } => {
                                bail!("the host redirected the session, which is not supported");
                            }
                            _ => {}
                        }
                    }
                }
                ActiveStageOutput::Terminate(reason) => return Ok(SessionEnd::Closed(reason.description())),
                _ => {}
            }
        }
        if frame_end && sendable!() {
            flush_due = true;
        }

        // Flush any resize that arrived before DisplayControl capabilities were received.
        if let Some((w, h, scale)) = pending_resize {
            if stage.display_control_capabilities().is_some() {
                pending_resize = None;
                let phys = Some(physical_dims_mm(u32::from(w), u32::from(h), scale));
                if let Some(frame) = stage.encode_resize(u32::from(w), u32::from(h), Some(scale), phys) {
                    let frame = frame.map_err(|e| anyhow!("RDP resize error: {e:#}"))?;
                    framed.write_all(&frame).await.context("writing to the host")?;
                    current_scale = scale;
                }
            }
        }

        if tstat.since.elapsed() >= Duration::from_secs(1) {
            if tstat.batches > 0 || tstat.updates > 0 || tstat.acks > 0 {
                let p = tiles.as_mut().map(Tiles::take_profile).unwrap_or_default();
                let mode = if gfx_lossless { "exact" } else { "tiles" };
                let win_dec_ms = if gfx_lossless {
                    gfx.as_ref().map_or(0.0, |g| std::mem::take(&mut g.lock().unwrap().stage_decode_us) as f64 / 1000.0)
                } else {
                    tstat.win_dec_us as f64 / 1000.0
                };
                tracing::debug!(
                    "session stage [user={} mode={} lan={}]: win_in={}/s ({:.1}ms dec, {} KB), pool_wait={:.1}ms (q={:.1}ms), pack={:.1}ms (copy={:.1} diff={:.1} pal={:.1} hash={:.1} enc={:.1}), send={:.1}ms ({} batches, {} KB), ack={:.1}ms avg {:.1}ms max ({}/s, inflight={}, unacked_gfx={}, link={:.0} Mbit/s)",
                    extras.win_username,
                    mode,
                    lan,
                    tstat.updates,
                    win_dec_ms,
                    tstat.bytes_in / 1024,
                    p.pool_wait_us as f64 / 1000.0,
                    p.pool_q_us as f64 / 1000.0,
                    p.pack_wall_us as f64 / 1000.0,
                    p.copy_us as f64 / 1000.0,
                    p.diff_us as f64 / 1000.0,
                    p.pal_us as f64 / 1000.0,
                    p.hash_us as f64 / 1000.0,
                    p.enc_us as f64 / 1000.0,
                    tstat.send_us as f64 / 1000.0,
                    tstat.batches,
                    tstat.bytes_out / 1024,
                    if tstat.acks > 0 { tstat.ack_ms / tstat.acks as f32 } else { 0.0 },
                    tstat.ack_max,
                    tstat.acks,
                    in_flight.len(),
                    unacked_gfx_ids.len(),
                    link.rate.unwrap_or(0.0) * 8.0 / 1e6,
                );
            }
            tstat = TileStats::default();
        }
        // Graphics pipeline: either composite lossless frames into `Tiles`
        // (zero tearing, bit-exact pixels, ~35x less RDP wire traffic), or
        // pass Windows' H.264 ops straight through to the browser.
        if let Some(shared) = &gfx {
            if gfx_lossless {
                let (frames, frame_dims, send_refresh, had_error, lossy_codec) = {
                    let mut sh = shared.lock().unwrap();
                    let frames = std::mem::take(&mut sh.frames);
                    let dims = sh.compositor.frame_slice().map(|(d, _, w, h)| (w, h, d.len()));
                    let now = std::time::Instant::now();
                    let had_error = sh.needs_refresh;
                    let lossy_codec = sh.saw_lossy_codec.take();
                    // Check the backoff timer BEFORE taking `needs_refresh` so a
                    // failure within the cooldown stays pending until the next tick.
                    let send_refresh = fb_w > 0 && fb_h > 0 && gfx_refresh.try_take(&mut sh.needs_refresh, now);
                    (frames, dims, send_refresh, had_error, lossy_codec)
                };
                if let Some(codec) = lossy_codec {
                    drop(start_guard);
                    return Ok(SessionEnd::LossyCodec(codec));
                }
                if send_refresh {
                    match stage.request_full_redraw(fb_w, fb_h, true, true) {
                        Ok(pkts) => {
                            for pkt in pkts {
                                framed.write_all(&pkt).await.context("writing redraw request to host")?;
                            }
                            tracing::warn!("graphics lossless: requested host redraw after decode error");
                        }
                        Err(e) => tracing::warn!("graphics lossless: redraw request failed: {e:#}"),
                    }
                }
                if !frames.is_empty() {
                    if !had_error {
                        gfx_refresh.note_clean_frame();
                    }
                    let now = std::time::Instant::now();
                    for frame in frames {
                        gfx_in += 1;
                        if let Some((w, h)) = frame.resized {
                            if (w, h) != (fb_w, fb_h) {
                                fb_w = w;
                                fb_h = h;
                                tiles = None;
                                (sent_seq, acked_seq) = (0, 0);
                                in_flight.clear();
                                force_flush_lossless_gfx_acks!();
                                unacked_gfx_ids.clear();
                                send_json(io, json!({"t": "size", "w": w, "h": h})).await?;
                            }
                        }
                        tstat.updates += 1;
                        last_update = now;
                        if let Some(t) = input_at.take() {
                            host_ms.push(t.elapsed().as_secs_f32() * 1000.0);
                            redraw_at = Some(now);
                        }
                        let (tw, th, tlen) = frame_dims
                            .unwrap_or((fb_w, fb_h, usize::from(fb_w) * usize::from(fb_h) * 4));
                        let t = tiles.get_or_insert_with(|| {
                            let mut t = Tiles::new(tw, th, tlen, lan);
                            t.set_lossless_link(link.lossless);
                            t.set_slow_link(slow_wan);
                            t
                        });
                        if frame.copy_hint.is_some() {
                            t.set_drag_hint(frame.copy_hint);
                        }
                        for r in &frame.dirty {
                            t.mark(r);
                        }
                        unacked_gfx_ids.push_back(frame.id);
                    }
                    // Each `LosslessFrame` ended at a real Windows `EndFrame`
                    // boundary: send immediately without strip-coalescing timers.
                    if sendable!() {
                        send_pending!();
                    } else {
                        flush_lossless_gfx_acks!();
                    }
                }
                if gfx_report_at.elapsed() >= Duration::from_secs(1) {
                    let s = std::mem::take(&mut shared.lock().unwrap().stats);
                    if gfx_in > 0 {
                        tracing::debug!(
                            "graphics lossless: {gfx_in} frames from Windows, {} KB wire (planar:{} clear:{} w2s2:{} KB), {moves_in} mouse moves in",
                            s.raw_in_bytes / 1024,
                            s.planar_bytes / 1024,
                            s.clear_bytes / 1024,
                            s.w2s2_bytes / 1024,
                        );
                    }
                    (gfx_in, gfx_acked, gfx_ack_ms, gfx_bytes, moves_in) = (0, 0, 0.0, 0, 0);
                    gfx_report_at = std::time::Instant::now();
                }
            } else {
                let ops = std::mem::take(&mut shared.lock().unwrap().ops);
                if !ops.is_empty() {
                    for op in &ops {
                        match op {
                            crate::gfx::Op::EndFrame { id } => {
                                gfx_in += 1;
                                if let Some(t) = gfx_input_at.take() {
                                    gfx_react.push(t.elapsed().as_secs_f64() * 1000.0);
                                }
                                gfx_sent_at.insert(*id, std::time::Instant::now());
                            }
                            crate::gfx::Op::Video { data, .. } => gfx_bytes += data.len(),
                            _ => {}
                        }
                    }
                    send_gfx_ops(io, ops).await?;
                }
                if gfx_report_at.elapsed() >= Duration::from_secs(1) {
                    let s = std::mem::take(&mut shared.lock().unwrap().stats);
                    if gfx_in > 0 {
                        gfx_react.sort_by(f64::total_cmp);
                        tracing::debug!(
                            "graphics: {gfx_in} frames from Windows, {gfx_acked} drawn, browser draw+ack {:.1} ms avg, {} KB video (420:{} main:{} aux:{} pix:{} KB), {moves_in} mouse moves in, input -> next frame median {:.0} ms",
                            if gfx_acked > 0 { gfx_ack_ms / f64::from(gfx_acked) } else { 0.0 },
                            gfx_bytes / 1024,
                            s.avc420_bytes / 1024,
                            s.avc444_main_bytes / 1024,
                            s.avc444_aux_bytes / 1024,
                            s.pixels_bytes / 1024,
                            gfx_react.get(gfx_react.len() / 2).copied().unwrap_or(0.0)
                        );
                        gfx_react.clear();
                    }
                    (gfx_in, gfx_acked, gfx_ack_ms, gfx_bytes, moves_in) = (0, 0, 0.0, 0, 0);
                    gfx_report_at = std::time::Instant::now();
                }
            }
        }
    }
}

/// Exact SHA-256 cache of pointer shapes mirrored in the browser. Switching
/// between arrow, I-beam and hand cursors while moving over text sends a 24-byte
/// reference instead of re-encoding and sending a base64 PNG every time.
struct CursorCache {
    slots: Vec<Option<[u8; 32]>>,
    by_hash: std::collections::HashMap<[u8; 32], u16>,
    next_slot: usize,
}

impl CursorCache {
    fn new(capacity: usize) -> Self {
        Self {
            slots: vec![None; capacity],
            by_hash: std::collections::HashMap::with_capacity(capacity),
            next_slot: 0,
        }
    }

    fn key(w: u16, h: u16, hx: u16, hy: u16, rgba: &[u8]) -> [u8; 32] {
        use sha2::{Digest as _, Sha256};
        let mut hsh = Sha256::new();
        for v in [w, h, hx, hy] {
            hsh.update(v.to_le_bytes());
        }
        hsh.update(rgba);
        hsh.finalize().into()
    }

    fn message(&mut self, w: u16, h: u16, hx: u16, hy: u16, rgba: &[u8]) -> Option<String> {
        let key = Self::key(w, h, hx, hy, rgba);
        if let Some(&id) = self.by_hash.get(&key) {
            return Some(json!({"t": "cur", "k": "ref", "id": id}).to_string());
        }
        let data = png(u32::from(w), u32::from(h), png::ColorType::Rgba, rgba).ok()?;
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.slots.len();
        if let Some(old) = self.slots[slot].replace(key) {
            self.by_hash.remove(&old);
        }
        let id = slot as u16;
        self.by_hash.insert(key, id);
        Some(
            json!({
                "t": "cur", "k": "png", "id": id, "d": STANDARD.encode(data),
                "x": hx, "y": hy,
            })
            .to_string(),
        )
    }
}

/// Local network: the link speed measured from the browser's acknowledgements
/// of big batches, and whether photo areas may go lossless at once.
#[derive(Default)]
struct LinkMeter {
    /// Bytes a second, smoothed; `None` until a big batch was acknowledged.
    rate: Option<f64>,
    lossless: bool,
}

impl LinkMeter {
    /// A batch of `bytes` took `secs` from sending to its acknowledgement.
    /// Returns the new setting when it changes.
    fn sample(&mut self, bytes: usize, secs: f64) -> Option<bool> {
        if bytes < RATE_SAMPLE_BYTES || secs <= 0.0 {
            return None;
        }
        let sample = bytes as f64 / secs;
        let rate = self.rate.map_or(sample, |r| r * 0.7 + sample * 0.3);
        self.rate = Some(rate);
        // Two thresholds, so a speed near one of them does not flip it back and forth.
        let fast = if self.lossless { rate >= LOSSLESS_OFF_RATE } else { rate >= LOSSLESS_ON_RATE };
        (fast != self.lossless).then(|| {
            self.lossless = fast;
            fast
        })
    }
}

/// Whether JPEG areas should be sharpened now: nothing new to send, some
/// JPEG areas left, the screen has been still for a moment, and no batch is
/// still in flight (prevents wasting bandwidth sharpening during motion).
fn refine_due(_lan: bool, dirty: bool, lossy: bool, still: Duration, in_flight: u32) -> bool {
    !dirty && lossy && still >= REFINE_AFTER && in_flight == 0
}

/// Backoff state for lossless EGFX full-redraw recovery requests after decode errors.
///
/// Starts at 500 ms and doubles on repeated failures (capped at 10 s) so a
/// persistently failing codec cannot spam Windows twice a second, while
/// resetting immediately once a clean frame arrives.
struct GfxRefreshBackoff {
    last_sent: Option<std::time::Instant>,
    delay: Duration,
}

impl Default for GfxRefreshBackoff {
    fn default() -> Self {
        Self { last_sent: None, delay: Duration::from_millis(500) }
    }
}

impl GfxRefreshBackoff {
    const MIN_DELAY: Duration = Duration::from_millis(500);
    const MAX_DELAY: Duration = Duration::from_secs(10);

    fn can_send(&self, now: std::time::Instant) -> bool {
        self.last_sent.is_none_or(|t| now.saturating_duration_since(t) >= self.delay)
    }

    fn try_take(&mut self, flag: &mut bool, now: std::time::Instant) -> bool {
        if *flag && self.can_send(now) {
            *flag = false;
            self.note_sent(now);
            true
        } else {
            false
        }
    }

    fn note_sent(&mut self, now: std::time::Instant) {
        if self.last_sent.is_some() {
            self.delay = (self.delay * 2).min(Self::MAX_DELAY);
        }
        self.last_sent = Some(now);
    }

    fn note_clean_frame(&mut self) {
        self.delay = Self::MIN_DELAY;
    }
}

/// Per-second counters for the tile path (diagnostics only).
struct TileStats {
    since: std::time::Instant,
    bytes_in: usize,
    updates: u32,
    batches: u32,
    bytes_out: usize,
    acks: u32,
    ack_ms: f32,
    ack_max: f32,
    send_us: u64,
    win_dec_us: u64,
}

impl Default for TileStats {
    fn default() -> Self {
        Self {
            since: std::time::Instant::now(),
            bytes_in: 0,
            updates: 0,
            batches: 0,
            bytes_out: 0,
            acks: 0,
            ack_ms: 0.0,
            ack_max: 0.0,
            send_us: 0,
            win_dec_us: 0,
        }
    }
}

/// Minimum threshold on fast links after which an unacknowledged `in_flight`
/// batch is treated as stalled. Set high enough (4 s) that brief multi-user
/// Wi-Fi/Tailscale congestion bursts never false-trigger a full-screen cache
/// reset, while a 15 s browser freeze still triggers early and recovers within
/// < 2 s of unblocking. On slower links the effective threshold scales up from
/// measured link rate, RTT, and queued + orphaned wire bytes.
const STALL_MIN: Duration = Duration::from_secs(4);
const STALL_MAX: Duration = Duration::from_secs(30);
const STALL_COOLDOWN_INIT: Duration = Duration::from_secs(4);
const STALL_COOLDOWN_MAX: Duration = Duration::from_secs(30);
/// Conservative default link rate (0.5 Mbit/s = 62.5 KB/s) used before the
/// first large batch has been measured, so even an initial full-screen paint on
/// a 0.5 Mbit/s link is never misclassified as stalled.
const STALL_DEFAULT_RATE_BPS: f64 = 62_500.0;

#[derive(Debug, PartialEq, Eq)]
struct RecoveryAction {
    clear_in_flight: bool,
    reset_cache_and_repaint: bool,
    flush_gfx_acks: bool,
    request_host_redraw: bool,
}

/// Watchdog ensuring a session can never stay frozen on an old picture after a
/// 15 s browser main-thread freeze, missed ack, or held `FrameAcknowledge`,
/// while emitting zero false repairs or repair loops on slow healthy links
/// (1 Mbit/s / 0.5 Mbit/s) or multi-user Wi-Fi bursts.
#[derive(Debug)]
struct StallWatchdog {
    last_recover: Option<std::time::Instant>,
    last_progress: Option<std::time::Instant>,
    cooldown: Duration,
    stalled: bool,
    /// True after a watchdog recovery or `bad:1` repair until a batch sent
    /// AFTER `recovery_seq` is acknowledged. Prevents repeated resets while
    /// earlier cleared bytes and the repair batch are still draining on the wire.
    awaiting_recovery_ack: bool,
    recovery_seq: u32,
    /// Estimated bytes of cleared `in_flight` batches still queued on the
    /// transport; drains at the measured link rate and zeroes once a post-
    /// recovery batch is acknowledged (FIFO proof of delivery).
    wire_backlog_bytes: f64,
    wire_backlog_at: Option<std::time::Instant>,
}

impl Default for StallWatchdog {
    fn default() -> Self {
        Self {
            last_recover: None,
            last_progress: None,
            cooldown: STALL_COOLDOWN_INIT,
            stalled: false,
            awaiting_recovery_ack: false,
            recovery_seq: 0,
            wire_backlog_bytes: 0.0,
            wire_backlog_at: None,
        }
    }
}

impl StallWatchdog {
    fn effective_rate(link_rate_bps: Option<f64>) -> f64 {
        link_rate_bps
            .unwrap_or(STALL_DEFAULT_RATE_BPS)
            .clamp(32_000.0, 50_000_000.0)
    }

    /// Drain estimated orphaned wire bytes from cleared `in_flight` batches at
    /// the measured link rate and return the remaining bytes still on the wire.
    fn drain_backlog(&mut self, now: std::time::Instant, link_rate_bps: Option<f64>) -> f64 {
        if let Some(prev) = self.wire_backlog_at {
            let dt = now.saturating_duration_since(prev).as_secs_f64();
            if dt > 0.0 && self.wire_backlog_bytes > 0.0 {
                let drained = dt * Self::effective_rate(link_rate_bps);
                self.wire_backlog_bytes = (self.wire_backlog_bytes - drained).max(0.0);
            }
        }
        self.wire_backlog_at = Some(now);
        self.wire_backlog_bytes
    }

    /// Record bytes from batches removed by `in_flight.clear()` so subsequent
    /// `stall_limit` checks still account for their wire serialization time.
    fn note_cleared_bytes(
        &mut self,
        now: std::time::Instant,
        cleared_bytes: usize,
        recovery_seq: u32,
        link_rate_bps: Option<f64>,
        set_recover_time: bool,
    ) {
        self.drain_backlog(now, link_rate_bps);
        self.wire_backlog_bytes += cleared_bytes as f64;
        self.awaiting_recovery_ack = true;
        self.recovery_seq = recovery_seq;
        if set_recover_time {
            self.last_recover = Some(now);
        }
    }

    /// Decide whether a browser `bad:1` repair request should trigger a cache
    /// reset and full repaint. Ignores duplicate `bad:1` requests for batches
    /// sent at or before an already-dispatched repair (`ack_n <= recovery_seq`).
    fn accept_bad_ack(
        &mut self,
        now: std::time::Instant,
        ack_n: u32,
        cleared_bytes: usize,
        sent_seq: u32,
        link_rate_bps: Option<f64>,
    ) -> bool {
        if self.awaiting_recovery_ack && (ack_n.wrapping_sub(self.recovery_seq) as i32) <= 0 {
            return false;
        }
        self.note_cleared_bytes(now, cleared_bytes, sent_seq, link_rate_bps, true);
        self.stalled = false;
        true
    }

    /// Compute the link- and byte-aware silence limit before treating an
    /// unacknowledged batch as stalled.
    fn stall_limit(queued_bytes: usize, link_rate_bps: Option<f64>, rtt: Duration) -> Duration {
        let rate = Self::effective_rate(link_rate_bps);
        let wire_s = queued_bytes as f64 / rate;
        // Generous headroom: 2x wire serialization + 2x RTT + 1.5 s slow-decode cushion.
        let secs = (wire_s * 2.0 + rtt.as_secs_f64() * 2.0 + 1.5)
            .clamp(STALL_MIN.as_secs_f64(), STALL_MAX.as_secs_f64());
        Duration::from_secs_f64(secs)
    }

    #[allow(clippy::too_many_arguments)]
    fn check(
        &mut self,
        now: std::time::Instant,
        oldest_in_flight: Option<(std::time::Instant, usize)>,
        link_rate_bps: Option<f64>,
        rtt: Duration,
        in_flight_blocked: bool,
        has_unacked_gfx: bool,
        last_host_frame: std::time::Instant,
        browser_just_spoke: bool,
    ) -> Option<RecoveryAction> {
        let backlog = self.drain_backlog(now, link_rate_bps) as usize;
        let (inflight_aged, limit) = match oldest_in_flight {
            Some((sent_at, queued_bytes)) => {
                // Any recent ack progress resets the silence clock so a steady
                // stream of slow batches never accumulates into a false stall.
                let ref_at = self.last_progress.map_or(sent_at, |p| p.max(sent_at));
                let total_queued = queued_bytes.saturating_add(backlog);
                let lim = Self::stall_limit(total_queued, link_rate_bps, rtt);
                (now.saturating_duration_since(ref_at) >= lim, lim)
            }
            None => (false, STALL_MIN),
        };
        if inflight_aged && (in_flight_blocked || has_unacked_gfx) {
            self.stalled = true;
        }
        if !self.stalled && !inflight_aged {
            return None;
        }
        // While a post-recovery repair batch is still unacknowledged, NEVER let
        // browser input bypass cooldown or trigger an early second recovery.
        // Only allow another recovery once the full link+backlog `stall_limit`
        // AND exponential backoff cooldown have both elapsed.
        let effective_cooldown = if self.awaiting_recovery_ack {
            if !inflight_aged {
                return None;
            }
            self.cooldown
        } else if browser_just_spoke && self.stalled {
            Duration::from_millis(200)
        } else {
            if !inflight_aged {
                return None;
            }
            self.cooldown
        };
        if self
            .last_recover
            .is_some_and(|t| now.saturating_duration_since(t) < effective_cooldown)
        {
            return None;
        }
        self.last_recover = Some(now);
        // Never reset cooldown on browser input; only genuine ack progress resets it.
        self.cooldown = (self.cooldown * 2).min(STALL_COOLDOWN_MAX);
        self.stalled = false;
        Some(RecoveryAction {
            clear_in_flight: true,
            reset_cache_and_repaint: true,
            flush_gfx_acks: has_unacked_gfx,
            request_host_redraw: now.saturating_duration_since(last_host_frame) >= limit,
        })
    }

    fn note_progress(&mut self, now: std::time::Instant, acked_seq: u32, in_flight_empty: bool) {
        self.last_progress = Some(now);
        self.stalled = false;
        self.cooldown = STALL_COOLDOWN_INIT;
        if self.awaiting_recovery_ack
            && ((acked_seq.wrapping_sub(self.recovery_seq) as i32) > 0
                || (in_flight_empty && acked_seq != self.recovery_seq))
        {
            // FIFO delivery guarantees every cleared pre-recovery byte has left the wire.
            self.awaiting_recovery_ack = false;
            self.wire_backlog_bytes = 0.0;
            self.wire_backlog_at = Some(now);
        }
    }
}

/// Monitors side by side, the first one primary, carrying `(width, height, scale_percent)`.
fn monitor_layout(monitors: &[(u32, u32, u32)]) -> anyhow::Result<ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout> {
    use ironrdp_displaycontrol::pdu::{DeviceScaleFactor, DisplayControlMonitorLayout, MonitorLayoutEntry};
    let mut entries = Vec::new();
    let mut left = 0i32;
    for (i, &(w, h, sc)) in monitors.iter().enumerate() {
        let sc = snap_scale_factor(sc);
        let (pw, ph) = physical_dims_mm(w, h, sc);
        let entry = if i == 0 {
            MonitorLayoutEntry::new_primary(w, h).map_err(|e| anyhow!("{e}"))?
        } else {
            MonitorLayoutEntry::new_secondary(w, h).map_err(|e| anyhow!("{e}"))?.with_position(left, 0).map_err(|e| anyhow!("{e}"))?
        };
        let entry = entry
            .with_desktop_scale_factor(sc)
            .map_err(|e| anyhow!("{e}"))?
            .with_device_scale_factor(DeviceScaleFactor::from_desktop_scale_factor(sc))
            .with_physical_dimensions(pw, ph)
            .map_err(|e| anyhow!("{e}"))?;
        entries.push(entry);
        left += w as i32;
    }
    DisplayControlMonitorLayout::new(&entries).map_err(|e| anyhow!("{e}"))
}

fn input_events(db: &mut Database, msg: ClientMsg, width: u16, height: u16) -> Vec<FastPathInputEvent> {
    let ops: Vec<Operation> = match msg {
        ClientMsg::Move { x, y } => vec![Operation::MouseMove(MousePosition {
            x: x.clamp(0, i32::from(width) - 1) as u16,
            y: y.clamp(0, i32::from(height) - 1) as u16,
        })],
        ClientMsg::Button { b, d } => match MouseButton::from_web_button(b) {
            Some(button) if d => vec![Operation::MouseButtonPressed(button)],
            Some(button) => vec![Operation::MouseButtonReleased(button)],
            None => Vec::new(),
        },
        ClientMsg::Wheel { v, h } => {
            let mut ops = Vec::new();
            if v != 0 {
                ops.push(Operation::WheelRotations(WheelRotations {
                    is_vertical: true,
                    rotation_units: (v.clamp(-10, 10) * 120) as i16,
                }));
            }
            if h != 0 {
                ops.push(Operation::WheelRotations(WheelRotations {
                    is_vertical: false,
                    rotation_units: (h.clamp(-10, 10) * 120) as i16,
                }));
            }
            ops
        }
        ClientMsg::Key { c, d } => match scancode(&c) {
            Some((extended, code)) => {
                let sc = Scancode::from_u8(extended, code);
                vec![if d { Operation::KeyPressed(sc) } else { Operation::KeyReleased(sc) }]
            }
            None => Vec::new(),
        },
        ClientMsg::Text { s } => {
            let shift = Scancode::from_u8(false, 0x2A);
            let mut ops = Vec::new();
            for c in s.chars().take(4096) {
                match char_key(c) {
                    // Characters on a US keyboard are pressed as real keys, which
                    // older applications handle more reliably than Unicode input.
                    Some((code, shifted)) => {
                        let key = Scancode::from_u8(false, code);
                        if shifted {
                            ops.push(Operation::KeyPressed(shift));
                        }
                        ops.push(Operation::KeyPressed(key));
                        ops.push(Operation::KeyReleased(key));
                        if shifted {
                            ops.push(Operation::KeyReleased(shift));
                        }
                    }
                    None if !c.is_control() => {
                        ops.push(Operation::UnicodeKeyPressed(c));
                        ops.push(Operation::UnicodeKeyReleased(c));
                    }
                    None => {}
                }
            }
            ops
        }
        ClientMsg::Sync { caps, num, scroll } => {
            return vec![ironrdp_input::synchronize_event(scroll, num, caps, false)];
        }
        ClientMsg::ReleaseAll => return db.release_all().into_iter().collect(),
        // Handled by the session loop, not as input.
        ClientMsg::Resize { .. }
        | ClientMsg::Clip { .. }
        | ClientMsg::Ack { .. }
        | ClientMsg::FrameAck { .. }
        | ClientMsg::SignOut
        | ClientMsg::Sound { .. }
        | ClientMsg::Ping { .. }
        | ClientMsg::Monitors { .. }
        | ClientMsg::ClipImage { .. }
        | ClientMsg::ClipFiles { .. }
        | ClientMsg::Fetch => return Vec::new(),
    };
    db.apply(ops).into_iter().collect()
}

/// A character -> the US-layout key that types it: `(scancode, needs shift)`.
fn char_key(c: char) -> Option<(u8, bool)> {
    const PLAIN: &str = "`1234567890-=qwertyuiop[]\\asdfghjkl;'zxcvbnm,./ ";
    const SHIFT: &str = "~!@#$%^&*()_+QWERTYUIOP{}|ASDFGHJKL:\"ZXCVBNM<>? ";
    const CODES: [u8; 48] = [
        0x29, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, // ` 1..0 - =
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x2B, // q..p [ ] \
        0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, // a..l ; '
        0x2C, 0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, // z..m , . /
        0x39, // space
    ];
    match c {
        '\n' | '\r' => return Some((0x1C, false)),
        '\t' => return Some((0x0F, false)),
        _ => {}
    }
    if let Some(i) = PLAIN.chars().position(|p| p == c) {
        return Some((CODES[i], false));
    }
    SHIFT.chars().position(|p| p == c).filter(|i| *i < 47).map(|i| (CODES[i], true))
}

/// DOM `KeyboardEvent.code` -> PC/AT set 1 scancode `(extended, code)`.
fn scancode(code: &str) -> Option<(bool, u8)> {
    let plain = |c: u8| Some((false, c));
    let ext = |c: u8| Some((true, c));
    match code {
        "Escape" => plain(0x01),
        "Digit1" => plain(0x02),
        "Digit2" => plain(0x03),
        "Digit3" => plain(0x04),
        "Digit4" => plain(0x05),
        "Digit5" => plain(0x06),
        "Digit6" => plain(0x07),
        "Digit7" => plain(0x08),
        "Digit8" => plain(0x09),
        "Digit9" => plain(0x0A),
        "Digit0" => plain(0x0B),
        "Minus" => plain(0x0C),
        "Equal" => plain(0x0D),
        "Backspace" => plain(0x0E),
        "Tab" => plain(0x0F),
        "KeyQ" => plain(0x10),
        "KeyW" => plain(0x11),
        "KeyE" => plain(0x12),
        "KeyR" => plain(0x13),
        "KeyT" => plain(0x14),
        "KeyY" => plain(0x15),
        "KeyU" => plain(0x16),
        "KeyI" => plain(0x17),
        "KeyO" => plain(0x18),
        "KeyP" => plain(0x19),
        "BracketLeft" => plain(0x1A),
        "BracketRight" => plain(0x1B),
        "Enter" => plain(0x1C),
        "ControlLeft" => plain(0x1D),
        "KeyA" => plain(0x1E),
        "KeyS" => plain(0x1F),
        "KeyD" => plain(0x20),
        "KeyF" => plain(0x21),
        "KeyG" => plain(0x22),
        "KeyH" => plain(0x23),
        "KeyJ" => plain(0x24),
        "KeyK" => plain(0x25),
        "KeyL" => plain(0x26),
        "Semicolon" => plain(0x27),
        "Quote" => plain(0x28),
        "Backquote" => plain(0x29),
        "ShiftLeft" => plain(0x2A),
        "Backslash" => plain(0x2B),
        "KeyZ" => plain(0x2C),
        "KeyX" => plain(0x2D),
        "KeyC" => plain(0x2E),
        "KeyV" => plain(0x2F),
        "KeyB" => plain(0x30),
        "KeyN" => plain(0x31),
        "KeyM" => plain(0x32),
        "Comma" => plain(0x33),
        "Period" => plain(0x34),
        "Slash" => plain(0x35),
        "ShiftRight" => plain(0x36),
        "NumpadMultiply" => plain(0x37),
        "AltLeft" => plain(0x38),
        "Space" => plain(0x39),
        "CapsLock" => plain(0x3A),
        "F1" => plain(0x3B),
        "F2" => plain(0x3C),
        "F3" => plain(0x3D),
        "F4" => plain(0x3E),
        "F5" => plain(0x3F),
        "F6" => plain(0x40),
        "F7" => plain(0x41),
        "F8" => plain(0x42),
        "F9" => plain(0x43),
        "F10" => plain(0x44),
        "NumLock" => plain(0x45),
        "ScrollLock" => plain(0x46),
        "Numpad7" => plain(0x47),
        "Numpad8" => plain(0x48),
        "Numpad9" => plain(0x49),
        "NumpadSubtract" => plain(0x4A),
        "Numpad4" => plain(0x4B),
        "Numpad5" => plain(0x4C),
        "Numpad6" => plain(0x4D),
        "NumpadAdd" => plain(0x4E),
        "Numpad1" => plain(0x4F),
        "Numpad2" => plain(0x50),
        "Numpad3" => plain(0x51),
        "Numpad0" => plain(0x52),
        "NumpadDecimal" => plain(0x53),
        "IntlBackslash" => plain(0x56),
        "F11" => plain(0x57),
        "F12" => plain(0x58),
        "NumpadEnter" => ext(0x1C),
        "ControlRight" => ext(0x1D),
        "NumpadDivide" => ext(0x35),
        "PrintScreen" => ext(0x37),
        "AltRight" => ext(0x38),
        "Home" => ext(0x47),
        "ArrowUp" => ext(0x48),
        "PageUp" => ext(0x49),
        "ArrowLeft" => ext(0x4B),
        "ArrowRight" => ext(0x4D),
        "End" => ext(0x4F),
        "ArrowDown" => ext(0x50),
        "PageDown" => ext(0x51),
        "Insert" => ext(0x52),
        "Delete" => ext(0x53),
        "MetaLeft" => ext(0x5B),
        "MetaRight" => ext(0x5C),
        "ContextMenu" => ext(0x5D),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_meter_ignores_small_batches() {
        let mut link = LinkMeter::default();
        assert_eq!(link.sample(64 * 1024, 0.0001), None);
        assert_eq!(link.rate, None);
    }

    #[test]
    fn link_meter_switches_with_hysteresis() {
        let mut link = LinkMeter::default();
        // 1 MB in 10 ms = 100 MB/s: lossless at once.
        assert_eq!(link.sample(1_000_000, 0.01), Some(true));
        // Down to about 30 MB/s: between the thresholds, stays lossless.
        for _ in 0..10 {
            link.sample(1_000_000, 1.0 / 30.0);
        }
        assert!(link.lossless);
        assert!(link.rate.unwrap() < LOSSLESS_ON_RATE);
        // Wi-Fi speed (5 MB/s): back to JPEG first, once.
        let switched: Vec<_> = (0..10).filter_map(|_| link.sample(1_000_000, 0.2)).collect();
        assert_eq!(switched, vec![false]);
        assert!(!link.lossless);
    }

    #[test]
    fn sharpening_waits_for_stillness_and_an_empty_link_on_the_local_network() {
        let still = REFINE_AFTER;
        let moving = Duration::from_millis(10);
        assert!(refine_due(true, false, true, still, 0));
        assert!(!refine_due(true, false, true, moving, 0), "screen still changing");
        assert!(!refine_due(true, false, true, still, 1), "a batch is on its way");
        assert!(!refine_due(true, true, true, still, 0), "new changes go first");
        assert!(!refine_due(true, false, false, still, 0), "nothing to sharpen");
        // Over the internet: also waits for stillness and empty flight window.
        assert!(!refine_due(false, false, true, moving, 3));
        assert!(refine_due(false, false, true, still, 0));
    }

    #[test]
    fn sane_size_handles_1080p_1440p_4k_phones_and_limits() {
        // Common desktop sizes pass through 1:1 (aligned to 4x2).
        assert_eq!(sane_size(1920, 1080), (1920, 1080));
        assert_eq!(sane_size(2560, 1440), (2560, 1440));
        assert_eq!(sane_size(3840, 2160), (3840, 2160));
        assert_eq!(sane_size(3840, 2400), (3840, 2400));
        // Portrait phones keep portrait orientation instead of forcing 800px width.
        assert_eq!(sane_size(1179, 2556), (1104, 2400));
        assert_eq!(sane_size(540, 1200), (540, 1200));
        // 5K Retina (5120x2880 @ 200%) scales proportionally to fit H.264 Level 5.2 area,
        // and adjusts scale factor proportionally so UI keeps the same physical size.
        let (w, h, sc) = sane_size_and_scale(5120, 2880, Some(200));
        assert!(u32::from(w) <= MAX_WIDTH && u32::from(h) <= MAX_HEIGHT);
        assert!(u64::from(w.div_ceil(16)) * u64::from(h.div_ceil(16)) <= MAX_MACROBLOCKS);
        // Edge case that used to exceed 36,864 MBs despite pixel area <= 4096*2304.
        let (ew, eh) = sane_size(3924, 2397);
        assert!(u64::from(ew.div_ceil(16)) * u64::from(eh.div_ceil(16)) <= MAX_MACROBLOCKS);
        // Aspect ratio preserved (16:9 within rounding).
        assert!(((f64::from(w) / f64::from(h)) - (16.0 / 9.0)).abs() < 0.02);
        assert_eq!(sc, Some(150));
        // Multi-monitor total area cap: four 4K screens scale down cleanly.
        let m4 = clamp_monitors(vec![(3840, 2160); 4], &[200; 4], 200);
        let tw: u32 = m4.iter().map(|m| m.0).sum();
        let th: u32 = m4.iter().map(|m| m.1).max().unwrap();
        assert!(tw <= MAX_TOTAL_WIDTH && u64::from(tw) * u64::from(th) <= MAX_TOTAL_AREA);
    }

    #[test]
    fn scale_snapping_and_physical_mm() {
        assert_eq!(snap_scale_factor(80), 100);
        assert_eq!(snap_scale_factor(100), 100);
        assert_eq!(snap_scale_factor(130), 125);
        assert_eq!(snap_scale_factor(145), 150);
        assert_eq!(snap_scale_factor(200), 200);
        assert_eq!(snap_scale_factor(600), 500);
        assert_eq!(device_scale_factor(100), 100);
        assert_eq!(device_scale_factor(125), 100);
        assert_eq!(device_scale_factor(150), 140);
        assert_eq!(device_scale_factor(200), 180);
        // 3840x2160 at 200% == 1920x1080 logical == ~508x286 mm
        assert_eq!(physical_dims_mm(3840, 2160, 200), (508, 286));
    }

    #[test]
    fn cursor_cache_deduplicates_alternating_shapes() {
        let mut cache = CursorCache::new(4);
        let arrow = vec![255u8; 16 * 16 * 4];
        let mut ibeam = vec![0u8; 16 * 16 * 4];
        ibeam[0] = 128;

        let m1 = cache.message(16, 16, 1, 1, &arrow).unwrap();
        assert!(m1.contains("\"k\":\"png\"") && m1.contains("\"id\":0"));
        let m2 = cache.message(16, 16, 8, 8, &ibeam).unwrap();
        assert!(m2.contains("\"k\":\"png\"") && m2.contains("\"id\":1"));
        // Switching back to arrow and ibeam sends tiny references instead of PNGs.
        let m3 = cache.message(16, 16, 1, 1, &arrow).unwrap();
        assert_eq!(m3, "{\"id\":0,\"k\":\"ref\",\"t\":\"cur\"}");
        let m4 = cache.message(16, 16, 8, 8, &ibeam).unwrap();
        assert_eq!(m4, "{\"id\":1,\"k\":\"ref\",\"t\":\"cur\"}");
        assert!(m3.len() * 3 < m1.len());
    }

    #[test]
    fn gfx_video_fuses_end_frame_cleanly() {
        let rects = vec![(0u16, 0u16, 1920u16, 1080u16)];
        let nal = vec![0u8, 0, 0, 1, 0x65, 0x88];

        let unfused = encode_gfx_video(7, true, true, &rects, &nal, None);
        assert_eq!(unfused[0], 5);
        assert_eq!(u16::from_le_bytes([unfused[1], unfused[2]]), 7);
        assert_eq!(unfused[3], 3); // draw (1) | key (2)
        assert_eq!(u16::from_le_bytes([unfused[4], unfused[5]]), 1);
        assert_eq!(&unfused[6 + 8..], &nal[..]);

        let fused = encode_gfx_video(7, true, false, &rects, &nal, Some(42));
        assert_eq!(fused[0], 5);
        assert_eq!(fused[3], 5); // draw (1) | fused EndFrame (4)
        assert_eq!(u16::from_le_bytes([fused[4], fused[5]]), 1);
        assert_eq!(u32::from_le_bytes([fused[6], fused[7], fused[8], fused[9]]), 42);
        assert_eq!(&fused[10 + 8..], &nal[..]);
    }

    #[tokio::test]
    async fn send_gfx_ops_fuses_adjacent_video_and_end_frame() {
        struct RecordingTransport {
            texts: Vec<String>,
            bins: Vec<Vec<u8>>,
        }
        #[async_trait::async_trait]
        impl Transport for RecordingTransport {
            async fn recv(&mut self) -> Incoming {
                Incoming::Closed
            }
            async fn send_text(&mut self, text: String) -> anyhow::Result<()> {
                self.texts.push(text);
                Ok(())
            }
            async fn send_binary(&mut self, data: Vec<u8>) -> anyhow::Result<()> {
                self.bins.push(data);
                Ok(())
            }
            async fn close(&mut self) {}
        }

        let mut io = RecordingTransport { texts: Vec::new(), bins: Vec::new() };
        let ops = vec![
            crate::gfx::Op::Video {
                surface: 1,
                draw: true,
                key: true,
                rects: vec![(0, 0, 1280, 720)],
                data: vec![0, 0, 0, 1, 0x65],
            },
            crate::gfx::Op::Video {
                surface: 1,
                draw: false,
                key: false,
                rects: vec![],
                data: vec![0, 0, 0, 1, 0x41],
            },
            crate::gfx::Op::EndFrame { id: 99 },
        ];
        send_gfx_ops(&mut io, ops).await.unwrap();
        // Zero JSON messages needed: stream1 is unfused, stream2 fuses EndFrame(99).
        assert!(io.texts.is_empty(), "expected no separate ef JSON message, got {:?}", io.texts);
        assert_eq!(io.bins.len(), 2);
        assert_eq!(io.bins[0][3] & 4, 0, "first video op is not fused");
        assert_eq!(io.bins[1][3] & 4, 4, "second video op fuses EndFrame");
        assert_eq!(u32::from_le_bytes(io.bins[1][6..10].try_into().unwrap()), 99);
    }

    #[test]
    fn detects_fastpath_surface_command_frame_markers() {
        use ironrdp_core::encode_vec;
        use ironrdp_pdu::fast_path::EncryptionFlags;
        use ironrdp_pdu::surface_commands::FrameMarkerPdu;

        let make_pdu = |action: FrameAction, id: u32| -> Vec<u8> {
            let cmd = SurfaceCommand::FrameMarker(FrameMarkerPdu { frame_action: action, frame_id: Some(id) });
            let cmd_bytes = encode_vec(&cmd).unwrap();
            let update = FastPathUpdatePdu {
                fragmentation: Fragmentation::Single,
                update_code: UpdateCode::SurfaceCommands,
                compression_flags: None,
                compression_type: None,
                data: &cmd_bytes,
            };
            let upd_bytes = encode_vec(&update).unwrap();
            let hdr = FastPathHeader::new(EncryptionFlags::empty(), upd_bytes.len());
            let mut full = encode_vec(&hdr).unwrap();
            full.extend_from_slice(&upd_bytes);
            full
        };

        assert_eq!(fastpath_frame_markers(&make_pdu(FrameAction::Begin, 1)), (true, false));
        assert_eq!(fastpath_frame_markers(&make_pdu(FrameAction::End, 1)), (false, true));
        assert_eq!(fastpath_frame_markers(&[]), (false, false));
    }

    #[test]
    fn strip_coalesce_skips_typing_and_catches_64px_bands() {
        use ironrdp_pdu::geometry::InclusiveRectangle;
        // Single typed character or short caret box: immediate 0 ms flush.
        assert!(!is_likely_strip(&InclusiveRectangle { left: 120, top: 1020, right: 140, bottom: 1041 }));
        assert!(!is_likely_strip(&InclusiveRectangle { left: 100, top: 1020, right: 320, bottom: 1041 }));
        // 64-pixel horizontal strip from Windows legacy bitmap encoder: coalesce.
        assert!(is_likely_strip(&InclusiveRectangle { left: 400, top: 192, right: 700, bottom: 255 }));
        // Top piece of a tall dialog ending cleanly on a 64-pixel band boundary: coalesce.
        assert!(is_likely_strip(&InclusiveRectangle { left: 400, top: 224, right: 700, bottom: 255 }));
    }

    #[test]
    fn gfx_refresh_keeps_pending_failure_and_backs_off() {
        let mut backoff = GfxRefreshBackoff::default();
        let mut needs_refresh = true;
        let t0 = std::time::Instant::now();

        // First failure sends immediately and clears the flag.
        assert!(backoff.try_take(&mut needs_refresh, t0));
        assert!(!needs_refresh);

        // Second failure within 500 ms: blocked, flag MUST stay set.
        needs_refresh = true;
        let t1 = t0 + Duration::from_millis(200);
        assert!(!backoff.try_take(&mut needs_refresh, t1));
        assert!(needs_refresh, "deferred refresh flag must not be cleared while rate-limited");

        // Once 500 ms has elapsed, the pending failure fires and backoff doubles to 1 s.
        let t2 = t0 + Duration::from_millis(500);
        assert!(backoff.try_take(&mut needs_refresh, t2));
        assert!(!needs_refresh);
        assert_eq!(backoff.delay, Duration::from_secs(1));

        // Repeated failures back off exponentially up to 10 s.
        let mut cur = t2;
        for expected in [Duration::from_secs(2), Duration::from_secs(4), Duration::from_secs(8), Duration::from_secs(10), Duration::from_secs(10)] {
            cur += backoff.delay;
            needs_refresh = true;
            assert!(backoff.try_take(&mut needs_refresh, cur));
            assert_eq!(backoff.delay, expected);
        }

        // A clean frame resets the delay back to 500 ms.
        backoff.note_clean_frame();
        assert_eq!(backoff.delay, Duration::from_millis(500));
    }

    #[test]
    fn stall_watchdog_recovers_after_freeze_without_input_storm() {
        let mut wd = StallWatchdog::default();
        let t0 = std::time::Instant::now();
        let lan_rate = Some(20_000_000.0); // 160 Mbit/s LAN
        let lan_rtt = Duration::from_millis(10);

        // Brief Wi-Fi/multi-user bursts (< 4 s) never false-trigger recovery.
        assert_eq!(wd.check(t0 + Duration::from_millis(500), Some((t0, 60_000)), lan_rate, lan_rtt, true, true, t0, false), None);
        assert_eq!(wd.check(t0 + Duration::from_millis(3900), Some((t0, 60_000)), lan_rate, lan_rtt, true, true, t0, true), None);

        // At 4.05 s on LAN with stalled in_flight: triggers first recovery.
        let t1 = t0 + Duration::from_millis(4050);
        let act = wd
            .check(t1, Some((t0, 60_000)), lan_rate, lan_rtt, true, true, t0, false)
            .expect("must recover after STALL_MIN on LAN");
        assert_eq!(
            act,
            RecoveryAction {
                clear_in_flight: true,
                reset_cache_and_repaint: true,
                flush_gfx_acks: true,
                request_host_redraw: true,
            }
        );
        wd.note_cleared_bytes(t1, 60_000, 10, lan_rate, false);

        // Browser input while awaiting post-recovery ack NEVER bypasses or resets cooldown.
        assert_eq!(
            wd.check(t1 + Duration::from_secs(2), Some((t1, 60_000)), lan_rate, lan_rtt, true, true, t0, true),
            None
        );
        assert_eq!(
            wd.check(t1 + Duration::from_secs(5), Some((t1, 60_000)), lan_rate, lan_rtt, true, true, t0, true),
            None
        );

        // Only after full exponential backoff (8 s) AND inflight_aged does a second recovery fire.
        let t2 = t1 + Duration::from_secs(8);
        assert!(wd.check(t2, Some((t1, 60_000)), lan_rate, lan_rtt, true, true, t0, true).is_some());
        wd.note_cleared_bytes(t2, 60_000, 11, lan_rate, false);
        assert_eq!(wd.cooldown, Duration::from_secs(16));

        // Duplicate pre-repair bad:1 (n <= 11) is ignored; post-repair ack (n = 12) clears backlog.
        assert!(!wd.accept_bad_ack(t2 + Duration::from_secs(1), 10, 60_000, 12, lan_rate));
        assert!(!wd.accept_bad_ack(t2 + Duration::from_secs(1), 11, 60_000, 12, lan_rate));
        wd.note_progress(t2 + Duration::from_secs(2), 12, true);
        assert!(!wd.awaiting_recovery_ack);
        assert_eq!(wd.wire_backlog_bytes, 0.0);
        assert_eq!(wd.cooldown, STALL_COOLDOWN_INIT);
    }

    #[test]
    fn stall_watchdog_zero_repairs_on_healthy_slow_links_and_slow_decode() {
        // 1) 1 Mbit/s (125 KB/s), 200 ms RTT, 220 KB full-screen change + 600 ms slow decode
        //    -> healthy ack arrives at 2,560 ms; must trigger 0 repairs even with mouse input in flight.
        {
            let mut wd = StallWatchdog::default();
            let t0 = std::time::Instant::now();
            let rate = Some(125_000.0);
            let rtt = Duration::from_millis(200);
            let mut repairs = 0;
            for step_ms in (50..=2560).step_by(50) {
                let spoke = step_ms % 400 == 0;
                if wd.check(t0 + Duration::from_millis(step_ms), Some((t0, 220_000)), rate, rtt, true, true, t0, spoke).is_some() {
                    repairs += 1;
                }
            }
            assert_eq!(repairs, 0, "1 Mbit/s 200 ms full-screen + slow decode must have 0 false repairs");
        }

        // 2) 0.5 Mbit/s (62.5 KB/s), 300 ms RTT, 220 KB full-screen change + 800 ms slow decode
        //    -> healthy ack arrives at 4,620 ms (also test with unknown rate=None on first frame!).
        for rate in [None, Some(62_500.0)] {
            let mut wd = StallWatchdog::default();
            let t0 = std::time::Instant::now();
            let rtt = Duration::from_millis(300);
            let mut repairs = 0;
            for step_ms in (50..=4620).step_by(50) {
                let spoke = step_ms % 500 == 0;
                if wd.check(t0 + Duration::from_millis(step_ms), Some((t0, 220_000)), rate, rtt, true, true, t0, spoke).is_some() {
                    repairs += 1;
                }
            }
            assert_eq!(repairs, 0, "0.5 Mbit/s 300 ms full-screen + slow decode (rate={rate:?}) must have 0 false repairs");
        }

        // 3) Steady stream of slow 2.9 s batches (like 3-user contention) where
        //    each ack advances progress -> 0 false repairs across 5 consecutive waves.
        {
            let mut wd = StallWatchdog::default();
            let t0 = std::time::Instant::now();
            let rate = Some(100_000.0);
            let rtt = Duration::from_millis(200);
            let mut repairs = 0;
            for wave in 0..5u64 {
                let sent = t0 + Duration::from_millis(wave * 2900);
                for dt in (100..2900).step_by(100) {
                    if wd.check(sent + Duration::from_millis(dt), Some((sent, 200_000)), rate, rtt, true, true, sent, false).is_some() {
                        repairs += 1;
                    }
                }
                wd.note_progress(sent + Duration::from_millis(2900), (wave + 1) as u32, true);
            }
            assert_eq!(repairs, 0, "steady slow progress must have 0 false repairs");
        }
    }

    #[test]
    fn stall_watchdog_slow_link_freeze_and_damage_have_no_repair_loop() {
        // Discrete-time model of slow links (0.5 Mbit/s 300 ms and 1 Mbit/s 200 ms)
        // with continuous mouse moves (50 ms), typing/scrolling, a 15 s browser
        // main-thread block, and damaged-tile repair requests (regression test for F1).
        struct SimCase {
            name: &'static str,
            rate_bps: f64,
            rtt_s: f64,
            change_every: f64,
            change_bytes: f64,
            full_bytes: f64,
            blocked: Option<(f64, f64)>,
            damage_at: Option<f64>,
            max_wd_repairs: usize,
            max_queue_kb: f64,
        }
        let cases = [
            SimCase {
                name: "0.5M_300ms_block15s_typing",
                rate_bps: 62_500.0,
                rtt_s: 0.30,
                change_every: 0.25,
                change_bytes: 2_000.0,
                full_bytes: 280_000.0,
                blocked: Some((15.0, 30.0)),
                damage_at: None,
                max_wd_repairs: 2,
                max_queue_kb: 950.0,
            },
            SimCase {
                name: "0.5M_300ms_damage_typing",
                rate_bps: 62_500.0,
                rtt_s: 0.30,
                change_every: 0.25,
                change_bytes: 2_000.0,
                full_bytes: 280_000.0,
                blocked: None,
                damage_at: Some(25.0),
                max_wd_repairs: 0,
                max_queue_kb: 950.0,
            },
            SimCase {
                name: "1M_200ms_damage_scrolling",
                rate_bps: 125_000.0,
                rtt_s: 0.20,
                change_every: 0.20,
                change_bytes: 14_000.0,
                full_bytes: 280_000.0,
                blocked: None,
                damage_at: Some(25.0),
                max_wd_repairs: 0,
                max_queue_kb: 950.0,
            },
        ];

        for c in cases {
            let base = std::time::Instant::now();
            let at = |s: f64| base + Duration::from_secs_f64(s);
            let dt = 0.005;
            let one_way = c.rtt_s / 2.0;

            let mut sent_seq: u32 = 0;
            let mut acked_seq: u32 = 0;
            let mut in_flight: std::collections::VecDeque<(u32, std::time::Instant, usize, usize)> =
                std::collections::VecDeque::new();
            let mut wd = StallWatchdog::default();
            let mut link = LinkMeter::default();
            let mut wan_rtt_s: Option<f64> = None;
            let mut slow_wan = false;
            let mut batch_bytes = BATCH_BYTES as f64;
            let mut pending = c.full_bytes;
            let mut repaint = true;
            let mut repair_flag = false;
            let mut stamp_full = 0.0f64;
            let mut last_update = at(0.0);
            let mut next_tick = 0.0;

            struct B { seq: u32, repair: bool, stamp: f64 }
            let mut wire: std::collections::VecDeque<(f64, B)> = std::collections::VecDeque::new();
            let mut delay_line: std::collections::VecDeque<(f64, B)> = std::collections::VecDeque::new();
            let mut page_q: std::collections::VecDeque<B> = std::collections::VecDeque::new();
            let mut up: std::collections::VecDeque<(f64, u32, bool, bool)> = std::collections::VecDeque::new();

            let mut shown_stamp = 0.0f64;
            let mut damaged = false;
            let mut repair_sent = false;
            let mut repair_wait_batch = false;
            let mut repair_timer: Option<f64> = None;
            let mut repair_delay = 1.2;
            let mut last_seq_seen = 0u32;
            let mut next_change = 1.0;
            let mut next_move = 0.0;
            let mut wd_repairs = 0usize;
            let mut max_q_kb = 0.0f64;
            let mut latest_change = 0.0f64;

            let mut t = 0.0f64;
            while t < 60.0 {
                let now = at(t);
                if t >= next_change && t < 50.0 {
                    pending = if repaint {
                        (pending + c.change_bytes).min(c.full_bytes)
                    } else {
                        pending.max(c.change_bytes)
                    };
                    latest_change = t;
                    last_update = now;
                    next_change += c.change_every;
                }
                let can_send = |s: u32, a: u32, q: &std::collections::VecDeque<(u32, std::time::Instant, usize, usize)>, p: f64, rp: bool, sw: bool| {
                    let inf = s.wrapping_sub(a);
                    let inf_b: usize = q.iter().map(|x| x.2).sum();
                    let lim = if rp || inf_b < 16 * 1024 { MAX_IN_FLIGHT } else if sw { 1 } else { 3 };
                    inf < lim && p > 0.0
                };
                while can_send(sent_seq, acked_seq, &in_flight, pending, repaint, slow_wan) {
                    let b = pending.min(batch_bytes);
                    pending -= b;
                    if pending <= 0.0 {
                        pending = 0.0;
                        stamp_full = t;
                        repaint = false;
                    }
                    sent_seq = sent_seq.wrapping_add(1);
                    let queued: usize = in_flight.iter().map(|x| x.2).sum::<usize>() + b as usize;
                    in_flight.push_back((sent_seq, now, b as usize, queued));
                    wire.push_back((b, B {
                        seq: sent_seq,
                        repair: std::mem::take(&mut repair_flag),
                        stamp: if pending == 0.0 { t } else { stamp_full },
                    }));
                }
                let mut budget = c.rate_bps * dt;
                while budget > 0.0 {
                    let Some(front) = wire.front_mut() else { break };
                    let take = front.0.min(budget);
                    front.0 -= take;
                    budget -= take;
                    if front.0 <= 0.0 {
                        let (_, b) = wire.pop_front().unwrap();
                        delay_line.push_back((t + one_way, b));
                    }
                }
                let q_kb = wire.iter().map(|x| x.0).sum::<f64>() / 1024.0;
                max_q_kb = max_q_kb.max(q_kb);
                while delay_line.front().is_some_and(|x| x.0 <= t) {
                    page_q.push_back(delay_line.pop_front().unwrap().1);
                }

                let is_blocked = c.blocked.is_some_and(|(a, b)| t >= a && t < b);
                if !is_blocked {
                    if let Some(b) = page_q.pop_front() {
                        if repair_sent {
                            repair_wait_batch = false;
                            repair_timer = None;
                        }
                        last_seq_seen = b.seq;
                        if b.repair {
                            damaged = false;
                            repair_sent = false;
                            repair_wait_batch = false;
                            repair_timer = None;
                        }
                        if !damaged {
                            shown_stamp = shown_stamp.max(b.stamp);
                            up.push_back((t + one_way, b.seq, false, true));
                        } else if !repair_sent {
                            repair_sent = true;
                            repair_wait_batch = true;
                            repair_delay = 1.2;
                            repair_timer = Some(t + repair_delay);
                            up.push_back((t + one_way, b.seq, true, true));
                        } else {
                            up.push_back((t + one_way, b.seq, false, true));
                        }
                    }
                    if let Some(da) = c.damage_at {
                        if t >= da && t < da + dt * 1.5 {
                            damaged = true;
                            repair_sent = true;
                            repair_wait_batch = true;
                            repair_delay = 1.2;
                            repair_timer = Some(t + repair_delay);
                            up.push_back((t + one_way, last_seq_seen, true, true));
                        }
                    }
                    if repair_timer.is_some_and(|x| t >= x) && damaged && repair_wait_batch {
                        up.push_back((t + one_way, last_seq_seen, true, true));
                        repair_delay = (repair_delay * 2.0).min(10.0);
                        repair_timer = Some(t + repair_delay);
                    }
                    if t >= next_move {
                        up.push_back((t + one_way, 0, false, false));
                        next_move = t + 0.05;
                    }
                } else {
                    next_move = next_move.max(t);
                    if let Some(x) = repair_timer.as_mut() {
                        *x = x.max(t);
                    }
                }

                while up.front().is_some_and(|x| x.0 <= t) {
                    let (_, n, bad, is_ack) = up.pop_front().unwrap();
                    if is_ack {
                        while let Some(&(seq, sent_at, bytes, queued)) = in_flight.front() {
                            if (seq.wrapping_sub(n) as i32) > 0 { break; }
                            in_flight.pop_front();
                            let secs = now.saturating_duration_since(sent_at).as_secs_f64();
                            if secs > 0.0 {
                                if bytes < 8 * 1024 {
                                    wan_rtt_s = Some(match wan_rtt_s {
                                        None => secs,
                                        Some(x) if secs < x => secs,
                                        Some(x) => x * 0.9 + secs * 0.1,
                                    });
                                } else if let Some(x) = wan_rtt_s {
                                    if secs < x {
                                        wan_rtt_s = Some(secs);
                                    }
                                }
                                if bytes >= WAN_RATE_SAMPLE_BYTES {
                                    let rtt_sub = wan_rtt_s.unwrap_or(0.0).min(secs * 0.5);
                                    let wire_s = (secs - rtt_sub * 0.85).max(0.005);
                                    let sample = queued as f64 / wire_s;
                                    let rate = link.rate.map_or(sample, |x| x * 0.7 + sample * 0.3);
                                    link.rate = Some(rate);
                                    slow_wan = if slow_wan { rate < SLOW_OFF_RATE } else { rate < SLOW_ON_RATE };
                                    batch_bytes = if slow_wan { SLOW_BATCH_BYTES } else { BATCH_BYTES } as f64;
                                }
                            }
                        }
                        if n <= sent_seq && n > acked_seq {
                            acked_seq = n;
                            wd.note_progress(now, acked_seq, in_flight.is_empty());
                        } else if !bad && in_flight.is_empty() {
                            wd.note_progress(now, acked_seq, true);
                        }
                        if bad {
                            let cleared: usize = in_flight.iter().map(|x| x.2).sum();
                            if wd.accept_bad_ack(now, n, cleared, sent_seq, link.rate) {
                                in_flight.clear();
                                acked_seq = sent_seq;
                                pending = c.full_bytes;
                                repaint = true;
                                repair_flag = true;
                            }
                        }
                    } else {
                        let blocked_now = !can_send(sent_seq, acked_seq, &in_flight, pending, repaint, slow_wan) && !in_flight.is_empty();
                        let rtt = Duration::from_secs_f64(wan_rtt_s.unwrap_or(0.30));
                        if let Some(act) = wd.check(now, in_flight.front().map(|x| (x.1, x.3)), link.rate, rtt, blocked_now, true, last_update, true) {
                            wd_repairs += 1;
                            if act.clear_in_flight {
                                let cleared: usize = in_flight.iter().map(|x| x.2).sum();
                                wd.note_cleared_bytes(now, cleared, sent_seq, link.rate, false);
                                in_flight.clear();
                                acked_seq = sent_seq;
                            }
                            if act.reset_cache_and_repaint {
                                pending = c.full_bytes;
                                repaint = true;
                                repair_flag = true;
                            }
                        }
                    }
                }
                if t >= next_tick {
                    next_tick = t + 0.05;
                    if !in_flight.is_empty() {
                        let blocked_now = !can_send(sent_seq, acked_seq, &in_flight, pending, repaint, slow_wan);
                        let rtt = Duration::from_secs_f64(wan_rtt_s.unwrap_or(0.30));
                        if let Some(act) = wd.check(now, in_flight.front().map(|x| (x.1, x.3)), link.rate, rtt, blocked_now, true, last_update, false) {
                            wd_repairs += 1;
                            if act.clear_in_flight {
                                let cleared: usize = in_flight.iter().map(|x| x.2).sum();
                                wd.note_cleared_bytes(now, cleared, sent_seq, link.rate, false);
                                in_flight.clear();
                                acked_seq = sent_seq;
                            }
                            if act.reset_cache_and_repaint {
                                pending = c.full_bytes;
                                repaint = true;
                                repair_flag = true;
                            }
                        }
                    }
                }
                t += dt;
            }
            assert!(
                wd_repairs <= c.max_wd_repairs,
                "{}: expected <= {} watchdog repairs, got {wd_repairs} (max_q_kb={max_q_kb:.1})",
                c.name,
                c.max_wd_repairs
            );
            assert!(
                max_q_kb <= c.max_queue_kb,
                "{}: expected max queue <= {:.0} KB, got {max_q_kb:.1} KB",
                c.name,
                c.max_queue_kb
            );
            assert!(
                shown_stamp >= latest_change,
                "{}: latest change at {latest_change:.2}s was still unshown at 60s (shown_stamp={shown_stamp:.2}s)",
                c.name
            );
        }
    }

    #[tokio::test]
    async fn gate_hold_bounds_hanging_connect_and_releases_guard() {
        use std::sync::Mutex;
        struct MemStore(Mutex<(Option<u32>, bool)>);
        impl crate::host::ImageQualityStore for MemStore {
            fn read(&self) -> (Option<u32>, bool) { *self.0.lock().unwrap() }
            fn write_managed_lossless(&self) -> anyhow::Result<()> {
                *self.0.lock().unwrap() = (Some(1), true);
                Ok(())
            }
            fn delete_managed_lossless(&self) -> anyhow::Result<()> {
                *self.0.lock().unwrap() = (None, false);
                Ok(())
            }
            fn clear_marker_only(&self) {
                self.0.lock().unwrap().1 = false;
            }
        }
        let store = MemStore(Mutex::new((None, false)));
        let gate = crate::host::ImageQualityGate::new(store);
        let guard = gate.enter_exact(Duration::from_secs(1)).await.expect("exact enters");
        assert!(guard.exact_enabled);

        // Simulate a hanging connect bounded by a short gate hold limit.
        let res: anyhow::Result<()> = run_under_gate_hold(
            Some(Duration::from_millis(60)),
            "testuser",
            std::future::pending(),
        )
        .await;
        assert!(res.is_err(), "hanging connect must fail once hold limit expires");
        drop(guard);

        // Once the aborted exact connect drops its guard, H.264 enters immediately.
        let h264 = gate.enter_h264(Duration::from_millis(200)).await;
        assert!(h264.is_some(), "H.264 must enter cleanly once hanging exact guard drops");
    }

    #[tokio::test]
    async fn h264_connect_is_not_bounded_by_exact_gate_hold_limit() {
        // Exact starts bound connect() to the remaining GATE_HOLD_TIMEOUT.
        assert_eq!(
            connect_gate_limit(true, Some(Duration::from_secs(3))),
            Some(GATE_HOLD_TIMEOUT - Duration::from_secs(3))
        );
        // Full desktop H.264 starts never set ImageQuality=1 and keep main's unbounded connect.
        assert_eq!(connect_gate_limit(false, Some(Duration::from_secs(12))), None);

        let lim = connect_gate_limit(false, Some(Duration::from_secs(12)));
        let res = run_under_gate_hold(lim, "fulluser", async {
            tokio::time::sleep(Duration::from_millis(80)).await;
            Ok::<&str, anyhow::Error>("connected")
        })
        .await;
        assert_eq!(res.unwrap(), "connected");
    }

    #[tokio::test]
    async fn h264_gate_timeout_returns_none_while_exact_holds_gate() {
        use std::sync::Mutex;
        struct MemStore(Mutex<(Option<u32>, bool)>);
        impl crate::host::ImageQualityStore for MemStore {
            fn read(&self) -> (Option<u32>, bool) { *self.0.lock().unwrap() }
            fn write_managed_lossless(&self) -> anyhow::Result<()> {
                *self.0.lock().unwrap() = (Some(1), true);
                Ok(())
            }
            fn delete_managed_lossless(&self) -> anyhow::Result<()> {
                *self.0.lock().unwrap() = (None, false);
                Ok(())
            }
            fn clear_marker_only(&self) {
                self.0.lock().unwrap().1 = false;
            }
        }
        let gate = crate::host::ImageQualityGate::new(MemStore(Mutex::new((None, false))));
        let _exact = gate.enter_exact(Duration::from_secs(1)).await.expect("exact enters");
        let h264 = gate.enter_h264(Duration::from_millis(60)).await;
        assert!(h264.is_none(), "H.264 must time out cleanly rather than entering while exact holds ImageQuality=1");
    }
}
