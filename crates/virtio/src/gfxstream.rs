use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW, SetDllDirectoryW};

// Official AOSP `virtio-gpu-gfxstream-renderer.h` constants
pub const STREAM_RENDERER_PARAM_USER_DATA: u64 = 1;
pub const STREAM_RENDERER_PARAM_RENDERER_FLAGS: u64 = 2;
pub const STREAM_RENDERER_PARAM_FENCE_CALLBACK: u64 = 3;
pub const STREAM_RENDERER_PARAM_WIN0_WIDTH: u64 = 4;
pub const STREAM_RENDERER_PARAM_WIN0_HEIGHT: u64 = 5;
pub const STREAM_RENDERER_PARAM_DEBUG_CALLBACK: u64 = 6;
pub const STREAM_RENDERER_PARAM_RENDERER_FEATURES: u64 = 11;

pub const STREAM_RENDERER_FLAGS_USE_EGL_BIT: u64 = 1 << 0;
pub const STREAM_RENDERER_FLAGS_USE_SURFACELESS_BIT: u64 = 1 << 3;
pub const STREAM_RENDERER_FLAGS_USE_GLES_BIT: u64 = 1 << 4;
pub const STREAM_RENDERER_FLAGS_USE_VK_BIT: u64 = 1 << 5;

pub const STREAM_RENDERER_FLAG_FENCE: u32 = 1 << 0;
pub const STREAM_RENDERER_FLAG_FENCE_RING_IDX: u32 = 1 << 1;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IoVec {
    pub iov_base: *mut c_void,
    pub iov_len: usize,
}

