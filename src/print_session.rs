//! The Windows side of a session's printer: give it its paper size, and read
//! what the user has chosen. Kept apart from `print.rs` because it only works
//! on the portal host itself.

use anyhow::Result;

/// What the account's own settings say right now.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Seen {
    /// Our printer is the account's default.
    pub default_ours: bool,
    /// Another printer is the default while ours is there too.
    pub other_default: bool,
    /// The paper the user set for our printer in its preferences (DMPAPER_*).
    pub paper: Option<u16>,
}

/// `Set-PrintConfiguration`'s name for a paper size number, for the sizes we
/// remember.
pub fn paper_name(kind: u16) -> Option<&'static str> {
    match kind {
        1 => Some("Letter"),
        5 => Some("Legal"),
        8 => Some("A3"),
        9 => Some("A4"),
        11 => Some("A5"),
        _ => None,
    }
}

/// Set the paper of the session printer of `account`, and return the printer's
/// name. `None` while Windows hasn't made it yet (or it is on another computer).
#[cfg(windows)]
pub fn set_paper(account: &str, kind: u16) -> Result<Option<String>> {
    use std::os::windows::process::CommandExt as _;
    let paper = paper_name(kind).unwrap_or("A4");
    for session in crate::win::sessions().into_iter().filter(|s| s.user.eq_ignore_ascii_case(account)) {
        // Windows names it "Portal printer (redirected 3)", 3 being the session.
        let script = format!(
            "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.Encoding]::UTF8; \
             $p = Get-Printer | Where-Object {{ $_.Name -like 'Portal printer (* {id})' }} | Select-Object -First 1; \
             if ($p) {{ Set-PrintConfiguration -PrinterName $p.Name -PaperSize {paper}; $p.Name }}",
            id = session.id
        );
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(0x0800_0000)
            .output()?;
        if !out.status.success() {
            anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !name.is_empty() {
            forget_own_paper(account, &name)?;
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Preferences Windows kept for this printer name would win over the paper just
/// set; what the user really chose is remembered by the portal and was applied.
#[cfg(windows)]
fn forget_own_paper(account: &str, printer: &str) -> Result<()> {
    let Some(user) = crate::win::user_info(account)? else { return Ok(()) };
    for key in ["DevModePerUser", "DevModes2"] {
        let path = format!(r"{}\Printers\{key}", user.sid);
        if let Some(key) = crate::win::Key::open(crate::win::HKEY_USERS, &path, true)? {
            key.delete_value(printer)?;
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn look(account: &str, printer: &str) -> Result<Option<Seen>> {
    let Some(user) = crate::win::user_info(account)? else { return Ok(None) };
    let open = |path: &str| crate::win::Key::open(crate::win::HKEY_USERS, &format!(r"{}\{path}", user.sid), false);
    let windows = r"Software\Microsoft\Windows NT\CurrentVersion";
    let Some(current) = open(&format!(r"{windows}\Windows"))? else { return Ok(None) };
    // "Name,winspool,port"
    let default = current.get_string("Device").and_then(|d| d.split(',').next().map(str::to_string)).unwrap_or_default();
    let present = match open(&format!(r"{windows}\Devices"))? {
        Some(devices) => devices.get_string(printer).is_some(),
        None => false,
    };
    // DEVMODEW: the paper size is 78 bytes in.
    let paper = open(r"Printers\DevModePerUser")?
        .and_then(|k| k.get_binary(printer))
        .and_then(|d| Some(u16::from_le_bytes([*d.get(78)?, *d.get(79)?])));
    Ok(Some(Seen {
        default_ours: default == printer,
        other_default: present && !default.is_empty() && default != printer,
        paper,
    }))
}

#[cfg(not(windows))]
pub fn set_paper(_account: &str, _kind: u16) -> Result<Option<String>> {
    Ok(None)
}

#[cfg(not(windows))]
pub fn look(_account: &str, _printer: &str) -> Result<Option<Seen>> {
    Ok(None)
}
