use crate::gfxstream::{
    GfxstreamBackend, IoVec, StreamRendererBox, StreamRendererFence,
    StreamRendererResourceCreateArgs, STREAM_RENDERER_FLAG_FENCE,
    STREAM_RENDERER_FLAG_FENCE_RING_IDX,
};
use crate::host_stream::HostStream;
use crate::pci::VirtioDevice;
use crate::queue::{Descriptor, VirtQueue, VirtioMem};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

// VirtIO-GPU feature bits
const VIRTIO_GPU_F_VIRGL: u64 = 1 << 0;
const VIRTIO_GPU_F_CONTEXT_INIT: u64 = 1 << 4;

// VirtIO-GPU 2D command types
const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x0102;
const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const VIRTIO_GPU_CMD_GET_CAPSET_INFO: u32 = 0x0108;
const VIRTIO_GPU_CMD_GET_CAPSET: u32 = 0x0109;

// VirtIO-GPU 3D command types
const VIRTIO_GPU_CMD_CTX_CREATE: u32 = 0x0200;
const VIRTIO_GPU_CMD_CTX_DESTROY: u32 = 0x0201;
const VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
const VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
const VIRTIO_GPU_CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
const VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const VIRTIO_GPU_CMD_SUBMIT_3D: u32 = 0x0207;

// Cursor commands
const VIRTIO_GPU_CMD_UPDATE_CURSOR: u32 = 0x0300;
const VIRTIO_GPU_CMD_MOVE_CURSOR: u32 = 0x0301;

// Response types
const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1202;

// Header flags
const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
const VIRTIO_GPU_FLAG_INFO_RING_IDX: u32 = 1 << 1;

// Pixel formats (2D fallback mode)
const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;
const VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM: u32 = 3;
const VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM: u32 = 4;
const VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM: u32 = 67;
const VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM: u32 = 68;
const VIRTIO_GPU_FORMAT_A8B8G8R8_UNORM: u32 = 121;
const VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM: u32 = 134;

// VirtIO-GPU PIPE_BUFFER attributes used by Android's `VirtioGpuPipeStream`
const PIPE_BUFFER_TARGET: u32 = 0;
const VIRGL_FORMAT_R8_UNORM: u32 = 64;
const VIRGL_BIND_CUSTOM: u32 = 1 << 17;

// Goldfish RenderControl opcodes on `pipe:opengles`
const OP_RC_UPDATE_COLOR_BUFFER: u32 = 10024;
const OP_RC_UPDATE_COLOR_BUFFER_DMA: u32 = 10034;

/// Capset IDs supported by `libgfxstream_backend.dll` (verified via stream_renderer_get_cap_set).
const GFXSTREAM_CAPSET_IDS: [u32; 3] = [
    3, // CAPSET_GFXSTREAM_VULKAN
    8, // CAPSET_GFXSTREAM_GLES
    9, // CAPSET_GFXSTREAM_COMPOSER
];

/// Callback invoked whenever 2D fallback mode flushes a scanout frame (0x00RRGGBB pixels).
pub trait FrameCallback: Send + Sync {
    fn on_frame(&self, width: u32, height: u32, pixels_xrgb: &[u32]);
}

struct Resource2d {
    width: u32,
    height: u32,
    format: u32,
    pixels: Vec<u8>,
    backing: Vec<(u64, u32)>,
}

struct PendingFence {
    fence_id: u64,
    ctx_id: u32,
    ring_idx: u8,
    has_ring_idx: bool,
    head_index: u16,
    resp_descs: Vec<Descriptor>,
    resp_bytes: Vec<u8>,
}

/// Per-resource parser for Android's `VirtioGpuPipeStream` (`pipe:opengles`).
///
/// Android 13's `mapper@3.0-impl-ranchu.so` uploads CPU software-rendered buffers
/// (such as `GrantPermissionsActivity` and software `Canvas` views) by writing pixels into
/// `GoldfishAddressSpace` BAR1 and issuing `OP_rcUpdateColorBufferDMA` (opcode 10034) with the
/// BAR1 guest physical address. Because standalone `libgfxstream_backend.dll` (`stream_renderer_*`)
/// has no `emugl_dma_ops` callback registered, `getDmaForReading(gpa)` returns NULL and CPU-drawn
/// windows appear 100% transparent.
///
/// This rewriter intercepts `OP_rcUpdateColorBufferDMA` on `pipe:opengles` streams, reads the
/// pixel bytes directly from guest physical memory (including `GoldfishAddressSpace` BAR1), and
/// replaces the command inline with `OP_rcUpdateColorBuffer` (opcode 10024) — whose wire reply
/// (4-byte `int` + optional ChecksumCalculator v1 trailer) is bit-for-bit identical.
struct PipeStreamState {
    res_width: u32,
    phase: PipePhase,
}

enum PipePhase {
    AwaitServiceName(Vec<u8>),
    OpenGles(OpenGlesParser),
    Passthrough,
}

struct OpenGlesParser {
    /// Leading 4-byte `flags` word sent once at the start of every `pipe:opengles` stream.
    flags_remaining: usize,
    /// Remaining payload bytes of a non-DMA packet we are skipping over in O(1).
    skip_remaining: usize,
    /// Partial 8-byte `[opcode: u32, packet_len: u32]` header if split across transfers.
    hdr_buf: [u8; 8],
    hdr_len: usize,
    /// Buffered `OP_rcUpdateColorBufferDMA` packet (52 bytes without checksum, 60 with v1 checksum).
    dma_buf: Vec<u8>,
    dma_expected: usize,
}

impl OpenGlesParser {
    fn new() -> Self {
        Self {
            flags_remaining: 4,
            skip_remaining: 0,
            hdr_buf: [0u8; 8],
            hdr_len: 0,
            dma_buf: Vec::new(),
            dma_expected: 0,
        }
    }
}

enum PipeRewriteResult {
    /// No DMA packets found; caller can invoke fast-path zero-copy `transfer_write_iov`.
    Passthrough,
    /// Rewritten stream bytes to send in chunks via `transfer_write_iov_with_slice`.
    Rewritten(Vec<u8>),
}

impl PipeStreamState {
    fn new(res_width: u32) -> Self {
        Self {
            res_width,
            phase: PipePhase::AwaitServiceName(Vec::with_capacity(32)),
        }
    }

