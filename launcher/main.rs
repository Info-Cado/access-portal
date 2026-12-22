//! The shell of a restricted (black-screen) Windows account: it starts the one
//! program the portal chose for the account, closes it safely when the portal
//! asks, and signs the session out when the program has closed.
//!
//! What to start is in the account's HKCU\Software\Policies\AccessPortal
//! (Program, Args, WorkDir, Profile), which the account can read but not change;
//! accounts set up by an earlier portal have it in HKCU\Software\AccessPortal.
//! Built by ../build.rs into the portal, which puts it in
//! %ProgramFiles%\AccessPortal\Shell (users may run it, only administrators may
//! change it). Standard library only: the few Windows calls are declared here.
//!
//! The portal reads the log this writes (see `src/host.rs`): keep "started …
//! profile X)", "app-close.ps1 finished", "could not start app-close.ps1" and
//! "program closed" as they are.

// Not under `cargo test`, which includes this file as a module.
#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::ffi::c_void;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

#[link(name = "advapi32")]
extern "system" {
    fn RegDeleteKeyValueW(key: isize, sub: *const u16, value: *const u16) -> i32;
    fn RegGetValueW(key: isize, sub: *const u16, value: *const u16, flags: u32, kind: *mut u32, data: *mut c_void, size: *mut u32) -> i32;
}
#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(window: isize, text: *const u16, title: *const u16, kind: u32) -> i32;
    fn ExitWindowsEx(flags: u32, reason: u32) -> i32;
    fn SetProcessDPIAware() -> i32;
}
#[repr(C)]
#[derive(Default)]
struct SystemTimeParts {
    year: u16,
    month: u16,
    weekday: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    millis: u16,
}
#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(time: *mut SystemTimeParts);
    fn ProcessIdToSessionId(process: u32, session: *mut u32) -> i32;
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TICK: Duration = Duration::from_millis(250);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;

const POLICIES: &str = r"Software\Microsoft\Windows\CurrentVersion\Policies\System";
const WINLOGON: &str = r"Software\Microsoft\Windows NT\CurrentVersion\Winlogon";

/// Whether the settings are the portal's protected ones: it marks that with a
/// value the account cannot change (see `SEAL` in `src/host.rs`). An earlier
/// version of the portal writes another or removes it when it changes the
/// account, and then its settings count, as they did before.
fn sealed() -> bool {
    number(POLICIES, "DisableRegistryTools") == Some(2)
}

/// Whether the portal still restricts this account (its mark is a number; text
/// counts too).
fn restricted() -> bool {
    sealed() || number(r"Software\AccessPortal", "Restricted") == Some(1) || setting("Restricted").as_deref() == Some("1")
}

/// A number value of this account's settings.
fn number(key: &str, name: &str) -> Option<u32> {
    const RRF_RT_REG_DWORD: u32 = 0x10;
    let (key, name) = (wide(key), wide(name));
    let (mut number, mut size) = (0u32, 4u32);
    let data: *mut u32 = &mut number;
    let found = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), data.cast(), &mut size)
    };
    (found == 0).then_some(number)
}

/// An account that is not restricted any more but still starts here (an older
/// version of the portal gave it its desktop back and did not know this
/// launcher): take the launcher out of its Shell and start the desktop. With
/// no Shell of its own left, Explorer comes up as the desktop, not as a window.
fn open_desktop() {
    note("this account is not restricted: starting the desktop");
    let (key, name) = (wide(WINLOGON), wide("Shell"));
    unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
    if let Err(e) = Command::new(windows_dir().join("explorer.exe")).spawn() {
        note(&format!("could not start the desktop: {e}"));
        sign_out();
    }
}

/// A setting of the launcher: from the protected place when the portal set that.
fn setting(name: &str) -> Option<String> {
    let key = if sealed() { r"Software\Policies\AccessPortal" } else { r"Software\AccessPortal" };
    text(key, name)
}

