//! "Sign in to Immich": the browser signs in (e.g. with Google) and comes
//! back through the `app.immich://` link, the same way Immich's phone app
//! does. Then the person ticks which of their albums to use.

use crate::config::{self, Account, Album};
use crate::engine::engine;
use immich_core::{AccountAlbum, ShareLink, SignIn};
use serde::Serialize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_opener::OpenerExt;

/// The sign-in waiting for the browser to come back.
#[derive(Default)]
pub struct PendingSignIn(Mutex<Option<std::sync::Arc<SignIn>>>);

/// Start signing in: opens the server's sign-in page in the browser.
#[tauri::command]
pub async fn sign_in(app: AppHandle, server: String) -> Result<(), String> {
    let server = immich_core::parse_server(&server).map_err(|e| e.to_string())?;
    let sign_in = SignIn::start(&server).await.map_err(|e| e.to_string())?;
    let url = sign_in.url.clone();
    *app.state::<PendingSignIn>().0.lock().unwrap() = Some(std::sync::Arc::new(sign_in));
    app.opener().open_url(url, None::<&str>).map_err(|e| format!("couldn't open the browser: {e}"))
}

/// Open Immich's albums page in the browser: the signed-in account's server,
/// or else the first album's, at the address the photos currently come from.
#[tauri::command]
pub fn open_immich(app: AppHandle) -> Result<(), String> {
    let eng = engine(&app);
    let cfg = eng.config();
    let server = cfg
        .accounts
        .first()
        .map(|a| a.server.clone())
        .or_else(|| cfg.albums.iter().find_map(|a| ShareLink::parse(&a.url).ok()).map(|l| l.server))
        .ok_or("Sign in to Immich or add an album first.")?;
    let server = eng.best_server(&cfg, &server);
    app.opener().open_url(format!("{server}/albums"), None::<&str>).map_err(|e| format!("couldn't open the browser: {e}"))
}

/// The browser came back (`app.immich:///oauth-callback?...`).
pub fn handle_link(app: &AppHandle, url: &str) {
    let pending = app.state::<PendingSignIn>().0.lock().unwrap().clone();
    let Some(sign_in) = pending.filter(|s| s.is_callback(url)) else { return };
    *app.state::<PendingSignIn>().0.lock().unwrap() = None;
    crate::show_settings(app);
    let (app, url) = (app.clone(), url.to_string());
    FINISHING.fetch_add(1, Ordering::SeqCst);
    tauri::async_runtime::spawn(async move {
        let _done = Finishing;
        match sign_in.finish(&url, &key_name()).await {
            Ok(a) => {
                let account = Account { server: a.server, email: a.email, user_id: a.user_id, api_key: a.api_key };
                let eng = engine(&app);
                let mut cfg = eng.config();
                cfg.accounts.retain(|x| x.server != account.server);
                cfg.accounts.push(account.clone());
                let _ = config::save_config(&app, &cfg);
                *eng.config.lock().unwrap() = cfg;
                crate::diag::log(&app, &format!("signed in as {} on {}", account.email, account.server));
                let _ = app.emit("signed-in", account.email);
            }
            Err(e) => {
                let _ = app.emit("sign-in-failed", e.to_string());
            }
        }
    });
}

/// Sign-ins being finished right now (Quit waits for them).
static FINISHING: AtomicUsize = AtomicUsize::new(0);
struct Finishing;
impl Drop for Finishing {
    fn drop(&mut self) {
        FINISHING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Wait until no sign-in is being finished.
pub async fn wait_finished() {
    while FINISHING.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// What the key is called in Immich's API keys list.
fn key_name() -> String {
    let computer = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| if cfg!(target_os = "macos") { "Mac".into() } else { "this computer".into() });
    format!("Cody’s Wallpapers on {computer}")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumChoice {
    #[serde(flatten)]
    album: AccountAlbum,
    /// What goes in the album list when it's ticked.
    url: String,
}

/// The signed-in account's albums (owned and shared with it).
#[tauri::command]
pub async fn account_albums(app: AppHandle) -> Result<Vec<AlbumChoice>, String> {
    let account = engine(&app).config().accounts.first().cloned().ok_or("Not signed in.")?;
    // Same addresses as the photos themselves: main, then the backup.
    let cfg = engine(&app).config();
    let mut servers = vec![account.server.clone()];
    servers.extend(cfg.backup_servers());
    let mut errors = Vec::new();
    for server in servers {
        match immich_core::list_albums(&server, &account.api_key, &account.user_id).await {
            Ok(list) => {
                return Ok(list
                    .into_iter()
                    .map(|album| AlbumChoice { url: ShareLink::account_album_url(&account.server, &album.id), album })
                    .collect())
            }
            Err(immich_core::Error::SignedOut) => {
                return Err("The app's access to your Immich account was removed. Sign out and sign in again.".into())
            }
            Err(e) => errors.push(e.to_string()),
        }
    }
    Err(errors.join(" · "))
}

/// Forget the account and the albums picked from it. (The key stays listed
/// in Immich until it's deleted there: Account settings → API keys.)
#[tauri::command]
pub fn sign_out(app: AppHandle) -> Result<(), String> {
    let eng = engine(&app);
    let mut cfg = eng.config();
    let servers: Vec<String> = cfg.accounts.drain(..).map(|a| a.server).collect();
    cfg.albums.retain(|a: &Album| {
        ShareLink::parse(&a.url).map_or(true, |l| !(l.is_account_album() && servers.contains(&l.server)))
    });
    config::save_config(&app, &cfg).map_err(|e| e.to_string())?;
    *eng.config.lock().unwrap() = cfg;
    eng.invalidate_cache();
    eng.settings_changed(&app);
    Ok(())
}
