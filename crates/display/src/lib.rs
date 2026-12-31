#[cfg(target_os = "windows")]
mod dcomp;

use anyhow::Result;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use softbuffer::{Context, Surface};
use std::ffi::c_void;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
#[cfg(target_os = "windows")]
use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
use winit::window::{Window, WindowId};

/// The icon built into the running program, if it has one.
fn program_icon() -> Option<winit::window::Icon> {
    const FIRST_ICON: u16 = 1;
    winit::window::Icon::from_resource(FIRST_ICON, None).ok()
}

/// Callback invoked when a file is dropped onto the emulator window.
pub type FileDropCallback = Arc<dyn Fn(PathBuf) + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub enum HostInputEvent {
    /// Normalized coordinates in [0.0, 1.0].
    Touch { x: f32, y: f32, down: bool },
    /// Linux evdev keycode + pressed state.
    Key { evdev_code: u16, pressed: bool },
}

/// Android display rotation reported by `DisplayRotation` (`mCurrentRotation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayRotation {
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl DisplayRotation {
    /// Returns true when display width and height are swapped relative to physical `fb_w x fb_h`.
    pub fn is_swapped(self) -> bool {
        matches!(self, DisplayRotation::Deg90 | DisplayRotation::Deg270)
    }
}

#[derive(Debug, Clone)]
enum UserEvent {
    FrameReady,
    SetTitle(String),
    SetRotation(DisplayRotation),
    Shutdown,
}

fn is_apk_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("apk"))
}

fn hover_title_for(path: &Path, base_title: &str) -> String {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    if is_apk_path(path) {
        format!("Drop APK to install: {name} | {base_title}")
    } else {
        format!("Unsupported file ({name}) — drop .apk to install | {base_title}")
    }
}

struct FrameData {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

/// Thread-safe framebuffer shared between `VirtioGpu` (vCPU thread) and the `winit` GUI thread.
pub struct SharedFramebuffer {
    data: Mutex<FrameData>,
    frame_seq: AtomicU64,
    proxy: Mutex<Option<EventLoopProxy<UserEvent>>>,
}

impl SharedFramebuffer {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            data: Mutex::new(FrameData {
                width,
                height,
                pixels: vec![0x0012_1218; (width * height) as usize],
            }),
            frame_seq: AtomicU64::new(0),
            proxy: Mutex::new(None),
        }
    }

    pub fn update(&self, width: u32, height: u32, pixels: &[u32]) {
        {
            let mut d = self.data.lock().unwrap();
            d.width = width;
            d.height = height;
            if d.pixels.len() != pixels.len() {
                d.pixels.resize(pixels.len(), 0);
            }
            d.pixels.copy_from_slice(pixels);
        }
        self.frame_seq.fetch_add(1, Ordering::Release);
        if let Some(proxy) = self.proxy.lock().unwrap().as_ref() {
            let _ = proxy.send_event(UserEvent::FrameReady);
        }
    }

    pub fn notify_shutdown(&self) {
        if let Some(proxy) = self.proxy.lock().unwrap().as_ref() {
            let _ = proxy.send_event(UserEvent::Shutdown);
        }
    }

    pub fn set_window_title(&self, title: impl Into<String>) {
        if let Some(proxy) = self.proxy.lock().unwrap().as_ref() {
            let _ = proxy.send_event(UserEvent::SetTitle(title.into()));
        }
    }

    pub fn set_rotation(&self, rotation: DisplayRotation) {
        if let Some(proxy) = self.proxy.lock().unwrap().as_ref() {
            let _ = proxy.send_event(UserEvent::SetRotation(rotation));
        }
    }

    pub fn frame_count(&self) -> u64 {
        self.frame_seq.load(Ordering::Acquire)
    }

    fn set_proxy(&self, proxy: EventLoopProxy<UserEvent>) {
        *self.proxy.lock().unwrap() = Some(proxy);
    }
}

struct EmuWindowApp {
    title: String,
    current_title: String,
    init_width: u32,
    init_height: u32,
    fb: Arc<SharedFramebuffer>,
    on_input: Arc<dyn Fn(HostInputEvent) + Send + Sync>,
    on_file_drop: FileDropCallback,
    stop_flag: Arc<AtomicBool>,
    window: Option<Arc<Window>>,
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,
    mouse_down: bool,
    cursor_pos: (f64, f64),
}

