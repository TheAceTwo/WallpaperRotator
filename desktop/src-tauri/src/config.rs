//! User settings and persisted state (JSON files in the app's data dirs).
//! The share link lives only here, on each user's machine; it is never
//! compiled into the app.

use crate::effects::Effects;
use immich_core::{History, Orientation};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};

/// One Immich shared album the photos come from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Album {
    /// Shown in the list (filled in from Immich when the album is added).
    pub name: String,
    /// Public share link, e.g. https://photos.example.com/s/family, or for
    /// an album picked after signing in, https://photos.example.com/albums/<id>
    pub url: String,
}

/// A signed-in Immich account (only the app's own read-only API key is
/// kept; the sign-in session itself is ended).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Account {
    /// e.g. https://photos.example.com (as typed when signing in)
    pub server: String,
    pub email: String,
    pub user_id: String,
    /// Never sent to the settings page (see `Config::for_ui`).
    pub api_key: String,
}

/// Shuffle photos from every album, or show just one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlbumMode {
    #[default]
    All,
    One,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    /// The albums photos come from (share links live only here, on each
    /// user's machine).
    pub albums: Vec<Album>,
    pub album_mode: AlbumMode,
    /// With `AlbumMode::One`: the chosen album's link.
    pub selected_album: String,
    /// Also try the same album links on `backup_domain` (e.g. the home
    /// network or Tailscale address of the same Immich server) when the
    /// main address can't be reached. Only the server part changes.
    pub use_backup_domain: bool,
    /// e.g. https://192.168.1.123:2283
    pub backup_domain: String,
    /// Use only the backup address (to check it works).
    pub always_use_backup: bool,
    /// Signed-in Immich accounts (for albums picked from a list).
    pub accounts: Vec<Account>,
    /// Before 0.1.9: a single album link and a whole backup link. Read once
    /// and moved into `albums` / `backup_domain` (see `migrate`).
    #[serde(skip_serializing)]
    pub share_url: String,
    #[serde(skip_serializing)]
    pub use_backup_link: bool,
    #[serde(skip_serializing)]
    pub backup_share_url: String,
    pub interval_minutes: u32,
    pub set_desktop: bool,
    /// Windows only (macOS lock screen follows the desktop picture).
    pub set_lock_screen: bool,
    /// Use a different random photo for the lock screen (Windows).
    pub separate_lock_image: bool,
    pub orientation: Orientation,
    /// Use full-resolution JPEG/PNG originals when the link allows downloads.
    pub prefer_original: bool,
    /// Windows: fall back to the machine-wide lock screen policy (needs admin).
    pub allow_policy_lock_screen: bool,
    pub paused: bool,
    /// Download and install new releases from GitHub automatically.
    pub auto_update: bool,
    /// Darken wallpapers by this many percent (0 = off).
    pub dim_percent: u8,
    /// Blur strength 0–10 (0 = off).
    pub blur_level: u8,
    /// Windows: apply the main dim/blur to the lock screen too.
    pub dim_lock_screen: bool,
    /// Use separate dim/blur on monitors other than the main one.
    pub separate_other_monitors: bool,
    pub other_dim_percent: u8,
    pub other_blur_level: u8,
    /// Change the wallpaper on the first launch after the computer starts.
    pub change_on_startup: bool,
    /// Change the wallpaper every time the screen is unlocked.
    pub change_on_unlock: bool,
    /// Windows: hold timed/unlock changes while a full-screen game or app runs.
    pub pause_during_fullscreen: bool,
    /// Windows: change pictures through Windows' slideshow, which crossfades.
    pub smooth_transitions: bool,
    /// A different photo on each virtual desktop (Windows 11) / Space (macOS).
    pub per_virtual_desktop: bool,
    /// Windows: draw the wallpaper ourselves behind the desktop icons (no
    /// Explorer redraw, so no freeze, and fades on every monitor).
    pub live_wallpaper: bool,
    /// The "drag my icon out of the ^ menu" tip was dismissed.
    pub tray_hint_dismissed: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            albums: Vec::new(),
            album_mode: AlbumMode::All,
            selected_album: String::new(),
            use_backup_domain: false,
            backup_domain: String::new(),
            always_use_backup: false,
            accounts: Vec::new(),
            share_url: String::new(),
            use_backup_link: false,
            backup_share_url: String::new(),
            interval_minutes: 60,
            set_desktop: true,
            set_lock_screen: true,
            separate_lock_image: false,
            orientation: Orientation::Landscape,
            prefer_original: true,
            allow_policy_lock_screen: false,
            paused: false,
            auto_update: true,
            dim_percent: 0,
            blur_level: 0,
            dim_lock_screen: true,
            separate_other_monitors: false,
            other_dim_percent: 0,
            other_blur_level: 0,
            change_on_startup: true,
            change_on_unlock: false,
            pause_during_fullscreen: true,
            smooth_transitions: true,
            per_virtual_desktop: false,
            live_wallpaper: false,
            tray_hint_dismissed: false,
        }
    }
}

