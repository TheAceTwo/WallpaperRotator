# Cody’s Wallpapers

Sets your desktop and lock screen backgrounds to random photos from a shared
[Immich](https://immich.app) album, on a schedule. It's built to hand out to
friends and family: everyone connects with a read-only album **share link**,
so nobody needs an Immich account or API key.

| Platform | What changes | How it's delivered |
|---|---|---|
| **Windows 10/11** | Desktop (all monitors) + lock screen (same or different photo) | Tray app, `.exe` / `.msi` installer |
| **macOS 11+** | Desktop on every screen (the lock screen follows it) | Menu-bar app, `.dmg` |
| **ChromeOS** | Wallpaper (the lock screen uses it too) | Chrome extension |
| **iPhone (iOS 16+)** | Lock screen and/or home screen | Apple Shortcuts automation ([why](ios-shortcut/BUILD_GUIDE.md)) |

---

## For the server owner

1. **Make the album public-by-link.** In Immich: open the album → **Share** →
   **Create link**. Leave the password **empty**, turn **Allow download** on
   (for full-resolution wallpapers), and set no expiry (or a long one).
2. Make sure that link opens on your **public domain over HTTPS** from
   outside your network (try it on your phone with Wi-Fi off).
3. Optional check from a computer with Rust installed:
   ```bash
   cargo run -p immich-core --example smoke -- "https://photos.yourdomain.com/share/XXXX"
   ```
4. Send people the share link plus the installer for their device (below).

To cut someone off, delete or regenerate the share link in Immich.

> The share link is **never** stored in this repo or compiled into the apps.
> Each person pastes it into their own settings. Don't commit it: this repo
> is public.

### Signing in instead of share links
People with an account on your server can click **Sign in** and tick their
own albums and albums shared with them, without needing share links.

- **Windows, Mac, Android:** the browser signs in (e.g. with Google) and comes
  back to the app through `app.immich:///oauth-callback`, the same link
  Immich's phone app uses. This needs OAuth's **Mobile redirect URI override**
  turned on in Immich (Administration → Settings → OAuth), which Google
  sign-in needs for the phone app anyway. On Android, if the Immich app is
  installed too, Android asks which app to open: pick the launcher.
- **Chromebook:** signs in on Immich's own page in a tab, then the extension
  uses that sign-in once. No server setup needed. An API key can also be
  pasted instead.

Each device then makes itself a **read-only API key** (album and photo read,
view, download) named like "Cody’s Wallpapers on <device>" and ends the
sign-in session. To cut a device off, delete its key in Immich: Account
settings → API keys.

---

## Installing

Download from the [Releases](../../releases) page.

### Windows
1. Run the file ending in `_x64-setup.exe` (or `_arm64-setup.exe` on a
   Windows-on-ARM laptop such as a Snapdragon / Copilot+ PC). Windows may show
   **"Windows protected your PC"** because the app isn't code-signed: click
   **More info → Run anyway**.
2. The settings window opens. Paste the album link and click **Test & add**. Settings save as soon as you change them.
3. The app lives in the system tray by the clock. Left-click its icon to open
   the settings panel (it pops up right above the icon and tucks away when you
   click elsewhere); right-click it for **Next wallpaper** / **Pause** / **Quit**.
4. **Keep the icon visible:** Windows puts new icons in the **^** menu. Drag
   the icon from there onto the taskbar, or go to Settings → Personalization →
   Taskbar → **Other system tray icons** and turn **Cody’s Wallpapers** on.

If the lock screen doesn't change: Settings → Personalization → Lock screen →
set **Personalize your lock screen** to **Picture** (not Windows spotlight).

### macOS
1. Open the `.dmg` and drag **Cody’s Wallpapers** to Applications.
2. The first time you open it, macOS says it can't verify the developer. Go
   to **System Settings → Privacy & Security**, scroll down, and click
   **Open Anyway**.
3. Paste the album link and click **Test & add**. The app lives in the menu bar
   (no Dock icon): click its icon to drop down the settings panel, or
   Control-click it for **Next wallpaper** / **Pause** / **Quit**.

### ChromeOS
Until it's on the Chrome Web Store:
1. Download and unzip `wallpaper-rotator-chromeos.zip`.
2. Open `chrome://extensions`, turn on **Developer mode**, click
   **Load unpacked**, and pick the unzipped folder.
3. The options page opens. Paste the album link, click **Test & add**, and allow
   access to the photo server when Chrome asks.

Click the toolbar icon for the next wallpaper. Right-click it → **Options**
for settings.

### iPhone
See [ios-shortcut/README.md](ios-shortcut/README.md).

---

## Repo layout

```
crates/immich-core/    Rust: share-link parsing, album listing, random picking, download (+ tests)
crates/wallsetter/     Rust: Windows desktop/lock screen + macOS desktop setters
desktop/               Tauri v2 tray app (Windows + macOS); settings UI in desktop/src
chromeos-extension/    Manifest V3 extension (JS port of immich-core + tests)
ios-shortcut/          Build guide for the iPhone Shortcut
docs/immich-api.md     The Immich endpoints all clients use
```

## Development

```bash
cargo test -p immich-core -p wallsetter
```

```bash
node --test chromeos-extension/test/immich.test.mjs
```

```bash
cd desktop && npm ci && npm run dev
```

Linux needs `libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev`
to build the desktop app. It runs on Linux for development, but the wallpaper
setters only target Windows and macOS.

### Auto-updates (one-time setup)
The desktop app checks GitHub Releases a minute after starting and then daily.
By default it installs new versions on its own (users can turn this off in
Settings → Advanced). Updates are signed, so the app only installs builds made
with **your** private key.

1. On your own computer (needs Node.js), generate a key pair and pick a password:
   ```bash
   npx @tauri-apps/cli signer generate -w ~/.tauri/wallpaperrotator.key
   ```
2. In GitHub → repo **Settings → Secrets and variables → Actions**, add:
   - `TAURI_SIGNING_PRIVATE_KEY`: the contents of `~/.tauri/wallpaperrotator.key`
   - `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`: the password you chose
3. Put the contents of `~/.tauri/wallpaperrotator.key.pub` in
   `desktop/src-tauri/tauri.conf.json` → `plugins.updater.pubkey`.
4. **Back up the private key and password** (e.g. in a password manager).
   If you lose them, installed apps can't auto-update anymore and everyone
   has to reinstall by hand. Never commit the private key: this repo is public.

Only **published** releases are offered as updates. Drafts aren't, so you can
check a release before anyone gets it.

### Releasing
1. Bump `version` in `Cargo.toml` (workspace), `desktop/src-tauri/tauri.conf.json`,
   and `chromeos-extension/manifest.json`. Version numbers are `big.feature.fix`:
   - **First number:** big changes that break something or make you re-enter settings.
   - **Second number:** new features (the third goes back to 0).
   - **Third number:** bug fixes only.
2. Run **Actions → Release → Run workflow** on `main` (releases are built from `main` only; other branches are refused).
3. GitHub Actions builds the Windows and macOS installers plus the ChromeOS
   zip into a **draft release**. Review it and click Publish.

CI checks Windows and Linux builds on every push; the Mac app is only built
(and checked) by Release. CI's Linux jobs can run on your own server: see
[docs/self-hosted-runner.md](docs/self-hosted-runner.md).

macOS builds are ad-hoc signed. To remove the "unverified developer" step,
join the Apple Developer Program and add the `APPLE_*` secrets listed in
`.github/workflows/release.yml`.

## License

MIT
