use anyhow::Context;

/// Configuration, read from environment variables. The app loads them from
/// `portal.env` in its data folder first (see `lib.rs`); `.env.example` lists them all.
#[derive(Clone)]
pub struct Config {
    pub database_url: String,
    pub bind_addr: String,

    /// Master secret used to encrypt Windows passwords at rest (and nothing else).
    pub portal_secret: String,

    /// Folder holding each user's transfer files (shown in sessions as the
    /// `\\tsclient\P` drive). Always absolute.
    pub files_dir: std::path::PathBuf,
    /// Largest single upload accepted from the browser, in bytes.
    pub max_upload_bytes: u64,

    /// Try a direct peer-to-peer link (WebRTC) before falling back to WebSocket.
    pub p2p: bool,
    /// STUN/TURN servers used to find a direct path, e.g. `stun:host:3478`.
    pub ice_urls: Vec<String>,
    /// Credentials for TURN servers in `ice_urls`, if any.
    pub ice_username: String,
    pub ice_credential: String,

    /// Fixed session resolution, or `None` to follow the browser window.
    pub session_size: Option<(u16, u16)>,

    /// Allow the H.264 motion path (still needs a browser that can decode it).
    pub video: bool,
    /// Use Windows' graphics pipeline (H.264 from the host) for sessions.
    pub egfx: bool,
    /// On the local network, send the screen as lossless pictures instead of
    /// H.264: the link is fast enough that compression costs more than it saves.
    pub lan_mode: bool,

    pub session_ttl_secs: i64,
    pub max_failed: i64,
    pub lockout_secs: i64,
    pub cookie_secure: bool,

    /// Where "Desktop" sessions connect (host, port): this computer's Remote
    /// Desktop, since the portal's Windows accounts live here.
    pub desktop_host: (String, String),
}

fn var(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let portal_secret = std::env::var("PORTAL_SECRET")
            .context("PORTAL_SECRET must be set (any long random string)")?;

        Ok(Self {
            database_url: var("DATABASE_URL", "sqlite://portal.db?mode=rwc"),
            bind_addr: var("BIND_ADDR", "127.0.0.1:8088"),
            portal_secret,
            files_dir: std::path::absolute(var("FILES_DIR", "files"))
                .context("resolving FILES_DIR")?,
            max_upload_bytes: var("MAX_UPLOAD_MB", "2048").parse::<u64>().unwrap_or(2048) * 1024 * 1024,
            p2p: var("P2P", "on") != "off",
            ice_urls: var("ICE_SERVERS", "stun:stun.l.google.com:19302")
                .split(',')
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty())
                .collect(),
            ice_username: var("ICE_USERNAME", ""),
            ice_credential: var("ICE_CREDENTIAL", ""),
            session_size: parse_session_size(&var("SESSION_SIZE", "auto")),
            video: var("VIDEO", "on") != "off",
            egfx: var("EGFX", "on") != "off",
            lan_mode: var("LAN_MODE", "on") != "off",
            session_ttl_secs: var("SESSION_TTL_SECS", "28800").parse().unwrap_or(28800),
            max_failed: var("MAX_FAILED", "5").parse().unwrap_or(5),
            lockout_secs: var("LOCKOUT_SECS", "300").parse().unwrap_or(300),
            cookie_secure: var("COOKIE_SECURE", "false") == "true",
            desktop_host: {
                let v = var("DESKTOP_HOST", "127.0.0.1:3389");
                match v.rsplit_once(':') {
                    Some((host, port)) if port.parse::<u16>().is_ok() => (host.to_string(), port.to_string()),
                    _ => (v, "3389".to_string()),
                }
            },
        })
    }
}

/// Parse `SESSION_SIZE` (`"auto"` -> `None`, `"1920x1080"` -> `Some((1920, 1080))`).
pub(crate) fn parse_session_size(v: &str) -> Option<(u16, u16)> {
    let trimmed = v.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    trimmed
        .split_once(['x', 'X'])
        .and_then(|(w, h)| Some((w.trim().parse().ok()?, h.trim().parse().ok()?)))
}

#[cfg(test)]
mod tests {
    use super::parse_session_size;

    #[test]
    fn parses_auto_and_explicit_session_sizes() {
        assert_eq!(parse_session_size("auto"), None);
        assert_eq!(parse_session_size("AUTO"), None);
        assert_eq!(parse_session_size(""), None);
        assert_eq!(parse_session_size("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_session_size(" 2560 X 1440 "), Some((2560, 1440)));
        assert_eq!(parse_session_size("invalid"), None);
    }
}
