//! Live wallpaper (Windows): the app draws the wallpaper itself in a window
//! behind the desktop icons, like Wallpaper Engine / Lively do.
//!
//! Setting a normal wallpaper makes Explorer decode, resize and repaint the
//! picture on every monitor, which freezes some PCs for a second or two and
//! can't fade with different pictures per monitor. Here the pictures are
//! Direct2D bitmaps on the GPU, and a change is a short crossfade between
//! two bitmaps: Explorer isn't involved at all.
//!
//! Everything runs on one dedicated thread with its own message loop; the
//! public functions send it commands and wait for the answer.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, GENERIC_READ, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap, ID2D1Factory, ID2D1HwndRenderTarget, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, EnumDisplayMonitors, GetMonitorInfoW, InvalidateRect, MapWindowPoints, HDC, HMONITOR,
    MONITORINFO, PAINTSTRUCT,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapPaletteTypeMedianCut, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, FindWindowExW, FindWindowW,
    GetLayeredWindowAttributes, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, IsWindow, KillTimer, PeekMessageW, PostThreadMessageW, RegisterClassW,
    SendMessageTimeoutW, SetLayeredWindowAttributes, SetParent, SetTimer, SetWindowLongPtrW, SetWindowPos,
    GWL_EXSTYLE, GWL_STYLE, LWA_ALPHA, MONITORINFOF_PRIMARY, MSG, PM_NOREMOVE, SMTO_NORMAL, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, WM_APP, WM_ERASEBKGND, WM_PAINT, WM_TIMER, WINDOW_EX_STYLE, WNDCLASSW, WS_CHILD,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
};

use crate::Result;

/// How long a change takes to fade in.
const FADE: Duration = Duration::from_millis(1200);
/// Animation frame timer, and the slower "is everything still attached?" check.
const FRAME_TIMER: usize = 1;
const FRAME_MS: u32 = 15;
const WATCH_MS: u32 = 3000;
/// D2DERR_RECREATE_TARGET: the graphics device was reset (driver update, GPU switch…).
const RECREATE_TARGET: i32 = 0x8899000Cu32 as i32;

enum Cmd {
    Show { primary: PathBuf, others: PathBuf, fade: bool, reply: Sender<Result<&'static str>> },
    Stop(Sender<()>),
}

struct Handle {
    tx: Sender<Cmd>,
    thread_id: u32,
}

static LIVE: Mutex<Option<Handle>> = Mutex::new(None);

/// Show `primary` on the main monitor and `others` on every other monitor,
/// crossfading from the current pictures when `fade` is set. Starts the
/// live wallpaper if it isn't running yet. Returns which desktop layout it
/// attached to (for the log).
pub fn show(primary: &Path, others: &Path, fade: bool) -> Result<&'static str> {
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    for attempt in 0..2 {
        if guard.is_none() {
            *guard = Some(spawn()?);
        }
        let h = guard.as_ref().expect("just started");
        let (reply, rx) = channel();
        let cmd = Cmd::Show { primary: primary.into(), others: others.into(), fade, reply };
        if h.tx.send(cmd).is_err() {
            // The thread is gone (shouldn't happen): start a fresh one once.
            *guard = None;
            continue;
        }
        wake(h.thread_id);
        let result = match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(r) => r,
            Err(_) => Err("the live wallpaper didn't respond".into()),
        };
        if result.is_err() && attempt == 0 {
            // One clean retry with a fresh thread: Explorer may have been restarting.
            stop_locked(&mut guard);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        if result.is_err() {
            stop_locked(&mut guard);
        }
        return result;
    }
    Err("the live wallpaper couldn't start".into())
}

/// Remove the live wallpaper (Windows' own wallpaper shows again).
pub fn stop() {
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    stop_locked(&mut guard);
}

/// Whether the live wallpaper is currently shown.
pub fn is_running() -> bool {
    LIVE.lock().map(|g| g.is_some()).unwrap_or(false)
}

fn stop_locked(guard: &mut Option<Handle>) {
    if let Some(h) = guard.take() {
        let (tx, rx) = channel();
        if h.tx.send(Cmd::Stop(tx)).is_ok() {
            wake(h.thread_id);
            let _ = rx.recv_timeout(Duration::from_secs(3));
        }
    }
}

