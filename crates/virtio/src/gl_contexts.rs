//! Reuses drawing contexts, because Intel's driver never gives back the memory of a deleted one.
//!
//! Each context costs 16 MB of graphics memory, however it is created or deleted, and Android
//! makes a new one whenever an app comes back to the screen. Contexts that the graphics library
//! deletes are therefore reset (see `gl_reset`) and handed out again.
//!
//! The library creates all its contexts alike and lets them share their objects with a first
//! one, the root. Only contexts that share with the root are reused.

use crate::gl_guard::{pixel_format, with_context};
use crate::gl_reset;
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{SetLastError, ERROR_INVALID_HANDLE};
use windows_sys::Win32::Graphics::Gdi::HDC;
use windows_sys::Win32::Graphics::OpenGL::{
    glGetString, wglCreateContext, wglDeleteContext, wglShareLists, GL_VENDOR, HGLRC,
};

/// A context handle, kept as a number because handles are plain names that any thread may use.
type Handle = usize;

#[derive(Clone, Copy)]
struct Shared {
    root: Handle,
    /// Tells the root from a later one with the same handle.
    root_number: u64,
    format: i32,
}

#[derive(Default)]
struct Contexts {
    /// Created, but not sharing with anything yet, with their pixel format.
    new: HashMap<Handle, i32>,
    /// The living roots with their numbers, and how many there have been.
    roots: HashMap<Handle, u64>,
    root_count: u64,
    /// In use by the library and fit for reuse.
    in_use: HashMap<Handle, Shared>,
    /// Reset and waiting for the next request.
    spare: Vec<(Handle, Shared)>,
}

impl Contexts {
    /// Takes a spare context. Its future root is not known yet, so there must be only one.
    fn reuse(&mut self, format: i32) -> Option<Handle> {
        let index = self.spare.iter().position(|(_, shared)| shared.format == format)?;
        let root = self.spare[index].1.root_number;
        let mut all = self.in_use.values().chain(self.spare.iter().map(|(_, shared)| shared));
        if !all.all(|shared| shared.root_number == root) {
            return None;
        }
        let (handle, shared) = self.spare.swap_remove(index);
        self.in_use.insert(handle, shared);
        Some(handle)
    }

    fn root_number(&mut self, root: Handle) -> u64 {
        *self.roots.entry(root).or_insert_with(|| {
            self.root_count += 1;
            self.root_count
        })
    }

    /// `false` if the root is gone, which makes the context useless.
    fn keep(&mut self, handle: Handle, shared: Shared) -> bool {
        let useful = self.roots.get(&shared.root) == Some(&shared.root_number);
        if useful {
            self.spare.push((handle, shared));
        }
        useful
    }
}

static SHARING: Mutex<()> = Mutex::new(());
static CONTEXTS: Mutex<Option<Contexts>> = Mutex::new(None);

fn contexts<R>(action: impl FnOnce(&mut Contexts) -> R) -> R {
    let mut guard = CONTEXTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    action(guard.get_or_insert_with(Contexts::default))
}

/// Stands in for `wglCreateContext`.
pub unsafe extern "system" fn create(dc: HDC) -> HGLRC {
    let format = pixel_format(dc);
    if let Some(handle) = contexts(|all| all.reuse(format)) {
        log::debug!("Reusing drawing context {handle:x}");
        // SAFETY: only sets this thread's error code.
        unsafe { SetLastError(0) };
        return handle as HGLRC;
    }
    // SAFETY: forwards the caller's argument to the real function.
    let context = unsafe { wglCreateContext(dc) };
    if !context.is_null() {
        contexts(|all| all.new.insert(context as Handle, format));
    }
    context
}

