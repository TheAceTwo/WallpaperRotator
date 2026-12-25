//! Fetch → pick → download → apply, plus the background schedule.

use crate::config::{self, Config, State};
use crate::schedule::{self, QueuedPhoto, QUEUE_LEN};
use immich_core::{Asset, ImmichClient, ShareLink};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;

/// How long a fetched album listing is reused before asking the server again.
const LIST_CACHE: Duration = Duration::from_secs(3 * 60 * 60);

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// Unix seconds of the last successful change.
    pub last_changed: Option<u64>,
    pub last_error: Option<String>,
    pub photo_count: Option<usize>,
    pub lock_screen_note: Option<String>,
    /// Why the smooth fade wasn't used last time (Windows refused the slideshow).
    pub transition_note: Option<String>,
}

struct ListCache {
    fetched: Instant,
    assets: Vec<Asset>,
}

/// Photos from all active albums, and which album each came from (needed
/// to download it: each album link has its own share key).
pub struct Pool {
    pub assets: Vec<Asset>,
    album_of: HashMap<String, String>,
}

impl Pool {
    fn album_for(&self, asset_id: &str) -> Option<&str> {
        self.album_of.get(asset_id).map(String::as_str)
    }

    fn image_count(&self) -> usize {
        self.assets.iter().filter(|a| a.is_image).count()
    }
}

pub struct Engine {
    pub config: Mutex<Config>,
    state: Mutex<State>,
    status: Mutex<Status>,
    /// Album listings by album link.
    cache: Mutex<HashMap<String, ListCache>>,
    /// The server address (main or backup) that worked most recently; tried first.
    last_good_server: Mutex<Option<String>>,
    /// Serialises rotations so the timer and "Next" can't overlap.
    busy: tokio::sync::Mutex<()>,
    /// How the photos for the current change were obtained (for the log).
    fetch_note: Mutex<String>,
    /// Only one cache refill at a time.
    refilling: tokio::sync::Mutex<()>,
    /// Held while the lock screen is being updated (after a change, in the
    /// background), so its picture isn't tidied away underneath it.
    lock_screen_busy: tokio::sync::Mutex<()>,
    /// Wakes the scheduler (settings changed / resumed).
    pub wake: Notify,
    /// With `wake`: change the photo now (settings changed what's shown).
    pub change_now: std::sync::atomic::AtomicBool,
    /// Pictures the live wallpaper shows (main monitor, other monitors), so
    /// Windows can be handed them when it stops.
    live_files: Mutex<Option<(PathBuf, PathBuf)>>,
}

impl Engine {
    pub fn new(app: &AppHandle) -> Self {
        Self {
            config: Mutex::new(config::load_config(app)),
            state: Mutex::new(config::load_state(app)),
            status: Mutex::new(Status::default()),
            cache: Mutex::new(HashMap::new()),
            last_good_server: Mutex::new(None),
            busy: tokio::sync::Mutex::new(()),
            refilling: tokio::sync::Mutex::new(()),
            lock_screen_busy: tokio::sync::Mutex::new(()),
            fetch_note: Mutex::new(String::new()),
            wake: Notify::new(),
            change_now: std::sync::atomic::AtomicBool::new(false),
            live_files: Mutex::new(None),
        }
    }

    pub fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn invalidate_cache(&self) {
        self.cache.lock().unwrap().clear();
    }

    /// Clients for one album: its own address and, if enabled, the backup
    /// address (same `/s/...` path, different server). Whichever worked last
    /// goes first, so an address that's unreachable on this network doesn't
    /// make every change wait for it to time out.
    fn links(&self, cfg: &Config, album_url: &str) -> Result<Vec<(String, ImmichClient)>, String> {
        let link = ShareLink::parse(album_url).map_err(|e| e.to_string())?;
        let last_good = self.last_good_server.lock().unwrap().clone();
        // Account albums use the account's key on every address.
        let key = cfg.api_key_for(&link);
        schedule::link_order(&link.server, &cfg.backup_servers(), last_good.as_deref(), cfg.backup_only())
            .into_iter()
            .map(|server| {
                let client =
                    ImmichClient::new(link.with_server(&server)).map_err(|e| e.to_string())?.with_api_key(key.clone());
                Ok((server, client))
            })
            .collect()
    }

