//! Keeps the display alive when the graphics library uses a drawing surface that is gone.
//!
//! The library creates its 1x1 helper surfaces in batches, on whichever app's thread runs out of
//! them, and shares them between all threads. Windows destroys such a batch when that thread
//! ends. Switching to one of them then fails; the library ignores that, so the context it wanted
//! to leave (the one shared by all graphics buffers) stays on the thread, every other thread gets
//! `ERROR_BUSY` from then on, and the screen stays black.
//!
//! The library looks up `wglMakeCurrent` by name, so `install` redirects that name, within this
//! process only, to a version that uses a spare surface instead. Nothing is lost: the library
//! draws into textures and needs a surface only because Windows asks for one.
//!
//! The functions that create and delete contexts are redirected too; see `gl_contexts`.

use crate::gl_contexts;
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::ffi::CStr;
use std::ptr::null_mut;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, Once, OnceLock};
use windows_sys::Win32::Foundation::{GetLastError, SetLastError, ERROR_BUSY, HWND};
use windows_sys::Win32::Graphics::Gdi::{GetDC, ReleaseDC, HDC};
use windows_sys::Win32::Graphics::OpenGL::{
    wglGetCurrentContext, wglMakeCurrent, DescribePixelFormat, GetPixelFormat, SetPixelFormat,
    HGLRC, PIXELFORMATDESCRIPTOR,
};
use windows_sys::Win32::System::LibraryLoader::LoadLibraryA;
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualProtect, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE,
};
use windows_sys::Win32::System::SystemServices::{
    IMAGE_DOS_HEADER, IMAGE_EXPORT_DIRECTORY,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    IMAGE_DIRECTORY_ENTRY_EXPORT, IMAGE_NT_HEADERS64,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExA, DefWindowProcA, DestroyWindow, RegisterClassA, CS_OWNDC, HWND_MESSAGE,
    WNDCLASSA, WS_POPUP,
};

const PAGE: usize = 4096;
/// Windows hands out addresses in steps of this size.
const ALLOCATION_STEP: usize = 0x1_0000;
/// `mov rax, <address>; jmp rax`
const JUMP_LEN: usize = 12;

/// Pixel formats seen on working surfaces; a spare surface must use the context's format.
static FORMATS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

thread_local! {
    static SPARES: RefCell<HashMap<i32, SpareSurface>> = RefCell::new(HashMap::new());
}

/// Redirects the functions that need help. Call before the graphics library is loaded.
pub fn install() -> Result<(), &'static str> {
    static INSTALLED: OnceLock<Result<(), &'static str>> = OnceLock::new();
    *INSTALLED.get_or_init(|| {
        // SAFETY: opengl32 is a Windows library that stays loaded, and the replacement has the
        // signature of the function it stands in for.
        unsafe {
            let module = LoadLibraryA(c"opengl32.dll".as_ptr().cast());
            if module.is_null() {
                return Err("opengl32.dll is missing");
            }
            let module = module as usize;
            redirect_export(module, c"wglMakeCurrent", make_current as *const () as usize)?;
            redirect_export(module, c"wglCreateContext", gl_contexts::create as *const () as usize)?;
            redirect_export(module, c"wglShareLists", gl_contexts::share as *const () as usize)?;
            redirect_export(module, c"wglDeleteContext", gl_contexts::delete as *const () as usize)
        }
    })
}

/// A hidden window whose only purpose is to be drawn to. It lives as long as its thread.
struct SpareSurface {
    window: HWND,
    dc: HDC,
}

impl SpareSurface {
    fn new(format: i32) -> Option<Self> {
        // SAFETY: plain window calls with valid arguments; `Drop` cleans up on every path.
        unsafe {
            let window = hidden_window();
            if window.is_null() {
                return None;
            }
            let surface = Self { window, dc: GetDC(window) };
            let mut descriptor: PIXELFORMATDESCRIPTOR = std::mem::zeroed();
            let size = size_of::<PIXELFORMATDESCRIPTOR>() as u32;
            let usable = DescribePixelFormat(surface.dc, format, size, &mut descriptor) != 0
                && SetPixelFormat(surface.dc, format, &descriptor) != 0;
            usable.then_some(surface)
        }
    }
}

/// Null if Windows refuses.
fn hidden_window() -> HWND {
    const CLASS: &CStr = c"EmulatorSpareSurface";
    static REGISTERED: Once = Once::new();
    // SAFETY: the class name is static and the window procedure is Windows' own.
    unsafe {
        REGISTERED.call_once(|| {
            RegisterClassA(&WNDCLASSA {
                // Drawing needs a handle that no other window is ever given.
                style: CS_OWNDC,
                lpfnWndProc: Some(DefWindowProcA),
                lpszClassName: CLASS.as_ptr().cast(),
                ..std::mem::zeroed()
            });
        });
        CreateWindowExA(
            0, CLASS.as_ptr().cast(), null_mut::<u8>(), WS_POPUP, 0, 0, 1, 1,
            HWND_MESSAGE, null_mut(), null_mut(), null_mut(),
        )
    }
}

