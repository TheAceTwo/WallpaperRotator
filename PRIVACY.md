# Privacy policy: Cody’s Wallpapers (Chrome extension)

Last updated: 25 December 2026

Cody’s Wallpapers sets your Chromebook wallpaper to photos from Immich albums you choose. The extension has no ads, analytics or tracking, and the developer does not receive any of your data.

## What the extension handles

- **Immich server addresses and album links** you enter. Share links can give access to an album, so treat them as private.
- **Sign-in details**, if you sign in to Immich or paste an API key: the API key, your Immich email address and your Immich user ID. When you sign in, the extension uses your browser’s existing Immich sign-in to create an API key limited to reading albums and viewing or downloading photos. It never sees your password. A key you paste yourself has whatever access you gave it.
- **Album and photo details** such as photo IDs, types and shapes, plus the photos it downloads to set as wallpaper.
- **Whether your Chromebook was locked or unlocked**, used only for the “change when I unlock” option.
- **Your settings**, such as how often to change the wallpaper.

## Where it is kept

- Settings, album links and server addresses are saved in Chrome’s sync storage. If Chrome sync is on, Google syncs them between your devices.
- Your API key, Immich email address and user ID, photo lists and recent photo history are kept only on the device.
- The current wallpaper is handed to ChromeOS, which stores it.

## Where it is sent

The extension connects only to the Immich servers you enter and allow. Your data is not sold, not used for advertising, and not shared with anyone else. If you enter an address that starts with `http://` (or a home network address without `https://`), that connection is not encrypted.

## Removing your data

Choose **Sign out** in the extension’s options to remove the saved key from the device. Removing the extension deletes its stored data. To end its access completely, delete its key in Immich under Account settings → API keys.

## Limited use

The use of information received from Google APIs will adhere to the [Chrome Web Store User Data Policy](https://developer.chrome.com/docs/webstore/program-policies/user-data-faq), including the Limited Use requirements.

## Contact

Open an issue at https://github.com/TheAceTwo/WallpaperRotator/issues. Please don’t include share links or API keys.