    fn process(&mut self, input: &[u8], mem: &dyn VirtioMem) -> PipeRewriteResult {
        if input.is_empty() {
            return PipeRewriteResult::Passthrough;
        }
        match &mut self.phase {
            PipePhase::Passthrough => PipeRewriteResult::Passthrough,
            PipePhase::AwaitServiceName(buf) => {
                for (idx, &b) in input.iter().enumerate() {
                    buf.push(b);
                    if b == 0 {
                        if buf.as_slice() == b"pipe:opengles\0" {
                            let mut parser = OpenGlesParser::new();
                            let trailing = &input[idx + 1..];
                            let res = if trailing.is_empty() {
                                PipeRewriteResult::Passthrough
                            } else {
                                match Self::process_opengles(&mut parser, trailing, mem) {
                                    PipeRewriteResult::Passthrough => PipeRewriteResult::Passthrough,
                                    PipeRewriteResult::Rewritten(rest) => {
                                        let mut full = Vec::with_capacity(idx + 1 + rest.len());
                                        full.extend_from_slice(&input[..idx + 1]);
                                        full.extend_from_slice(&rest);
                                        PipeRewriteResult::Rewritten(full)
                                    }
                                }
                            };
                            self.phase = PipePhase::OpenGles(parser);
                            return res;
                        } else {
                            self.phase = PipePhase::Passthrough;
                            return PipeRewriteResult::Passthrough;
                        }
                    }
                    if buf.len() > 64 {
                        self.phase = PipePhase::Passthrough;
                        return PipeRewriteResult::Passthrough;
                    }
                }
                PipeRewriteResult::Passthrough
            }
            PipePhase::OpenGles(parser) => {
                let res = Self::process_opengles(parser, input, mem);
                if matches!(res, PipeRewriteResult::Passthrough) && parser.flags_remaining == usize::MAX {
                    self.phase = PipePhase::Passthrough;
                }
                res
            }
        }
    }

    fn process_opengles(
        p: &mut OpenGlesParser,
        input: &[u8],
        mem: &dyn VirtioMem,
    ) -> PipeRewriteResult {
        let mut pos = 0usize;
        let mut out: Option<Vec<u8>> = None;

        // Helper to lazily materialize `out` with all preceding untouched bytes from `input[..up_to]`.
        fn ensure_out<'a>(
            out: &'a mut Option<Vec<u8>>,
            input: &[u8],
            up_to: usize,
        ) -> &'a mut Vec<u8> {
            out.get_or_insert_with(|| {
                let mut v = Vec::with_capacity(input.len() + 64);
                v.extend_from_slice(&input[..up_to]);
                v
            })
        }

        while pos < input.len() {
            // 1. Leading 4-byte `flags` field on `pipe:opengles`
            if p.flags_remaining > 0 {
                let take = p.flags_remaining.min(input.len() - pos);
                if let Some(ref mut v) = out {
                    v.extend_from_slice(&input[pos..pos + take]);
                }
                p.flags_remaining -= take;
                pos += take;
                continue;
            }

            // 2. Currently accumulating an `OP_rcUpdateColorBufferDMA` packet
            if p.dma_expected > 0 {
                let need = p.dma_expected - p.dma_buf.len();
                let take = need.min(input.len() - pos);
                // Ensure we are in rewritten mode (hold back these DMA bytes)
                let _ = ensure_out(&mut out, input, pos);
                p.dma_buf.extend_from_slice(&input[pos..pos + take]);
                pos += take;
                if p.dma_buf.len() == p.dma_expected {
                    let v = out.as_mut().unwrap();
                    rewrite_dma_packet(&p.dma_buf, mem, v);
                    p.dma_buf.clear();
                    p.dma_expected = 0;
                }
                continue;
            }

            // 3. Skipping remaining payload bytes of a non-DMA packet
            if p.skip_remaining > 0 {
                let take = p.skip_remaining.min(input.len() - pos);
                if let Some(ref mut v) = out {
                    v.extend_from_slice(&input[pos..pos + take]);
                }
                p.skip_remaining -= take;
                pos += take;
                continue;
            }

            // 4. Accumulating the 8-byte `[opcode: u32, packet_len: u32]` header
            let hdr_start_pos = pos;
            let had_partial_hdr = p.hdr_len > 0;
            let need = 8 - p.hdr_len;
            let take = need.min(input.len() - pos);
            p.hdr_buf[p.hdr_len..p.hdr_len + take].copy_from_slice(&input[pos..pos + take]);
            p.hdr_len += take;
            pos += take;

            if p.hdr_len < 8 {
                // Hold back partial header bytes until the next transfer completes the 8-byte header
                let _ = ensure_out(&mut out, input, hdr_start_pos);
                break;
            }
            if had_partial_hdr {
                // Previous transfer held back the first bytes of `p.hdr_buf`, so we must emit
                // the full 8-byte header (if non-DMA) or rewrite it (if DMA) via `out`.
                let _ = ensure_out(&mut out, input, hdr_start_pos);
            }

            let opcode = u32::from_le_bytes(p.hdr_buf[0..4].try_into().unwrap());
            let pkt_len = u32::from_le_bytes(p.hdr_buf[4..8].try_into().unwrap()) as usize;
            p.hdr_len = 0;

            if pkt_len < 8 {
                // Unexpected framing desync; safely flush and fall back to passthrough
                log::warn!(
                    "virtio-gpu: pipe:opengles invalid packet_len={pkt_len} (opcode={opcode}); disabling DMA rewriter on stream"
                );
                p.flags_remaining = usize::MAX;
                if let Some(ref mut v) = out {
                    v.extend_from_slice(&p.hdr_buf);
                    v.extend_from_slice(&input[pos..]);
                    return PipeRewriteResult::Rewritten(std::mem::take(v));
                }
                return PipeRewriteResult::Passthrough;
            }

            if opcode == OP_RC_UPDATE_COLOR_BUFFER_DMA && (pkt_len == 52 || pkt_len == 60) {
                // Intercept! Hold back the 8-byte header (and any bytes prior to `hdr_start_pos`
                // are preserved in `out`).
                let _ = ensure_out(&mut out, input, hdr_start_pos);
                p.dma_buf.clear();
                p.dma_buf.extend_from_slice(&p.hdr_buf);
                p.dma_expected = pkt_len;
            } else {
                // Normal non-DMA command: pass header through and skip `pkt_len - 8` payload bytes
                if let Some(ref mut v) = out {
                    v.extend_from_slice(&p.hdr_buf);
                }
                p.skip_remaining = pkt_len - 8;
            }
        }

        match out {
            Some(v) => PipeRewriteResult::Rewritten(v),
            None => PipeRewriteResult::Passthrough,
        }
    }
}