    /// The address to try first for `main`: itself, or the backup address if
    /// that's what worked last (or is always used).
    pub fn best_server(&self, cfg: &Config, main: &str) -> String {
        let last_good = self.last_good_server.lock().unwrap().clone();
        schedule::link_order(main, &cfg.backup_servers(), last_good.as_deref(), cfg.backup_only())
            .into_iter()
            .next()
            .unwrap_or_else(|| main.to_string())
    }

    /// Combine per-address errors into one readable message.
    fn link_errors(cfg: &Config, errors: Vec<(String, String)>) -> String {
        let backups = cfg.backup_servers();
        if errors.len() == 1 {
            let (server, e) = errors.into_iter().next().unwrap_or_default();
            return if cfg.backup_only() && backups.contains(&server) { format!("Backup address (always on): {e}") } else { e };
        }
        errors
            .into_iter()
            .map(|(server, e)| {
                let which = if backups.contains(&server) { format!("Backup address {server}") } else { "Main address".into() };
                format!("{which}: {e}")
            })
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// One album's listing (cached), trying each address in turn.
    async fn album_assets(&self, cfg: &Config, album_url: &str) -> Result<Vec<Asset>, String> {
        if let Some(c) = self.cache.lock().unwrap().get(album_url) {
            if c.fetched.elapsed() < LIST_CACHE {
                return Ok(c.assets.clone());
            }
        }
        let mut errors = Vec::new();
        for (server, client) in self.links(cfg, album_url)? {
            match client.list_assets().await {
                Ok(assets) => {
                    *self.last_good_server.lock().unwrap() = Some(server);
                    self.cache
                        .lock()
                        .unwrap()
                        .insert(album_url.to_string(), ListCache { fetched: Instant::now(), assets: assets.clone() });
                    return Ok(assets);
                }
                Err(e) => errors.push((server, e.to_string())),
            }
        }
        Err(Self::link_errors(cfg, errors))
    }

    /// Photos from every active album, pooled so every photo is equally
    /// likely (a bigger album shows up more often). An album that can't be
    /// reached is skipped as long as another one works.
    async fn assets(&self, cfg: &Config) -> Result<Pool, String> {
        let urls = cfg.active_album_urls();
        if urls.is_empty() {
            return Err("Add an Immich album in Settings first.".into());
        }
        let mut pool = Pool { assets: Vec::new(), album_of: HashMap::new() };
        let mut errors = Vec::new();
        for url in &urls {
            match self.album_assets(cfg, url).await {
                Ok(list) => {
                    for a in list {
                        // A photo in two albums counts once.
                        if pool.album_of.insert(a.id.clone(), url.clone()).is_none() {
                            pool.assets.push(a);
                        }
                    }
                }
                Err(e) => errors.push(format!("{}: {e}", album_label(cfg, url))),
            }
        }
        if pool.assets.is_empty() {
            return Err(if errors.is_empty() { "The albums have no photos.".into() } else { errors.join(" · ") });
        }
        Ok(pool)
    }

    /// Download a photo from `album_url`, trying each address in turn.
    async fn download(
        &self,
        cfg: &Config,
        album_url: &str,
        asset: &Asset,
        dir: &Path,
        prefix: &str,
        stamp: u64,
    ) -> Result<PathBuf, String> {
        let mut errors = Vec::new();
        for (server, client) in self.links(cfg, album_url)? {
            match download_to(&client, asset, cfg.prefer_original, dir, prefix, stamp).await {
                Ok(path) => {
                    *self.last_good_server.lock().unwrap() = Some(server);
                    return Ok(path);
                }
                Err(e) => errors.push((server, e)),
            }
        }
        Err(Self::link_errors(cfg, errors))
    }

    /// Change the wallpaper now. Records the outcome in `status`.
    /// `hurry`: someone is waiting for it (pressed Next), so prepare the
    /// photo at normal priority instead of the gentle background priority.
    /// Wait for a wallpaper change (and its lock screen update) under way.
    pub async fn wait_idle(&self) {
        drop(self.busy.lock().await);
        drop(self.lock_screen_busy.lock().await);
    }

    pub async fn rotate(&self, app: &AppHandle, hurry: bool) -> Result<(), String> {
        let result = {
            let _guard = self.busy.lock().await;
            self.rotate_inner(app, hurry).await
        };
        {
            let mut st = self.status.lock().unwrap();
            match &result {
                Ok(()) => {
                    st.last_changed = Some(now_secs());
                    st.last_error = None;
                }
                Err(e) => st.last_error = Some(e.clone()),
            }
        }
        if result.is_ok() {
            let state = {
                let mut st = self.state.lock().unwrap();
                st.last_changed = Some(now_secs());
                st.clone()
            };
            let _ = config::save_state(app, &state);
        }
        let _ = app.emit("status", self.status());
        // Top the cache back up in the background (needs network; may fail).
        let app2 = app.clone();
        tauri::async_runtime::spawn(async move { engine(&app2).refill_queue(&app2).await });
        result
    }

    async fn rotate_inner(&self, app: &AppHandle, hurry: bool) -> Result<(), String> {
        let cfg = self.config();
        if !cfg.has_albums() {
            return Err("Add an Immich album in Settings first.".into());
        }
        let dir = config::wallpaper_dir(app);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let stamp = now_millis();
        let fetch_started = Instant::now();

        let want_lock = cfg.set_lock_screen && wallsetter::SUPPORTS_SEPARATE_LOCK_SCREEN;
        let extras = if cfg_per_vd(&cfg) && cfg!(windows) {
            let count = tauri::async_runtime::spawn_blocking(wallsetter::system::virtual_desktop_count)
                .await
                .ok()
                .flatten();
            schedule::extra_desktop_photos(true, count, false)
        } else {
            schedule::extra_desktop_photos(cfg_per_vd(&cfg), None, cfg!(target_os = "macos"))
        };
        let separate_lock = want_lock && cfg.separate_lock_image;
        let need = 1 + extras + usize::from(separate_lock);
        // File-name prefix for the i-th photo of this change.
        let prefix = |i: usize| -> String {
            if i == 0 {
                "desktop-orig".into()
            } else if i <= extras {
                format!("vd{i}-orig")
            } else {
                "lock-orig".into()
            }
        };

        // 1. Use photos downloaded ahead of time (instant, works offline).
        let queued = {
            let mut st = self.state.lock().unwrap();
            self.prune_locked(&mut st, &cfg);
            schedule::take(&mut st.queue, need)
        };
        let mut originals: Vec<(String, PathBuf)> = Vec::new();
        for (i, q) in queued.into_iter().enumerate() {
            // Move it out of the cache folder so normal cleanup manages it.
            let ext = q.path.extension().and_then(|e| e.to_str()).unwrap_or("jpg").to_string();
            let dest = dir.join(format!("{}-{stamp}.{ext}", prefix(i)));
            if std::fs::rename(&q.path, &dest).is_ok() {
                originals.push((q.asset_id, dest));
            }
        }

        // 2. Download whatever is still missing.
        if originals.len() < need {
            let pool = self.assets(&cfg).await?;
            self.status.lock().unwrap().photo_count = Some(pool.image_count());
            while originals.len() < need {
                let asset = {
                    let mut st = self.state.lock().unwrap();
                    immich_core::pick(&pool.assets, cfg.orientation, &mut st.history, &mut rand::thread_rng()).cloned()
                }
                .ok_or("The albums have no photos.")?;
                let album = pool.album_for(&asset.id).unwrap_or_default().to_string();
                let path = self.download(&cfg, &album, &asset, &dir, &prefix(originals.len()), stamp).await?;
                originals.push((asset.id, path));
            }
        }

        *self.fetch_note.lock().unwrap() = format!("photos={need} fetch={}ms", fetch_started.elapsed().as_millis());
        let desktop_orig = originals[0].1.clone();
        let extra_origs: Vec<PathBuf> = originals.iter().skip(1).take(extras).map(|(_, p)| p.clone()).collect();
        let lock_orig = if !want_lock {
            None
        } else if let Some((id, p)) = originals.get(1 + extras).filter(|_| separate_lock) {
            // Separate lock photo, unless it happens to be the same one.
            Some(if *id == originals[0].0 { desktop_orig.clone() } else { p.clone() })
        } else {
            Some(desktop_orig.clone())
        };
        {
            let mut st = self.state.lock().unwrap();
            st.current_desktop_original = Some(desktop_orig.clone());
            st.current_lock_original = lock_orig.clone();
            st.current_extra_originals = extra_origs.clone();
        }
        self.apply_originals(app, &cfg, &dir, desktop_orig, extra_origs, lock_orig, stamp, hurry).await
    }

    /// Drop cached photos that don't match the current settings.
    fn prune_locked(&self, st: &mut State, cfg: &Config) {
        for p in schedule::prune_queue(&mut st.queue, &cfg.active_album_urls(), cfg.orientation, Path::exists) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Stop the live wallpaper (turned off, or quitting) and give Windows the
    /// same pictures, so the desktop doesn't jump back to an old photo.
    /// Blocking: call off the async runtime when it matters.
    pub fn leave_live(&self) {
        #[cfg(windows)]
        if wallsetter::live::is_running() {
            let files = self.live_files.lock().unwrap().take();
            if let Some((main, other)) = files.filter(|(m, o)| m.exists() && o.exists()) {
                // Set first: Explorer redraws behind our window, then ours goes.
                let _ = if main == other { wallsetter::set_desktop(&main) } else { wallsetter::set_desktop_split(&main, &other) };
            }
        }
        // Also forgets an earlier refusal, so turning it back on tries again.
        #[cfg(windows)]
        wallsetter::live::stop();
    }

    /// After settings change: drop stale cached photos and download fresh ones.
    pub fn settings_changed(&self, app: &AppHandle) {
        let cfg = self.config();
        let state = {
            let mut st = self.state.lock().unwrap();
            self.prune_locked(&mut st, &cfg);
            st.clone()
        };
        let _ = config::save_state(app, &state);
        let app2 = app.clone();
        tauri::async_runtime::spawn(async move { engine(&app2).refill_queue(&app2).await });
    }

    /// Download photos until QUEUE_LEN are waiting. Quietly stops on errors
    /// (e.g. offline); the next change tries again.
    pub async fn refill_queue(&self, app: &AppHandle) {
        let Ok(_guard) = self.refilling.try_lock() else { return };
        let cfg = self.config();
        if !cfg.has_albums() {
            return;
        }
        let qdir = config::wallpaper_dir(app).join("queue");
        if std::fs::create_dir_all(&qdir).is_err() {
            return;
        }
        loop {
            let missing = {
                let mut st = self.state.lock().unwrap();
                self.prune_locked(&mut st, &cfg);
                QUEUE_LEN.saturating_sub(st.queue.len())
            };
            if missing == 0 {
                break;
            }
            let Ok(pool) = self.assets(&cfg).await else { break };
            let asset = {
                let mut st = self.state.lock().unwrap();
                immich_core::pick(&pool.assets, cfg.orientation, &mut st.history, &mut rand::thread_rng()).cloned()
            };
            let Some(asset) = asset else { break };
            let album = pool.album_for(&asset.id).unwrap_or_default().to_string();
            let Ok(path) = self.download(&cfg, &album, &asset, &qdir, "q", now_millis()).await else {
                break;
            };
            let state = {
                let mut st = self.state.lock().unwrap();
                st.queue.push(QueuedPhoto {
                    asset_id: asset.id,
                    path,
                    share_url: album,
                    orientation: cfg.orientation,
                });
                st.clone()
            };
            let _ = config::save_state(app, &state);
        }
        // Remove stray files no longer referenced (e.g. after a crash).
        let keep: Vec<PathBuf> = self.state.lock().unwrap().queue.iter().map(|q| q.path.clone()).collect();
        if let Ok(entries) = std::fs::read_dir(&qdir) {
            for e in entries.flatten() {
                if !keep.contains(&e.path()) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    /// Re-apply the current photos with the current dim setting (no download).
    pub async fn reapply(&self, app: &AppHandle) -> Result<(), String> {
        let _guard = self.busy.lock().await;
        let cfg = self.config();
        let (desktop_orig, lock_orig, extra_origs) = {
            let st = self.state.lock().unwrap();
            let extras: Vec<PathBuf> = st.current_extra_originals.iter().filter(|p| p.exists()).cloned().collect();
            (st.current_desktop_original.clone(), st.current_lock_original.clone(), extras)
        };
        let extra_origs = if cfg_per_vd(&self.config()) { extra_origs } else { Vec::new() };
        let desktop_orig = desktop_orig
            .filter(|p| p.exists())
            .ok_or("No wallpaper has been set yet. It will be dimmed when the next photo is applied.")?;
        let want_lock = cfg.set_lock_screen && wallsetter::SUPPORTS_SEPARATE_LOCK_SCREEN;
        let lock_orig = lock_orig.filter(|p| want_lock && p.exists());
        let dir = config::wallpaper_dir(app);
        let result = self.apply_originals(app, &cfg, &dir, desktop_orig, extra_origs, lock_orig, now_millis(), true).await;
        if let Err(e) = &result {
            self.status.lock().unwrap().last_error = Some(e.clone());
        }
        let _ = app.emit("status", self.status());
        result
    }

    /// Dim (if enabled) and apply the given original files, then tidy up.
    async fn apply_originals(
        &self,
        app: &AppHandle,
        cfg: &Config,
        dir: &Path,
        desktop_orig: PathBuf,
        extra_origs: Vec<PathBuf>,
        lock_orig: Option<PathBuf>,
        stamp: u64,
        hurry: bool,
    ) -> Result<(), String> {
        let prepare_started = Instant::now();
        let fit = screen_fit(app);
        let main_fx = cfg.main_effects();
        let other_fx = cfg.other_effects();
        let lock_fx = cfg.lock_effects();

        // Other monitors only need their own file when their effects differ
        // and there actually is another monitor.
        let multi = monitor_count(app).await > 1;
        let own_other = multi && other_fx != main_fx;
        // Same photo and same effects as the desktop: the lock screen reuses its file.
        let own_lock = lock_orig.clone().filter(|l| !(*l == desktop_orig && lock_fx == main_fx));
        // Prepared side by side (each is a separate decode + resize).
        let (desktop_file, other_file, own_lock_file) = tokio::try_join!(
            processed(&desktop_orig, dir, "desktop", stamp, main_fx, fit, hurry),
            async {
                if own_other {
                    processed(&desktop_orig, dir, "other", stamp, other_fx, fit, hurry).await.map(Some)
                } else {
                    Ok(None)
                }
            },
            async {
                match &own_lock {
                    Some(l) => processed(l, dir, "lock", stamp, lock_fx, fit, hurry).await.map(Some),
                    None => Ok(None),
                }
            },
        )?;
        let other_file = other_file.unwrap_or_else(|| desktop_file.clone());
        let lock_file = lock_orig.as_ref().map(|_| own_lock_file.unwrap_or_else(|| desktop_file.clone()));

        // Pictures for virtual desktops / Spaces 2..N (same dim & blur as the main monitor).
        let mut extra_files = Vec::new();
        for (i, orig) in extra_origs.iter().enumerate() {
            extra_files.push(processed(orig, dir, &format!("vd{}", i + 1), stamp, main_fx, fit, hurry).await?);
        }

        let prepare_ms = prepare_started.elapsed().as_millis();
        let desktop_started = Instant::now();
        let mut method = "desktop off";

        let prev_desktop = self.state.lock().unwrap().current_desktop_file.clone().filter(|p| p.exists());
        if cfg.set_desktop {
            let mut done = false;
            let mut live_note = None;
            if live_on(cfg) {
                // Drawn by the app behind the icons: Explorer never redraws,
                // so no freeze, and it fades even with per-monitor effects.
                // No fade while a game is full screen (nobody would see it).
                let fade = cfg.smooth_transitions && !wallsetter::system::fullscreen_app_running();
                let (main, other) = (desktop_file.clone(), other_file.clone());
                let shown = tauri::async_runtime::spawn_blocking(move || show_live(&main, &other, fade))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r);
                match shown {
                    Ok(desktop) => {
                        done = true;
                        method = match (fade, desktop) {
                            (true, "24H2+ desktop") => "live fade, 24H2+ desktop",
                            (true, _) => "live fade, classic desktop",
                            (false, "24H2+ desktop") => "live, 24H2+ desktop",
                            (false, _) => "live, classic desktop",
                        };
                        *self.live_files.lock().unwrap() = Some((desktop_file.clone(), other_file.clone()));
                        self.status.lock().unwrap().transition_note = None;
                    }
                    Err(e) => {
                        *self.live_files.lock().unwrap() = None;
                        live_note = Some(format!(
                            "Live wallpaper isn't working on this PC ({e}), so Windows' normal wallpaper is used."
                        ));
                    }
                }
            }
            if cfg!(windows) && !done && !extra_files.is_empty() {
                // One photo per virtual desktop. If Windows refuses (older
                // version, or a big update changed the hidden API), fall back
                // to one photo everywhere without bothering the user.
                let all: Vec<PathBuf> = std::iter::once(desktop_file.clone()).chain(extra_files.iter().cloned()).collect();
                done = tauri::async_runtime::spawn_blocking(move || wallsetter::system::set_virtual_desktop_wallpapers(&all))
                    .await
                    .map(|r| r.is_ok())
                    .unwrap_or(false);
                if done {
                    method = "virtual desktops";
                }
            }
            if !done {
                let smooth = cfg.smooth_transitions && desktop_file == other_file;
                let refused = apply_desktop(app, desktop_file.clone(), other_file.clone(), prev_desktop.clone(), smooth).await?;
                method = match (&refused, smooth, desktop_file == other_file) {
                    (Some(_), _, _) => "plain (slideshow refused)",
                    (None, true, _) => "slideshow fade",
                    (None, false, true) => "plain",
                    (None, false, false) => "per-monitor (no fade)",
                };
                self.status.lock().unwrap().transition_note = live_note.or(refused.map(|why| {
                    format!("Smooth transitions aren't working on this PC, so pictures switch without a fade ({why}).")
                }));
            }
            let mut st = self.state.lock().unwrap();
            st.current_desktop_file = Some(desktop_file.clone());
            st.round_desktop_files = std::iter::once(desktop_file.clone()).chain(extra_files.iter().cloned()).collect();
            st.next_space_photo = 1;
        }
        let desktop_ms = desktop_started.elapsed().as_millis();
        let lock_ms = if lock_file.is_some() { "in background" } else { "off" };
        let fetch = std::mem::take(&mut *self.fetch_note.lock().unwrap());
        let fetch = if fetch.is_empty() { "re-apply".to_string() } else { fetch };
        let note = self.status.lock().unwrap().transition_note.clone().unwrap_or_default();
        crate::diag::log(
            app,
            &format!(
                "change: {fetch} prepare={prepare_ms}ms desktop={desktop_ms}ms [{method}] lock={lock_ms} monitors={} {note}",
                monitor_count(app).await
            ),
        );

        // Wait for an earlier lock-screen update to finish before tidying
        // up, so its picture isn't deleted while Windows reads it.
        drop(self.lock_screen_busy.lock().await);
        // Keep the previous picture too: Windows may still be fading from it.
        let mut keep = vec![Some(desktop_orig), lock_orig, Some(desktop_file), Some(other_file), lock_file.clone(), prev_desktop];
        keep.extend(extra_origs.into_iter().map(Some));
        keep.extend(extra_files.into_iter().map(Some));
        cleanup(dir, &keep);
        let state = self.state.lock().unwrap().clone();
        let _ = config::save_state(app, &state);

        // The lock screen isn't visible right now, so it's updated after the
        // desktop, without holding up the next change.
        if let Some(lock) = lock_file {
            let (app2, set_desktop, live, allow_policy) =
                (app.clone(), cfg.set_desktop, live_on(cfg), cfg.allow_policy_lock_screen);
            tauri::async_runtime::spawn(async move { engine(&app2).update_lock_screen(&app2, lock, set_desktop, live, allow_policy).await });
        }
        Ok(())
    }

    async fn update_lock_screen(&self, app: &AppHandle, lock: PathBuf, set_desktop: bool, live: bool, allow_policy: bool) {
        let _guard = self.lock_screen_busy.lock().await;
        let started = Instant::now();
        // Don't stack the lock-screen update on top of Windows redrawing the
        // desktop: each decodes an image, and together they make a longer
        // hitch. The live wallpaper is drawn by the app, so no wait then.
        if set_desktop && !live {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        let res = tauri::async_runtime::spawn_blocking(move || wallsetter::set_lock_screen(&lock, allow_policy))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
        self.status.lock().unwrap().lock_screen_note = match res {
            Ok(wallsetter::LockScreenMethod::Policy) => Some("Lock screen set via system policy (admin).".into()),
            Ok(_) => None,
            Err(e) => Some(format!("Lock screen not changed: {e}")),
        };
        crate::diag::log(app, &format!("lock screen: {}ms", started.elapsed().as_millis()));
        let _ = app.emit("status", self.status());
    }

    /// Background loop: optional change at startup, then every
    /// `interval_minutes` measured from the last change (kept across restarts).
    pub async fn run_scheduler(&self, app: AppHandle) {
        // Was the app just started because the computer started / user signed in?
        let session = wallsetter::system::session_start_time();
        let fresh_start = {
            let mut st = self.state.lock().unwrap();
            let fresh = schedule::is_new_session(st.last_session_start, session);
            st.last_session_start = session;
            fresh
        };
        let state = self.state.lock().unwrap().clone();
        let _ = config::save_state(&app, &state);

        let mut force = fresh_start && self.config().change_on_startup;
        // A change the user just asked for (settings saved) skips the game check.
        let mut user_asked = false;
        // Fill the cache even if nothing changes right now.
        self.settings_changed(&app);

        loop {
            let cfg = self.config();
            let ready = !cfg.paused && !!cfg.has_albums();
            let last = self.state.lock().unwrap().last_changed;
            if ready && (force || schedule::secs_until_due(last, cfg.interval_minutes, now_secs()) == 0) {
                if !user_asked {
                    self.wait_out_fullscreen().await;
                }
                let _ = self.rotate(&app, user_asked).await;
            }
            force = false;
            user_asked = false;
            let last = self.state.lock().unwrap().last_changed;
            // Retry after a minute if a change failed and none has succeeded yet.
            let wait = schedule::secs_until_due(last, cfg.interval_minutes, now_secs()).max(60);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(wait)), if ready => {}
                // Settings saved / resumed: re-check the timer, and change now
                // if the settings changed which photos are shown.
                _ = self.wake.notified() => {
                    force = self.change_now.swap(false, std::sync::atomic::Ordering::SeqCst);
                    user_asked = force;
                }
            }
        }
    }

    /// Hold off while a full-screen game/app is running (if enabled), so the
    /// wallpaper change can't cause a stutter mid-game.
    async fn wait_out_fullscreen(&self) {
        loop {
            if !self.config().pause_during_fullscreen {
                return;
            }
            let busy = tauri::async_runtime::spawn_blocking(wallsetter::system::fullscreen_app_running)
                .await
                .unwrap_or(false);
            if !busy {
                return;
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    }

    /// macOS only lets apps change the *current* Space. When you switch to a
    /// Space still showing an older picture, give it this round's photo: the
    /// main one, or (with "different photo on each Space") the next extra one.
    pub async fn run_space_watcher(&self, app: AppHandle) {
        if !cfg!(target_os = "macos") {
            return;
        }
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let cfg = self.config();
            if !cfg.set_desktop || cfg.paused {
                continue;
            }
            let round = self.state.lock().unwrap().round_desktop_files.clone();
            if round.is_empty() || !round.iter().all(|p| p.exists()) {
                continue;
            }
            let Ok(_guard) = self.busy.try_lock() else { continue };
            let showing = on_main_thread(&app, wallsetter::system::current_space_picture).await.flatten();
            if showing.as_ref().is_some_and(|s| round.contains(s)) {
                continue;
            }
            let pick = {
                let mut st = self.state.lock().unwrap();
                if cfg.per_virtual_desktop && round.len() > 1 {
                    let i = st.next_space_photo % round.len();
                    st.next_space_photo = i + 1;
                    round[i].clone()
                } else {
                    round[0].clone()
                }
            };
            let _ = on_main_thread(&app, move || wallsetter::set_desktop(&pick)).await;
        }
    }

    /// Watch for the screen being unlocked and change the wallpaper then.
    pub async fn run_unlock_watcher(&self, app: AppHandle) {
        const MIN_GAP_SECS: u64 = 60;
        let mut was_locked = false;
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let cfg = self.config();
            if !cfg.change_on_unlock || cfg.paused || !cfg.has_albums() {
                was_locked = false;
                continue;
            }
            let locked = tauri::async_runtime::spawn_blocking(wallsetter::system::is_screen_locked)
                .await
                .ok()
                .flatten();
            match locked {
                Some(true) => was_locked = true,
                Some(false) if was_locked => {
                    was_locked = false;
                    let last = self.state.lock().unwrap().last_changed.unwrap_or(0);
                    if now_secs().saturating_sub(last) >= MIN_GAP_SECS {
                        self.wait_out_fullscreen().await;
                        let _ = self.rotate(&app, false).await;
                    }
                }
                _ => {}
            }
        }
    }
}

async fn download_to(
    client: &ImmichClient,
    asset: &Asset,
    prefer_original: bool,
    dir: &Path,
    prefix: &str,
    stamp: u64,
) -> Result<PathBuf, String> {
    let img = client.download(asset, prefer_original).await.map_err(|e| e.to_string())?;
    // Unique name per change: Windows and macOS cache wallpapers by path.
    let path = dir.join(format!("{prefix}-{stamp}.{}", img.ext));
    std::fs::write(&path, &img.bytes).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Delete wallpapers other than the ones in use.
fn cleanup(dir: &Path, keep: &[Option<PathBuf>]) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if !keep.iter().flatten().any(|k| *k == p) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Set `main` on the main monitor and `others` on the rest.
#[cfg(target_os = "macos")]
async fn apply_desktop(
    app: &AppHandle,
    main: PathBuf,
    others: PathBuf,
    _prev: Option<PathBuf>,
    _smooth: bool,
) -> Result<Option<String>, String> {
    // AppKit needs the main thread.
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(wallsetter::set_desktop_split(&main, &others));
    })
    .map_err(|e| e.to_string())?;
    rx.await.map_err(|e| e.to_string())?.map(|()| None)
}

/// With `smooth` (Windows), go through Windows' slideshow so it crossfades
/// from `prev` instead of swapping abruptly.
#[cfg(not(target_os = "macos"))]
async fn apply_desktop(
    _app: &AppHandle,
    main: PathBuf,
    others: PathBuf,
    prev: Option<PathBuf>,
    smooth: bool,
) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if main == others && smooth {
            wallsetter::set_desktop_slideshow(prev.as_deref(), &main)
        } else if main == others {
            wallsetter::set_desktop(&main).map(|()| None)
        } else {
            wallsetter::set_desktop_split(&main, &others).map(|()| None)
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// An album's name for messages (its link if it has no name).
fn album_label(cfg: &Config, url: &str) -> String {
    cfg.albums
        .iter()
        .find(|a| a.url.trim() == url)
        .map(|a| a.name.trim())
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| url.to_string())
}

/// Is "different photo on each virtual desktop / Space" in effect? (The
/// live wallpaper shows one photo on every virtual desktop.)
fn cfg_per_vd(cfg: &Config) -> bool {
    cfg.per_virtual_desktop && !live_on(cfg) && (cfg!(windows) || cfg!(target_os = "macos"))
}

/// Is the live wallpaper (Windows) in charge of the desktop picture?
pub fn live_on(cfg: &Config) -> bool {
    cfg!(windows) && cfg.live_wallpaper && cfg.set_desktop
}

#[cfg(windows)]
fn show_live(main: &Path, other: &Path, fade: bool) -> Result<&'static str, String> {
    wallsetter::live::show(main, other, fade)
}

#[cfg(not(windows))]
fn show_live(_main: &Path, _other: &Path, _fade: bool) -> Result<&'static str, String> {
    Err("only available on Windows".into())
}