impl Drop for SpareSurface {
    fn drop(&mut self) {
        // SAFETY: both handles came from `new`, on this same thread.
        unsafe {
            ReleaseDC(self.window, self.dc);
            DestroyWindow(self.window);
        }
    }
}

/// Stands in for `wglMakeCurrent`.
unsafe extern "system" fn make_current(dc: HDC, context: HGLRC) -> i32 {
    // SAFETY: forwards the caller's own arguments. `wglMakeCurrent` here is this program's
    // import, which was resolved before the redirection and is the real function.
    let (switched, error) = unsafe { (wglMakeCurrent(dc, context), GetLastError()) };
    if switched != 0 {
        if !context.is_null() {
            remember_format(dc);
            // SAFETY: leaves the error code as the switch itself set it.
            unsafe { SetLastError(error) };
        }
        return switched;
    }
    // A busy context is fine where it is, so it must not be taken to another surface.
    if context.is_null() || error == ERROR_BUSY {
        return switched;
    }
    if use_spare_surface(context) {
        log::debug!("Graphics surface {dc:p} is gone (error {error}); using a spare one");
        // SAFETY: only sets this thread's error code.
        unsafe { SetLastError(0) };
        return 1;
    }
    log::warn!("Graphics surface {dc:p} is gone (error {error}) and no spare one fits");
    // SAFETY: gives up the thread's context, so that other threads can still use it.
    unsafe {
        wglMakeCurrent(null_mut(), null_mut());
        SetLastError(error);
    }
    switched
}

/// The pixel format of a surface, or 0 if it is gone.
pub fn pixel_format(dc: HDC) -> i32 {
    // SAFETY: a stale handle only yields 0.
    unsafe { GetPixelFormat(dc) }
}

/// Runs `action` with `context` current on a spare surface. `None` if the context cannot be used,
/// for example because a thread is using it.
///
/// Everything happens on one thread that never ends: apps' threads come and go, and would each
/// have to create a window for this and destroy it again.
pub fn with_context<R: Send + 'static>(
    context: HGLRC,
    format: i32,
    action: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    type Job = Box<dyn FnOnce() + Send>;
    static HELPER: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
    let helper = HELPER.get_or_init(|| {
        let (sender, jobs) = channel::<Job>();
        std::thread::spawn(move || jobs.iter().for_each(|job| job()));
        Mutex::new(sender)
    });
    // SAFETY: only takes the context away from this thread, whose caller is done with it.
    unsafe {
        if wglGetCurrentContext() == context {
            wglMakeCurrent(null_mut(), null_mut());
        }
    }
    let (answer, result) = channel();
    let handle = context as usize;
    let job = Box::new(move || {
        let done = switch_to_spare_surface(handle as HGLRC, &[format]).then(action);
        // SAFETY: leaves the helper thread without a context.
        unsafe { wglMakeCurrent(null_mut(), null_mut()) };
        let _ = answer.send(done);
    });
    helper.lock().ok()?.send(job).ok()?;
    result.recv().ok()?
}

fn remember_format(dc: HDC) {
    let format = pixel_format(dc);
    let mut formats = FORMATS.lock().unwrap();
    if format != 0 && !formats.contains(&format) {
        formats.push(format);
    }
}

fn use_spare_surface(context: HGLRC) -> bool {
    let formats = FORMATS.lock().unwrap().clone();
    switch_to_spare_surface(context, &formats)
}

/// Tries one format after the other.
fn switch_to_spare_surface(context: HGLRC, formats: &[i32]) -> bool {
    // The thread may be ending, with its spare surfaces already gone.
    SPARES
        .try_with(|spares| {
            let Ok(mut spares) = spares.try_borrow_mut() else {
                return false;
            };
            formats.iter().any(|&format| {
                let surface = match spares.entry(format) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => match SpareSurface::new(format) {
                        Some(surface) => entry.insert(surface),
                        None => return false,
                    },
                };
                // SAFETY: the surface belongs to this thread; Windows checks the context.
                unsafe { wglMakeCurrent(surface.dc, context) != 0 }
            })
        })
        .unwrap_or(false)
}

/// Makes later lookups of `name` in `module` return `target`.
///
/// # Safety
/// `module` must be the base address of a loaded 64-bit library, and `target` a function with
/// the signature of the one it replaces.
unsafe fn redirect_export(module: usize, name: &CStr, target: usize) -> Result<(), &'static str> {
    // SAFETY: the loader has checked these headers, and the export tables lie within the module.
    unsafe {
        let headers = module + (*(module as *const IMAGE_DOS_HEADER)).e_lfanew as usize;
        let optional = &(*(headers as *const IMAGE_NT_HEADERS64)).OptionalHeader;
        let table = optional.DataDirectory[IMAGE_DIRECTORY_ENTRY_EXPORT as usize].VirtualAddress;
        let exports = &*((module + table as usize) as *const IMAGE_EXPORT_DIRECTORY);
        let names = (module + exports.AddressOfNames as usize) as *const u32;
        let ordinals = (module + exports.AddressOfNameOrdinals as usize) as *const u16;
        let index = (0..exports.NumberOfNames as usize)
            .find(|&i| CStr::from_ptr((module + *names.add(i) as usize) as *const i8) == name)
            .ok_or("the function to redirect is missing")?;
        let functions = (module + exports.AddressOfFunctions as usize) as *mut u32;
        let entry = functions.add(*ordinals.add(index) as usize);

        let jump = jump_above(module, optional.SizeOfImage as usize, target)?;
        let mut protection = 0;
        if VirtualProtect(entry.cast(), size_of::<u32>(), PAGE_READWRITE, &mut protection) == 0 {
            return Err("the function table is read-only");
        }
        entry.write((jump - module) as u32);
        VirtualProtect(entry.cast(), size_of::<u32>(), protection, &mut protection);
    }
    Ok(())
}