/// Stands in for `wglShareLists`.
pub unsafe extern "system" fn share(root: HGLRC, context: HGLRC) -> i32 {
    let handle = context as Handle;
    if let Some(shared) = contexts(|all| all.in_use.get(&handle).copied()) {
        // A reused context has shared with the root all along.
        return i32::from(shared.root == root as Handle);
    }
    let done = {
        // Windows calls the root busy if two threads do this at once.
        let _turn = SHARING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // SAFETY: forwards the caller's arguments to the real function.
        unsafe { wglShareLists(root, context) }
    };
    let format = contexts(|all| all.new.remove(&handle));
    if let (true, Some(format)) = (done != 0, format) {
        let reusable = with_context(context, format, || loses_deleted_contexts() && gl_reset::mark_new());
        if reusable == Some(true) {
            contexts(|all| {
                let root = root as Handle;
                let shared = Shared { root, root_number: all.root_number(root), format };
                all.in_use.insert(handle, shared)
            });
        }
    }
    done
}

/// Stands in for `wglDeleteContext`.
pub unsafe extern "system" fn delete(context: HGLRC) -> i32 {
    let handle = context as Handle;
    let known = contexts(|all| {
        if all.spare.iter().any(|(spare, _)| *spare == handle) {
            return None;
        }
        all.new.remove(&handle);
        all.roots.remove(&handle);
        // Without their root, spare contexts are of no use to anyone.
        let (orphans, spare) = std::mem::take(&mut all.spare)
            .into_iter()
            .partition::<Vec<_>, _>(|(_, shared)| shared.root == handle);
        all.spare = spare;
        Some((all.in_use.remove(&handle), orphans))
    });
    let Some((shared, orphans)) = known else {
        // The library has deleted it before.
        // SAFETY: only sets this thread's error code.
        unsafe { SetLastError(ERROR_INVALID_HANDLE) };
        return 0;
    };
    for (orphan, _) in orphans {
        // SAFETY: nobody else knows this context any more.
        unsafe { wglDeleteContext(orphan as HGLRC) };
    }
    if let Some(shared) = shared {
        let is_new = with_context(context, shared.format, gl_reset::reset) == Some(true);
        if is_new && contexts(|all| all.keep(handle, shared)) {
            // SAFETY: only sets this thread's error code.
            unsafe { SetLastError(0) };
            return 1;
        }
        log::debug!("Drawing context {handle:x} cannot be reused");
    }
    // SAFETY: forwards the caller's argument to the real function.
    unsafe { wglDeleteContext(context) }
}

