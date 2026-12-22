//! The Windows side of a session's printer: give it its paper size, and read
//! what the user has chosen. Kept apart from `print.rs` because it only works
//! on the portal host itself.
//!
//! Windows lets neither an administrator nor the user change a session's
//! printer from outside it, so the paper is set by a one-off scheduled task
//! that runs inside the user's session, as the user's own preference. What the
//! user has is read back from their registry.

use anyhow::Result;

/// What the account's own settings say right now.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Seen {
    /// The account's default printer (not the session's own default, which
    /// Windows keeps apart and which the user can't change).
    pub default: String,
    /// That default is a portal printer: this session's, or that of another
    /// session of the same account.
    pub ours: bool,
    /// Our printer exists now.
    pub present: bool,
    /// The paper the account's preferences give our printer (DMPAPER_*).
    pub paper: Option<u16>,
}

/// The paper sizes we set and remember: number and print-ticket name.
pub fn paper_name(kind: u16) -> Option<&'static str> {
    match kind {
        1 => Some("NorthAmericaLetter"),
        5 => Some("NorthAmericaLegal"),
        8 => Some("ISOA3"),
        9 => Some("ISOA4"),
        11 => Some("ISOA5"),
        _ => None,
    }
}

/// Run inside the session: give `printer` this paper and, with `default`, make
/// it the account's stored default. Older programs (accounting software among
/// them) read that one, not the session's own default.
#[cfg_attr(not(windows), allow(dead_code))]
fn paper_script(printer: &str, paper: &str, default: bool) -> String {
    // Without the first line Windows moves the default to the last printer used.
    let default = if default {
        "Set-ItemProperty 'HKCU:\\Software\\Microsoft\\Windows NT\\CurrentVersion\\Windows' LegacyDefaultPrinterMode 1 -Type DWord; \
         (New-Object -ComObject WScript.Network).SetDefaultPrinter($n)"
    } else {
        ""
    };
    let printer = printer.replace('\'', "''");
    format!(
        "$ProgressPreference='SilentlyContinue'; $ErrorActionPreference='Stop'; \
         Add-Type -AssemblyName System.Printing, ReachFramework; \
         $n = '{printer}'; \
         $q = (New-Object System.Printing.LocalPrintServer).GetPrintQueue($n); \
         $t = $q.UserPrintTicket; \
         $t.PageMediaSize = New-Object System.Printing.PageMediaSize([System.Printing.PageMediaSizeName]::{paper}); \
         $q.UserPrintTicket = $t; $q.Commit(); {default}"
    )
}

/// Run from the portal: start `inner` as `account`, in its session, and wait.
#[cfg_attr(not(windows), allow(dead_code))]
fn task_script(account: &str, task: &str, inner: &str) -> String {
    use base64::Engine as _;
    let utf16: Vec<u8> = inner.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let (account, task) = (account.replace('\'', "''"), task.replace('\'', "''"));
    // A new task reads "has not run" (267011) until it starts, then "running"
    // (267009): both mean wait.
    format!(
        "$ProgressPreference='SilentlyContinue'; $ErrorActionPreference='Stop'; \
         $at = @{{ TaskPath='\\AccessPortal\\'; TaskName='{task}' }}; \
         $action = New-ScheduledTaskAction -Execute 'conhost.exe' -Argument '--headless powershell.exe -NoProfile -NonInteractive -EncodedCommand {encoded}'; \
         $who = New-ScheduledTaskPrincipal -UserId ($env:COMPUTERNAME + '\\{account}') -LogonType Interactive; \
         Register-ScheduledTask @at -Action $action -Principal $who -Force | Out-Null; \
         try {{ Start-ScheduledTask @at; $until = (Get-Date).AddSeconds(30); \
           do {{ Start-Sleep -Milliseconds 500; $last = (Get-ScheduledTaskInfo @at).LastTaskResult }} \
           while (($last -in 267009, 267011 -or (Get-ScheduledTask @at).State -ne 'Ready') -and (Get-Date) -lt $until) }} \
         finally {{ Unregister-ScheduledTask @at -Confirm:$false }}"
    )
}

/// An account the portal made and no administrator: its default printer is the
/// portal's to set. Anyone else's (the owner's own, say) is left alone.
#[cfg(windows)]
fn portal_made(sid: &str) -> Result<bool> {
    let in_group = |m: &[(String, String)]| m.iter().any(|(s, _)| s == sid);
    Ok(crate::win::group_members("Portal RDP Users")?.is_some_and(|m| in_group(&m))
        && !in_group(&crate::win::administrators()?))
}