impl Config {
    /// Move settings from before multiple albums into the new fields.
    pub fn migrate(&mut self) {
        let old = std::mem::take(&mut self.share_url);
        if self.albums.is_empty() && !old.trim().is_empty() {
            self.albums.push(Album { name: String::new(), url: old.trim().to_string() });
        }
        let old_backup = std::mem::take(&mut self.backup_share_url);
        if self.backup_domain.is_empty() && !old_backup.trim().is_empty() {
            if let Ok(server) = immich_core::parse_server(&old_backup) {
                self.backup_domain = server;
                self.use_backup_domain = self.use_backup_link;
            }
        }
        self.use_backup_link = false;
    }

    /// Is at least one album set up?
    pub fn has_albums(&self) -> bool {
        self.albums.iter().any(|a| !a.url.trim().is_empty())
    }

    /// The album links photos are drawn from right now.
    pub fn active_album_urls(&self) -> Vec<String> {
        let all: Vec<String> =
            self.albums.iter().map(|a| a.url.trim().to_string()).filter(|u| !u.is_empty()).collect();
        match self.album_mode {
            AlbumMode::All => all,
            AlbumMode::One => {
                let chosen = all.iter().find(|u| **u == self.selected_album.trim()).or(all.first());
                chosen.cloned().into_iter().collect()
            }
        }
    }

    /// The backup server addresses to try, when turned on and filled in
    /// (a bare IP also gets Immich's port 2283 tried).
    pub fn backup_servers(&self) -> Vec<String> {
        let d = self.backup_domain.trim();
        if !self.use_backup_domain || d.is_empty() {
            return vec![];
        }
        immich_core::server_candidates(d).unwrap_or_else(|_| vec![d.to_string()])
    }

    /// The API key for an album link's server, if it's an account album.
    pub fn api_key_for(&self, link: &immich_core::ShareLink) -> Option<String> {
        if !link.is_account_album() {
            return None;
        }
        self.accounts.iter().find(|a| a.server.trim_end_matches('/') == link.server).map(|a| a.api_key.clone())
    }

    /// What the settings page gets: everything but the API keys.
    pub fn for_ui(&self) -> Config {
        let mut c = self.clone();
        for a in &mut c.accounts {
            a.api_key.clear();
        }
        c
    }

    /// Settings now save as soon as they're changed, so only changes that
    /// affect which photos are shown (or turn something on that needs one)
    /// bring a new photo right away. The rest just take effect.
    pub fn needs_new_photo(&self, new: &Config) -> bool {
        let turned_on = |old: bool, now: bool| !old && now;
        self.active_album_urls() != new.active_album_urls()
            || self.orientation != new.orientation
            || turned_on(self.set_desktop, new.set_desktop)
            || turned_on(self.set_lock_screen, new.set_lock_screen)
            || turned_on(self.separate_lock_image, new.separate_lock_image)
            || turned_on(self.per_virtual_desktop, new.per_virtual_desktop)
            || turned_on(self.always_use_backup && self.use_backup_domain, new.always_use_backup && new.use_backup_domain)
    }

    /// Only the backup address is used (Advanced option, for testing it).
    pub fn backup_only(&self) -> bool {
        self.always_use_backup && !self.backup_servers().is_empty()
    }

    /// Dim/blur for the main monitor.
    pub fn main_effects(&self) -> Effects {
        Effects { dim: self.dim_percent, blur: self.blur_level }
    }