impl EmuWindowApp {
    fn redraw(&mut self) {
        let (Some(window), Some(surface)) = (&self.window, &mut self.surface) else {
            return;
        };
        let win_size = window.inner_size();
        let (Some(dst_w), Some(dst_h)) =
            (NonZeroU32::new(win_size.width), NonZeroU32::new(win_size.height))
        else {
            return;
        };
        if surface.resize(dst_w, dst_h).is_err() {
            return;
        }
        let Ok(mut buffer) = surface.buffer_mut() else {
            return;
        };

        let frame = self.fb.data.lock().unwrap();
        let src_w = frame.width as usize;
        let src_h = frame.height as usize;
        let dw = win_size.width as usize;
        let dh = win_size.height as usize;

        if src_w == 0 || src_h == 0 || frame.pixels.len() < src_w * src_h {
            buffer.fill(0x0010_1014);
        } else if src_w == dw && src_h == dh {
            buffer.copy_from_slice(&frame.pixels[..dw * dh]);
        } else {
            // Fast nearest-neighbor scale to window dimensions
            for y in 0..dh {
                let sy = (y * src_h) / dh;
                let src_row = &frame.pixels[sy * src_w..(sy + 1) * src_w];
                let dst_row = &mut buffer[y * dw..(y + 1) * dw];
                for x in 0..dw {
                    let sx = (x * src_w) / dw;
                    dst_row[x] = src_row[sx];
                }
            }
        }
        let _ = buffer.present();
    }

    fn emit_touch(&self, down: bool) {
        if let Some(window) = &self.window {
            let sz = window.inner_size();
            if sz.width > 0 && sz.height > 0 {
                let x = (self.cursor_pos.0 / sz.width as f64).clamp(0.0, 1.0) as f32;
                let y = (self.cursor_pos.1 / sz.height as f64).clamp(0.0, 1.0) as f32;
                (self.on_input)(HostInputEvent::Touch { x, y, down });
            }
        }
    }
}

