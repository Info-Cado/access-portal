//! The Windows app for Windows' own Remote Desktop ("Access Portal Client",
//! `client-app/`).
//!
//! The app signs in here with the same checks as the sign-in page, lists the
//! user's apps, and opens one in Windows' Remote Desktop Connection (mstsc).
//! Remote Desktop connects to a private address on the user's own PC; the app
//! carries those bytes to the portal over a WebSocket (`/client/tunnel/<app>`),
//! and the portal passes them to the app's Remote Desktop host unchanged. So
//! Remote Desktop works over the portal's public link, after the portal's
//! sign-in, two-step code, access rules and app permissions, and port 3389 never
//! has to be open to the internet.
//!
//! Remote Desktop needs the Windows password. `/client/open/<app>` hands it to
//! the signed-in app, which saves it in Windows' credential store for that one
//! private address only while the connection is open (Windows does not show
//! saved Remote Desktop passwords to the user). It also gives the host
//! certificate's fingerprint, so Remote Desktop can trust the host without a
//! warning.
//!
//! The app authenticates with `Authorization: Bearer <token>`, a normal portal
//! sign-in token, never a cookie, so other web pages cannot use these routes.

use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use crate::activity::Actor;
use crate::error::AppError;
use crate::models::User;
use crate::web::{
    behind_https, account_is_ready, allowed, allowed_app, client_address, full_desktop, program_can_start, watch_sign_in, DESKTOP_KEY,
};
use crate::{auth, db, host, presence, AppState};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/client/login", post(login))
        .route("/client/logout", post(logout))
        .route("/client/apps", get(apps))
        .route("/client/open/:key", post(open))
        .route("/client/tunnel/:key", get(tunnel))
        .route("/client/download", get(download))
}

/// WebSocket close code for "the portal ended this connection on purpose"
/// (administrator, block, access hours, sign-out). The reason is shown to the
/// user and the app closes Remote Desktop instead of letting it reconnect.
const CLOSE_ENDED: u16 = 4001;

/// Shown in the admin panel as the device of these connections.
const DEVICE: &str = "Windows · Remote Desktop";

/// A JSON error the app shows as it is.
fn fail(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// A user signed in through the app (its token in `Authorization: Bearer`).
pub struct ClientUser {
    pub user: User,
    pub token: String,
}

#[async_trait]
impl FromRequestParts<AppState> for ClientUser {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        if let Some(token) = token {
            if let Ok(Some(user)) = db::user_by_session(&state.pool, &token).await {
                return Ok(ClientUser { user, token });
            }
        }
        Err(fail(StatusCode::UNAUTHORIZED, "Sign in again."))
    }
}

// ---------------------------------------------------------------------------
// Sign-in
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct LoginInput {
    username: String,
    password: String,
    /// The two-step code, once the first answer asked for it.
    #[serde(default)]
    code: Option<String>,
}

