//! Opening an app in Windows' Remote Desktop (mstsc).
//!
//! 1. The portal gives the Windows sign-in and the host certificate's
//!    fingerprint for the app.
//! 2. The app listens on a private address of this PC (127.77.x.y, a free
//!    port), and saves the sign-in and the fingerprint for that address only.
//! 3. Remote Desktop is started on that address. Each connection it makes is
//!    carried to the portal over a WebSocket, and from there to the host.
//! 4. When Remote Desktop closes, the saved sign-in and fingerprint are removed.
//!
//! If the portal ends the connection on purpose (an administrator, a block,
//! access hours, a sign-out), Remote Desktop is closed too, so it does not keep
//! reconnecting, and the reason is shown.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;

use crate::portal::Portal;

/// The portal's close code for "ended on purpose" (see the portal's client.rs).
const CLOSE_ENDED: u16 = 4001;

#[derive(Deserialize)]
#[cfg_attr(not(windows), allow(dead_code))]
struct OpenInfo {
    username: String,
    password: String,
    /// SHA-256 of the host's certificate, hex.
    cert: String,
    /// Its SHA-1 (portals before 0.2.24 don't send it).
    #[serde(default)]
    cert_sha1: String,
}

/// Why a connection was ended by the portal, shared by the connections of one
/// Remote Desktop window.
type Ended = Arc<Mutex<Option<String>>>;

/// Start Remote Desktop on app `key`. Returns once Remote Desktop is running;
/// `done` is called when it has closed (with the portal's reason, if any).
pub async fn open(portal: Portal, key: String, done: impl FnOnce(Option<String>) + Send + 'static) -> Result<(), String> {
    let info: OpenInfo = portal.post(&format!("/client/open/{key}"), None).await?;
    let (listener, address, port) = listen().await?;
    if let Err(e) = prepare(&address, &info) {
        forget(&address);
        return Err(e);
    }
    let mut mstsc = match start_mstsc(&address, port) {
        Ok(child) => child,
        Err(e) => {
            forget(&address);
            return Err(e);
        }
    };

    let ended: Ended = Arc::default();
    let url = portal.tunnel_url(&key);
    tokio::spawn(async move {
        let (stop_tx, mut stop_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((tcp, _)) = accepted else { continue };
                    let (portal, url, ended, stop) = (portal.clone(), url.clone(), ended.clone(), stop_tx.clone());
                    tokio::spawn(async move {
                        if let Some(why) = carry(tcp, &portal, &url).await {
                            *ended.lock().unwrap() = Some(why);
                            let _ = stop.send(());
                        }
                    });
                }
                _ = stop_rx.recv() => {
                    let _ = mstsc.kill().await;
                    break;
                }
                _ = mstsc.wait() => break,
            }
        }
        forget(&address);
        let why = ended.lock().unwrap().take();
        done(why);
    });
    Ok(())
}

/// A listening socket on a private address of this PC that no other
/// connection of this app is using.
async fn listen() -> Result<(TcpListener, String, u16), String> {
    use rand::Rng as _;
    for _ in 0..20 {
        let (c, d) = {
            let mut rng = rand::thread_rng();
            (rng.gen_range(0..=255), rng.gen_range(1..=254))
        };
        let ip = Ipv4Addr::new(127, 77, c, d);
        if let Ok(listener) = TcpListener::bind((ip, 0)).await {
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            return Ok((listener, ip.to_string(), port));
        }
    }
    Err("Could not open a private address on this PC.".into())
}

#[cfg(windows)]
fn prepare(address: &str, info: &OpenInfo) -> Result<(), String> {
    let decode = |text: &str, len: usize| hex::decode(text).ok().filter(|b| b.len() == len);
    let sha256 = decode(&info.cert, 32).ok_or("The portal sent a bad certificate fingerprint.")?;
    let sha1 = decode(&info.cert_sha1, 20);
    // Windows would take over the session Remote Desktop was started from.
    if sha1.as_deref().is_some_and(crate::win::is_this_pc) {
        return Err("This app runs on this PC. Open it in the browser here.".into());
    }
    crate::win::save_credential(address, &info.username, &info.password)?;
    crate::win::trust_certificate(address, &sha256, sha1.as_deref())
}

#[cfg(not(windows))]
fn prepare(_: &str, _: &OpenInfo) -> Result<(), String> {
    Err("Remote Desktop needs Windows.".into())
}

#[cfg(windows)]
fn forget(address: &str) {
    crate::win::forget(address);
}

#[cfg(not(windows))]
fn forget(_: &str) {}

fn start_mstsc(address: &str, port: u16) -> Result<tokio::process::Child, String> {
    let system = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    tokio::process::Command::new(system.join("System32").join("mstsc.exe"))
        .arg(format!("/v:{address}:{port}"))
        .kill_on_drop(false)
        .spawn()
        .map_err(|e| format!("Could not start Remote Desktop: {e}"))
}

/// Carry one Remote Desktop connection to the portal and back. Returns the
/// portal's reason when it ended the connection on purpose.
async fn carry(mut tcp: TcpStream, portal: &Portal, url: &str) -> Option<String> {
    let _ = tcp.set_nodelay(true);
    let mut request = match url.into_client_request() {
        Ok(r) => r,
        Err(_) => return Some("The portal's address is not valid.".into()),
    };
    if let Some(token) = &portal.token {
        if let Ok(value) = format!("Bearer {token}").parse() {
            request.headers_mut().insert("Authorization", value);
        }
    }
    let connector = tokio_tungstenite::Connector::Rustls(portal.tls.clone());
    let ws = match tokio_tungstenite::connect_async_tls_with_config(request, None, true, Some(connector)).await {
        Ok((ws, _)) => ws,
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            let body = response.body().as_deref().map(String::from_utf8_lossy).unwrap_or_default().to_string();
            let message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string))
                .unwrap_or_else(|| format!("The portal refused the connection ({}).", response.status()));
            let _ = tcp.shutdown().await;
            return Some(if response.status() == 401 { "Your sign-in has ended. Sign in again in Access Portal.".into() } else { message });
        }
        Err(_) => {
            // A network hiccup: let Remote Desktop try again by itself.
            let _ = tcp.shutdown().await;
            return None;
        }
    };
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (mut tcp_rx, mut tcp_tx) = tcp.into_split();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        tokio::select! {
            read = tcp_rx.read(&mut buf) => match read {
                Ok(0) | Err(_) => {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    return None;
                }
                Ok(n) => {
                    if ws_tx.send(Message::Binary(buf[..n].to_vec())).await.is_err() {
                        return None;
                    }
                }
            },
            message = ws_rx.next() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    if tcp_tx.write_all(&bytes).await.is_err() {
                        return None;
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    let _ = tcp_tx.shutdown().await;
                    return frame.filter(|f| f.code == CloseCode::from(CLOSE_ENDED)).map(|f| f.reason.to_string());
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => {
                    let _ = tcp_tx.shutdown().await;
                    return None;
                }
            },
        }
    }
}
