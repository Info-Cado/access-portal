//! Access Portal Client: signs in to an Access Portal, lists the user's apps
//! and opens them in Windows' own Remote Desktop (see `remote.rs`).
//!
//! Closing the window while Remote Desktop windows are open only hides it: the
//! connections run through this app, so it stays until the last one closes.

mod portal;
mod remote;
#[cfg(windows)]
mod win;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};

use portal::Portal;

#[derive(Default)]
struct App {
    portal: Mutex<Option<Portal>>,
    /// Remote Desktop windows open right now.
    open: Arc<AtomicUsize>,
}

/// What the app remembers between runs (no passwords, no sign-in tokens).
#[derive(Default, Serialize, Deserialize)]
struct Settings {
    #[serde(default)]
    address: String,
    #[serde(default)]
    username: String,
    /// Trusted certificate (SHA-256, hex) per local portal address.
    #[serde(default)]
    pins: HashMap<String, String>,
}

fn settings_file() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Access Portal Client").join("settings.json")
}

fn load_settings() -> Settings {
    std::fs::read_to_string(settings_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_settings(settings: &Settings) {
    let file = settings_file();
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(file, text);
    }
}

/// The remembered address (or the portal this file was downloaded from) and
/// username, for the sign-in form.
#[tauri::command]
fn start() -> Value {
    let settings = load_settings();
    #[cfg(windows)]
    let downloaded_from = win::downloaded_from;
    #[cfg(not(windows))]
    let downloaded_from = || None::<String>;
    let address = Some(settings.address.clone()).filter(|a| !a.is_empty()).or_else(downloaded_from).unwrap_or_default();
    json!({ "address": address, "username": settings.username })
}

#[derive(Deserialize)]
struct SignIn {
    address: String,
    username: String,
    password: String,
    code: Option<String>,
}

#[derive(Deserialize)]
struct LoginAnswer {
    token: Option<String>,
    #[serde(default)]
    code: bool,
}

/// Sign in. Answers `{code: true}` when the two-step code is needed, else the
/// app list (as `apps`).
#[tauri::command]
async fn sign_in(state: State<'_, App>, form: SignIn) -> Result<Value, String> {
    let (_, host) = portal::normalize(&form.address)?;
    let mut settings = load_settings();
    let pin = settings.pins.get(&host).and_then(|h| hex::decode(h).ok()).and_then(|b| b.try_into().ok());
    let mut portal = Portal::new(&form.address, pin)?;
    let username = form.username.trim().to_string();
    if username.is_empty() || form.password.is_empty() {
        return Err("Enter your username and password.".into());
    }
    let body = json!({ "username": username, "password": form.password, "code": form.code });
    let answer: LoginAnswer = portal.post("/client/login", Some(body)).await?;
    if answer.code {
        return Ok(json!({ "code": true }));
    }
    portal.token = Some(answer.token.ok_or("The portal did not sign you in.")?);

    settings.address = form.address.trim().to_string();
    settings.username = username;
    if let Some(seen) = *portal.seen.lock().unwrap() {
        settings.pins.insert(host, hex::encode(seen));
    }
    save_settings(&settings);

    let apps: Value = portal.get("/client/apps").await?;
    *state.portal.lock().unwrap() = Some(portal);
    Ok(json!({ "apps": apps }))
}

fn signed_in(state: &State<'_, App>) -> Result<Portal, String> {
    state.portal.lock().unwrap().clone().ok_or_else(|| "Sign in again.".to_string())
}

#[tauri::command]
async fn apps(state: State<'_, App>) -> Result<Value, String> {
    signed_in(&state)?.get("/client/apps").await
}

/// Open app `key` in Remote Desktop. Returns once Remote Desktop has started.
#[tauri::command]
async fn open_app(app: AppHandle, state: State<'_, App>, key: String) -> Result<(), String> {
    let portal = signed_in(&state)?;
    let open = state.open.clone();
    open.fetch_add(1, Ordering::SeqCst);
    let handle = app.clone();
    let counter = open.clone();
    let result = remote::open(portal, key.clone(), move |why| {
        let left = counter.fetch_sub(1, Ordering::SeqCst) - 1;
        let _ = handle.emit("closed", json!({ "key": key, "why": why }));
        if let Some(why) = why {
            #[cfg(windows)]
            std::thread::spawn(move || win::message(&why));
            #[cfg(not(windows))]
            let _ = why;
        }
        // The window was closed while Remote Desktop ran: nothing left to do.
        let hidden = handle.get_webview_window("main").map(|w| !w.is_visible().unwrap_or(true)).unwrap_or(true);
        if left == 0 && hidden {
            // Leave time for a message to be read.
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(500));
                handle.exit(0);
            });
        }
    })
    .await;
    if result.is_err() {
        open.fetch_sub(1, Ordering::SeqCst);
    }
    result
}

#[tauri::command]
async fn sign_out(state: State<'_, App>) -> Result<(), String> {
    let portal = state.portal.lock().unwrap().take();
    if let Some(portal) = portal {
        let _: Result<Value, String> = portal.post("/client/logout", None).await;
    }
    Ok(())
}

pub fn run() {
    #[cfg(windows)]
    win::forget_leftovers();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .manage(App::default())
        .invoke_handler(tauri::generate_handler![start, sign_in, apps, open_app, sign_out])
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let open = window.state::<App>().open.load(Ordering::SeqCst);
                if open > 0 {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Access Portal Client");
}