/// The sign-in page's checks, answered as JSON: `{token, user}` when signed in,
/// `{code: true}` when the two-step code is needed (send everything again with
/// `code`), or `{error}`.
async fn login(State(state): State<AppState>, headers: HeaderMap, Json(input): Json<LoginInput>) -> Result<Response, AppError> {
    let address = client_address(&headers);
    if state.limiter.blocked(&address) {
        return Ok(fail(StatusCode::TOO_MANY_REQUESTS, "Too many failed sign-ins from your network. Try again in 15 minutes."));
    }
    let Some(user) = db::user_by_username(&state.pool, input.username.trim()).await? else {
        state.limiter.failed(&address);
        let typed: String = input.username.trim().chars().take(64).collect();
        crate::activity::log(&state.pool, None, &typed, "signin_failed", "Unknown username (Windows app)", &address).await;
        return Ok(fail(StatusCode::UNAUTHORIZED, "Invalid username or password."));
    };
    let actor = Actor::new(&state.pool, &user, &address);

    if user.locked_until.is_some_and(|until| until > db::now()) {
        actor.log("signin_failed", "Account locked after too many attempts (Windows app)").await;
        return Ok(fail(StatusCode::FORBIDDEN, "Account temporarily locked after too many attempts. Try again later."));
    }
    if !auth::verify_password(&input.password, &user.password_hash) {
        state.limiter.failed(&address);
        db::note_failed_login(&state.pool, &state.config, user.id).await?;
        actor.log("signin_failed", "Wrong password (Windows app)").await;
        return Ok(fail(StatusCode::UNAUTHORIZED, "Invalid username or password."));
    }
    db::reset_failed_login(&state.pool, user.id).await?;

    if let Err(why) = allowed(&user, &headers) {
        actor.log("signin_denied", &why).await;
        return Ok(fail(StatusCode::FORBIDDEN, &why));
    }

    let mut how = "Signed in (Windows app)";
    if user.totp_enabled() {
        let code = input.code.as_deref().map(str::trim).unwrap_or("");
        if code.is_empty() {
            return Ok(Json(json!({ "code": true })).into_response());
        }
        let secret = user.totp_secret.clone().unwrap_or_default();
        if !auth::verify_totp(&secret, code) {
            state.limiter.failed(&address);
            actor.log("signin_failed", "Wrong two-step code (Windows app)").await;
            return Ok(fail(StatusCode::UNAUTHORIZED, "Incorrect code. Try again."));
        }
        how = "Signed in with two-step code (Windows app)";
    }

    let token = db::create_session(&state.pool, &state.config, user.id).await?;
    actor.log("signin", how).await;
    Ok(Json(json!({ "token": token, "user": user.username })).into_response())
}

async fn logout(State(state): State<AppState>, headers: HeaderMap, client: ClientUser) -> Result<Response, AppError> {
    Actor::new(&state.pool, &client.user, &client_address(&headers))
        .log("signout", "Signed out of the Windows app")
        .await;
    db::delete_session(&state.pool, &client.token).await?;
    Ok(Json(json!({})).into_response())
}

// ---------------------------------------------------------------------------
// Apps
// ---------------------------------------------------------------------------

/// What the user may open: "Desktop" first when their account has the full
/// desktop, then their apps.
async fn apps(State(state): State<AppState>, headers: HeaderMap, client: ClientUser) -> Result<Response, AppError> {
    if let Err(why) = allowed(&client.user, &headers) {
        return Ok(fail(StatusCode::FORBIDDEN, &why));
    }
    let mut list = Vec::new();
    if full_desktop(&client.user).await {
        list.push(json!({ "key": DESKTOP_KEY, "name": "Desktop" }));
    }
    for app in db::apps_for_user(&state.pool, client.user.id).await? {
        list.push(json!({ "key": app.key, "name": app.name }));
    }
    Ok(Json(json!({ "user": client.user.username, "apps": list })).into_response())
}

/// What Remote Desktop needs to open app `key`: the Windows account and
/// password, and the fingerprints of the host's certificate (hex).
async fn open(
    State(state): State<AppState>,
    headers: HeaderMap,
    client: ClientUser,
    Path(key): Path<String>,
) -> Result<Response, AppError> {
    let user = &client.user;
    if let Err(why) = allowed(user, &headers) {
        return Ok(fail(StatusCode::FORBIDDEN, &why));
    }
    let app = match allowed_app(&state, user, &key).await? {
        Ok(app) => app,
        Err(StatusCode::NOT_FOUND) => return Ok(fail(StatusCode::NOT_FOUND, "This app no longer exists.")),
        Err(_) => return Ok(fail(StatusCode::FORBIDDEN, "You don't have access to this app.")),
    };
    let port = app.port.parse().unwrap_or(3389);
    let cert = match host_certificate(&app.hostname, port).await {
        Ok(cert) => cert,
        Err(e) => {
            tracing::warn!("reading the certificate of {}:{port} for {}: {e:#}", app.hostname, user.username);
            let message = if user.is_admin() {
                format!("{} could not be reached: {e:#}", app.name)
            } else {
                format!("{} could not be reached. Try again, or ask your administrator.", app.name)
            };
            return Ok(fail(StatusCode::BAD_GATEWAY, &message));
        }
    };
    let password = auth::decrypt_at_rest(&state.config.portal_secret, &user.win_password)?;
    Ok(Json(json!({
        "name": app.name,
        "username": user.win_username,
        "password": password,
        "cert": hex::encode(cert.sha256),
        "cert_sha1": hex::encode(cert.sha1),
    }))
    .into_response())
}