/// Convert a complete `OP_rcUpdateColorBufferDMA` (52 or 60 bytes) packet into an inline
/// `OP_rcUpdateColorBuffer` (opcode 10024) packet with pixels copied from `guest_paddr`.
fn rewrite_dma_packet(dma_pkt: &[u8], mem: &dyn VirtioMem, out: &mut Vec<u8>) {
    if dma_pkt.len() < 48 {
        out.extend_from_slice(dma_pkt);
        return;
    }

    let guest_paddr = u64::from_le_bytes(dma_pkt[36..44].try_into().unwrap());
    let pixels_size = u32::from_le_bytes(dma_pkt[44..48].try_into().unwrap()) as usize;

    // ChecksumCalculator v1 appends `[48u32.reverse_bits(), seq_num]` right after byte 48
    // (total packet length 60 = 48 fields + 8 checksum + 4 emugen padding).
    let has_checksum = dma_pkt.len() >= 56
        && u32::from_le_bytes(dma_pkt[48..52].try_into().unwrap()) == 48u32.reverse_bits();
    let seq_num = if has_checksum {
        u32::from_le_bytes(dma_pkt[52..56].try_into().unwrap())
    } else {
        0
    };

    // Sanity limit (64 MiB) to protect against corrupt sizes
    if pixels_size > 64 * 1024 * 1024 {
        log::warn!("virtio-gpu: rcUpdateColorBufferDMA pixels_size={pixels_size} too large");
        out.extend_from_slice(dma_pkt);
        return;
    }

    let mut pixels = vec![0u8; pixels_size];
    if pixels_size > 0 {
        if let Err(e) = mem.read_slice(guest_paddr, &mut pixels) {
            log::warn!(
                "virtio-gpu: rcUpdateColorBufferDMA read failed (gpa=0x{guest_paddr:016X}, len={pixels_size}): {e}"
            );
            out.extend_from_slice(dma_pkt);
            return;
        }
    }

    let size_without_checksum = 40 + pixels_size;
    let total_size = size_without_checksum + if has_checksum { 8 } else { 0 };
    static LOGGED_DMA_REWRITE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if !LOGGED_DMA_REWRITE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        log::info!(
            "virtio-gpu: translating OP_rcUpdateColorBufferDMA -> inline OP_rcUpdateColorBuffer (gpa=0x{guest_paddr:X}, bytes={pixels_size}, checksum_v1={has_checksum})"
        );
    }
    out.reserve(total_size);
    out.extend_from_slice(&OP_RC_UPDATE_COLOR_BUFFER.to_le_bytes());
    out.extend_from_slice(&(total_size as u32).to_le_bytes());
    // Copy `(colorbuffer, x, y, width, height, format, type)` verbatim (28 bytes)
    out.extend_from_slice(&dma_pkt[8..36]);
    out.extend_from_slice(&(pixels_size as u32).to_le_bytes());
    out.extend_from_slice(&pixels);
    if has_checksum {
        out.extend_from_slice(&(size_without_checksum as u32).reverse_bits().to_le_bytes());
        out.extend_from_slice(&seq_num.to_le_bytes());
    }
}

/// Read `[start .. start + len)` from a resource's attached host `IoVec` array.
fn read_from_attached_iovs(iovs: &[IoVec], start: usize, len: usize) -> Option<Vec<u8>> {
    let end = start.checked_add(len)?;
    let mut buf = Vec::with_capacity(len);
    let mut iov_off = 0usize;
    for iov in iovs {
        let iov_end = iov_off.checked_add(iov.iov_len)?;
        let lo = iov_off.max(start);
        let hi = iov_end.min(end);
        if lo < hi {
            let n = hi - lo;
            if iov.iov_base.is_null() {
                return None;
            }
            let src = unsafe {
                std::slice::from_raw_parts((iov.iov_base as *const u8).add(lo - iov_off), n)
            };
            buf.extend_from_slice(src);
        }
        iov_off = iov_end;
        if buf.len() == len {
            return Some(buf);
        }
    }
    if buf.len() == len { Some(buf) } else { None }
}

struct GpuState {
    display_width: u32,
    display_height: u32,
    resources_2d: HashMap<u32, Resource2d>,
    attached_iovs: HashMap<u32, Box<[IoVec]>>,
    pipe_streams: HashMap<u32, PipeStreamState>,
    scanout_resource_id: u32,
    frame_scratch: Vec<u32>,
    flush_count: u64,
    host_stream: Option<HostStream>,
}

/// VirtIO-GPU device (VIRTIO_ID_GPU = 16) supporting BOTH:
/// - **Gfxstream 3D mode** (`libgfxstream_backend.dll`, hardware OpenGL ES 3 / Vulkan)
/// - **Pure 2D mode** (software scanout fallback)
pub struct VirtioGpu {
    state: Mutex<GpuState>,
    gfxstream: Option<Arc<GfxstreamBackend>>,
    callback: Arc<dyn FrameCallback>,
    pending_fences: Mutex<Vec<PendingFence>>,
    completed_fences: Mutex<Vec<StreamRendererFence>>,
    fence_cvar: Condvar,
    commands: AtomicU64,
    queue_sizes: [u16; 2],
}

impl VirtioGpu {
    /// Create a pure 2D VirtIO-GPU device.
    pub fn new(width: u32, height: u32, callback: Arc<dyn FrameCallback>) -> Self {
        Self::new_inner(width, height, callback, None)
    }

    /// Create a hardware-accelerated 3D VirtIO-GPU device backed by `libgfxstream_backend.dll`.
    pub fn new_with_gfxstream(
        width: u32,
        height: u32,
        callback: Arc<dyn FrameCallback>,
        gfxstream: Arc<GfxstreamBackend>,
    ) -> Arc<Self> {
        let gpu = Arc::new(Self::new_inner(width, height, callback, Some(Arc::clone(&gfxstream))));
        let gpu_weak = Arc::downgrade(&gpu);
        gfxstream.set_fence_handler(Arc::new(move |fence| {
            if let Some(g) = gpu_weak.upgrade() {
                g.on_gfxstream_fence_signaled(fence);
            }
        }));
        gpu
    }

    fn new_inner(
        width: u32,
        height: u32,
        callback: Arc<dyn FrameCallback>,
        gfxstream: Option<Arc<GfxstreamBackend>>,
    ) -> Self {
        Self {
            state: Mutex::new(GpuState {
                display_width: width,
                display_height: height,
                resources_2d: HashMap::new(),
                attached_iovs: HashMap::new(),
                pipe_streams: HashMap::new(),
                scanout_resource_id: 0,
                frame_scratch: vec![0u32; (width * height) as usize],
                flush_count: 0,
                host_stream: None,
            }),
            gfxstream,
            callback,
            pending_fences: Mutex::new(Vec::new()),
            completed_fences: Mutex::new(Vec::new()),
            fence_cvar: Condvar::new(),
            commands: AtomicU64::new(0),
            queue_sizes: [256, 32],
        }
    }

    fn on_gfxstream_fence_signaled(&self, fence: StreamRendererFence) {
        let mut comp = self.completed_fences.lock().unwrap();
        comp.push(fence);
        self.fence_cvar.notify_one();
    }

    /// Wait briefly for any async gfxstream fence completion (used by VMM completion pump thread).
    pub fn wait_for_completed_fences(&self, timeout: std::time::Duration) -> bool {
        let comp = self.completed_fences.lock().unwrap();
        if !comp.is_empty() {
            return true;
        }
        let (guard, _) = self.fence_cvar.wait_timeout(comp, timeout).unwrap();
        !guard.is_empty()
    }