/// Run `f` on the main thread (AppKit requires it) and wait for the result.
async fn on_main_thread<T: Send + 'static>(app: &AppHandle, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(f());
    })
    .ok()?;
    rx.await.ok()
}

/// Number of monitors (AppKit needs the main thread on macOS).
pub async fn monitor_count(app: &AppHandle) -> usize {
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if app.run_on_main_thread(move || { let _ = tx.send(wallsetter::monitor_count()); }).is_err() {
            return 1;
        }
        rx.await.unwrap_or(1)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        wallsetter::monitor_count()
    }
}

/// Largest width and height across all monitors, in physical pixels.
/// Photos are shrunk to cover this so the OS has less to decode.
fn screen_fit(app: &AppHandle) -> Option<(u32, u32)> {
    let monitors = app.available_monitors().ok()?;
    let w = monitors.iter().map(|m| m.size().width).max()?;
    let h = monitors.iter().map(|m| m.size().height).max()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// Apply dim/blur to `orig` into `<prefix>-<stamp>.jpg` off the async runtime (CPU work).
async fn processed(
    orig: &Path,
    dir: &Path,
    prefix: &str,
    stamp: u64,
    fx: crate::effects::Effects,
    fit: Option<(u32, u32)>,
    hurry: bool,
) -> Result<PathBuf, String> {
    let (orig, dst) = (orig.to_path_buf(), dir.join(format!("{prefix}-{stamp}.jpg")));
    // Low priority (must never take CPU from games or the desktop), unless
    // someone pressed Next and is waiting for it.
    tauri::async_runtime::spawn_blocking(move || {
        let work = || crate::effects::apply_effects(&orig, &dst, fx, fit);
        if hurry { work() } else { wallsetter::system::in_background(work) }
    })
        .await
        .map_err(|e| e.to_string())?
}

/// Used in file names: unique per change even when changes come quickly.
fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Convenience accessor.
pub fn engine(app: &AppHandle) -> tauri::State<'_, Engine> {
    app.state::<Engine>()
}