/// The fingerprints of a certificate. Remote Desktop stores one of them when told
/// to trust a host ("Don't ask me again"): SHA-256 since Microsoft's update of
/// July 2023, SHA-1 before it.
struct Fingerprints {
    sha256: [u8; 32],
    sha1: [u8; 20],
}

/// The fingerprints of the certificate the Remote Desktop host at `host:port`
/// presents. Asks the host for TLS the way Remote Desktop
/// does (an X.224 connection request offering TLS and network-level sign-in),
/// then reads the certificate from the TLS handshake.
async fn host_certificate(host: &str, port: u16) -> anyhow::Result<Fingerprints> {
    use sha2::Digest as _;
    let work = async {
        let mut tcp = TcpStream::connect((host, port)).await?;
        // TPKT (4) + X.224 connection request (7) + RDP negotiation request (8):
        // protocols = TLS | CredSSP.
        const REQUEST: [u8; 19] = [3, 0, 0, 19, 14, 0xE0, 0, 0, 0, 0, 0, 1, 0, 8, 0, 3, 0, 0, 0];
        tcp.write_all(&REQUEST).await?;
        let mut head = [0u8; 4];
        tcp.read_exact(&mut head).await?;
        let len = usize::from(u16::from_be_bytes([head[2], head[3]]));
        anyhow::ensure!(head[0] == 3 && (11..=512).contains(&len), "the host did not answer as Remote Desktop");
        let mut rest = vec![0u8; len - 4];
        tcp.read_exact(&mut rest).await?;
        // rest: X.224 connection confirm (7 bytes), then the negotiation answer.
        match rest.get(7) {
            Some(2) => {}
            Some(3) => anyhow::bail!("the host refused TLS (is network-level sign-in on?)"),
            _ => anyhow::bail!("the host does not offer TLS"),
        }
        let (tls, _) = ironrdp_tls::upgrade(tcp, host).await?;
        let der = tls
            .get_ref()
            .peer_certificate()?
            .ok_or_else(|| anyhow::anyhow!("the host sent no certificate"))?
            .to_der()?;
        Ok::<_, anyhow::Error>(Fingerprints { sha256: sha2::Sha256::digest(&der).into(), sha1: sha1::Sha1::digest(&der).into() })
    };
    tokio::time::timeout(Duration::from_secs(10), work)
        .await
        .map_err(|_| anyhow::anyhow!("the host did not answer in time"))?
}

// ---------------------------------------------------------------------------
// Tunnel
// ---------------------------------------------------------------------------