/// A text value of this account's settings.
fn text(key: &str, name: &str) -> Option<String> {
    const RRF_RT_REG_SZ: u32 = 0x2;
    let (key, name) = (wide(key), wide(name));
    let mut size = 0u32;
    let get = |data: *mut c_void, size: &mut u32| unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), data, size)
    };
    if get(std::ptr::null_mut(), &mut size) != 0 {
        return None;
    }
    let mut data = vec![0u16; size as usize / 2 + 1];
    if get(data.as_mut_ptr().cast(), &mut size) != 0 {
        return None;
    }
    let end = data.iter().position(|&c| c == 0).unwrap_or(data.len());
    Some(String::from_utf16_lossy(&data[..end]))
}

/// A short log in the user's own temp folder, for diagnosing (admins can read it).
fn note(text: &str) {
    let Some(temp) = std::env::var_os("TEMP") else { return };
    let mut t = SystemTimeParts::default();
    unsafe { GetLocalTime(&mut t) };
    // One line per entry: the portal reads the log line by line.
    let text = text.replace(['\r', '\n'], " ");
    let line = format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}  {text}\r\n", t.year, t.month, t.day, t.hour, t.minute, t.second);
    let path = PathBuf::from(temp).join("access-portal-launcher.log");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn windows_dir() -> PathBuf {
    std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into())
}

fn sign_out() {
    // Session 0 belongs to Windows' services: a shell never runs there (only a
    // test run from a scheduled task does), so nothing is signed out.
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } != 0 && session == 0 {
        note("session 0: not signing out");
        return;
    }
    if unsafe { ExitWindowsEx(0 /* EWX_LOGOFF */, 0) } == 0 {
        note(&format!("could not sign out: {}", std::io::Error::last_os_error()));
    }
}

/// The administrator's request to close (a file only administrators can write).
struct CloseRequest {
    path: PathBuf,
    /// Requests older than this process are not for it.
    since: SystemTime,
    seen: Option<SystemTime>,
}

impl CloseRequest {
    fn new(folder: &Path) -> Self {
        let user = std::env::var("USERNAME").unwrap_or_default().to_lowercase();
        let since = SystemTime::now() - Duration::from_millis(100);
        Self { path: folder.join("close").join(format!("{user}.req")), since, seen: None }
    }

    /// Whether there is a request that was not answered yet.
    fn is_new(&mut self) -> bool {
        let Ok(at) = std::fs::metadata(&self.path).and_then(|m| m.modified()) else { return false };
        if at < self.since || self.seen.is_some_and(|seen| same_request(seen, at)) {
            return false;
        }
        self.seen = Some(at);
        true
    }
}

/// Writing the file can change its time twice (created, then written), so
/// times less than a second apart are one request.
fn same_request(a: SystemTime, b: SystemTime) -> bool {
    let apart = a.duration_since(b).or_else(|_| b.duration_since(a)).unwrap_or_default();
    apart < Duration::from_secs(1)
}

/// Tell the user why there is only a black screen, then sign out once they have
/// read it (or the administrator asks to close).
fn cannot_start(reason: &str, mut request: CloseRequest) {
    note(&format!("could not start: {reason}"));
    let text = wide(&format!("Your program could not be started.\n\n{reason}\n\nClick OK to sign out, then tell your administrator."));
    let title = wide("Access Portal");
    unsafe { SetProcessDPIAware() };
    // MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST
    let message = std::thread::spawn(move || unsafe { MessageBoxW(0, text.as_ptr(), title.as_ptr(), 0x10 | 0x1_0000 | 0x4_0000) });
    while !message.is_finished() && !request.is_new() {
        std::thread::sleep(TICK);
    }
    note("program closed: signing out");
    sign_out();
}