fn wake(thread_id: u32) {
    unsafe {
        let _ = PostThreadMessageW(thread_id, WM_APP, WPARAM(0), LPARAM(0));
    }
}

fn spawn() -> Result<Handle> {
    let (tx, rx) = channel::<Cmd>();
    let (ready_tx, ready_rx) = channel::<Result<u32>>();
    std::thread::Builder::new()
        .name("live-wallpaper".into())
        .spawn(move || run(rx, ready_tx))
        .map_err(|e| e.to_string())?;
    let thread_id = ready_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "the live wallpaper didn't start".to_string())??;
    Ok(Handle { tx, thread_id })
}

// ---------------------------------------------------------------------------
// The live-wallpaper thread.

/// A monitor, in our window's client coordinates.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Mon {
    rect: RECT,
    primary: bool,
}

/// What the window is attached to and where it is, to notice changes.
#[derive(Clone, PartialEq, Debug)]
struct Layout {
    parent: HWND,
    origin: (i32, i32),
    size: (i32, i32),
    mons: Vec<Mon>,
}

#[derive(Clone)]
struct Pics {
    primary: ID2D1Bitmap,
    others: ID2D1Bitmap,
}

struct State {
    factory: ID2D1Factory,
    wic: IWICImagingFactory,
    hwnd: Option<HWND>,
    layout: Option<Layout>,
    target: Option<ID2D1HwndRenderTarget>,
    paths: Option<(PathBuf, PathBuf)>,
    current: Option<Pics>,
    previous: Option<Pics>,
    fade_start: Option<Instant>,
    /// Attached to the Windows 11 24H2+ desktop (as a layered child of Progman).
    raised: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn run(rx: Receiver<Cmd>, ready: Sender<Result<u32>>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // Create this thread's message queue before anyone posts to it.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_APP, WM_APP, PM_NOREMOVE);

        let setup = (|| -> Result<State> {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                .map_err(|e| format!("Direct2D isn't available: {e}"))?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("image decoding isn't available: {e}"))?;
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: GetModuleHandleW(None).map_err(|e| e.to_string())?.into(),
                lpszClassName: w!("CodysWallpapersLive"),
                ..Default::default()
            };
            // Fails harmlessly if a previous live thread already registered it.
            RegisterClassW(&class);
            Ok(State {
                factory,
                wic,
                hwnd: None,
                layout: None,
                target: None,
                paths: None,
                current: None,
                previous: None,
                fade_start: None,
                raised: false,
            })
        })();
        match setup {
            Ok(s) => {
                STATE.with(|st| *st.borrow_mut() = Some(s));
                let _ = ready.send(Ok(GetCurrentThreadId()));
            }
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        }

        // Thread timer (no window): checks the window survived Explorer
        // restarts and follows monitor changes.
        let watch = SetTimer(None, 0, WATCH_MS, None);

        'outer: while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd.is_invalid() {
                if msg.message == WM_APP {
                    while let Ok(cmd) = rx.try_recv() {
                        match cmd {
                            Cmd::Show { primary, others, fade, reply } => {
                                let r = with_state(|s| s.show(primary, others, fade))
                                    .unwrap_or_else(|| Err("busy".into()));
                                let _ = reply.send(r);
                            }
                            Cmd::Stop(done) => {
                                with_state(|s| s.destroy());
                                let _ = done.send(());
                                break 'outer;
                            }
                        }
                    }
                    continue;
                }
                if msg.message == WM_TIMER && msg.wParam.0 == watch {
                    with_state(|s| s.check());
                    continue;
                }
            }
            DispatchMessageW(&msg);
        }
        let _ = KillTimer(None, watch);
        with_state(|s| s.destroy());
        STATE.with(|st| st.borrow_mut().take());
    }
}