/// Carries one Remote Desktop connection: binary WebSocket messages in both
/// directions are the raw bytes between Remote Desktop and the host.
async fn tunnel(
    State(state): State<AppState>,
    headers: HeaderMap,
    client: ClientUser,
    Path(key): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, AppError> {
    let user = client.user.clone();
    if let Err(why) = allowed(&user, &headers) {
        return Ok(fail(StatusCode::FORBIDDEN, &why));
    }
    let app = match allowed_app(&state, &user, &key).await? {
        Ok(app) => app,
        Err(status) => return Ok(fail(status, "You don't have access to this app.")),
    };
    // As for a session in the browser: a restricted account is secured before
    // Windows signs it in, and is not signed in when that can't be done.
    let ready = if program_can_start(&state, &user, &headers).await { account_is_ready(&state, &user, &headers).await } else { None };
    let Some(restricted) = ready else {
        return Ok(fail(StatusCode::FORBIDDEN, "Your program can't be opened right now. Tell your administrator."));
    };
    let port: u16 = app.port.parse().unwrap_or(3389);
    let tcp = match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect((app.hostname.as_str(), port))).await {
        Ok(Ok(tcp)) => tcp,
        result => {
            let why = match result {
                Ok(Err(e)) => e.to_string(),
                _ => "no answer in time".to_string(),
            };
            tracing::warn!("Remote Desktop app: connecting {}:{port} for {}: {why}", app.hostname, user.username);
            state.health.session_failed(&format!("{}: {why}", app.name));
            return Ok(fail(StatusCode::BAD_GATEWAY, &format!("{} could not be reached.", app.name)));
        }
    };
    let _ = tcp.set_nodelay(true);

    let address = client_address(&headers);
    let connection = presence::Connection {
        id: 0,
        user_id: user.id,
        app: app.name.clone(),
        since: db::now(),
        address: address.clone(),
        device: DEVICE.to_string(),
        link: "rdp",
    };
    Ok(upgrade.on_upgrade(move |socket| async move {
        let listed = state.presence.enter(connection);
        let actor = Actor::new(&state.pool, &user, &address);
        actor.log("session_start", &format!("Opened {} in Remote Desktop", app.name)).await;
        let started = db::now();
        // Also as in the browser: a session Windows made without the account's
        // restriction is signed out again. The host gets no bytes before this
        // has noted the sessions that were there already.
        let (sign_in, hold) = host::SignIn::begin(&user.win_username).await;
        let (connected, over) = tokio::sync::oneshot::channel();
        tokio::spawn(watch_sign_in(sign_in, hold, restricted, over, Some(actor.clone())));
        let why = relay(socket, tcp, &state, &listed, &client.token, &headers).await;
        drop(connected);
        actor
            .log("session_end", &format!("Closed {} after {}: {why}", app.name, crate::activity::duration(db::now() - started)))
            .await;
        drop(listed);
    }))
}

/// Pass bytes both ways until one side closes, an administrator ends the
/// connection, or the user may no longer use the portal. Returns why it ended.
async fn relay(
    socket: WebSocket,
    tcp: TcpStream,
    state: &AppState,
    listed: &presence::Guard,
    token: &str,
    headers: &HeaderMap,
) -> String {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (mut host_rx, mut host_tx) = tcp.into_split();
    let mut buf = vec![0u8; 64 * 1024];
    // Checked now and then: still signed in, not blocked, inside access hours.
    // The ping also keeps quiet connections open through the public link.
    let mut check = tokio::time::interval(Duration::from_secs(30));
    check.tick().await;
    let kicked = listed.kick.wait();
    tokio::pin!(kicked);

    let ended = loop {
        tokio::select! {
            read = host_rx.read(&mut buf) => match read {
                Ok(0) | Err(_) => break None,
                Ok(n) => {
                    if ws_tx.send(Message::Binary(buf[..n].to_vec())).await.is_err() {
                        return "Remote Desktop was closed".to_string();
                    }
                }
            },
            message = ws_rx.next() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    if host_tx.write_all(&bytes).await.is_err() {
                        break None;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return "Remote Desktop was closed".to_string(),
                Some(Ok(_)) => {}
            },
            reason = &mut kicked => break Some(reason),
            _ = check.tick() => {
                if let Some(why) = still_allowed(state, token, headers).await {
                    break Some(why);
                }
                if ws_tx.send(Message::Ping(Vec::new())).await.is_err() {
                    return "Remote Desktop was closed".to_string();
                }
            }
        }
    };
    match ended {
        None => {
            let _ = ws_tx.send(Message::Close(None)).await;
            "the connection to Windows ended".to_string()
        }
        Some(why) => {
            let frame = CloseFrame { code: CLOSE_ENDED, reason: why.clone().into() };
            let _ = ws_tx.send(Message::Close(Some(frame))).await;
            why.trim_end_matches('.').to_string()
        }
    }
}