/// The program as it is to be started. Its output goes nowhere: a channel that
/// nobody reads fills up after a few KB and stops the program (Miracle hung in
/// a backup that way under the VBScript launcher), and whatever starts this
/// launcher may hand it such channels. A console program gets no window.
fn program_command(program: &str, args: &str, work: &str) -> Command {
    let mut command = Command::new(program);
    if !args.is_empty() {
        // As stored: the portal (or the shortcut) already quoted them.
        command.raw_arg(args);
    }
    if !work.is_empty() {
        command.current_dir(work);
    }
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW);
    command
}

/// Run app-close.ps1, which closes the program the way a person would, and wait
/// for it. No console window.
fn run_closer(closer: &Path, process: u32, profile: &str) {
    let powershell = windows_dir().join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let status = Command::new(powershell)
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(closer)
        .args(["-ProcessId", &process.to_string(), "-AppProfile", profile])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    match status {
        Ok(s) => note(&format!("app-close.ps1 finished (exit {})", s.code().unwrap_or(-1))),
        Err(e) => note(&format!("could not start app-close.ps1: {e}")),
    }
}

/// An earlier version of the portal has restricted this account again, with its
/// script launcher: that one runs, so that this version's portal sees it too.
fn hand_over() -> bool {
    let theirs = !sealed() && text(WINLOGON, "Shell").is_some_and(|s| s.to_lowercase().contains("app-shell.vbs"));
    let script = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| r"C:\ProgramData".into());
    let script = script.join("AccessPortal-Shell").join("app-shell.vbs");
    if !theirs || !script.is_file() {
        return false;
    }
    note("an earlier portal set this account up: starting its launcher");
    let status = Command::new(windows_dir().join(r"System32\wscript.exe")).arg("//B").arg(script).status();
    status.map_err(|e| note(&format!("could not start it: {e}"))).is_ok()
}