    /// Keeps a graphics buffer alive while any Android process has it open.
    pub fn hold_color_buffer(&self, handle: u32, hold: bool) {
        let Some(gfx) = &self.gfxstream else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let stream = st.host_stream.get_or_insert_with(|| HostStream::open(gfx));
        if hold {
            stream.open_color_buffer(gfx, handle);
        } else {
            stream.close_color_buffer(gfx, handle);
        }
    }

    /// Rises whenever Android draws; unchanged means the screen is still.
    pub fn command_count(&self) -> u64 {
        self.commands.load(Ordering::Relaxed)
    }

    pub fn flush_count(&self) -> u64 {
        self.state.lock().unwrap().flush_count
    }

    fn read_u32(buf: &[u8], off: usize) -> u32 {
        if off + 4 <= buf.len() {
            u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
        } else {
            0
        }
    }

    fn read_u64(buf: &[u8], off: usize) -> u64 {
        if off + 8 <= buf.len() {
            u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
        } else {
            0
        }
    }

    fn build_resp_hdr(req: &[u8], resp_type: u32) -> [u8; 24] {
        let mut resp = [0u8; 24];
        resp[0..4].copy_from_slice(&resp_type.to_le_bytes());
        if req.len() >= 24 {
            let flags = Self::read_u32(req, 4);
            if (flags & VIRTIO_GPU_FLAG_FENCE) != 0 {
                resp[4..8].copy_from_slice(&(flags & 0x3).to_le_bytes());
                resp[8..16].copy_from_slice(&req[8..16]); // fence_id
                resp[16..20].copy_from_slice(&req[16..20]); // ctx_id
                resp[20] = req[20]; // ring_idx
            }
        }
        resp
    }

    fn write_response(mem: &dyn VirtioMem, resp_descs: &[Descriptor], resp: &[u8]) -> u32 {
        let mut written = 0usize;
        for d in resp_descs {
            if written >= resp.len() {
                break;
            }
            let take = (d.len as usize).min(resp.len() - written);
            let _ = mem.write_slice(d.addr, &resp[written..written + take]);
            written += take;
        }
        written as u32
    }

    fn drain_completed_fences(&self, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        let signaled: Vec<StreamRendererFence> = {
            let mut comp = self.completed_fences.lock().unwrap();
            if comp.is_empty() {
                return false;
            }
            std::mem::take(&mut *comp)
        };

        let mut retired = Vec::new();
        {
            let mut pending = self.pending_fences.lock().unwrap();
            let mut i = 0;
            while i < pending.len() {
                let p = &pending[i];
                let matched = signaled.iter().any(|sf| {
                    let ring_match = if p.has_ring_idx {
                        sf.ctx_id == p.ctx_id && sf.ring_idx == p.ring_idx
                    } else {
                        true
                    };
                    ring_match && p.fence_id <= sf.fence_id
                });
                if matched {
                    retired.push(pending.remove(i));
                } else {
                    i += 1;
                }
            }
        }

        let mut pushed = false;
        for p in retired {
            let written = Self::write_response(mem, &p.resp_descs, &p.resp_bytes);
            queue.push_used(mem, p.head_index, written);
            pushed = true;
        }
        pushed
    }

    fn process_command(&self, req: &[u8], mem: &dyn VirtioMem) -> Vec<u8> {
        if req.len() < 24 {
            return Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_UNSPEC).to_vec();
        }
        let cmd_type = Self::read_u32(req, 0);
        let ctx_id = Self::read_u32(req, 16);

