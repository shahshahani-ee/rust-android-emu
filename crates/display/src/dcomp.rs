#![cfg(target_os = "windows")]

use crate::DisplayRotation;
use std::ffi::c_void;
use std::sync::Once;
use windows::core::w;
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice2, IDCompositionDesktopDevice, IDCompositionTarget,
    IDCompositionVisual,
};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
use windows::Win32::Graphics::Gdi::{GetStockObject, InvalidateRect, BLACK_BRUSH, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowPos, ShowWindow,
    HWND_BOTTOM, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

static REGISTER_CLASS: Once = Once::new();

// Keep the live ANGLE host popup on-monitor at (0, 0) (non-layered so ANGLE D3D11 renders at
// full 60 FPS) and cloak it via `DWMWA_CLOAK = 1` so it is completely invisible to the user and
// taskbar while DWM continuously composites its surface into `CreateSurfaceFromHwnd`.
const OFFSCREEN_X: i32 = 0;
const OFFSCREEN_Y: i32 = 0;

unsafe extern "system" fn offscreen_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// GPU-accelerated 90°/180°/270° compositor using Windows DirectComposition (`dcomp.dll`).
///
/// Because `libgfxstream_backend.dll` only exposes `gfxstream_backend_setup_window` without a
/// rotation parameter, whenever Android natively rotates to `ROTATION_90` / `ROTATION_270`
/// (e.g., landscape games on a `1080x1920` portrait phone), we render gfxstream into an
/// off-monitor host HWND and composite it onto the visible emulator window with an exact
/// hardware-accelerated DirectComposition 2D rotation matrix.
pub struct DcompRotator {
    main_hwnd: HWND,
    offscreen_hwnd: HWND,
    device: IDCompositionDesktopDevice,
    target: IDCompositionTarget,
    visual: IDCompositionVisual,
}

impl DcompRotator {
    pub fn new(main_hwnd_raw: *mut c_void) -> Result<Self, String> {
        let main_hwnd = HWND(main_hwnd_raw);
        unsafe {
            let hinstance = GetModuleHandleW(None)
                .map_err(|e| format!("GetModuleHandleW: {e}"))?;

            REGISTER_CLASS.call_once(|| {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(offscreen_wnd_proc),
                    hInstance: hinstance.into(),
                    hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                    lpszClassName: w!("RustAndroidEmuDcompHost"),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
            });

            let offscreen_hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                w!("RustAndroidEmuDcompHost"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                OFFSCREEN_X,
                OFFSCREEN_Y,
                540,
                960,
                main_hwnd,
                None,
                hinstance,
                None,
            )
            .map_err(|e| format!("CreateWindowExW: {e}"))?;

            let cloak: i32 = 1;
            if let Err(e) = DwmSetWindowAttribute(
                offscreen_hwnd,
                DWMWA_CLOAK,
                (&cloak as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            ) {
                log::warn!("DwmSetWindowAttribute(DWMWA_CLOAK) failed: {e}");
            }

            let device: IDCompositionDesktopDevice = DCompositionCreateDevice2(None)
                .map_err(|e| format!("DCompositionCreateDevice2: {e}"))?;
            let target = device
                .CreateTargetForHwnd(main_hwnd, true)
                .map_err(|e| format!("CreateTargetForHwnd: {e}"))?;
            let visual = device
                .CreateVisual()
                .map_err(|e| format!("CreateVisual: {e}"))?;

            Ok(Self {
                main_hwnd,
                offscreen_hwnd,
                device,
                target,
                visual: visual.into(),
            })
        }
    }

    /// Raw HWND of the cloaked host window for `gfxstream_backend_setup_window`.
    pub fn offscreen_hwnd_raw(&self) -> *mut c_void {
        self.offscreen_hwnd.0
    }

    /// Resize the cloaked host window to `(src_w, src_h)` (the unrotated portrait pixels)
    /// BEFORE calling `gfxstream_backend_setup_window(offscreen_hwnd, 0, 0, src_w, src_h, ...)`.
    pub fn prepare_offscreen(&self, src_w: u32, src_h: u32) {
        unsafe {
            let cloak: i32 = 1;
            let _ = DwmSetWindowAttribute(
                self.offscreen_hwnd,
                DWMWA_CLOAK,
                (&cloak as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
            let _ = SetWindowPos(
                self.offscreen_hwnd,
                HWND_BOTTOM,
                OFFSCREEN_X,
                OFFSCREEN_Y,
                src_w as i32,
                src_h as i32,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    /// Bind the offscreen HWND surface (`src_w x src_h`) to our DirectComposition visual and
    /// apply the exact rotation + scaling + placement matrix into `(vp_x, vp_y, vp_w, vp_h)`
    /// on `main_hwnd`.
    pub fn present_rotated(
        &self,
        rotation: DisplayRotation,
        src_w: u32,
        src_h: u32,
        vp_x: i32,
        vp_y: i32,
        vp_w: u32,
        vp_h: u32,
    ) -> Result<(), String> {
        let sw = src_w.max(1) as f32;
        let sh = src_h.max(1) as f32;
        let vx = vp_x as f32;
        let vy = vp_y as f32;
        let vw = vp_w as f32;
        let vh = vp_h as f32;

        // Direct2D/Numerics row-vector affine matrix:
        // [x', y'] = [M11*x + M21*y + M31, M12*x + M22*y + M32]
        let matrix = match rotation {
            DisplayRotation::Deg0 => Matrix3x2 {
                M11: vw / sw,
                M12: 0.0,
                M21: 0.0,
                M22: vh / sh,
                M31: vx,
                M32: vy,
            },
            // Android ROTATION_90 -> host rotates 90° CCW and scales (sh->vw, sw->vh):
            // x' = vx + y * (vw / sh),  y' = vy + vh - x * (vh / sw)
            DisplayRotation::Deg90 => Matrix3x2 {
                M11: 0.0,
                M12: -(vh / sw),
                M21: vw / sh,
                M22: 0.0,
                M31: vx,
                M32: vy + vh,
            },
            // Android ROTATION_180 -> host rotates 180°:
            // x' = vx + vw - x * (vw / sw),  y' = vy + vh - y * (vh / sh)
            DisplayRotation::Deg180 => Matrix3x2 {
                M11: -(vw / sw),
                M12: 0.0,
                M21: 0.0,
                M22: -(vh / sh),
                M31: vx + vw,
                M32: vy + vh,
            },
            // Android ROTATION_270 -> host rotates 90° CW and scales (sh->vw, sw->vh):
            // x' = vx + vw - y * (vw / sh),  y' = vy + x * (vh / sw)
            DisplayRotation::Deg270 => Matrix3x2 {
                M11: 0.0,
                M12: vh / sw,
                M21: -(vw / sh),
                M22: 0.0,
                M31: vx + vw,
                M32: vy,
            },
        };

        unsafe {
            let surface = self
                .device
                .CreateSurfaceFromHwnd(self.offscreen_hwnd)
                .map_err(|e| format!("CreateSurfaceFromHwnd: {e}"))?;
            self.visual
                .SetContent(&surface)
                .map_err(|e| format!("SetContent: {e}"))?;
            self.visual
                .SetTransform2(&matrix)
                .map_err(|e| format!("SetTransform2: {e}"))?;
            self.target
                .SetRoot(&self.visual)
                .map_err(|e| format!("SetRoot: {e}"))?;
            self.device
                .Commit()
                .map_err(|e| format!("DComp Commit: {e}"))?;
            let _ = InvalidateRect(self.main_hwnd, None, true);
        }
        Ok(())
    }

    /// Detach the rotated DirectComposition visual and hide the offscreen host window
    /// (used when returning to direct `ROTATION_0` portrait rendering on `main_hwnd`).
    pub fn deactivate(&self) {
        unsafe {
            let _ = self.target.SetRoot(None);
            let _ = self.device.Commit();
            let _ = ShowWindow(self.offscreen_hwnd, SW_HIDE);
            let _ = InvalidateRect(self.main_hwnd, None, true);
        }
    }
}

impl Drop for DcompRotator {
    fn drop(&mut self) {
        self.deactivate();
        unsafe {
            let _ = DestroyWindow(self.offscreen_hwnd);
        }
    }
}