unsafe impl Send for IoVec {}
unsafe impl Sync for IoVec {}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StreamRendererBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StreamRendererResourceCreateArgs {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct StreamRendererFence {
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StreamRendererParam {
    pub key: u64,
    pub value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StreamRendererCommand {
    pub ctx_id: u32,
    pub cmd_size: u32,
    pub cmd: *const u8,
    pub num_in_fences: u32,
    pub fences: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StreamRendererDebug {
    pub debug_type: u32,
    pub message: *const c_char,
}

type FnInit = unsafe extern "C" fn(*mut StreamRendererParam, u64) -> c_int;
type FnTeardown = unsafe extern "C" fn();
type FnSetupWindow =
    unsafe extern "C" fn(*mut c_void, i32, i32, i32, i32, i32, i32);
type FnGetCapSet = unsafe extern "C" fn(u32, *mut u32, *mut u32);
type FnFillCaps = unsafe extern "C" fn(u32, u32, *mut c_void);
type FnContextCreate = unsafe extern "C" fn(u32, u32, *const c_char, u32) -> c_int;
type FnContextDestroy = unsafe extern "C" fn(u32);
type FnResourceCreate =
    unsafe extern "C" fn(*mut StreamRendererResourceCreateArgs, *mut IoVec, u32) -> c_int;
type FnResourceUnref = unsafe extern "C" fn(u32);
type FnResourceAttachIov = unsafe extern "C" fn(c_int, *mut IoVec, c_int) -> c_int;
type FnResourceDetachIov = unsafe extern "C" fn(c_int, *mut *mut IoVec, *mut c_int);
type FnCtxAttachResource = unsafe extern "C" fn(c_int, c_int);
type FnCtxDetachResource = unsafe extern "C" fn(c_int, c_int);
type FnSubmitCmd = unsafe extern "C" fn(*const StreamRendererCommand) -> c_int;
type FnTransferReadIov =
    unsafe extern "C" fn(u32, u32, u32, u32, u32, *mut StreamRendererBox, u64, *mut IoVec, c_int) -> c_int;
type FnTransferWriteIov =
    unsafe extern "C" fn(u32, u32, c_int, u32, u32, *mut StreamRendererBox, u64, *mut IoVec, c_uint) -> c_int;
type FnFlush = unsafe extern "C" fn(u32);
type FnCreateFence = unsafe extern "C" fn(*const StreamRendererFence) -> c_int;

pub type FenceHandler = Arc<dyn Fn(StreamRendererFence) + Send + Sync>;

struct CallbackBox {
    on_fence: Mutex<Option<FenceHandler>>,
}

unsafe extern "C" fn raw_fence_cb(user_data: *mut c_void, fence: *const StreamRendererFence) {
    if user_data.is_null() || fence.is_null() {
        return;
    }
    let cb_box = unsafe { &*(user_data as *const CallbackBox) };
    let f = unsafe { *fence };
    let handler = cb_box.on_fence.lock().unwrap().clone();
    if let Some(h) = handler {
        h(f);
    }
}

unsafe extern "C" fn raw_debug_cb(_user_data: *mut c_void, dbg: *const StreamRendererDebug) {
    if dbg.is_null() {
        return;
    }
    let d = unsafe { &*dbg };
    if d.message.is_null() {
        return;
    }
    let msg = unsafe { CStr::from_ptr(d.message) }.to_string_lossy();
    let msg = msg.trim();
    match d.debug_type {
        1 => log::error!("[gfxstream] {msg}"),
        2 => log::warn!("[gfxstream] {msg}"),
        3 => log::info!("[gfxstream] {msg}"),
        _ => log::debug!("[gfxstream] {msg}"),
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

unsafe fn load_sym<T>(module: HMODULE, name: &[u8]) -> Result<T, String> {
    let ptr = unsafe { GetProcAddress(module, name.as_ptr()) };
    match ptr {
        Some(f) => Ok(unsafe { std::mem::transmute_copy(&f) }),
        None => Err(format!(
            "Missing symbol {} in libgfxstream_backend.dll",
            String::from_utf8_lossy(name)
        )),
    }
}

/// Safe dynamic wrapper around Google's `libgfxstream_backend.dll`.
pub struct GfxstreamBackend {
    module: HMODULE,
    cb_box: Box<CallbackBox>,
    fn_teardown: FnTeardown,
    fn_setup_window: FnSetupWindow,
    fn_get_cap_set: FnGetCapSet,
    fn_fill_caps: FnFillCaps,
    fn_context_create: FnContextCreate,
    fn_context_destroy: FnContextDestroy,
    fn_resource_create: FnResourceCreate,
    fn_resource_unref: FnResourceUnref,
    fn_resource_attach_iov: FnResourceAttachIov,
    fn_resource_detach_iov: FnResourceDetachIov,
    fn_ctx_attach_resource: FnCtxAttachResource,
    fn_ctx_detach_resource: FnCtxDetachResource,
    fn_submit_cmd: FnSubmitCmd,
    fn_transfer_read_iov: FnTransferReadIov,
    fn_transfer_write_iov: FnTransferWriteIov,
    fn_flush: FnFlush,
    fn_create_fence: FnCreateFence,
}

unsafe impl Send for GfxstreamBackend {}
unsafe impl Sync for GfxstreamBackend {}

impl GfxstreamBackend {
    pub fn load_and_init(
        emu_lib64_dir: &Path,
        width: u32,
        height: u32,
        headless: bool,
    ) -> Result<Self, String> {
        // Ensure PATH and DLL search directory include emu_lib64 + gles_angle + gles_swiftshader
        let mut path_entries = vec![emu_lib64_dir.to_path_buf()];
        for sub in ["gles_angle", "gles_swiftshader", "vulkan"] {
            let p = emu_lib64_dir.join(sub);
            if p.is_dir() {
                path_entries.push(p);
            }
        }
        // The C++ runtime that the library needs; not every PC has its own.
        path_entries.extend(emu_lib64_dir.parent().map(Path::to_path_buf));
        let existing_path = std::env::var_os("PATH").unwrap_or_default();
        let mut new_path = std::ffi::OsString::new();
        for p in &path_entries {
            new_path.push(p.as_os_str());
            new_path.push(";");
        }
        new_path.push(&existing_path);
        unsafe { std::env::set_var("PATH", &new_path) };

        let dir_wide = to_wide_null(emu_lib64_dir.as_os_str());
        unsafe { SetDllDirectoryW(dir_wide.as_ptr()) };

        let dll_path = emu_lib64_dir.join("libgfxstream_backend.dll");
        let dll_wide = to_wide_null(dll_path.as_os_str());
        if let Err(reason) = crate::gl_guard::install() {
            log::warn!("The screen may go black while apps run: {reason}");
        }
        let module = unsafe { LoadLibraryW(dll_wide.as_ptr()) };
        if module.is_null() {
            return Err(format!(
                "LoadLibraryW failed for {:?} (check dependencies in {:?})",
                dll_path, emu_lib64_dir
            ));
        }

        let fn_init: FnInit = unsafe { load_sym(module, b"stream_renderer_init\0")? };
        let fn_teardown: FnTeardown = unsafe { load_sym(module, b"stream_renderer_teardown\0")? };
        let fn_setup_window: FnSetupWindow =
            unsafe { load_sym(module, b"gfxstream_backend_setup_window\0")? };
        let fn_get_cap_set: FnGetCapSet =
            unsafe { load_sym(module, b"stream_renderer_get_cap_set\0")? };
        let fn_fill_caps: FnFillCaps = unsafe { load_sym(module, b"stream_renderer_fill_caps\0")? };
        let fn_context_create: FnContextCreate =
            unsafe { load_sym(module, b"stream_renderer_context_create\0")? };
        let fn_context_destroy: FnContextDestroy =
            unsafe { load_sym(module, b"stream_renderer_context_destroy\0")? };
        let fn_resource_create: FnResourceCreate =
            unsafe { load_sym(module, b"stream_renderer_resource_create\0")? };
        let fn_resource_unref: FnResourceUnref =
            unsafe { load_sym(module, b"stream_renderer_resource_unref\0")? };
        let fn_resource_attach_iov: FnResourceAttachIov =
            unsafe { load_sym(module, b"stream_renderer_resource_attach_iov\0")? };
        let fn_resource_detach_iov: FnResourceDetachIov =
            unsafe { load_sym(module, b"stream_renderer_resource_detach_iov\0")? };
        let fn_ctx_attach_resource: FnCtxAttachResource =
            unsafe { load_sym(module, b"stream_renderer_ctx_attach_resource\0")? };
        let fn_ctx_detach_resource: FnCtxDetachResource =
            unsafe { load_sym(module, b"stream_renderer_ctx_detach_resource\0")? };
        let fn_submit_cmd: FnSubmitCmd =
            unsafe { load_sym(module, b"stream_renderer_submit_cmd\0")? };
        let fn_transfer_read_iov: FnTransferReadIov =
            unsafe { load_sym(module, b"stream_renderer_transfer_read_iov\0")? };
        let fn_transfer_write_iov: FnTransferWriteIov =
            unsafe { load_sym(module, b"stream_renderer_transfer_write_iov\0")? };
        let fn_flush: FnFlush = unsafe { load_sym(module, b"stream_renderer_flush\0")? };
        let fn_create_fence: FnCreateFence =
            unsafe { load_sym(module, b"stream_renderer_create_fence\0")? };

        let cb_box = Box::new(CallbackBox {
            on_fence: Mutex::new(None),
        });
        let user_data_ptr = (&*cb_box as *const CallbackBox) as u64;

        let mut flags = STREAM_RENDERER_FLAGS_USE_GLES_BIT | STREAM_RENDERER_FLAGS_USE_VK_BIT;
        if headless {
            flags |= STREAM_RENDERER_FLAGS_USE_SURFACELESS_BIT;
        }

        let features_cstr = CString::new(
            // Without RefCountPipe the library counts references itself; see `HostStream`.
            "RefCountPipe:disabled,HostComposition:enabled,GlesDynamicVersion:enabled,VirtioGpuNext:enabled,VirtioGpuNativeSync:enabled",
        )
        .unwrap();

        let mut params = [
            StreamRendererParam {
                key: STREAM_RENDERER_PARAM_USER_DATA,
                value: user_data_ptr,
            },
            StreamRendererParam {
                key: STREAM_RENDERER_PARAM_RENDERER_FLAGS,
                value: flags,
            },
            StreamRendererParam {
                key: STREAM_RENDERER_PARAM_FENCE_CALLBACK,
                value: raw_fence_cb as *const () as u64,
            },
            StreamRendererParam {
                key: STREAM_RENDERER_PARAM_WIN0_WIDTH,
                value: width as u64,
            },
            StreamRendererParam {
                key: STREAM_RENDERER_PARAM_WIN0_HEIGHT,
                value: height as u64,
            },
            StreamRendererParam {
                key: STREAM_RENDERER_PARAM_DEBUG_CALLBACK,
                value: raw_debug_cb as *const () as u64,
            },
            StreamRendererParam {
                key: STREAM_RENDERER_PARAM_RENDERER_FEATURES,
                value: features_cstr.as_ptr() as u64,
            },
        ];

        let rc = unsafe { fn_init(params.as_mut_ptr(), params.len() as u64) };
        if rc != 0 {
            unsafe { FreeLibrary(module) };
            return Err(format!("stream_renderer_init failed with rc={rc}"));
        }

        Ok(Self {
            module,
            cb_box,
            fn_teardown,
            fn_setup_window,
            fn_get_cap_set,
            fn_fill_caps,
            fn_context_create,
            fn_context_destroy,
            fn_resource_create,
            fn_resource_unref,
            fn_resource_attach_iov,
            fn_resource_detach_iov,
            fn_ctx_attach_resource,
            fn_ctx_detach_resource,
            fn_submit_cmd,
            fn_transfer_read_iov,
            fn_transfer_write_iov,
            fn_flush,
            fn_create_fence,
        })
    }

    pub fn set_fence_handler(&self, handler: FenceHandler) {
        *self.cb_box.on_fence.lock().unwrap() = Some(handler);
    }

    pub fn setup_window(
        &self,
        hwnd: *mut c_void,
        win_x: i32,
        win_y: i32,
        win_w: i32,
        win_h: i32,
        fb_w: i32,
        fb_h: i32,
    ) {
        log::info!(
            "gfxstream_backend_setup_window(hwnd={:?}, rect=({},{} {}x{}), fb={}x{})",
            hwnd,
            win_x,
            win_y,
            win_w,
            win_h,
            fb_w,
            fb_h
        );
        unsafe {
            (self.fn_setup_window)(hwnd, win_x, win_y, win_w, win_h, fb_w, fb_h);
        }
    }

    pub fn get_cap_set(&self, capset_id: u32) -> (u32, u32) {
        let mut max_ver = 0u32;
        let mut max_size = 0u32;
        unsafe { (self.fn_get_cap_set)(capset_id, &mut max_ver, &mut max_size) };
        (max_ver, max_size)
    }

    pub fn fill_caps(&self, capset_id: u32, version: u32, buf: &mut [u8]) {
        unsafe { (self.fn_fill_caps)(capset_id, version, buf.as_mut_ptr().cast()) };
    }

    pub fn context_create(&self, ctx_id: u32, name: &[u8], context_init: u32) -> i32 {
        unsafe {
            (self.fn_context_create)(
                ctx_id,
                name.len() as u32,
                name.as_ptr().cast(),
                context_init,
            )
        }
    }

    pub fn context_destroy(&self, ctx_id: u32) {
        unsafe { (self.fn_context_destroy)(ctx_id) };
    }

    pub fn resource_create(&self, mut args: StreamRendererResourceCreateArgs) -> i32 {
        unsafe { (self.fn_resource_create)(&mut args, null_mut(), 0) }
    }

    pub fn resource_unref(&self, res_id: u32) {
        unsafe { (self.fn_resource_unref)(res_id) };
    }

    pub fn resource_attach_iov(&self, res_id: u32, iovs: &mut [IoVec]) -> i32 {
        unsafe {
            (self.fn_resource_attach_iov)(
                res_id as c_int,
                iovs.as_mut_ptr(),
                iovs.len() as c_int,
            )
        }
    }

    pub fn resource_detach_iov(&self, res_id: u32) {
        let mut ptr: *mut IoVec = null_mut();
        let mut cnt: c_int = 0;
        unsafe { (self.fn_resource_detach_iov)(res_id as c_int, &mut ptr, &mut cnt) };
    }

    pub fn ctx_attach_resource(&self, ctx_id: u32, res_id: u32) {
        unsafe { (self.fn_ctx_attach_resource)(ctx_id as c_int, res_id as c_int) };
    }

    pub fn ctx_detach_resource(&self, ctx_id: u32, res_id: u32) {
        unsafe { (self.fn_ctx_detach_resource)(ctx_id as c_int, res_id as c_int) };
    }

    pub fn submit_cmd(&self, ctx_id: u32, cmd: &[u8]) -> i32 {
        let sc = StreamRendererCommand {
            ctx_id,
            cmd_size: cmd.len() as u32,
            cmd: cmd.as_ptr(),
            num_in_fences: 0,
            fences: null(),
        };
        unsafe { (self.fn_submit_cmd)(&sc) }
    }

    pub fn transfer_read_iov(
        &self,
        res_id: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        mut b: StreamRendererBox,
        offset: u64,
    ) -> i32 {
        unsafe {
            (self.fn_transfer_read_iov)(
                res_id,
                ctx_id,
                level,
                stride,
                layer_stride,
                &mut b,
                offset,
                null_mut(),
                0,
            )
        }
    }

    pub fn transfer_write_iov(
        &self,
        res_id: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        mut b: StreamRendererBox,
        offset: u64,
    ) -> i32 {
        unsafe {
            (self.fn_transfer_write_iov)(
                res_id,
                ctx_id,
                level as c_int,
                stride,
                layer_stride,
                &mut b,
                offset,
                null_mut(),
                0,
            )
        }
    }

    /// Write an arbitrary host byte slice into a VirtIO-GPU PIPE resource at `[box_x, box_x + data.len())`
    /// without mutating guest backing memory. Used to translate `OP_rcUpdateColorBufferDMA` into inline
    /// `OP_rcUpdateColorBuffer` for CPU software-rendered Android surfaces (e.g. `GrantPermissionsActivity`).
    pub fn transfer_write_iov_with_slice(
        &self,
        res_id: u32,
        ctx_id: u32,
        box_x: u32,
        data: &[u8],
    ) -> i32 {
        if data.is_empty() {
            return 0;
        }
        let mut b = StreamRendererBox {
            x: box_x,
            y: 0,
            z: 0,
            w: data.len() as u32,
            h: 1,
            d: 1,
        };
        let mut iovs = [
            IoVec {
                iov_base: null_mut(),
                iov_len: box_x as usize,
            },
            IoVec {
                iov_base: data.as_ptr() as *mut c_void,
                iov_len: data.len(),
            },
        ];
        let (iov_ptr, iov_cnt) = if box_x == 0 {
            (&mut iovs[1] as *mut IoVec, 1u32)
        } else {
            (iovs.as_mut_ptr(), 2u32)
        };
        unsafe {
            (self.fn_transfer_write_iov)(
                res_id,
                ctx_id,
                0,
                0,
                0,
                &mut b,
                0,
                iov_ptr,
                iov_cnt,
            )
        }
    }

    pub fn flush(&self, res_id: u32) {
        unsafe { (self.fn_flush)(res_id) };
    }

    pub fn create_fence(&self, fence: StreamRendererFence) -> i32 {
        unsafe { (self.fn_create_fence)(&fence) }
    }
}

impl Drop for GfxstreamBackend {
    fn drop(&mut self) {
        *self.cb_box.on_fence.lock().unwrap() = None;
        unsafe {
            (self.fn_teardown)();
            FreeLibrary(self.module);
        }
    }
}