/// Why the connection must end now, if it must.
async fn still_allowed(state: &AppState, token: &str, headers: &HeaderMap) -> Option<String> {
    match db::user_by_session(&state.pool, token).await {
        Ok(Some(user)) => allowed(&user, headers).err(),
        Ok(None) => Some("You were signed out of the portal.".to_string()),
        // A database hiccup is not a reason to drop someone's work.
        Err(_) => None,
    }
}

// ---------------------------------------------------------------------------
// Download
// ---------------------------------------------------------------------------

/// Where the app's program file is: `CLIENT_EXE` (the Access Portal app sets it
/// to the copy it ships with).
pub fn client_exe() -> Option<std::path::PathBuf> {
    let path = std::path::PathBuf::from(std::env::var_os("CLIENT_EXE")?);
    path.is_file().then_some(path)
}

/// The name the app is downloaded under. It carries the portal's address, which
/// the app reads back to fill in its sign-in form: Windows deletes the browser's
/// own note of where a file came from as soon as the file is opened. `:` can't be
/// in a file name, so a port follows `_`. Without HTTPS (which the app needs), or
/// with an address that doesn't fit, the name is plain.
fn download_name(headers: &HeaderMap) -> String {
    let host = ["x-forwarded-host", header::HOST.as_str()]
        .iter()
        .find_map(|name| headers.get(*name).and_then(|v| v.to_str().ok()).filter(|h| !h.is_empty()))
        .unwrap_or("");
    let (name, port) = host.split_once(':').map_or((host, None), |(n, p)| (n, Some(p)));
    let fits = behind_https(headers)
        && (1..=200).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        && port.is_none_or(|p| p.parse::<u16>().is_ok());
    match port {
        _ if !fits => "Access Portal.exe".into(),
        Some(port) => format!("Access Portal ({name}_{port}).exe"),
        None => format!("Access Portal ({name}).exe"),
    }
}

async fn download(headers: HeaderMap) -> Result<Response, AppError> {
    let Some(path) = client_exe() else {
        return Ok((StatusCode::NOT_FOUND, "The Windows app is not available on this portal.").into_response());
    };
    let file = tokio::fs::File::open(&path).await?;
    let len = file.metadata().await?.len();
    let response = Response::builder()
        .header(header::CONTENT_TYPE, "application/vnd.microsoft.portable-executable")
        .header(header::CONTENT_LENGTH, len)
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", download_name(&headers)))
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from_stream(tokio_util::io::ReaderStream::new(file)))
        .map_err(|e| anyhow::anyhow!("building download response: {e}"))?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_download_is_named_after_the_portal() {
        let name = |pairs: &[(&'static str, &str)]| {
            download_name(&pairs.iter().map(|(k, v)| (header::HeaderName::from_static(k), v.parse().unwrap())).collect())
        };
        let https = ("x-forwarded-proto", "https");
        assert_eq!(name(&[("host", "portal.example.com"), https]), "Access Portal (portal.example.com).exe");
        assert_eq!(name(&[("host", "192.168.1.5:8443"), https]), "Access Portal (192.168.1.5_8443).exe");
        assert_eq!(name(&[("host", "127.0.0.1:8088"), ("x-forwarded-host", "p.example.com"), https]), "Access Portal (p.example.com).exe");
        // The app only speaks HTTPS, so an HTTP address would not help it.
        assert_eq!(name(&[("host", "127.0.0.1:8088")]), "Access Portal.exe");
        // Nothing from the request can end the name early or leave the folder.
        for host in ["", "[::1]:8443", "a\"b.com", "a/../b", "a b", "p.example.com:99999", "p.example.com:80:80"] {
            assert_eq!(name(&[("host", host), https]), "Access Portal.exe", "{host}");
        }
    }
}