/// Export tables hold 32-bit distances from the module, so the jump must lie close above it.
fn jump_above(module: usize, size: usize, target: usize) -> Result<usize, &'static str> {
    let first = (module + size).next_multiple_of(ALLOCATION_STEP);
    let last = module + u32::MAX as usize - PAGE;
    let mut code = [0x48, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xE0];
    code[2..10].copy_from_slice(&target.to_le_bytes());
    for address in (first..last).step_by(ALLOCATION_STEP) {
        // SAFETY: asks for unused memory at this address; the page is ours if it succeeds.
        unsafe {
            let page = VirtualAlloc(address as _, PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            if page.is_null() {
                continue;
            }
            std::ptr::copy_nonoverlapping(code.as_ptr(), page.cast::<u8>(), JUMP_LEN);
            let mut old = 0;
            if VirtualProtect(page, PAGE, PAGE_EXECUTE_READ, &mut old) == 0 {
                return Err("the jump cannot be made executable");
            }
            return Ok(page as usize);
        }
    }
    Err("no free memory near opengl32.dll")
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use windows_sys::Win32::Graphics::OpenGL::{
        wglCreateContext, wglDeleteContext, ChoosePixelFormat,
        PFD_DRAW_TO_WINDOW, PFD_SUPPORT_OPENGL,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

    type MakeCurrent = unsafe extern "system" fn(HDC, HGLRC) -> i32;

    /// What the graphics library gets when it asks Windows for a function.
    pub fn look_up(name: &CStr) -> unsafe extern "system" fn() -> isize {
        unsafe {
            let module = GetModuleHandleA(c"opengl32.dll".as_ptr().cast());
            GetProcAddress(module, name.as_ptr().cast()).unwrap()
        }
    }

    fn looked_up() -> MakeCurrent {
        unsafe { std::mem::transmute(look_up(c"wglMakeCurrent")) }
    }

    /// A surface like the ones the graphics library draws to, and its pixel format.
    pub fn surface() -> (impl Drop, HDC) {
        let surface = SpareSurface::new(window_format()).unwrap();
        let dc = surface.dc;
        (surface, dc)
    }

    fn window_format() -> i32 {
        unsafe {
            let window = hidden_window();
            let dc = GetDC(window);
            let wanted = PIXELFORMATDESCRIPTOR {
                nSize: size_of::<PIXELFORMATDESCRIPTOR>() as u16,
                nVersion: 1,
                dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL,
                cColorBits: 32,
                ..std::mem::zeroed()
            };
            let format = ChoosePixelFormat(dc, &wanted);
            ReleaseDC(window, dc);
            DestroyWindow(window);
            format
        }
    }

    #[test]
    fn a_lost_surface_does_not_leave_the_shared_context_stuck() {
        install().unwrap();
        let make = looked_up();
        unsafe {
            let surface = SpareSurface::new(window_format()).unwrap();
            let shared = wglCreateContext(surface.dc);
            let app = wglCreateContext(surface.dc);
            assert_ne!(make(surface.dc, shared), 0);

            // The app's own surface is gone when the thread goes back to it.
            let gone = SpareSurface::new(window_format()).unwrap();
            let gone_dc = gone.dc;
            drop(gone);
            assert_ne!(make(gone_dc, app), 0);
            assert_eq!(wglGetCurrentContext(), app);

            let shared_address = shared as usize;
            let other_thread_can_use_it = std::thread::spawn(move || {
                let own = SpareSurface::new(window_format()).unwrap();
                let switched = make(own.dc, shared_address as HGLRC) != 0;
                make(null_mut(), null_mut());
                switched
            });
            assert!(other_thread_can_use_it.join().unwrap());

            make(null_mut(), null_mut());
            wglDeleteContext(app);
            wglDeleteContext(shared);
        }
    }

    #[test]
    fn a_busy_context_is_reported_and_stays_with_its_thread() {
        install().unwrap();
        let make = looked_up();
        unsafe {
            let surface = SpareSurface::new(window_format()).unwrap();
            let context = wglCreateContext(surface.dc);
            assert_ne!(make(surface.dc, context), 0);
            let address = context as usize;
            let taken = std::thread::spawn(move || {
                let own = SpareSurface::new(window_format()).unwrap();
                make(own.dc, address as HGLRC) != 0
            });
            assert!(!taken.join().unwrap());
            assert_eq!(wglGetCurrentContext(), context);
            make(null_mut(), null_mut());
            wglDeleteContext(context);
        }
    }
}
