//! Live wallpaper (Windows): the app draws the wallpaper itself in a window
//! behind the desktop icons, like Wallpaper Engine / Lively do.
//!
//! Setting a normal wallpaper makes Explorer decode, resize and repaint the
//! picture on every monitor, which freezes some PCs for a second or two and
//! can't fade with different pictures per monitor. Here each monitor's
//! picture is decoded and scaled once into a ready-to-draw bitmap, and a
//! change is a short crossfade between two bitmaps: Explorer isn't involved.
//!
//! Drawing uses plain GDI. On Windows 11 24H2+ the window must be a layered
//! child window, and GDI is what Windows reliably shows in those (graphics-
//! card drawing via Direct2D stayed invisible there). After attaching, the
//! screen is sampled to confirm the picture really shows; if not, `show`
//! fails so the caller can fall back to the normal wallpaper.
//!
//! Everything runs on one dedicated thread with its own message loop; the
//! public functions send it commands and wait for the answer.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{w, Interface, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, GENERIC_READ, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    AlphaBlend, BeginPaint, BitBlt, InvalidateRect, UpdateWindow, BLACKNESS, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
    EnumDisplayMonitors, GetDC, GetMonitorInfoW, GetPixel, MapWindowPoints, ReleaseDC, SelectObject, AC_SRC_OVER,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLR_INVALID, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    HMONITOR, MONITORINFO, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGR, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeMedianCut,
    WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, FindWindowExW, FindWindowW,
    GetClassNameW, GetLayeredWindowAttributes, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, IsWindow,
    KillTimer, PeekMessageW, PostThreadMessageW, RegisterClassW, SendMessageTimeoutW, SetLayeredWindowAttributes,
    SetParent, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, SW_SHOWNOACTIVATE, WindowFromPoint, GWL_EXSTYLE, GWL_STYLE, HWND_BOTTOM,
    LWA_ALPHA, MONITORINFOF_PRIMARY, MSG, PM_NOREMOVE, SMTO_NORMAL, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    WINDOW_EX_STYLE, WM_APP, WM_ERASEBKGND, WM_PAINT, WM_TIMER, WNDCLASSW, WS_CHILD, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
};

use crate::Result;

const CLASS: PCWSTR = w!("CodysWallpapersLive");
/// How long a change takes to fade in.
const FADE: Duration = Duration::from_millis(1200);
/// Animation frame timer, and the slower "is everything still attached?" check.
const FRAME_TIMER: usize = 1;
const FRAME_MS: u32 = 16;
const WATCH_MS: u32 = 3000;

enum Cmd {
    Show { primary: PathBuf, others: PathBuf, fade: bool, reply: Sender<Result<&'static str>> },
    Stop(Sender<()>),
}

struct Handle {
    tx: Sender<Cmd>,
    thread_id: u32,
}

static LIVE: Mutex<Option<Handle>> = Mutex::new(None);
/// Windows refused to show the live wallpaper: don't try again on every
/// change (cleared by `stop`, i.e. turning the setting off and on).
static REFUSED: Mutex<Option<String>> = Mutex::new(None);

/// Show `primary` on the main monitor and `others` on every other monitor,
/// crossfading from the current pictures when `fade` is set. Starts the
/// live wallpaper if it isn't running yet. Returns which desktop layout it
/// attached to (for the log).
pub fn show(primary: &Path, others: &Path, fade: bool) -> Result<&'static str> {
    if let Some(why) = REFUSED.lock().ok().and_then(|r| r.clone()) {
        return Err(why);
    }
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
        // Retry once with a fresh thread (Explorer may have been restarting),
        // but not when Windows simply isn't showing our window: that won't
        // change a moment later.
        let retry = matches!(&result, Err(e) if !e.starts_with(NOT_SHOWING));
        if result.is_err() {
            stop_locked(&mut guard);
        }
        if retry && attempt == 0 {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        if let Err(e) = &result {
            if e.starts_with(NOT_SHOWING) {
                if let Ok(mut r) = REFUSED.lock() {
                    *r = Some(e.clone());
                }
            }
        }
        return result;
    }
    Err("the live wallpaper couldn't start".into())
}

const NOT_SHOWING: &str = "Windows isn't showing it behind the desktop icons";

/// Remove the live wallpaper (Windows' own wallpaper shows again).
pub fn stop() {
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    stop_locked(&mut guard);
    if let Ok(mut r) = REFUSED.lock() {
        *r = None;
    }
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

/// A monitor: `rect` in our window's client coordinates.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Mon {
    rect: RECT,
    primary: bool,
}

impl Mon {
    fn size(&self) -> (i32, i32) {
        (self.rect.right - self.rect.left, self.rect.bottom - self.rect.top)
    }
}