    /// Dim/blur for other monitors (same as main unless set separately).
    pub fn other_effects(&self) -> Effects {
        if self.separate_other_monitors {
            Effects { dim: self.other_dim_percent, blur: self.other_blur_level }
        } else {
            self.main_effects()
        }
    }

    /// Dim/blur for the lock screen (Windows).
    pub fn lock_effects(&self) -> Effects {
        if self.dim_lock_screen {
            self.main_effects()
        } else {
            Effects::default()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn copies_settings_from_the_old_id_folder() {
        let root = std::env::temp_dir().join(format!("cw-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (old, new) = (root.join(super::OLD_IDENTIFIER), root.join("net.theacetwo.wallpapers"));
        std::fs::create_dir_all(old.join("wallpapers")).unwrap();
        std::fs::create_dir_all(old.join("EBWebView")).unwrap();
        std::fs::write(old.join("config.json"), "{\"intervalMinutes\":60}").unwrap();
        std::fs::write(old.join("wallpapers").join("a.jpg"), "jpg").unwrap();
        let photo = old.join("wallpapers").join("a.jpg");
        let state = serde_json::json!({ "currentDesktopFile": photo }).to_string();
        std::fs::write(old.join("state.json"), state).unwrap();
        // The new folder may already exist (the settings window's data).
        std::fs::create_dir_all(&new).unwrap();

        super::migrate_dir(&old, &new);
        assert_eq!(std::fs::read_to_string(new.join("config.json")).unwrap(), "{\"intervalMinutes\":60}");
        assert!(new.join("wallpapers").join("a.jpg").exists());
        assert!(!new.join("EBWebView").exists());
        let moved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(new.join("state.json")).unwrap()).unwrap();
        assert_eq!(moved["currentDesktopFile"].as_str().unwrap(), new.join("wallpapers").join("a.jpg").to_str().unwrap());
        // Only once: later edits in the new folder aren't overwritten.
        std::fs::write(new.join("config.json"), "{}").unwrap();
        std::fs::remove_file(new.join("wallpapers").join("a.jpg")).unwrap();
        super::migrate_dir(&old, &new);
        assert!(!new.join("wallpapers").join("a.jpg").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    use super::*;

    #[test]
    fn migrates_single_link_and_backup_link() {
        let mut c = Config {
            share_url: "https://immich.theacetwo.net/s/family".into(),
            use_backup_link: true,
            backup_share_url: "http://192.168.1.123:2283/s/family".into(),
            ..Config::default()
        };
        c.migrate();
        assert_eq!(c.albums, vec![Album { name: String::new(), url: "https://immich.theacetwo.net/s/family".into() }]);
        assert_eq!(c.backup_domain, "http://192.168.1.123:2283");
        assert!(c.use_backup_domain);
        assert!(c.share_url.is_empty());
    }

    #[test]
    fn active_albums_follow_the_mode() {
        let a = |u: &str| Album { name: String::new(), url: u.into() };
        let mut c = Config { albums: vec![a("https://x/s/a"), a("https://x/s/b")], ..Config::default() };
        assert_eq!(c.active_album_urls().len(), 2, "shuffle all");
        c.album_mode = AlbumMode::One;
        c.selected_album = "https://x/s/b".into();
        assert_eq!(c.active_album_urls(), vec!["https://x/s/b"]);
        c.selected_album = "https://gone/s/z".into();
        assert_eq!(c.active_album_urls(), vec!["https://x/s/a"], "falls back to the first");
        assert!(c.backup_servers().is_empty());
        let mut d = c.clone();
        d.interval_minutes += 5;
        d.smooth_transitions = !d.smooth_transitions;
        assert!(!c.needs_new_photo(&d), "timing/fade settings don't change the photo");
        d.selected_album = "https://x/s/b".into();
        assert!(c.needs_new_photo(&d), "different album");
        let mut d = c.clone();
        d.set_desktop = false;
        assert!(!c.needs_new_photo(&d), "turning the desktop off");
        assert!(d.needs_new_photo(&c), "turning the desktop on");
        c.use_backup_domain = true;
        c.backup_domain = "192.168.1.135".into();
        assert_eq!(c.backup_servers(), ["http://192.168.1.135", "http://192.168.1.135:2283"]);
        assert!(!c.backup_only());
        c.always_use_backup = true;
        assert!(c.backup_only());
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub history: History,
    /// Undimmed copies of the photos currently in use, so dimming can be
    /// changed without downloading again.
    pub current_desktop_original: Option<PathBuf>,
    pub current_lock_original: Option<PathBuf>,
    /// The processed file currently on the desktop (where a crossfade starts).
    pub current_desktop_file: Option<PathBuf>,
    /// Originals for virtual desktops / Spaces 2..N this round.
    pub current_extra_originals: Vec<PathBuf>,
    /// This round's processed desktop pictures: [main, extras...]. macOS hands
    /// these out as you switch to Spaces that still show an older picture.
    pub round_desktop_files: Vec<PathBuf>,
    pub next_space_photo: usize,
    /// Photos downloaded ahead of time (see schedule::QUEUE_LEN).
    pub queue: Vec<crate::schedule::QueuedPhoto>,
    /// Session start seen at the last launch (detects a fresh start).
    pub last_session_start: Option<u64>,
    /// Unix seconds of the last successful change (keeps the timer across restarts).
    pub last_changed: Option<u64>,
}

/// The app's ID before 0.1.11. Settings and photos live in folders named
/// after the ID, so they're copied over once from the old folder.
const OLD_IDENTIFIER: &str = "io.github.theacetwo.wallpaperrotator";

/// Copy settings, state, cached photos and the log from the old ID's folder
/// (first launch after the ID changed). Paths saved in the state are pointed
/// at the new folder. The old folder is left alone: Windows may still be
/// showing a picture from it until the next change.
pub fn migrate_old_identifier(app: &AppHandle) {
    let mut dirs: Vec<PathBuf> = [app.path().app_config_dir(), app.path().app_data_dir()].into_iter().flatten().collect();
    dirs.dedup();
    for dir in dirs {
        if let Some(old) = dir.parent().map(|p| p.join(OLD_IDENTIFIER)) {
            migrate_dir(&old, &dir);
        }
    }
}

fn migrate_dir(old: &Path, dir: &Path) {
    let marker = dir.join(".copied-from-old-id");
    if old == dir || !old.is_dir() || marker.exists() {
        return;
    }
    if copy_missing(old, dir).is_err() {
        return;
    }
    let state = dir.join("state.json");
    if let (Ok(text), Ok(from), Ok(to)) = (
        std::fs::read_to_string(&state),
        serde_json::to_string(&old.to_string_lossy()),
        serde_json::to_string(&dir.to_string_lossy()),
    ) {
        // Compare as JSON-escaped strings (Windows paths have backslashes).
        let (from, to) = (from.trim_matches('"'), to.trim_matches('"'));
        let _ = std::fs::write(&state, text.replace(from, to));
    }
    let _ = std::fs::write(marker, "");
}

/// Copy `from` into `to`, keeping files that already exist in `to`.
fn copy_missing(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            // The settings window's browser data: recreated as needed.
            if entry.file_name() != "EBWebView" {
                copy_missing(&entry.path(), &target)?;
            }
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn config_path(app: &AppHandle) -> PathBuf {
    app.path().app_config_dir().expect("no config dir").join("config.json")
}

fn state_path(app: &AppHandle) -> PathBuf {
    app.path().app_data_dir().expect("no data dir").join("state.json")
}

/// Folder for downloaded wallpapers. Kept in the data dir (not a temp dir)
/// because the OS reads the file again on every login.
pub fn wallpaper_dir(app: &AppHandle) -> PathBuf {
    app.path().app_data_dir().expect("no data dir").join("wallpapers")
}

fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(tmp, path)
}

pub fn load_config(app: &AppHandle) -> Config {
    let mut c: Config = load(&config_path(app));
    let needs_migration = !c.share_url.is_empty() || !c.backup_share_url.is_empty();
    c.migrate();
    if needs_migration {
        let _ = save_config(app, &c);
    }
    c
}

pub fn save_config(app: &AppHandle, c: &Config) -> std::io::Result<()> {
    save(&config_path(app), c)
}

pub fn load_state(app: &AppHandle) -> State {
    load(&state_path(app))
}

pub fn save_state(app: &AppHandle, s: &State) -> std::io::Result<()> {
    save(&state_path(app), s)
}