#[cfg(windows)]
fn key(sid: &str, path: &str) -> Result<Option<crate::win::Key>> {
    crate::win::Key::open(crate::win::HKEY_USERS, &format!(r"{sid}\{path}"), false)
}

#[cfg(windows)]
const WINDOWS_KEY: &str = r"Software\Microsoft\Windows NT\CurrentVersion";

/// The session printer of `account`. `None` while Windows hasn't made it (or it
/// is on another computer), and when the account has more than one: a
/// connection can't tell which is its own, so it changes neither.
#[cfg(windows)]
pub fn printer(account: &str) -> Result<Option<String>> {
    let Some(user) = crate::win::user_info(account)? else { return Ok(None) };
    let Some(devices) = key(&user.sid, &format!(r"{WINDOWS_KEY}\Devices"))? else { return Ok(None) };
    // Windows names it "Portal printer (redirected 3)", 3 being the session.
    let ids: Vec<String> = crate::win::sessions()
        .into_iter()
        .filter(|s| s.user.eq_ignore_ascii_case(account))
        .map(|s| format!(" {})", s.id))
        .collect();
    let mut ours = devices
        .value_names()
        .into_iter()
        .filter(|n| n.starts_with("Portal printer (") && ids.iter().any(|id| n.ends_with(id)));
    Ok(match (ours.next(), ours.next()) {
        (Some(one), None) => Some(one),
        _ => None,
    })
}

/// Give `printer` this paper.
#[cfg(windows)]
pub fn set_paper(account: &str, printer: &str, kind: u16, default: bool) -> Result<()> {
    use std::os::windows::process::CommandExt as _;
    use std::sync::atomic::{AtomicU32, Ordering};
    static TASKS: AtomicU32 = AtomicU32::new(0);
    let Some(user) = crate::win::user_info(account)? else { anyhow::bail!("no such account") };
    let inner = paper_script(printer, paper_name(kind).unwrap_or("ISOA4"), default && portal_made(&user.sid)?);
    // A name of its own, so that no other connection's task cuts this one short.
    let task = format!("Printer-{account}-{}-{}", std::process::id(), TASKS.fetch_add(1, Ordering::Relaxed));
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &task_script(account, &task, &inner)])
        .creation_flags(0x0800_0000)
        .output()?;
    if !out.status.success() {
        anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    anyhow::ensure!(look(account, printer)?.and_then(|s| s.paper) == Some(kind), "Windows did not keep the paper size");
    Ok(())
}

#[cfg(windows)]
pub fn look(account: &str, printer: &str) -> Result<Option<Seen>> {
    let Some(user) = crate::win::user_info(account)? else { return Ok(None) };
    let Some(current) = key(&user.sid, &format!(r"{WINDOWS_KEY}\Windows"))? else { return Ok(None) };
    // "Name,winspool,port"
    let default = current.get_string("Device").and_then(|d| d.split(',').next().map(str::to_string)).unwrap_or_default();
    let present = match key(&user.sid, &format!(r"{WINDOWS_KEY}\Devices"))? {
        Some(devices) => devices.get_string(printer).is_some(),
        None => false,
    };
    // DEVMODEW: the paper size is 78 bytes in.
    let paper = key(&user.sid, r"Printers\DevModePerUser")?
        .and_then(|k| k.get_binary(printer))
        .and_then(|d| Some(u16::from_le_bytes([*d.get(78)?, *d.get(79)?])));
    Ok(Some(Seen { ours: default.starts_with("Portal printer ("), default, present, paper }))
}

#[cfg(not(windows))]
pub fn printer(_account: &str) -> Result<Option<String>> {
    Ok(None)
}

#[cfg(not(windows))]
pub fn set_paper(_account: &str, _printer: &str, _kind: u16, _default: bool) -> Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn look(_account: &str, _printer: &str) -> Result<Option<Seen>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With `PRINT_SCRIPTS` set to a folder, write the scripts there to be
    /// parsed and tried on Windows.
    #[test]
    fn scripts_are_built() {
        assert!(!paper_script("Portal printer (redirected 3)", "ISOA4", false).contains("SetDefaultPrinter"));
        let inner = paper_script("Portal printer (redirected 3)", "ISOA4", true);
        let script = task_script("o'neil", "Printer-o'neil-1", &inner);
        assert!(script.contains("'Printer-o''neil-1'") && !script.contains('"'));
        let Ok(dir) = std::env::var("PRINT_SCRIPTS") else { return };
        std::fs::write(format!("{dir}/task.ps1"), task_script("aprint1", "Printer-aprint1-1", &inner)).unwrap();
        std::fs::write(format!("{dir}/paper.ps1"), inner).unwrap();
    }
}