        if let Some(ref gfx) = self.gfxstream {
            return self.process_command_gfxstream(gfx, cmd_type, ctx_id, req, mem);
        }
        self.process_command_2d(cmd_type, req, mem)
    }

    fn process_command_gfxstream(
        &self,
        gfx: &GfxstreamBackend,
        cmd_type: u32,
        ctx_id: u32,
        req: &[u8],
        mem: &dyn VirtioMem,
    ) -> Vec<u8> {
        let mut st = self.state.lock().unwrap();
        match cmd_type {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                let mut resp = vec![0u8; 24 + 16 * 24];
                resp[0..24]
                    .copy_from_slice(&Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_DISPLAY_INFO));
                resp[32..36].copy_from_slice(&st.display_width.to_le_bytes());
                resp[36..40].copy_from_slice(&st.display_height.to_le_bytes());
                resp[40..44].copy_from_slice(&1u32.to_le_bytes());
                log::info!(
                    "virtio-gpu(gfxstream): GET_DISPLAY_INFO -> {}x{}",
                    st.display_width,
                    st.display_height
                );
                resp
            }

            VIRTIO_GPU_CMD_GET_CAPSET_INFO => {
                let idx = Self::read_u32(req, 24) as usize;
                let capset_id = GFXSTREAM_CAPSET_IDS.get(idx).copied().unwrap_or(0);
                let (max_ver, max_size) = if capset_id != 0 {
                    gfx.get_cap_set(capset_id)
                } else {
                    (0, 0)
                };
                let mut resp = vec![0u8; 40];
                resp[0..24]
                    .copy_from_slice(&Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_CAPSET_INFO));
                resp[24..28].copy_from_slice(&capset_id.to_le_bytes());
                resp[28..32].copy_from_slice(&max_ver.to_le_bytes());
                resp[32..36].copy_from_slice(&max_size.to_le_bytes());
                log::info!(
                    "virtio-gpu(gfxstream): GET_CAPSET_INFO idx={idx} -> id={capset_id} ver={max_ver} size={max_size}"
                );
                resp
            }

            VIRTIO_GPU_CMD_GET_CAPSET => {
                let capset_id = Self::read_u32(req, 24);
                let capset_ver = Self::read_u32(req, 28);
                let (_mv, max_size) = gfx.get_cap_set(capset_id);
                let mut resp = vec![0u8; 24 + max_size as usize];
                resp[0..24]
                    .copy_from_slice(&Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_CAPSET));
                if max_size > 0 {
                    gfx.fill_caps(capset_id, capset_ver, &mut resp[24..]);
                }
                resp
            }

            VIRTIO_GPU_CMD_CTX_CREATE => {
                let nlen = (Self::read_u32(req, 24) as usize).min(64);
                let context_init = Self::read_u32(req, 28);
                let name = if req.len() >= 32 + nlen {
                    &req[32..32 + nlen]
                } else {
                    b"android"
                };
                let rc = gfx.context_create(ctx_id, name, context_init);
                if rc != 0 {
                    log::warn!("gfxstream context_create(ctx={ctx_id}, init=0x{context_init:X}) rc={rc}");
                    return Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_UNSPEC).to_vec();
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_CTX_DESTROY => {
                gfx.context_destroy(ctx_id);
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE => {
                let res_id = Self::read_u32(req, 24);
                gfx.ctx_attach_resource(ctx_id, res_id);
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE => {
                let res_id = Self::read_u32(req, 24);
                gfx.ctx_detach_resource(ctx_id, res_id);
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                let res_id = Self::read_u32(req, 24);
                let format = Self::read_u32(req, 28);
                let width = Self::read_u32(req, 32);
                let height = Self::read_u32(req, 36);
                let args = StreamRendererResourceCreateArgs {
                    handle: res_id,
                    target: 2, // PIPE_TEXTURE_2D
                    format,
                    bind: 2, // VIRGL_BIND_SAMPLER_VIEW
                    width,
                    height,
                    depth: 1,
                    array_size: 1,
                    last_level: 0,
                    nr_samples: 0,
                    flags: 0,
                };
                let rc = gfx.resource_create(args);
                if rc != 0 {
                    log::warn!("gfxstream resource_create(2D id={res_id}) rc={rc}");
                    return Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_UNSPEC).to_vec();
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_RESOURCE_CREATE_3D => {
                let args = StreamRendererResourceCreateArgs {
                    handle: Self::read_u32(req, 24),
                    target: Self::read_u32(req, 28),
                    format: Self::read_u32(req, 32),
                    bind: Self::read_u32(req, 36),
                    width: Self::read_u32(req, 40),
                    height: Self::read_u32(req, 44),
                    depth: Self::read_u32(req, 48),
                    array_size: Self::read_u32(req, 52),
                    last_level: Self::read_u32(req, 56),
                    nr_samples: Self::read_u32(req, 60),
                    flags: Self::read_u32(req, 64),
                };
                let rc = gfx.resource_create(args);
                if rc != 0 {
                    log::warn!("gfxstream resource_create(3D id={}) rc={rc}", args.handle);
                    return Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_UNSPEC).to_vec();
                }
                if args.target == PIPE_BUFFER_TARGET
                    && args.format == VIRGL_FORMAT_R8_UNORM
                    && (args.bind & VIRGL_BIND_CUSTOM) != 0
                    && args.height == 1
                    && args.width >= 4096
                {
                    st.pipe_streams
                        .insert(args.handle, PipeStreamState::new(args.width));
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                let res_id = Self::read_u32(req, 24);
                gfx.resource_unref(res_id);
                st.attached_iovs.remove(&res_id);
                st.pipe_streams.remove(&res_id);
                if st.scanout_resource_id == res_id {
                    st.scanout_resource_id = 0;
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                let res_id = Self::read_u32(req, 24);
                let nr_entries = Self::read_u32(req, 28) as usize;
                let mut iovs = Vec::with_capacity(nr_entries);
                for i in 0..nr_entries {
                    let off = 32 + i * 16;
                    if off + 16 > req.len() {
                        break;
                    }
                    let gpa = Self::read_u64(req, off);
                    let length = Self::read_u32(req, off + 8) as usize;
                    if let Some(ptr) = mem.gpa_to_host_ptr(gpa, length) {
                        iovs.push(IoVec {
                            iov_base: ptr.cast(),
                            iov_len: length,
                        });
                    }
                }
                let mut boxed = iovs.into_boxed_slice();
                let rc = gfx.resource_attach_iov(res_id, &mut boxed);
                st.attached_iovs.insert(res_id, boxed);
                if rc != 0 {
                    log::warn!("gfxstream resource_attach_iov(id={res_id}) rc={rc}");
                    return Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_UNSPEC).to_vec();
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                let res_id = Self::read_u32(req, 24);
                gfx.resource_detach_iov(res_id);
                st.attached_iovs.remove(&res_id);
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_SET_SCANOUT => {
                let res_id = Self::read_u32(req, 44);
                st.scanout_resource_id = res_id;
                log::info!("virtio-gpu(gfxstream): SET_SCANOUT resource_id={res_id}");
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                let res_id = Self::read_u32(req, 40);
                let target = if res_id != 0 {
                    res_id
                } else {
                    st.scanout_resource_id
                };
                if target != 0 {
                    gfx.flush(target);
                    st.flush_count += 1;
                    if st.flush_count == 1 || st.flush_count % 60 == 0 {
                        log::info!(
                            "virtio-gpu(gfxstream): flushed frame #{} (res={target})",
                            st.flush_count
                        );
                    }
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                let b = StreamRendererBox {
                    x: Self::read_u32(req, 24),
                    y: Self::read_u32(req, 28),
                    z: 0,
                    w: Self::read_u32(req, 32),
                    h: Self::read_u32(req, 36),
                    d: 1,
                };
                let offset = Self::read_u64(req, 40);
                let res_id = Self::read_u32(req, 48);
                let _ = gfx.transfer_write_iov(res_id, ctx_id, 0, 0, 0, b, offset);
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D => {
                let b = StreamRendererBox {
                    x: Self::read_u32(req, 24),
                    y: Self::read_u32(req, 28),
                    z: Self::read_u32(req, 32),
                    w: Self::read_u32(req, 36),
                    h: Self::read_u32(req, 40),
                    d: Self::read_u32(req, 44),
                };
                let offset = Self::read_u64(req, 48);
                let res_id = Self::read_u32(req, 56);
                let level = Self::read_u32(req, 60);
                let stride = Self::read_u32(req, 64);
                let layer_stride = Self::read_u32(req, 68);

                let rewritten = if b.h == 1 && b.d == 1 && b.w > 0 {
                    let guest_slice = st
                        .attached_iovs
                        .get(&res_id)
                        .and_then(|iovs| read_from_attached_iovs(iovs, b.x as usize, b.w as usize));
                    match (st.pipe_streams.get_mut(&res_id), guest_slice) {
                        (Some(pipe), Some(bytes)) => {
                            let res_width = pipe.res_width;
                            match pipe.process(&bytes, mem) {
                                PipeRewriteResult::Passthrough => None,
                                PipeRewriteResult::Rewritten(data) => Some((res_width, data)),
                            }
                        }
                        _ => None,
                    }
                } else {
                    None
                };

                if let Some((res_width, data)) = rewritten {
                    // Stream rewritten bytes into the write half of the pipe resource (`box_x = b.x`)
                    // in chunks that fit within `res_width - box_x`.
                    let box_x = if b.x < res_width { b.x } else { res_width / 2 };
                    let max_chunk = (res_width - box_x).max(1) as usize;
                    for chunk in data.chunks(max_chunk) {
                        let rc = gfx.transfer_write_iov_with_slice(res_id, ctx_id, box_x, chunk);
                        if rc != 0 {
                            log::warn!(
                                "virtio-gpu: rewritten pipe transfer_write_iov(res={res_id}, len={}) rc={rc}",
                                chunk.len()
                            );
                            break;
                        }
                    }
                } else {
                    let _ = gfx.transfer_write_iov(
                        res_id,
                        ctx_id,
                        level,
                        stride,
                        layer_stride,
                        b,
                        offset,
                    );
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D => {
                let b = StreamRendererBox {
                    x: Self::read_u32(req, 24),
                    y: Self::read_u32(req, 28),
                    z: Self::read_u32(req, 32),
                    w: Self::read_u32(req, 36),
                    h: Self::read_u32(req, 40),
                    d: Self::read_u32(req, 44),
                };
                let offset = Self::read_u64(req, 48);
                let res_id = Self::read_u32(req, 56);
                let level = Self::read_u32(req, 60);
                let stride = Self::read_u32(req, 64);
                let layer_stride = Self::read_u32(req, 68);
                let _ = gfx.transfer_read_iov(res_id, ctx_id, level, stride, layer_stride, b, offset);
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_SUBMIT_3D => {
                let size = Self::read_u32(req, 24) as usize;
                let cmd_slice = if 32 + size <= req.len() {
                    &req[32..32 + size]
                } else if req.len() > 32 {
                    &req[32..]
                } else {
                    &[]
                };
                let rc = gfx.submit_cmd(ctx_id, cmd_slice);
                if rc != 0 {
                    log::debug!("gfxstream submit_cmd(ctx={ctx_id}, len={size}) rc={rc}");
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            VIRTIO_GPU_CMD_UPDATE_CURSOR | VIRTIO_GPU_CMD_MOVE_CURSOR => {
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }

            other => {
                log::debug!("virtio-gpu(gfxstream): unsupported cmd 0x{other:04X}");
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_UNSPEC).to_vec()
            }
        }
    }

    fn process_command_2d(&self, cmd_type: u32, req: &[u8], mem: &dyn VirtioMem) -> Vec<u8> {
        let mut st = self.state.lock().unwrap();
        match cmd_type {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                let mut resp = vec![0u8; 24 + 16 * 24];
                resp[0..24]
                    .copy_from_slice(&Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_DISPLAY_INFO));
                resp[32..36].copy_from_slice(&st.display_width.to_le_bytes());
                resp[36..40].copy_from_slice(&st.display_height.to_le_bytes());
                resp[40..44].copy_from_slice(&1u32.to_le_bytes());
                log::info!(
                    "virtio-gpu(2D): GET_DISPLAY_INFO -> {}x{}",
                    st.display_width,
                    st.display_height
                );
                resp
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                let res_id = Self::read_u32(req, 24);
                let format = Self::read_u32(req, 28);
                let width = Self::read_u32(req, 32);
                let height = Self::read_u32(req, 36);
                let byte_len = (width as usize).saturating_mul(height as usize).saturating_mul(4);
                if res_id == 0 || byte_len == 0 || byte_len > 64 * 1024 * 1024 {
                    return Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_UNSPEC).to_vec();
                }
                st.resources_2d.insert(
                    res_id,
                    Resource2d {
                        width,
                        height,
                        format,
                        pixels: vec![0u8; byte_len],
                        backing: Vec::new(),
                    },
                );
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                let res_id = Self::read_u32(req, 24);
                st.resources_2d.remove(&res_id);
                if st.scanout_resource_id == res_id {
                    st.scanout_resource_id = 0;
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                let res_id = Self::read_u32(req, 24);
                let nr_entries = Self::read_u32(req, 28) as usize;
                let Some(res) = st.resources_2d.get_mut(&res_id) else {
                    return Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID)
                        .to_vec();
                };
                res.backing.clear();
                for i in 0..nr_entries {
                    let off = 32 + i * 16;
                    if off + 16 > req.len() {
                        break;
                    }
                    res.backing
                        .push((Self::read_u64(req, off), Self::read_u32(req, off + 8)));
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                let res_id = Self::read_u32(req, 24);
                if let Some(res) = st.resources_2d.get_mut(&res_id) {
                    res.backing.clear();
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }
            VIRTIO_GPU_CMD_SET_SCANOUT => {
                let res_id = Self::read_u32(req, 44);
                st.scanout_resource_id = res_id;
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                let rx = Self::read_u32(req, 24) as usize;
                let ry = Self::read_u32(req, 28) as usize;
                let rw = Self::read_u32(req, 32) as usize;
                let rh = Self::read_u32(req, 36) as usize;
                let offset = Self::read_u64(req, 40) as usize;
                let res_id = Self::read_u32(req, 48);
                let Some(res) = st.resources_2d.get_mut(&res_id) else {
                    return Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID)
                        .to_vec();
                };
                let stride = (res.width as usize) * 4;
                let copy_rows = rh.min((res.height as usize).saturating_sub(ry));
                let copy_cols_bytes = rw.min((res.width as usize).saturating_sub(rx)) * 4;
                if copy_rows > 0 && copy_cols_bytes > 0 && !res.backing.is_empty() {
                    for row in 0..copy_rows {
                        let dst_off = (ry + row) * stride + rx * 4;
                        let src_off = offset + row * stride;
                        if dst_off + copy_cols_bytes <= res.pixels.len() {
                            read_from_sg(
                                mem,
                                &res.backing,
                                src_off,
                                &mut res.pixels[dst_off..dst_off + copy_cols_bytes],
                            );
                        }
                    }
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }
            VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                let res_id = Self::read_u32(req, 40);
                let scanout_id = st.scanout_resource_id;
                let target_id = if res_id != 0 { res_id } else { scanout_id };
                let present_dims = if let Some(res) = st.resources_2d.get(&target_id) {
                    let w = res.width;
                    let h = res.height;
                    let fmt = res.format;
                    let n_px = (w as usize) * (h as usize);
                    let pixels_clone = res.pixels.clone();
                    if st.frame_scratch.len() != n_px {
                        st.frame_scratch.resize(n_px, 0);
                    }
                    convert_to_xrgb8888(fmt, &pixels_clone, &mut st.frame_scratch);
                    st.flush_count += 1;
                    Some((w, h))
                } else {
                    None
                };
                if let Some((w, h)) = present_dims {
                    self.callback.on_frame(w, h, &st.frame_scratch);
                }
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }
            VIRTIO_GPU_CMD_UPDATE_CURSOR | VIRTIO_GPU_CMD_MOVE_CURSOR => {
                Self::build_resp_hdr(req, VIRTIO_GPU_RESP_OK_NODATA).to_vec()
            }
            _ => Self::build_resp_hdr(req, VIRTIO_GPU_RESP_ERR_UNSPEC).to_vec(),
        }
    }
}

fn read_from_sg(mem: &dyn VirtioMem, sg: &[(u64, u32)], mut src_off: usize, mut dst: &mut [u8]) {
    for &(gpa, len) in sg {
        let seg_len = len as usize;
        if src_off >= seg_len {
            src_off -= seg_len;
            continue;
        }
        let avail = seg_len - src_off;
        let take = avail.min(dst.len());
        let _ = mem.read_slice(gpa + src_off as u64, &mut dst[..take]);
        dst = &mut dst[take..];
        src_off = 0;
        if dst.is_empty() {
            break;
        }
    }
}

fn convert_to_xrgb8888(format: u32, src: &[u8], dst: &mut [u32]) {
    for (px_bytes, out) in src.chunks_exact(4).zip(dst.iter_mut()) {
        let (r, g, b) = match format {
            VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM | VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM => {
                (px_bytes[2], px_bytes[1], px_bytes[0])
            }
            VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM | VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM => {
                (px_bytes[0], px_bytes[1], px_bytes[2])
            }
            VIRTIO_GPU_FORMAT_A8R8G8B8_UNORM | VIRTIO_GPU_FORMAT_X8R8G8B8_UNORM => {
                (px_bytes[1], px_bytes[2], px_bytes[3])
            }
            VIRTIO_GPU_FORMAT_A8B8G8R8_UNORM | VIRTIO_GPU_FORMAT_X8B8G8R8_UNORM => {
                (px_bytes[3], px_bytes[2], px_bytes[1])
            }
            _ => (px_bytes[2], px_bytes[1], px_bytes[0]),
        };
        *out = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
    }
}

impl VirtioDevice for VirtioGpu {
    fn device_type(&self) -> u16 {
        16 // VIRTIO_ID_GPU
    }

    fn pci_class(&self) -> u32 {
        0x038000 // Display controller
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn features(&self) -> u64 {
        if self.gfxstream.is_some() {
            VIRTIO_GPU_F_VIRGL | VIRTIO_GPU_F_CONTEXT_INIT
        } else {
            0
        }
    }

    fn read_device_config(&self, offset: u64, data: &mut [u8]) {
        let num_capsets: u32 = if self.gfxstream.is_some() {
            GFXSTREAM_CAPSET_IDS.len() as u32
        } else {
            0
        };
        let mut cfg = [0u8; 16];
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes()); // num_scanouts = 1
        cfg[12..16].copy_from_slice(&num_capsets.to_le_bytes());
        let start = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(start + i).copied().unwrap_or(0);
        }
    }

    fn handle_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        if queue_idx == 1 {
            let mut completed = false;
            while let Some(chain) = queue.pop_avail(mem) {
                queue.push_used(mem, chain.head_index, 0);
                completed = true;
            }
            return completed;
        }

        let mut completed = self.drain_completed_fences(queue, mem);

        while let Some(chain) = queue.pop_avail(mem) {
            let mut req_bytes = Vec::new();
            let mut resp_descs = Vec::new();
            for d in &chain.descriptors {
                if d.is_write_only() {
                    resp_descs.push(*d);
                } else if d.len > 0 {
                    let old_len = req_bytes.len();
                    req_bytes.resize(old_len + d.len as usize, 0);
                    let _ = mem.read_slice(d.addr, &mut req_bytes[old_len..]);
                }
            }

            self.commands.fetch_add(1, Ordering::Relaxed);
            let resp = self.process_command(&req_bytes, mem);

            // Check if this command requested an async gfxstream fence
            let flags = Self::read_u32(&req_bytes, 4);
            if let Some(ref gfx) = self.gfxstream {
                if (flags & VIRTIO_GPU_FLAG_FENCE) != 0 && req_bytes.len() >= 24 {
                    let fence_id = Self::read_u64(&req_bytes, 8);
                    let ctx_id = Self::read_u32(&req_bytes, 16);
                    let ring_idx = req_bytes[20];
                    let has_ring_idx = (flags & VIRTIO_GPU_FLAG_INFO_RING_IDX) != 0;

                    self.pending_fences.lock().unwrap().push(PendingFence {
                        fence_id,
                        ctx_id,
                        ring_idx,
                        has_ring_idx,
                        head_index: chain.head_index,
                        resp_descs,
                        resp_bytes: resp,
                    });

                    let mut sf_flags = STREAM_RENDERER_FLAG_FENCE;
                    if has_ring_idx {
                        sf_flags |= STREAM_RENDERER_FLAG_FENCE_RING_IDX;
                    }
                    let rc = gfx.create_fence(StreamRendererFence {
                        flags: sf_flags,
                        fence_id,
                        ctx_id,
                        ring_idx,
                    });
                    if rc != 0 {
                        // Fallback: retire immediately if backend refused fence creation
                        self.on_gfxstream_fence_signaled(StreamRendererFence {
                            flags: sf_flags,
                            fence_id,
                            ctx_id,
                            ring_idx,
                        });
                    }
                    continue;
                }
            }

            let written = Self::write_response(mem, &resp_descs, &resp);
            queue.push_used(mem, chain.head_index, written);
            completed = true;
        }

        if self.drain_completed_fences(queue, mem) {
            completed = true;
        }
        completed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyCb(Mutex<Vec<u32>>);
    impl FrameCallback for DummyCb {
        fn on_frame(&self, _w: u32, _h: u32, pixels: &[u32]) {
            *self.0.lock().unwrap() = pixels.to_vec();
        }
    }

    struct VecMem(Mutex<Vec<u8>>);
    impl VirtioMem for VecMem {
        fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<(), String> {
            let m = self.0.lock().unwrap();
            buf.copy_from_slice(&m[gpa as usize..gpa as usize + buf.len()]);
            Ok(())
        }
        fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<(), String> {
            let mut m = self.0.lock().unwrap();
            m[gpa as usize..gpa as usize + data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    #[test]
    fn gpu_2d_create_transfer_and_flush() {
        let cb = Arc::new(DummyCb(Mutex::new(Vec::new())));
        let gpu = VirtioGpu::new(2, 2, cb.clone());
        let mem = VecMem(Mutex::new(vec![0u8; 4096]));
        let red = [255u8, 0, 0, 255];
        for i in 0..4 {
            mem.write_slice(0x100 + i * 4, &red).unwrap();
        }

        let mut create = vec![0u8; 40];
        create[0..4].copy_from_slice(&VIRTIO_GPU_CMD_RESOURCE_CREATE_2D.to_le_bytes());
        create[24..28].copy_from_slice(&1u32.to_le_bytes());
        create[28..32].copy_from_slice(&VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM.to_le_bytes());
        create[32..36].copy_from_slice(&2u32.to_le_bytes());
        create[36..40].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            VirtioGpu::read_u32(&gpu.process_command(&create, &mem), 0),
            VIRTIO_GPU_RESP_OK_NODATA
        );

        let mut attach = vec![0u8; 48];
        attach[0..4].copy_from_slice(&VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING.to_le_bytes());
        attach[24..28].copy_from_slice(&1u32.to_le_bytes());
        attach[28..32].copy_from_slice(&1u32.to_le_bytes());
        attach[32..40].copy_from_slice(&0x100u64.to_le_bytes());
        attach[40..44].copy_from_slice(&16u32.to_le_bytes());
        gpu.process_command(&attach, &mem);

        let mut xfer = vec![0u8; 56];
        xfer[0..4].copy_from_slice(&VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D.to_le_bytes());
        xfer[32..36].copy_from_slice(&2u32.to_le_bytes());
        xfer[36..40].copy_from_slice(&2u32.to_le_bytes());
        xfer[48..52].copy_from_slice(&1u32.to_le_bytes());
        gpu.process_command(&xfer, &mem);

        let mut flush = vec![0u8; 48];
        flush[0..4].copy_from_slice(&VIRTIO_GPU_CMD_RESOURCE_FLUSH.to_le_bytes());
        flush[40..44].copy_from_slice(&1u32.to_le_bytes());
        gpu.process_command(&flush, &mem);

        assert_eq!(*cb.0.lock().unwrap(), vec![0x00FF_0000; 4]);
    }

    fn make_dma_packet(
        color_buf: u32,
        w: u32,
        h: u32,
        gpa: u64,
        pixels_size: u32,
        checksum_seq: Option<u32>,
    ) -> Vec<u8> {
        let total = if checksum_seq.is_some() { 60u32 } else { 52u32 };
        let mut pkt = vec![0u8; total as usize];
        pkt[0..4].copy_from_slice(&OP_RC_UPDATE_COLOR_BUFFER_DMA.to_le_bytes());
        pkt[4..8].copy_from_slice(&total.to_le_bytes());
        pkt[8..12].copy_from_slice(&color_buf.to_le_bytes());
        pkt[20..24].copy_from_slice(&w.to_le_bytes());
        pkt[24..28].copy_from_slice(&h.to_le_bytes());
        pkt[28..32].copy_from_slice(&0x1908u32.to_le_bytes()); // GL_RGBA
        pkt[32..36].copy_from_slice(&0x1401u32.to_le_bytes()); // GL_UNSIGNED_BYTE
        pkt[36..44].copy_from_slice(&gpa.to_le_bytes());
        pkt[44..48].copy_from_slice(&pixels_size.to_le_bytes());
        if let Some(seq) = checksum_seq {
            pkt[48..52].copy_from_slice(&48u32.reverse_bits().to_le_bytes());
            pkt[52..56].copy_from_slice(&seq.to_le_bytes());
        }
        pkt
    }

    #[test]
    fn pipe_rewriter_translates_dma_with_checksum_v1_and_batching() {
        let mem = VecMem(Mutex::new(vec![0u8; 4096]));
        let pixels = [0x11u8, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xFF];
        mem.write_slice(0x200, &pixels).unwrap();

        let mut pipe = PipeStreamState::new(1048576);
        // 1. Handshake
        assert!(matches!(
            pipe.process(b"pipe:opengles\0", &mem),
            PipeRewriteResult::Passthrough
        ));
        // 2. Leading 4-byte flags
        assert!(matches!(
            pipe.process(&0u32.to_le_bytes(), &mem),
            PipeRewriteResult::Passthrough
        ));
        // 3. Normal non-DMA command stays zero-copy passthrough
        let mut noop = [0u8; 12];
        noop[0..4].copy_from_slice(&10001u32.to_le_bytes());
        noop[4..8].copy_from_slice(&12u32.to_le_bytes());
        assert!(matches!(
            pipe.process(&noop, &mem),
            PipeRewriteResult::Passthrough
        ));

        // 4. Batched [normal cmd + OP_rcUpdateColorBufferDMA (checksum v1, seq=77) + normal cmd]
        let mut batch = Vec::new();
        batch.extend_from_slice(&noop);
        batch.extend_from_slice(&make_dma_packet(42, 2, 1, 0x200, 8, Some(77)));
        batch.extend_from_slice(&noop);

        let rewritten = match pipe.process(&batch, &mem) {
            PipeRewriteResult::Rewritten(v) => v,
            PipeRewriteResult::Passthrough => panic!("expected rewrite"),
        };

        // First 12 bytes = untouched leading noop
        assert_eq!(&rewritten[0..12], &noop);
        // Next = OP_rcUpdateColorBuffer (40 header + 8 pixels + 8 checksum = 56 bytes)
        let rc = &rewritten[12..12 + 56];
        assert_eq!(u32::from_le_bytes(rc[0..4].try_into().unwrap()), OP_RC_UPDATE_COLOR_BUFFER);
        assert_eq!(u32::from_le_bytes(rc[4..8].try_into().unwrap()), 56);
        assert_eq!(u32::from_le_bytes(rc[8..12].try_into().unwrap()), 42);
        assert_eq!(u32::from_le_bytes(rc[36..40].try_into().unwrap()), 8);
        assert_eq!(&rc[40..48], &pixels);
        assert_eq!(
            u32::from_le_bytes(rc[48..52].try_into().unwrap()),
            48u32.reverse_bits()
        );
        assert_eq!(u32::from_le_bytes(rc[52..56].try_into().unwrap()), 77);
        // Trailing 12 bytes = untouched trailing noop
        assert_eq!(&rewritten[12 + 56..], &noop);
    }

    #[test]
    fn pipe_rewriter_handles_split_dma_without_checksum() {
        let mem = VecMem(Mutex::new(vec![0u8; 4096]));
        let pixels = [0xAAu8, 0xBB, 0xCC, 0xFF];
        mem.write_slice(0x300, &pixels).unwrap();

        let mut pipe = PipeStreamState::new(1048576);
        pipe.process(b"pipe:opengles\0", &mem);
        pipe.process(&0u32.to_le_bytes(), &mem);

        let dma = make_dma_packet(9, 1, 1, 0x300, 4, None);
        // Split right inside the 8-byte header (first 5 bytes, then rest)
        let p1 = match pipe.process(&dma[..5], &mem) {
            PipeRewriteResult::Rewritten(v) => v,
            PipeRewriteResult::Passthrough => panic!("expected held header"),
        };
        assert!(p1.is_empty());

        let p2 = match pipe.process(&dma[5..], &mem) {
            PipeRewriteResult::Rewritten(v) => v,
            PipeRewriteResult::Passthrough => panic!("expected rewritten packet"),
        };
        assert_eq!(p2.len(), 44);
        assert_eq!(u32::from_le_bytes(p2[0..4].try_into().unwrap()), OP_RC_UPDATE_COLOR_BUFFER);
        assert_eq!(u32::from_le_bytes(p2[4..8].try_into().unwrap()), 44);
        assert_eq!(&p2[40..44], &pixels);

        // Also verify a split NON-DMA header reassembles without losing its leading bytes
        let mut cmd = [0u8; 12];
        cmd[0..4].copy_from_slice(&10005u32.to_le_bytes());
        cmd[4..8].copy_from_slice(&12u32.to_le_bytes());
        cmd[8..12].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let h1 = match pipe.process(&cmd[..3], &mem) {
            PipeRewriteResult::Rewritten(v) => v,
            PipeRewriteResult::Passthrough => panic!("expected held partial header"),
        };
        assert!(h1.is_empty());
        let h2 = match pipe.process(&cmd[3..], &mem) {
            PipeRewriteResult::Rewritten(v) => v,
            PipeRewriteResult::Passthrough => panic!("expected reassembled non-DMA command"),
        };
        assert_eq!(h2, cmd);
    }
}