/// Run `f` with the thread's state, unless it's already in use further up
/// the stack (window messages can arrive while we're inside a call).
fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|st| st.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(f)))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(hwnd, &mut ps);
            with_state(|s| s.render());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == FRAME_TIMER => {
            with_state(|s| s.render());
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

impl State {
    fn show(&mut self, primary: PathBuf, others: PathBuf, fade: bool) -> Result<&'static str> {
        let fresh = !self.attached();
        if fresh {
            self.attach()?;
        }
        let target = self.target()?;
        let pics = self.load(&target, &primary, &others)?;
        // Finish any fade still running, then fade from what's on screen now.
        self.previous = if fade && !fresh { self.current.take() } else { None };
        self.current = Some(pics);
        self.paths = Some((primary, others));
        if self.previous.is_some() {
            self.fade_start = Some(Instant::now());
            if let Some(hwnd) = self.hwnd {
                unsafe { SetTimer(Some(hwnd), FRAME_TIMER, FRAME_MS, None) };
            }
        } else {
            self.fade_start = None;
        }
        self.render();
        Ok(if self.raised { "24H2+ desktop" } else { "classic desktop" })
    }

    fn attached(&self) -> bool {
        match (self.hwnd, &self.layout) {
            (Some(h), Some(l)) => unsafe { IsWindow(Some(h)).as_bool() && IsWindow(Some(l.parent)).as_bool() },
            _ => false,
        }
    }

    /// Every few seconds: re-attach after an Explorer restart, follow
    /// monitors being added, removed or rearranged.
    fn check(&mut self) {
        if self.paths.is_none() {
            return;
        }
        let moved = match &self.layout {
            Some(l) => *l != layout_for(l.parent),
            None => true,
        };
        if self.attached() && !moved {
            return;
        }
        let Some((p, o)) = self.paths.clone() else { return };
        self.destroy_window();
        let _ = self.show(p, o, false);
    }

    fn attach(&mut self) -> Result<()> {
        self.destroy_window();
        let (parent, insert_after, layered) = find_parent()?;
        let layout = layout_for(parent);
        unsafe {
            let ex = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | if layered { WS_EX_LAYERED } else { Default::default() };
            let hwnd = CreateWindowExW(
                ex,
                w!("CodysWallpapersLive"),
                w!("Cody’s Wallpapers"),
                WS_POPUP,
                0,
                0,
                layout.size.0,
                layout.size.1,
                None,
                None,
                Some(GetModuleHandleW(None).map_err(|e| e.to_string())?.into()),
                None,
            )
            .map_err(|e| format!("couldn't create the wallpaper window: {e}"))?;
            self.hwnd = Some(hwnd);
            if layered {
                // Windows 11 24H2+: a child of Progman only shows if layered.
                SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA).map_err(|e| e.to_string())?;
            }
            SetParent(hwnd, Some(parent)).map_err(|e| format!("couldn't attach behind the desktop icons: {e}"))?;
            SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_CHILD | WS_VISIBLE).0 as isize);
            let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW | if insert_after.is_none() { SWP_NOZORDER } else { Default::default() };
            SetWindowPos(hwnd, insert_after, layout.origin.0, layout.origin.1, layout.size.0, layout.size.1, flags)
                .map_err(|e| e.to_string())?;
            if layered {
                // Windows silently refuses layered child windows for apps
                // that don't declare Windows 8+ support; then nothing shows.
                let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
                if !ex.contains(WS_EX_LAYERED) || GetLayeredWindowAttributes(hwnd, None, None, None).is_err() {
                    return Err("Windows wouldn't show the wallpaper window behind the icons".into());
                }
                // Keep Windows' own wallpaper layer underneath ours.
                if let Ok(worker) = FindWindowExW(Some(parent), None, w!("WorkerW"), PCWSTR::null()) {
                    let _ = SetWindowPos(worker, Some(hwnd), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
            }
        }
        self.layout = Some(layout);
        self.raised = layered;
        Ok(())
    }

    fn target(&mut self) -> Result<ID2D1HwndRenderTarget> {
        if let Some(t) = &self.target {
            return Ok(t.clone());
        }
        let (hwnd, layout) = match (self.hwnd, &self.layout) {
            (Some(h), Some(l)) => (h, l),
            _ => return Err("the wallpaper window isn't ready".into()),
        };
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
            // 96 DPI: one unit = one physical pixel.
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let hprops = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U { width: layout.size.0.max(1) as u32, height: layout.size.1.max(1) as u32 },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        let t = unsafe { self.factory.CreateHwndRenderTarget(&props, &hprops) }
            .map_err(|e| format!("couldn't start drawing: {e}"))?;
        self.target = Some(t.clone());
        Ok(t)
    }

    fn load(&self, target: &ID2D1HwndRenderTarget, primary: &Path, others: &Path) -> Result<Pics> {
        let p = self.bitmap(target, primary)?;
        let o = if others == primary { p.clone() } else { self.bitmap(target, others)? };
        Ok(Pics { primary: p, others: o })
    }

    fn bitmap(&self, target: &ID2D1HwndRenderTarget, path: &Path) -> Result<ID2D1Bitmap> {
        let err = |e: windows::core::Error| format!("couldn't read {}: {e}", path.display());
        unsafe {
            let decoder = self
                .wic
                .CreateDecoderFromFilename(
                    &HSTRING::from(path.as_os_str()),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
                .map_err(err)?;
            let frame = decoder.GetFrame(0).map_err(err)?;
            let converter = self.wic.CreateFormatConverter().map_err(err)?;
            converter
                .Initialize(&frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)
                .map_err(err)?;
            target.CreateBitmapFromWicBitmap(&converter, None).map_err(err)
        }
    }

    fn render(&mut self) {
        let (Some(target), Some(layout), Some(current)) = (self.target.clone(), self.layout.clone(), self.current.clone())
        else {
            return;
        };
        // Fade progress, eased; None when not fading.
        let t = self.fade_start.map(|s| (s.elapsed().as_secs_f32() / FADE.as_secs_f32()).min(1.0));
        let previous = if t.is_some_and(|t| t < 1.0) { self.previous.clone() } else { None };
        let alpha = t.map(|t| t * t * (3.0 - 2.0 * t)).unwrap_or(1.0);
        let result = unsafe {
            target.BeginDraw();
            target.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 1.0 }));
            for m in &layout.mons {
                let pick = |p: &Pics| if m.primary { p.primary.clone() } else { p.others.clone() };
                if let Some(prev) = &previous {
                    draw_cover(&target, &pick(prev), &m.rect, 1.0);
                    draw_cover(&target, &pick(&current), &m.rect, alpha);
                } else {
                    draw_cover(&target, &pick(&current), &m.rect, 1.0);
                }
            }
            target.EndDraw(None, None)
        };
        if previous.is_none() && self.fade_start.is_some() {
            self.fade_start = None;
            self.previous = None;
            if let Some(hwnd) = self.hwnd {
                unsafe {
                    let _ = KillTimer(Some(hwnd), FRAME_TIMER);
                }
            }
        }
        if let Err(e) = result {
            if e.code().0 == RECREATE_TARGET {
                // Device lost: rebuild and redraw (no fade).
                self.target = None;
                self.previous = None;
                self.fade_start = None;
                if let (Some((p, o)), Ok(target)) = (self.paths.clone(), self.target()) {
                    self.current = self.load(&target, &p, &o).ok();
                    if let Some(hwnd) = self.hwnd {
                        unsafe {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
            }
        }
    }

    fn destroy_window(&mut self) {
        self.target = None;
        self.current = None;
        self.previous = None;
        self.fade_start = None;
        if let Some(h) = self.hwnd.take() {
            unsafe {
                if IsWindow(Some(h)).as_bool() {
                    let _ = DestroyWindow(h);
                }
            }
        }
        self.layout = None;
    }

    fn destroy(&mut self) {
        self.destroy_window();
        self.paths = None;
    }
}

/// Draw `bmp` filling `rect` (cropped to the same shape, centred).
unsafe fn draw_cover(target: &ID2D1HwndRenderTarget, bmp: &ID2D1Bitmap, rect: &RECT, opacity: f32) {
    let size = bmp.GetSize();
    let dest = D2D_RECT_F { left: rect.left as f32, top: rect.top as f32, right: rect.right as f32, bottom: rect.bottom as f32 };
    let src = cover_source(size.width, size.height, dest.right - dest.left, dest.bottom - dest.top);
    target.DrawBitmap(bmp, Some(&dest), opacity, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, Some(&src));
}

/// The centred part of a `bw`×`bh` image with the shape of a `dw`×`dh` area.
fn cover_source(bw: f32, bh: f32, dw: f32, dh: f32) -> D2D_RECT_F {
    if bw <= 0.0 || bh <= 0.0 || dw <= 0.0 || dh <= 0.0 {
        return D2D_RECT_F { left: 0.0, top: 0.0, right: bw.max(0.0), bottom: bh.max(0.0) };
    }
    let (want, have) = (dw / dh, bw / bh);
    if have > want {
        let w = bh * want;
        let x = (bw - w) / 2.0;
        D2D_RECT_F { left: x, top: 0.0, right: x + w, bottom: bh }
    } else {
        let h = bw / want;
        let y = (bh - h) / 2.0;
        D2D_RECT_F { left: 0.0, top: y, right: bw, bottom: y + h }
    }
}

/// The window to draw in, the sibling to sit right under (24H2+), and
/// whether our window must be layered.
fn find_parent() -> Result<(HWND, Option<HWND>, bool)> {
    unsafe {
        let progman = FindWindowW(w!("Progman"), PCWSTR::null()).map_err(|_| "the desktop (Explorer) isn't running")?;
        // Ask Explorer to create the WorkerW layer behind the icons.
        SendMessageTimeoutW(progman, 0x052C, WPARAM(0xD), LPARAM(1), SMTO_NORMAL, 1000, None);

        // Windows 11 24H2+: icons (SHELLDLL_DefView) and the wallpaper
        // (WorkerW) are both children of Progman; we go between them.
        let defview = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null()).ok();
        let worker = FindWindowExW(Some(progman), None, w!("WorkerW"), PCWSTR::null()).ok();
        if let (Some(defview), Some(_)) = (defview, worker) {
            return Ok((progman, Some(defview), true));
        }

        // Older Windows: the WorkerW right after the top-level window that
        // holds the icons is the wallpaper layer; draw inside it.
        let mut found = HWND::default();
        let _ = EnumWindows(Some(find_worker), LPARAM(&mut found as *mut HWND as isize));
        if found.is_invalid() {
            return Err("couldn't find the desktop wallpaper layer".into());
        }
        Ok((found, None, false))
    }
}

