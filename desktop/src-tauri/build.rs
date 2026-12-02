fn main() {
    // Our own Windows manifest: Tauri's default doesn't declare Windows 8+
    // support, which the live wallpaper's layered child window requires.
    let windows = tauri_build::WindowsAttributes::new().app_manifest(include_str!("windows-app-manifest.xml"));
    tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows))
        .expect("failed to run the Tauri build script");
}