/// What the window is attached to and where it is, to notice changes.
#[derive(Clone, PartialEq, Debug)]
struct Layout {
    parent: HWND,
    /// Our window's position in the parent's client coordinates.
    origin: (i32, i32),
    /// Top-left of the whole desktop in screen coordinates (our client 0,0).
    screen_origin: (i32, i32),
    size: (i32, i32),
    mons: Vec<Mon>,
}

/// A 32-bit top-down bitmap selected into its own memory DC, ready to blit.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl Canvas {
    fn new(width: i32, height: i32) -> Result<Canvas> {
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down rows
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| format!("not enough memory for the picture: {e}"))?;
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, bitmap.into());
            Ok(Canvas { dc, bitmap, old, bits: bits as *mut u8, width, height })
        }
    }

    fn pixels(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.width * self.height * 4) as usize) }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// One picture per monitor (same order as `Layout::mons`).
type Pics = Vec<Rc<Canvas>>;

struct State {
    wic: IWICImagingFactory,
    hwnd: Option<HWND>,
    layout: Option<Layout>,
    paths: Option<(PathBuf, PathBuf)>,
    current: Option<Pics>,
    previous: Option<Pics>,
    /// Whole-window buffer used while fading.
    back: Option<Canvas>,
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
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("image decoding isn't available: {e}"))?;
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: GetModuleHandleW(None).map_err(|e| e.to_string())?.into(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            // Fails harmlessly if a previous live thread already registered it.
            RegisterClassW(&class);
            Ok(State {
                wic,
                hwnd: None,
                layout: None,
                paths: None,
                current: None,
                previous: None,
                back: None,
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
                                let r = with_state(|s| s.show(primary, others, fade, true))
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
            let dc = BeginPaint(hwnd, &mut ps);
            with_state(|s| s.paint(dc));
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == FRAME_TIMER => {
            with_state(|s| s.frame());
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

impl State {
    fn show(&mut self, primary: PathBuf, others: PathBuf, fade: bool, verify: bool) -> Result<&'static str> {
        let fresh = !self.attached();
        if fresh {
            self.attach()?;
        }
        let layout = self.layout.clone().ok_or("the wallpaper window isn't ready")?;
        let pics = self.load(&layout, &primary, &others)?;
        if fresh && verify {
            if let Err(e) = self.verify() {
                self.destroy();
                return Err(e);
            }
        }
        // Finish any fade still running, then fade from what's on screen now.
        self.previous = if fade && !fresh { self.current.take() } else { None };
        self.current = Some(pics);
        self.paths = Some((primary, others));
        self.back = None;
        if self.previous.is_some() {
            self.fade_start = Some(Instant::now());
            if let Some(hwnd) = self.hwnd {
                unsafe { SetTimer(Some(hwnd), FRAME_TIMER, FRAME_MS, None) };
            }
        } else {
            self.fade_start = None;
        }
        self.redraw();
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
        let _ = self.show(p, o, false, false);
    }

    fn attach(&mut self) -> Result<()> {
        self.destroy_window();
        let (parent, insert_after, layered) = find_parent()?;
        let layout = layout_for(parent);
        unsafe {
            // Order matters (tested on a 24H2 PC): the window must really be
            // shown as a normal window first (off-screen), and only then made
            // layered and moved behind the icons. Flipping WS_VISIBLE on with
            // SetWindowLong skips Windows' show step, and the window is never
            // put on screen even though it reports itself visible.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                CLASS,
                w!("Cody’s Wallpapers"),
                WS_POPUP,
                -32000,
                -32000,
                1,
                1,
                None,
                None,
                Some(GetModuleHandleW(None).map_err(|e| e.to_string())?.into()),
                None,
            )
            .map_err(|e| format!("couldn't create the wallpaper window: {e}"))?;
            self.hwnd = Some(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            if layered {
                // Windows 11 24H2+: a child of Progman only shows if layered.
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) | WS_EX_LAYERED.0 as isize;
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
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
                    return Err(format!("{NOT_SHOWING} (layered window refused)"));
                }
                // Windows' own wallpaper layer goes to the very bottom.
                if let Ok(worker) = FindWindowExW(Some(parent), None, w!("WorkerW"), PCWSTR::null()) {
                    let _ = SetWindowPos(worker, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            let _ = UpdateWindow(hwnd);
        }
        self.layout = Some(layout);
        self.raised = layered;
        Ok(())
    }

    /// Decode each file once and scale it to fill each monitor.
    fn load(&self, layout: &Layout, primary: &Path, others: &Path) -> Result<Pics> {
        let mut sources: HashMap<&Path, IWICBitmapSource> = HashMap::new();
        let mut made: HashMap<(&Path, i32, i32), Rc<Canvas>> = HashMap::new();
        let mut out = Vec::new();
        for m in &layout.mons {
            let path = if m.primary { primary } else { others };
            let (w, h) = m.size();
            if let Some(c) = made.get(&(path, w, h)) {
                out.push(c.clone());
                continue;
            }
            if !sources.contains_key(path) {
                sources.insert(path, self.decode(path)?);
            }
            let canvas = Rc::new(self.scaled(&sources[path], w, h, path)?);
            made.insert((path, w, h), canvas.clone());
            out.push(canvas);
        }
        Ok(out)
    }

    fn decode(&self, path: &Path) -> Result<IWICBitmapSource> {
        let err = |e: windows::core::Error| format!("couldn't read {}: {e}", path.display());
        unsafe {
            let decoder = self
                .wic
                .CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
                .map_err(err)?;
            let frame = decoder.GetFrame(0).map_err(err)?;
            let converter = self.wic.CreateFormatConverter().map_err(err)?;
            converter
                .Initialize(&frame, &GUID_WICPixelFormat32bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)
                .map_err(err)?;
            converter.cast::<IWICBitmapSource>().map_err(err)
        }
    }

    /// `source` scaled to cover `w`×`h` and cropped to it (centred).
    fn scaled(&self, source: &IWICBitmapSource, w: i32, h: i32, path: &Path) -> Result<Canvas> {
        let err = |e: windows::core::Error| format!("couldn't scale {}: {e}", path.display());
        let mut canvas = Canvas::new(w.max(1), h.max(1))?;
        unsafe {
            let (mut bw, mut bh) = (0u32, 0u32);
            source.GetSize(&mut bw, &mut bh).map_err(err)?;
            let (sw, sh, crop) = cover_scale(bw, bh, w.max(1) as u32, h.max(1) as u32);
            let scaler = self.wic.CreateBitmapScaler().map_err(err)?;
            scaler.Initialize(source, sw, sh, WICBitmapInterpolationModeFant).map_err(err)?;
            let rect = WICRect { X: crop.0 as i32, Y: crop.1 as i32, Width: w.max(1), Height: h.max(1) };
            let stride = (w.max(1) * 4) as u32;
            scaler.CopyPixels(&rect, stride, canvas.pixels()).map_err(err)?;
        }
        Ok(canvas)
    }

    /// Paint now (outside WM_PAINT).
    fn redraw(&mut self) {
        let Some(hwnd) = self.hwnd else { return };
        unsafe {
            let dc = GetDC(Some(hwnd));
            if !dc.is_invalid() {
                self.paint(dc);
                ReleaseDC(Some(hwnd), dc);
            }
        }
    }

    /// One animation frame (frame timer).
    fn frame(&mut self) {
        self.redraw();
        if self.fade_start.is_none() {
            if let Some(hwnd) = self.hwnd {
                unsafe {
                    let _ = KillTimer(Some(hwnd), FRAME_TIMER);
                }
            }
        }
    }

    fn paint(&mut self, dc: HDC) {
        let (Some(layout), Some(current)) = (self.layout.clone(), self.current.clone()) else { return };
        // Fade progress (eased); None when not fading or finished.
        let t = self.fade_start.map(|s| (s.elapsed().as_secs_f32() / FADE.as_secs_f32()).min(1.0));
        let previous = match t {
            Some(t) if t < 1.0 => self.previous.clone(),
            _ => {
                self.fade_start = None;
                self.previous = None;
                self.back = None;
                None
            }
        };
        unsafe {
            let Some(previous) = previous else {
                for (m, pic) in layout.mons.iter().zip(&current) {
                    let (w, h) = m.size();
                    let _ = BitBlt(dc, m.rect.left, m.rect.top, w, h, Some(pic.dc), 0, 0, SRCCOPY);
                }
                return;
            };
            let t = t.unwrap_or(1.0);
            let alpha = (t * t * (3.0 - 2.0 * t) * 255.0).round().clamp(0.0, 255.0) as u8;
            if self.back.is_none() {
                self.back = Canvas::new(layout.size.0.max(1), layout.size.1.max(1)).ok();
            }
            let Some(back) = &self.back else { return };
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: 0 };
            for ((m, old), new) in layout.mons.iter().zip(&previous).zip(&current) {
                let (w, h) = m.size();
                let (x, y) = (m.rect.left, m.rect.top);
                let _ = BitBlt(back.dc, x, y, w, h, Some(old.dc), 0, 0, SRCCOPY);
                let _ = AlphaBlend(back.dc, x, y, w, h, new.dc, 0, 0, w, h, blend);
                let _ = BitBlt(dc, x, y, w, h, Some(back.dc), x, y, SRCCOPY);
            }
        }
    }

    /// Confirm Windows really shows our window: note what the visible
    /// desktop looks like, paint the window black for a moment and check
    /// those points went dark. (Comparing against the photo could be fooled
    /// when Windows' own wallpaper is the same photo.)
    fn verify(&mut self) -> Result<()> {
        let (Some(layout), Some(hwnd)) = (self.layout.clone(), self.hwnd) else { return Ok(()) };
        unsafe {
            let flush = || {
                for _ in 0..3 {
                    let _ = DwmFlush();
                }
                std::thread::sleep(Duration::from_millis(100));
            };
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Ok(());
            }
            // Desktop points that aren't already near black.
            let mut points = Vec::new();
            for m in &layout.mons {
                let (w, h) = m.size();
                for gy in 1..=5 {
                    for gx in 1..=5 {
                        let x = layout.screen_origin.0 + m.rect.left + w * gx / 6;
                        let y = layout.screen_origin.1 + m.rect.top + h * gy / 6;
                        if desktop_visible_at(x, y) && !near_black(GetPixel(screen, x, y)) {
                            points.push((x, y));
                        }
                    }
                }
            }
            if points.len() < 4 {
                ReleaseDC(None, screen);
                return Ok(()); // not enough visible desktop to tell
            }
            let dc = GetDC(Some(hwnd));
            let _ = BitBlt(dc, 0, 0, layout.size.0, layout.size.1, None, 0, 0, BLACKNESS);
            ReleaseDC(Some(hwnd), dc);
            flush();
            let dark = points.iter().filter(|&&(x, y)| near_black(GetPixel(screen, x, y))).count();
            ReleaseDC(None, screen);
            // Icons and labels cover some points: a clear majority is enough.
            if dark * 2 < points.len() {
                return Err(format!("{NOT_SHOWING} ({dark} of {} checked points changed)", points.len()));
            }
        }
        Ok(())
    }

    fn destroy_window(&mut self) {
        self.current = None;
        self.previous = None;
        self.back = None;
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

fn near_black(c: COLORREF) -> bool {
    c.0 != CLR_INVALID && (c.0 & 0xff) < 24 && ((c.0 >> 8) & 0xff) < 24 && ((c.0 >> 16) & 0xff) < 24
}

/// Is the desktop (not some app window) what's showing at this screen point?
fn desktop_visible_at(x: i32, y: i32) -> bool {
    unsafe {
        let hwnd = WindowFromPoint(POINT { x, y });
        if hwnd.is_invalid() {
            return false;
        }
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut buf).max(0) as usize;
        let class = String::from_utf16_lossy(&buf[..n]);
        matches!(class.as_str(), "SysListView32" | "SHELLDLL_DefView" | "WorkerW" | "Progman" | "CodysWallpapersLive")
    }
}

/// Size to scale a `bw`×`bh` image to so it covers `w`×`h`, and the
/// top-left of the centred `w`×`h` crop within it.
fn cover_scale(bw: u32, bh: u32, w: u32, h: u32) -> (u32, u32, (u32, u32)) {
    if bw == 0 || bh == 0 {
        return (w, h, (0, 0));
    }
    let scale = (w as f64 / bw as f64).max(h as f64 / bh as f64);
    let sw = ((bw as f64 * scale).ceil() as u32).max(w);
    let sh = ((bh as f64 * scale).ceil() as u32).max(h);
    (sw, sh, ((sw - w) / 2, (sh - h) / 2))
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

/// Covers every monitor; `origin` is in `parent`'s client coordinates.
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
        Layout { parent, origin: (pt[0].x, pt[0].y), screen_origin: (vx, vy), size: (vw, vh), mons }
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
    use super::cover_scale;

    #[test]
    fn cover_fills_the_screen_and_crops_evenly() {
        // Wide photo on a 16:9 screen: height fits, sides trimmed equally.
        let (sw, sh, (x, y)) = cover_scale(4000, 2000, 1920, 1080);
        assert_eq!(sh, 1080);
        assert!(sw >= 1920);
        assert_eq!((x, y), ((sw - 1920) / 2, 0));
        // Tall photo: width fits, top and bottom trimmed.
        let (sw, sh, (x, y)) = cover_scale(2000, 3000, 1920, 1080);
        assert_eq!(sw, 1920);
        assert_eq!((x, y), (0, (sh - 1080) / 2));
        // Exact size: nothing to crop.
        assert_eq!(cover_scale(2560, 1440, 2560, 1440), (2560, 1440, (0, 0)));
    }
}