fn main() {
    // The portal's check that this program can be started.
    if std::env::args_os().nth(1).is_some_and(|a| a == "--self-check") {
        return;
    }
    if hand_over() {
        return;
    }
    let program = setting("Program").filter(|p| !p.is_empty());
    let args = setting("Args").unwrap_or_default();
    let work = setting("WorkDir").unwrap_or_default();
    let profile = setting("Profile").filter(|p| !p.is_empty()).unwrap_or_else(|| "generic".into());
    let here = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default();
    let mut request = CloseRequest::new(&here);
    // A restricted account without a program never gets a desktop.
    let Some(program) = program else {
        if !restricted() {
            return open_desktop();
        }
        return cannot_start("No program is set up for this account.", request);
    };

    if !work.is_empty() && !Path::new(&work).is_dir() {
        return cannot_start(&format!("This folder is missing or cannot be opened:\n{work}"), request);
    }
    let mut child = match program_command(&program, &args, &work).spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return cannot_start(&format!("This program was not found:\n{program}"), request);
        }
        Err(e) => return cannot_start(&format!("{program}\n{e}"), request),
    };
    note(&format!("started \"{program}\" {args} (pid {}, profile {profile})", child.id()));
    // Only the program itself is watched: the session ends when it does, also
    // if it handed over to another process.
    while matches!(child.try_wait(), Ok(None)) {
        std::thread::sleep(TICK);
        if request.is_new() {
            note("close requested: running app-close.ps1");
            run_closer(&here.join("app-close.ps1"), child.id(), &profile);
        }
    }
    note("program closed: signing out");
    sign_out();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;

    #[test]
    fn close_request_times_within_a_second_are_one() {
        let at = SystemTime::now();
        for apart in [0, 1, 999] {
            assert!(same_request(at, at + Duration::from_millis(apart)));
            assert!(same_request(at + Duration::from_millis(apart), at));
        }
        assert!(!same_request(at, at + Duration::from_secs(1)));
    }

    /// Arguments arrive as they were stored, and the folder is used as given.
    #[test]
    fn arguments_and_folder_arrive_as_stored() {
        const OUT: &str = "AP_LAUNCHER_ARGS";
        if let Some(out) = std::env::var_os(OUT) {
            let args: Vec<String> = std::env::args().skip(5).collect();
            let folder = std::env::current_dir().unwrap().display().to_string();
            std::fs::write(out, format!("{folder}\n{}", args.join("\n"))).unwrap();
            return;
        }
        let folder = std::env::temp_dir().join(format!("ap ડેટા 1 {}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let out = folder.join("args.txt");
        let args = concat!(
            "launcher::tests::arguments_and_folder_arrive_as_stored --exact --nocapture --test-threads=1 ",
            r#"02 "0" "C:\Miracle Companies\કંપની" "say \"hi\"" "ends\\" last\"#
        );
        let me = std::env::current_exe().unwrap().display().to_string();
        let work = format!("{}\\", folder.display());
        let status = program_command(&me, args, &work).env(OUT, &out).status().unwrap();
        assert!(status.success());
        let seen = std::fs::read_to_string(&out).unwrap();
        let mut lines = seen.lines();
        assert_eq!(lines.next().unwrap().trim_end_matches('\\'), folder.display().to_string());
        assert_eq!(lines.collect::<Vec<_>>(), ["02", "0", r"C:\Miracle Companies\કંપની", "say \"hi\"", r"ends\", r"last\"]);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleWindow() -> isize;
    }
    #[link(name = "user32")]
    extern "system" {
        fn IsWindowVisible(window: isize) -> i32;
    }

    const STAGE: &str = "AP_LAUNCHER_STAGE";
    const DONE: &str = "AP_LAUNCHER_DONE";
    const THIS_TEST: &str = "launcher::tests::a_program_that_writes_a_lot_runs_to_its_end";

    /// The test starts itself: as a "launcher" whose own output channels nobody
    /// reads, which then starts the "program" that writes 200 KB to each.
    #[test]
    fn a_program_that_writes_a_lot_runs_to_its_end() {
        let me = std::env::current_exe().unwrap();
        let args = format!("{THIS_TEST} --exact --nocapture --test-threads=1");
        match std::env::var(STAGE).as_deref() {
            Ok("program") => {
                let window = unsafe { GetConsoleWindow() };
                let shown = window != 0 && unsafe { IsWindowVisible(window) } != 0;
                let block = [b'x'; 1024];
                for _ in 0..200 {
                    // Past the test harness's capture; failures to write are fine.
                    let _ = std::io::stdout().write_all(&block);
                    let _ = std::io::stderr().write_all(&block);
                }
                std::fs::write(std::env::var_os(DONE).unwrap(), if shown { "window" } else { "no window" }).unwrap();
            }
            Ok(how) => {
                // The "launcher": as ours does it, or (the control) passing
                // its own channels on.
                let mut command = if how == "launcher" {
                    program_command(&me.display().to_string(), &args, "")
                } else {
                    let mut command = Command::new(&me);
                    command.raw_arg(&args);
                    command
                };
                command.env(STAGE, "program").status().unwrap();
            }
            Err(_) => {
                let run = |how: &str, limit: u64| {
                    let done = std::env::temp_dir().join(format!("ap-output-{how}-{}", std::process::id()));
                    let _ = std::fs::remove_file(&done);
                    let mut launcher = Command::new(&me)
                        .raw_arg(&args)
                        .env(STAGE, how)
                        .env(DONE, &done)
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .unwrap();
                    assert!(launcher.stdout.as_ref().unwrap().as_raw_handle() as usize != 0);
                    let until = std::time::Instant::now() + Duration::from_secs(limit);
                    while launcher.try_wait().unwrap().is_none() && std::time::Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let answer = std::fs::read_to_string(&done).ok();
                    // Closing the unread channels lets a stuck program fail and end.
                    drop((launcher.stdout.take(), launcher.stderr.take()));
                    let _ = launcher.wait();
                    let _ = std::fs::remove_file(&done);
                    answer
                };
                assert_eq!(run("control", 5), None, "the test no longer detects a stuck program");
                assert_eq!(run("launcher", 30).as_deref(), Some("no window"));
            }
        }
    }
}