unsafe extern "system" fn find_worker(top: HWND, out: LPARAM) -> BOOL {
    if FindWindowExW(Some(top), None, w!("SHELLDLL_DefView"), PCWSTR::null()).is_ok() {
        if let Ok(worker) = FindWindowExW(None, Some(top), w!("WorkerW"), PCWSTR::null()) {
            *(out.0 as *mut HWND) = worker;
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// Covers every monitor; positions are in `parent`'s client coordinates.
fn layout_for(parent: HWND) -> Layout {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let mut pt = [POINT { x: vx, y: vy }];
        MapWindowPoints(None, Some(parent), &mut pt);
        let mut screens: Vec<Mon> = Vec::new();
        let _ = EnumDisplayMonitors(None, None, Some(add_monitor), LPARAM(&mut screens as *mut Vec<Mon> as isize));
        let mons = screens
            .into_iter()
            .map(|m| Mon {
                rect: RECT { left: m.rect.left - vx, top: m.rect.top - vy, right: m.rect.right - vx, bottom: m.rect.bottom - vy },
                primary: m.primary,
            })
            .collect();
        Layout { parent, origin: (pt[0].x, pt[0].y), size: (vw, vh), mons }
    }
}

unsafe extern "system" fn add_monitor(mon: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if GetMonitorInfoW(mon, &mut info).as_bool() {
        let list = &mut *(out.0 as *mut Vec<Mon>);
        list.push(Mon { rect: info.rcMonitor, primary: info.dwFlags & MONITORINFOF_PRIMARY != 0 });
    }
    BOOL(1)
}

#[cfg(test)]
mod tests {
    use super::cover_source;

    #[test]
    fn cover_crops_the_long_side_evenly() {
        // Wide photo on a 16:9 screen: trims left and right.
        let r = cover_source(4000.0, 2000.0, 1920.0, 1080.0);
        assert!((r.right - r.left - 2000.0 * 16.0 / 9.0).abs() < 0.01);
        assert!((r.left - (4000.0 - (r.right - r.left)) / 2.0).abs() < 0.01);
        assert_eq!((r.top, r.bottom), (0.0, 2000.0));
        // Tall photo: trims top and bottom.
        let r = cover_source(2000.0, 3000.0, 1920.0, 1080.0);
        assert_eq!((r.left, r.right), (0.0, 2000.0));
        assert!((r.bottom - r.top - 2000.0 * 1080.0 / 1920.0).abs() < 0.01);
    }
}