fn loses_deleted_contexts() -> bool {
    // SAFETY: with a current context this is a constant string, or null.
    let vendor = unsafe { glGetString(GL_VENDOR) };
    // SAFETY: see above; checked for null first.
    !vendor.is_null() && unsafe { CStr::from_ptr(vendor.cast()) }.to_string_lossy().contains("Intel")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gl_guard::{install, tests::{look_up, surface}};
    use std::ptr::null_mut;
    use windows_sys::Win32::Graphics::OpenGL::{glClear, glFinish, wglMakeCurrent, GL_COLOR_BUFFER_BIT};
    use windows_sys::Win32::System::Performance::*;

    type Create = unsafe extern "system" fn(HDC) -> HGLRC;
    type Share = unsafe extern "system" fn(HGLRC, HGLRC) -> i32;
    type Delete = unsafe extern "system" fn(HGLRC) -> i32;

    /// The tests would otherwise get each other's contexts.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    fn looked_up() -> (Create, Share, Delete) {
        unsafe {
            (
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Create>(look_up(c"wglCreateContext")),
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Share>(look_up(c"wglShareLists")),
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Delete>(look_up(c"wglDeleteContext")),
            )
        }
    }

    /// Graphics memory of this process in MB, as Task Manager shows it.
    fn graphics_memory() -> f64 {
        let path: Vec<u16> = format!("\\GPU Process Memory(pid_{}_*)\\Shared Usage\0", std::process::id())
            .encode_utf16()
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(500));
        unsafe {
            let (mut query, mut counter) = (0, 0);
            assert_eq!(PdhOpenQueryW(std::ptr::null(), 0, &mut query), 0);
            assert_eq!(PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter), 0);
            assert_eq!(PdhCollectQueryData(query), 0);
            let (mut size, mut count) = (0, 0);
            PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, null_mut());
            let mut buffer = vec![0u64; size as usize / 8 + 1];
            let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            assert_eq!(PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, items), 0);
            let total = (0..count as usize).map(|i| (*items.add(i)).FmtValue.Anonymous.doubleValue).sum::<f64>();
            PdhCloseQuery(query);
            total / 1048576.0
        }
    }

    #[test]
    fn opening_and_closing_apps_does_not_use_up_graphics_memory() {
        const APPS: usize = 20;
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        install().unwrap();
        let (create, share, delete) = looked_up();
        let (_surface, dc) = surface();
        unsafe {
            let root = create(dc);
            let open_and_close_app = || {
                let app = create(dc);
                assert_ne!(share(root, app), 0);
                assert_ne!(wglMakeCurrent(dc, app), 0);
                glClear(GL_COLOR_BUFFER_BIT);
                glFinish();
                assert_ne!(wglMakeCurrent(dc, root), 0);
                assert_ne!(delete(app), 0);
            };
            open_and_close_app();
            let before = graphics_memory();
            (0..APPS).for_each(|_| open_and_close_app());
            let growth = graphics_memory() - before;
            wglMakeCurrent(null_mut(), null_mut());
            delete(root);
            println!("grew by {growth:.1} MB");
            assert!(growth < 100.0, "{APPS} apps left {growth:.0} MB behind");
        }
    }

    #[test]
    fn two_apps_at_once_get_different_contexts() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        install().unwrap();
        let (create, share, delete) = looked_up();
        let (_surface, dc) = surface();
        unsafe {
            let root = create(dc);
            let (first, second) = (create(dc), create(dc));
            assert_ne!(share(root, first), 0);
            assert_ne!(share(root, second), 0);
            assert_ne!(first, second);
            assert_ne!(delete(first), 0);
            let third = create(dc);
            assert_ne!(third, second);
            assert_eq!(third, first, "the closed app's context was not reused");
            assert_ne!(share(root, third), 0);
            for context in [second, third, root] {
                assert_ne!(delete(context), 0);
            }
        }
    }

    #[test]
    fn a_closed_context_cannot_be_closed_again_or_outlive_its_root() {
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        install().unwrap();
        let (create, share, delete) = looked_up();
        let (_surface, dc) = surface();
        unsafe {
            let root = create(dc);
            let (first, second) = (create(dc), create(dc));
            assert_ne!(share(root, first), 0);
            assert_ne!(share(root, second), 0);
            assert_ne!(delete(first), 0);
            assert_eq!(delete(first), 0);
            assert_ne!(delete(root), 0);
            assert_ne!(delete(second), 0);
            assert!(contexts(|all| all.spare.is_empty()));
        }
    }

    /// Android starts and ends several apps at once, each on its own short-lived threads.
    #[test]
    fn many_apps_can_open_and_close_at_the_same_time() {
        const AT_ONCE: usize = 6;
        const ROUNDS: usize = 25;
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        install().unwrap();
        let (create, share, delete) = looked_up();
        let (_surface, dc) = surface();
        let root = unsafe { create(dc) } as Handle;
        let open_and_close_app = move || unsafe {
            let (_surface, dc) = surface();
            let app = create(dc);
            let shared = share(root as HGLRC, app);
            assert_ne!(shared, 0, "error {}", std::io::Error::last_os_error());
            assert_ne!(wglMakeCurrent(dc, app), 0);
            glClear(GL_COLOR_BUFFER_BIT);
            glFinish();
            assert_ne!(wglMakeCurrent(null_mut(), null_mut()), 0);
            assert_ne!(delete(app), 0);
        };
        for _ in 0..ROUNDS {
            let apps: Vec<_> = (0..AT_ONCE).map(|_| std::thread::spawn(open_and_close_app)).collect();
            for app in apps {
                app.join().unwrap();
            }
        }
        unsafe { delete(root as HGLRC) };
    }
}