impl ApplicationHandler<UserEvent> for EmuWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(&self.title)
            .with_inner_size(LogicalSize::new(self.init_width, self.init_height));
        #[cfg(target_os = "windows")]
        let attrs = attrs.with_drag_and_drop(true).with_window_icon(program_icon());
        let window = Arc::new(event_loop.create_window(attrs).expect("create winit window"));
        let context = Context::new(Arc::clone(&window)).expect("create softbuffer context");
        let surface = Surface::new(&context, Arc::clone(&window)).expect("create softbuffer surface");
        self.window = Some(window);
        self.surface = Some(surface);
        self.redraw();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::FrameReady => {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            UserEvent::SetTitle(new_title) => {
                self.current_title = new_title;
                if let Some(w) = &self.window {
                    w.set_title(&self.current_title);
                }
            }
            UserEvent::SetRotation(_) => {}
            UserEvent::Shutdown => {
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.stop_flag.store(true, Ordering::SeqCst);
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => {
                self.redraw();
            }
            WindowEvent::HoveredFile(path) => {
                if let Some(w) = &self.window {
                    w.set_title(&hover_title_for(&path, &self.title));
                }
            }
            WindowEvent::HoveredFileCancelled => {
                if let Some(w) = &self.window {
                    w.set_title(&self.current_title);
                }
            }
            WindowEvent::DroppedFile(path) => {
                if let Some(w) = &self.window {
                    w.set_title(&self.current_title);
                }
                (self.on_file_drop)(path);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = (position.x, position.y);
                if self.mouse_down {
                    self.emit_touch(true);
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                self.mouse_down = state == ElementState::Pressed;
                self.emit_touch(self.mouse_down);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    if let Some(evdev) = keycode_to_evdev(code) {
                        (self.on_input)(HostInputEvent::Key {
                            evdev_code: evdev,
                            pressed: event.state == ElementState::Pressed,
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

/// Compute the largest centered rectangle `(x, y, w, h)` inside `(win_w, win_h)` that
/// preserves the Android framebuffer's exact `(fb_w, fb_h)` aspect ratio.
///
/// Using the exact same rectangle for both `gfxstream_backend_setup_window` and mouse->touch
/// coordinate mapping guarantees clicks land pixel-accurately at any window size, DPI scale,
/// or maximized aspect ratio.
pub fn fit_viewport(win_w: u32, win_h: u32, fb_w: u32, fb_h: u32) -> (i32, i32, u32, u32) {
    if win_w == 0 || win_h == 0 || fb_w == 0 || fb_h == 0 {
        return (0, 0, win_w.max(1), win_h.max(1));
    }
    let scale = (win_w as f64 / fb_w as f64).min(win_h as f64 / fb_h as f64);
    let vp_w = ((fb_w as f64 * scale).round() as u32).clamp(1, win_w);
    let vp_h = ((fb_h as f64 * scale).round() as u32).clamp(1, win_h);
    let vp_x = ((win_w - vp_w) / 2) as i32;
    let vp_y = ((win_h - vp_h) / 2) as i32;
    (vp_x, vp_y, vp_w, vp_h)
}

/// Compute the centered active viewport `(vp_x, vp_y, vp_w, vp_h)` inside `(win_w, win_h)`
/// for a physical framebuffer `(fb_w, fb_h)` presented at `rotation`.
pub fn fit_viewport_for_rotation(
    win_w: u32,
    win_h: u32,
    fb_w: u32,
    fb_h: u32,
    rotation: DisplayRotation,
) -> (i32, i32, u32, u32) {
    let (disp_w, disp_h) = if rotation.is_swapped() {
        (fb_h, fb_w)
    } else {
        (fb_w, fb_h)
    };
    fit_viewport(win_w, win_h, disp_w, disp_h)
}

/// Compute ideal desktop logical window dimensions `(w, h)` for a physical framebuffer `(fb_w, fb_h)`
/// presented at `rotation`, fitting comfortably inside 125%/150% DPI laptop monitors.
pub fn logical_window_size_for_rotation(
    fb_w: u32,
    fb_h: u32,
    rotation: DisplayRotation,
) -> (u32, u32) {
    let (target_w, target_h) = if rotation.is_swapped() {
        (fb_h, fb_w)
    } else {
        (fb_w, fb_h)
    };
    let scale = (1024.0 / target_w.max(1) as f64)
        .min(720.0 / target_h.max(1) as f64)
        .min(1.0);
    let w = ((target_w as f64 * scale).round() as u32).max(1);
    let h = ((target_h as f64 * scale).round() as u32).max(1);
    (w, h)
}

/// Map a cursor position `(cx, cy)` inside `(win_w, win_h)` into normalized `[0.0, 1.0]`
/// Android physical touchscreen coordinates, applying the inverse of `rotation`.
pub fn cursor_to_normalized_touch_rotated(
    cx: f64,
    cy: f64,
    win_w: u32,
    win_h: u32,
    fb_w: u32,
    fb_h: u32,
    rotation: DisplayRotation,
    require_inside: bool,
) -> Option<(f32, f32)> {
    let (vp_x, vp_y, vp_w, vp_h) = fit_viewport_for_rotation(win_w, win_h, fb_w, fb_h, rotation);
    let rel_x = cx - vp_x as f64;
    let rel_y = cy - vp_y as f64;
    if require_inside
        && (rel_x < 0.0 || rel_y < 0.0 || rel_x > vp_w as f64 || rel_y > vp_h as f64)
    {
        return None;
    }
    let mx = (rel_x / vp_w.max(1) as f64).clamp(0.0, 1.0) as f32;
    let my = (rel_y / vp_h.max(1) as f64).clamp(0.0, 1.0) as f32;
    let (px, py) = match rotation {
        DisplayRotation::Deg0 => (mx, my),
        // Android ROTATION_90 (host rotated 90° CCW):
        // monitor top-left (0,0) -> portrait top-right (1,0)
        DisplayRotation::Deg90 => (1.0 - my, mx),
        DisplayRotation::Deg180 => (1.0 - mx, 1.0 - my),
        // Android ROTATION_270 (host rotated 90° CW):
        // monitor top-left (0,0) -> portrait bottom-left (0,1)
        DisplayRotation::Deg270 => (my, 1.0 - mx),
    };
    Some((px, py))
}

/// Map a cursor position `(cx, cy)` inside `(win_w, win_h)` into normalized `[0.0, 1.0]`
/// Android touch coordinates using the fitted viewport `(vp_x, vp_y, vp_w, vp_h)`.
/// When `require_inside` is true (initial mouse press), clicks in the black letterbox bars
/// return `None` instead of spuriously tapping the edge of the phone display.
pub fn cursor_to_normalized_touch(
    cx: f64,
    cy: f64,
    win_w: u32,
    win_h: u32,
    fb_w: u32,
    fb_h: u32,
    require_inside: bool,
) -> Option<(f32, f32)> {
    cursor_to_normalized_touch_rotated(
        cx,
        cy,
        win_w,
        win_h,
        fb_w,
        fb_h,
        DisplayRotation::Deg0,
        require_inside,
    )
}

#[cfg(target_os = "windows")]
fn set_window_black_background(hwnd: *mut c_void) {
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetStockObject(i: i32) -> isize;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetClassLongPtrW(hwnd: *mut c_void, nindex: i32, dwnewlong: isize) -> isize;
        fn InvalidateRect(hwnd: *mut c_void, lprect: *const c_void, berase: i32) -> i32;
    }
    const BLACK_BRUSH: i32 = 4;
    const GCLP_HBRBACKGROUND: i32 = -10;
    unsafe {
        let brush = GetStockObject(BLACK_BRUSH);
        if brush != 0 {
            SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, brush);
            InvalidateRect(hwnd, std::ptr::null(), 1);
        }
    }
}

/// Native Win32 HWND callback used by gfxstream hardware rendering (`gfxstream_backend_setup_window`).
/// Receives `(hwnd, vp_x, vp_y, vp_w, vp_h)` in physical window coordinates.
pub type NativeSurfaceCallback = Arc<dyn Fn(*mut c_void, i32, i32, u32, u32) + Send + Sync>;

struct NativeWindowApp {
    title: String,
    current_title: String,
    init_width: u32,
    init_height: u32,
    fb_width: u32,
    fb_height: u32,
    rotation: DisplayRotation,
    #[cfg(target_os = "windows")]
    dcomp: Option<dcomp::DcompRotator>,
    on_surface: NativeSurfaceCallback,
    on_input: Arc<dyn Fn(HostInputEvent) + Send + Sync>,
    on_file_drop: FileDropCallback,
    stop_flag: Arc<AtomicBool>,
    window: Option<Arc<Window>>,
    hwnd_raw: usize,
    mouse_down: bool,
    cursor_pos: (f64, f64),
}

impl NativeWindowApp {
    fn emit_touch(&mut self, down: bool, is_press: bool) {
        if let Some(window) = &self.window {
            let sz = window.inner_size();
            if sz.width > 0 && sz.height > 0 {
                if let Some((x, y)) = cursor_to_normalized_touch_rotated(
                    self.cursor_pos.0,
                    self.cursor_pos.1,
                    sz.width,
                    sz.height,
                    self.fb_width,
                    self.fb_height,
                    self.rotation,
                    is_press,
                ) {
                    if is_press {
                        self.mouse_down = true;
                    }
                    (self.on_input)(HostInputEvent::Touch { x, y, down });
                }
            }
        }
    }

    fn update_surface(&mut self, win_w: u32, win_h: u32) {
        if self.hwnd_raw == 0 || win_w == 0 || win_h == 0 {
            return;
        }
        let (vp_x, vp_y, vp_w, vp_h) = fit_viewport_for_rotation(
            win_w,
            win_h,
            self.fb_width,
            self.fb_height,
            self.rotation,
        );

        #[cfg(target_os = "windows")]
        {
            // libgfxstream_backend.dll binds its ANGLE subWin to the FIRST parent HWND ever passed
            // to `gfxstream_backend_setup_window`. Always routing through `DcompRotator`'s
            // off-monitor host HWND lets us smoothly composite at 0°, 90°, 180°, or 270° on the GPU.
            if self.dcomp.is_none() {
                match dcomp::DcompRotator::new(self.hwnd_raw as *mut c_void) {
                    Ok(dc) => {
                        log::info!("DirectComposition GPU compositor initialized");
                        self.dcomp = Some(dc);
                    }
                    Err(e) => {
                        log::warn!("DirectComposition compositor unavailable ({e}); falling back to direct surface");
                    }
                }
            }
            if let Some(ref dc) = self.dcomp {
                let (want_w, want_h) = if self.rotation.is_swapped() {
                    (vp_h, vp_w)
                } else {
                    (vp_w, vp_h)
                };
                // Win32 clamps top-level WS_POPUP height to the monitor height (e.g. 1080px).
                // Keep the offscreen host <= 960px on both axes and let DirectComposition's
                // GPU affine matrix scale cleanly to the full destination viewport (even maximized!).
                const MAX_OFFSCREEN_DIM: f64 = 960.0;
                let s = (MAX_OFFSCREEN_DIM / want_w.max(1) as f64)
                    .min(MAX_OFFSCREEN_DIM / want_h.max(1) as f64)
                    .min(1.0);
                let src_w = ((want_w as f64 * s).round() as u32).max(1);
                let src_h = ((want_h as f64 * s).round() as u32).max(1);
                dc.prepare_offscreen(src_w, src_h);
                (self.on_surface)(dc.offscreen_hwnd_raw(), 0, 0, src_w, src_h);
                if let Err(e) = dc.present_rotated(self.rotation, src_w, src_h, vp_x, vp_y, vp_w, vp_h) {
                    log::warn!("DirectComposition present_rotated failed: {e}");
                }
                return;
            }
        }

        (self.on_surface)(self.hwnd_raw as *mut c_void, vp_x, vp_y, vp_w, vp_h);
    }

    fn apply_rotation(&mut self, new_rot: DisplayRotation) {
        if self.rotation == new_rot {
            return;
        }
        let swapped_changed = self.rotation.is_swapped() != new_rot.is_swapped();
        self.rotation = new_rot;
        if let Some(window) = self.window.clone() {
            if swapped_changed && !window.is_maximized() {
                let (log_w, log_h) =
                    logical_window_size_for_rotation(self.fb_width, self.fb_height, new_rot);
                let scale = window.scale_factor();
                let old_pos = window.outer_position().ok();
                let old_size = window.outer_size();
                let _ = window.request_inner_size(LogicalSize::new(log_w, log_h));
                if let Some(pos) = old_pos {
                    let new_phys_w = (log_w as f64 * scale).round() as i32;
                    let new_phys_h = (log_h as f64 * scale).round() as i32;
                    let cx = pos.x + (old_size.width as i32 / 2);
                    let cy = pos.y + (old_size.height as i32 / 2);
                    let nx = (cx - new_phys_w / 2).max(16);
                    let ny = (cy - new_phys_h / 2).max(16);
                    window.set_outer_position(PhysicalPosition::new(nx, ny));
                }
            }
            let sz = window.inner_size();
            self.update_surface(sz.width, sz.height);
        }
    }
}

impl ApplicationHandler<UserEvent> for NativeWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(&self.title)
            .with_inner_size(LogicalSize::new(self.init_width, self.init_height));
        #[cfg(target_os = "windows")]
        let attrs = attrs.with_drag_and_drop(true).with_window_icon(program_icon());
        let window = Arc::new(event_loop.create_window(attrs).expect("create winit window"));
        let sz = window.inner_size();
        if let Ok(wh) = window.window_handle() {
            if let RawWindowHandle::Win32(h) = wh.as_raw() {
                let hwnd = h.hwnd.get() as *mut c_void;
                self.hwnd_raw = hwnd as usize;
                #[cfg(target_os = "windows")]
                set_window_black_background(hwnd);
                self.update_surface(sz.width, sz.height);
            }
        }
        self.window = Some(window);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::SetTitle(new_title) => {
                self.current_title = new_title;
                if let Some(w) = &self.window {
                    w.set_title(&self.current_title);
                }
            }
            UserEvent::SetRotation(rot) => {
                self.apply_rotation(rot);
            }
            UserEvent::Shutdown => {
                event_loop.exit();
            }
            UserEvent::FrameReady => {}
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.stop_flag.store(true, Ordering::SeqCst);
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                self.update_surface(new_size.width, new_size.height);
            }
            WindowEvent::HoveredFile(path) => {
                if let Some(w) = &self.window {
                    w.set_title(&hover_title_for(&path, &self.title));
                }
            }
            WindowEvent::HoveredFileCancelled => {
                if let Some(w) = &self.window {
                    w.set_title(&self.current_title);
                }
            }
            WindowEvent::DroppedFile(path) => {
                if let Some(w) = &self.window {
                    w.set_title(&self.current_title);
                }
                (self.on_file_drop)(path);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = (position.x, position.y);
                if self.mouse_down {
                    self.emit_touch(true, false);
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if state == ElementState::Pressed {
                    self.emit_touch(true, true);
                } else if self.mouse_down {
                    self.mouse_down = false;
                    self.emit_touch(false, false);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    if let Some(evdev) = keycode_to_evdev(code) {
                        (self.on_input)(HostInputEvent::Key {
                            evdev_code: evdev,
                            pressed: event.state == ElementState::Pressed,
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

/// Run a native Win32 window whose HWND is handed directly to gfxstream for hardware 3D presentation.
#[allow(clippy::too_many_arguments)]
pub fn run_native_window(
    title: impl Into<String>,
    window_width: u32,
    window_height: u32,
    fb_width: u32,
    fb_height: u32,
    fb: Arc<SharedFramebuffer>,
    on_surface: NativeSurfaceCallback,
    on_input: Arc<dyn Fn(HostInputEvent) + Send + Sync>,
    on_file_drop: FileDropCallback,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    fb.set_proxy(event_loop.create_proxy());

    let title_str = title.into();
    let mut app = NativeWindowApp {
        current_title: title_str.clone(),
        title: title_str,
        init_width: window_width,
        init_height: window_height,
        fb_width,
        fb_height,
        rotation: DisplayRotation::Deg0,
        #[cfg(target_os = "windows")]
        dcomp: None,
        on_surface,
        on_input,
        on_file_drop,
        stop_flag,
        window: None,
        hwnd_raw: 0,
        mouse_down: false,
        cursor_pos: (0.0, 0.0),
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

/// Run the native Windows GUI window on the main thread until closed or `Shutdown` is signaled.
pub fn run_window(
    title: impl Into<String>,
    window_width: u32,
    window_height: u32,
    fb: Arc<SharedFramebuffer>,
    on_input: Arc<dyn Fn(HostInputEvent) + Send + Sync>,
    on_file_drop: FileDropCallback,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    fb.set_proxy(event_loop.create_proxy());

    let title_str = title.into();
    let mut app = EmuWindowApp {
        current_title: title_str.clone(),
        title: title_str,
        init_width: window_width,
        init_height: window_height,
        fb,
        on_input,
        on_file_drop,
        stop_flag,
        window: None,
        surface: None,
        mouse_down: false,
        cursor_pos: (0.0, 0.0),
    };

    event_loop.run_app(&mut app)?;
    Ok(())
}

/// Map winit `KeyCode` to standard Linux evdev keycodes.
fn keycode_to_evdev(code: KeyCode) -> Option<u16> {
    Some(match code {
        KeyCode::Escape => 158,    // KEY_BACK (Android Back)
        KeyCode::Home => 172,      // KEY_HOMEPAGE (Android Home)
        KeyCode::F1 => 116,        // KEY_POWER
        KeyCode::F2 => 114,        // KEY_VOLUMEDOWN
        KeyCode::F3 => 115,        // KEY_VOLUMEUP
        KeyCode::Digit1 => 2,
        KeyCode::Digit2 => 3,
        KeyCode::Digit3 => 4,
        KeyCode::Digit4 => 5,
        KeyCode::Digit5 => 6,
        KeyCode::Digit6 => 7,
        KeyCode::Digit7 => 8,
        KeyCode::Digit8 => 9,
        KeyCode::Digit9 => 10,
        KeyCode::Digit0 => 11,
        KeyCode::Minus => 12,
        KeyCode::Equal => 13,
        KeyCode::Backspace => 14,
        KeyCode::Tab => 15,
        KeyCode::KeyQ => 16,
        KeyCode::KeyW => 17,
        KeyCode::KeyE => 18,
        KeyCode::KeyR => 19,
        KeyCode::KeyT => 20,
        KeyCode::KeyY => 21,
        KeyCode::KeyU => 22,
        KeyCode::KeyI => 23,
        KeyCode::KeyO => 24,
        KeyCode::KeyP => 25,
        KeyCode::Enter => 28,
        KeyCode::KeyA => 30,
        KeyCode::KeyS => 31,
        KeyCode::KeyD => 32,
        KeyCode::KeyF => 33,
        KeyCode::KeyG => 34,
        KeyCode::KeyH => 35,
        KeyCode::KeyJ => 36,
        KeyCode::KeyK => 37,
        KeyCode::KeyL => 38,
        KeyCode::ShiftLeft => 42,
        KeyCode::KeyZ => 44,
        KeyCode::KeyX => 45,
        KeyCode::KeyC => 46,
        KeyCode::KeyV => 47,
        KeyCode::KeyB => 48,
        KeyCode::KeyN => 49,
        KeyCode::KeyM => 50,
        KeyCode::Comma => 51,
        KeyCode::Period => 52,
        KeyCode::Slash => 53,
        KeyCode::ShiftRight => 54,
        KeyCode::Space => 57,
        KeyCode::ArrowUp => 103,
        KeyCode::ArrowLeft => 105,
        KeyCode::ArrowRight => 106,
        KeyCode::ArrowDown => 108,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_portrait_framebuffer_centered_in_maximized_widescreen_window() {
        let (vx, vy, vw, vh) = fit_viewport(1536, 792, 540, 960);
        assert_eq!(vh, 792);
        assert_eq!(vw, 446);
        assert_eq!(vx, 545);
        assert_eq!(vy, 0);

        // Clicking outside the centered phone viewport in the black pillarbox margin is ignored
        assert_eq!(
            cursor_to_normalized_touch(100.0, 400.0, 1536, 792, 540, 960, true),
            None
        );

        // Clicking the exact center of the maximized window maps to (0.5, 0.5)
        let (nx, ny) =
            cursor_to_normalized_touch(545.0 + 223.0, 396.0, 1536, 792, 540, 960, true).unwrap();
        assert!((nx - 0.5).abs() < 0.005);
        assert!((ny - 0.5).abs() < 0.005);
    }

    #[test]
    fn rotated_landscape_viewport_and_touch_mapping_on_1080x1920_phone() {
        // Portrait 1080x1920 phone rotated 90° (landscape game) in 1024x576 window
        let vp = fit_viewport_for_rotation(1024, 576, 1080, 1920, DisplayRotation::Deg90);
        assert_eq!(vp, (0, 0, 1024, 576));

        // Top-left of landscape game (0, 0) -> top-right of portrait phone (1, 0)
        let (px, py) = cursor_to_normalized_touch_rotated(
            0.0,
            0.0,
            1024,
            576,
            1080,
            1920,
            DisplayRotation::Deg90,
            true,
        )
        .unwrap();
        assert!((px - 1.0).abs() < 0.005);
        assert!((py - 0.0).abs() < 0.005);

        // Top-right of landscape game (1024, 0) -> bottom-right of portrait phone (1, 1)
        let (px, py) = cursor_to_normalized_touch_rotated(
            1024.0,
            0.0,
            1024,
            576,
            1080,
            1920,
            DisplayRotation::Deg90,
            true,
        )
        .unwrap();
        assert!((px - 1.0).abs() < 0.005);
        assert!((py - 1.0).abs() < 0.005);

        // Bottom-right of landscape game (1024, 576) -> bottom-left of portrait phone (0, 1)
        let (px, py) = cursor_to_normalized_touch_rotated(
            1024.0,
            576.0,
            1024,
            576,
            1080,
            1920,
            DisplayRotation::Deg90,
            true,
        )
        .unwrap();
        assert!((px - 0.0).abs() < 0.005);
        assert!((py - 1.0).abs() < 0.005);

        // Window logical size for portrait vs landscape
        assert_eq!(
            logical_window_size_for_rotation(1080, 1920, DisplayRotation::Deg0),
            (405, 720)
        );
        assert_eq!(
            logical_window_size_for_rotation(1080, 1920, DisplayRotation::Deg90),
            (1024, 576)
        );
    }
}
