use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const GOLDFISH_PIPE_MMIO_BASE: u64 = 0xD00F_0000;
pub const GOLDFISH_PIPE_MMIO_SIZE: u64 = 0x1000;
pub const GOLDFISH_PIPE_GSI: u8 = 18;

// Goldfish Pipe V2 register offsets
const REG_CMD: u64 = 0x00;
const REG_SIGNAL_BUFFER_HIGH: u64 = 0x04;
const REG_SIGNAL_BUFFER: u64 = 0x08;
const REG_SIGNAL_BUFFER_COUNT: u64 = 0x0C;
const REG_OPEN_BUFFER_HIGH: u64 = 0x14;
const REG_OPEN_BUFFER: u64 = 0x18;
const REG_VERSION: u64 = 0x24;
const REG_GET_SIGNALLED: u64 = 0x30;

const PIPE_DEVICE_VERSION_V2: u32 = 2;
const MAX_BUFFERS_PER_COMMAND: usize = 336;

// PipeCmdCode
const PIPE_CMD_OPEN: i32 = 1;
const PIPE_CMD_CLOSE: i32 = 2;
const PIPE_CMD_POLL: i32 = 3;
const PIPE_CMD_WRITE: i32 = 4;
const PIPE_CMD_WAKE_ON_WRITE: i32 = 5;
const PIPE_CMD_READ: i32 = 6;
const PIPE_CMD_WAKE_ON_READ: i32 = 7;
const PIPE_CMD_WAKE_ON_DONE_IO: i32 = 8;
const PIPE_CMD_DMA_HOST_MAP: i32 = 9;
const PIPE_CMD_DMA_HOST_UNMAP: i32 = 10;

// PipeErrors
const PIPE_ERROR_INVAL: i32 = -1;
const PIPE_ERROR_AGAIN: i32 = -2;

// PipePollFlags
const PIPE_POLL_IN: i32 = 1 << 0;
const PIPE_POLL_OUT: i32 = 1 << 1;
const PIPE_POLL_HUP: i32 = 1 << 2;

// PipeWakeFlags
const PIPE_WAKE_CLOSED: u32 = 1 << 0;
const PIPE_WAKE_READ: u32 = 1 << 1;
const PIPE_WAKE_WRITE: u32 = 1 << 2;

// Offsets inside struct goldfish_pipe_command
const CMD_OFF_CMD: u64 = 0;
const CMD_OFF_STATUS: u64 = 8;
const CMD_OFF_BUFFERS_COUNT: u64 = 16;
const CMD_OFF_CONSUMED_SIZE: u64 = 20;
const CMD_OFF_PTRS: u64 = 24;
const CMD_OFF_SIZES: u64 = 24 + (MAX_BUFFERS_PER_COMMAND as u64) * 8;

/// Guest RAM read/write access for `GoldfishPipe`.
pub trait PipeGuestMem: Send + Sync {
    fn read_guest(&self, gpa: u64, buf: &mut [u8]) -> Result<(), String>;
    fn write_guest(&self, gpa: u64, data: &[u8]) -> Result<(), String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PipeService {
    Connecting(Vec<u8>),
    /// `refcount`: tracks ColorBuffer hostHandle lifetime until fd close.
    RefCount {
        buf: Vec<u8>,
        host_handle: Option<u32>,
    },
    /// `GLProcessPipe`: receives 4-byte confirmInt, replies with 8-byte unique puid.
    GlProcessPipe {
        received: usize,
        replied: bool,
    },
    /// `qemud:boot-properties`: serves boot properties (`ro.sf.lcd_density`, etc.).
    BootProperties {
        rx_buf: Vec<u8>,
    },
    /// `qemud:sensors`: answers `list-sensors` with `"0"` so `sensors-hal-2-1-multihal` registers cleanly.
    Sensors {
        rx_buf: Vec<u8>,
    },
}

struct PipeChannel {
    cmd_buf_gpa: u64,
    service: PipeService,
    read_queue: VecDeque<u8>,
    closed: bool,
    wake_on_read: bool,
    wake_on_write: bool,
}

struct Inner {
    signal_buf_hi: u32,
    signal_buf_lo: u32,
    signal_buf_count: u32,
    open_buf_hi: u32,
    open_buf_lo: u32,
    pipes: HashMap<u32, PipeChannel>,
    signalled: VecDeque<(u32, u32)>,
}

impl Inner {
    /// The graphics buffer this pipe keeps in use, if it is a `refcount` pipe.
    fn buffer_of(&self, pipe_id: u32) -> Option<u32> {
        match self.pipes.get(&pipe_id)?.service {
            PipeService::RefCount { host_handle, .. } => host_handle,
            _ => None,
        }
    }
}

/// Receives a graphics buffer's handle with `true` when the guest starts using it, and with
/// `false` once no guest process has it open any more.
pub type BufferUseHandler = Box<dyn Fn(u32, bool) + Send + Sync>;

/// Goldfish Pipe v2 MMIO device (ACPI `GFSH0003`).
///
/// Serves essential Android 13 Ranchu pipes (`refcount`, `GLProcessPipe`,
/// `qemud:boot-properties`) alongside VirtIO-GPU gfxstream.
pub struct GoldfishPipe {
    mem: Arc<dyn PipeGuestMem>,
    boot_properties: Vec<String>,
    next_puid: AtomicU64,
    on_buffer_use: Option<BufferUseHandler>,
    inner: Mutex<Inner>,
}

impl GoldfishPipe {
    pub fn new(mem: Arc<dyn PipeGuestMem>, boot_properties: Vec<String>) -> Self {
        Self {
            mem,
            boot_properties,
            next_puid: AtomicU64::new(1),
            on_buffer_use: None,
            inner: Mutex::new(Inner {
                signal_buf_hi: 0,
                signal_buf_lo: 0,
                signal_buf_count: 64,
                open_buf_hi: 0,
                open_buf_lo: 0,
                pipes: HashMap::new(),
                signalled: VecDeque::new(),
            }),
        }
    }

    pub fn with_buffer_use_handler(mut self, handler: BufferUseHandler) -> Self {
        self.on_buffer_use = Some(handler);
        self
    }

    fn read_u32_guest(&self, gpa: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        self.mem.read_guest(gpa, &mut b).ok()?;
        Some(u32::from_le_bytes(b))
    }

    fn read_u64_guest(&self, gpa: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.mem.read_guest(gpa, &mut b).ok()?;
        Some(u64::from_le_bytes(b))
    }

    fn write_i32_guest(&self, gpa: u64, v: i32) {
        let _ = self.mem.write_guest(gpa, &v.to_le_bytes());
    }

    fn push_qemud_frame(queue: &mut VecDeque<u8>, payload: &[u8]) {
        let hdr = format!("{:04x}", payload.len());
        queue.extend(hdr.as_bytes());
        queue.extend(payload);
    }

    fn handle_write_data(&self, ch: &mut PipeChannel, data: &[u8]) -> i32 {
        match &mut ch.service {
            PipeService::Connecting(acc) => {
                acc.extend_from_slice(data);
                if let Some(nul_pos) = acc.iter().position(|&b| b == 0) {
                    let raw_name = String::from_utf8_lossy(&acc[..nul_pos]).to_string();
                    let svc_name = raw_name.strip_prefix("pipe:").unwrap_or(&raw_name);
                    let trailing = acc[nul_pos + 1..].to_vec();
                    match svc_name {
                        "refcount" => {
                            log::debug!("goldfish_pipe: connected 'refcount'");
                            ch.service = PipeService::RefCount {
                                buf: Vec::new(),
                                host_handle: None,
                            };
                        }
                        "GLProcessPipe" => {
                            log::debug!("goldfish_pipe: connected 'GLProcessPipe'");
                            ch.service = PipeService::GlProcessPipe {
                                received: 0,
                                replied: false,
                            };
                        }
                        "qemud:boot-properties" => {
                            log::info!("goldfish_pipe: connected 'qemud:boot-properties'");
                            ch.service = PipeService::BootProperties { rx_buf: Vec::new() };
                        }
                        "qemud:sensors" => {
                            log::info!("goldfish_pipe: connected 'qemud:sensors'");
                            ch.service = PipeService::Sensors { rx_buf: Vec::new() };
                        }
                        other => {
                            log::debug!("goldfish_pipe: rejecting unsupported service '{other}'");
                            ch.closed = true;
                            return PIPE_ERROR_INVAL;
                        }
                    }
                    if !trailing.is_empty() {
                        return self.handle_write_data(ch, &trailing);
                    }
                }
                0
            }
            PipeService::RefCount { buf, host_handle } => {
                buf.extend_from_slice(data);
                if host_handle.is_none() && buf.len() >= 4 {
                    let h = u32::from_le_bytes(buf[0..4].try_into().unwrap());
                    *host_handle = Some(h);
                    log::trace!("goldfish_pipe[refcount]: tracking ColorBuffer handle={h}");
                }
                0
            }
            PipeService::GlProcessPipe { received, replied } => {
                *received += data.len();
                if !*replied && *received >= 4 {
                    let puid = self.next_puid.fetch_add(1, Ordering::Relaxed);
                    ch.read_queue.extend(puid.to_le_bytes());
                    *replied = true;
                    log::debug!("goldfish_pipe[GLProcessPipe]: assigned puid={puid}");
                }
                0
            }
            PipeService::BootProperties { rx_buf } => {
                rx_buf.extend_from_slice(data);
                // qemu-props sends qemud-framed "0004list" (or raw "list")
                let text = String::from_utf8_lossy(rx_buf);
                if text.contains("list") {
                    rx_buf.clear();
                    for prop in &self.boot_properties {
                        Self::push_qemud_frame(&mut ch.read_queue, prop.as_bytes());
                    }
                    // Empty frame terminates the property list
                    Self::push_qemud_frame(&mut ch.read_queue, b"");
                    ch.closed = true;
                }
                0
            }
            PipeService::Sensors { rx_buf } => {
                rx_buf.extend_from_slice(data);
                // Parse length-prefixed qemud frames ("%04x<payload>")
                while rx_buf.len() >= 4 {
                    let Ok(hdr) = std::str::from_utf8(&rx_buf[..4]) else {
                        rx_buf.clear();
                        break;
                    };
                    let Ok(len) = usize::from_str_radix(hdr, 16) else {
                        rx_buf.clear();
                        break;
                    };
                    if rx_buf.len() < 4 + len {
                        break;
                    }
                    let payload = rx_buf[4..4 + len].to_vec();
                    rx_buf.drain(..4 + len);
                    if payload.as_slice() == b"list-sensors" {
                        Self::push_qemud_frame(&mut ch.read_queue, b"0");
                    }
                }
                0
            }
        }
    }

    /// The guest waits for its command to finish, so it cannot free the buffer before this
    /// has taken the reference.
    fn report_buffer_use(&self, before: Option<u32>, after: Option<u32>) {
        let Some(handler) = &self.on_buffer_use else {
            return;
        };
        if before == after {
            return;
        }
        if let Some(handle) = after {
            handler(handle, true);
        }
        if let Some(handle) = before {
            handler(handle, false);
        }
    }

    /// Execute a command on `pipe_id`. Returns `true` if an IRQ should be raised.
    fn exec_cmd(&self, inner: &mut Inner, pipe_id: u32) -> bool {
        let mut raise_irq = false;

        // If pipe does not exist yet, inspect open_command_params for PIPE_CMD_OPEN
        let cmd_buf_gpa = if let Some(ch) = inner.pipes.get(&pipe_id) {
            ch.cmd_buf_gpa
        } else {
            let open_gpa = ((inner.open_buf_hi as u64) << 32) | (inner.open_buf_lo as u64);
            let Some(gpa) = self.read_u64_guest(open_gpa) else {
                return false;
            };
            gpa
        };

        let Some(cmd_raw) = self.read_u32_guest(cmd_buf_gpa + CMD_OFF_CMD) else {
            return false;
        };
        let cmd = cmd_raw as i32;

        match cmd {
            PIPE_CMD_OPEN => {
                inner.pipes.insert(
                    pipe_id,
                    PipeChannel {
                        cmd_buf_gpa,
                        service: PipeService::Connecting(Vec::new()),
                        read_queue: VecDeque::new(),
                        closed: false,
                        wake_on_read: false,
                        wake_on_write: false,
                    },
                );
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_STATUS, 0);
            }
            PIPE_CMD_CLOSE => {
                inner.pipes.remove(&pipe_id);
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_STATUS, 0);
            }
            PIPE_CMD_POLL => {
                let mut flags = PIPE_POLL_OUT;
                if let Some(ch) = inner.pipes.get(&pipe_id) {
                    if !ch.read_queue.is_empty() {
                        flags |= PIPE_POLL_IN;
                    }
                    if ch.closed && ch.read_queue.is_empty() {
                        flags |= PIPE_POLL_HUP;
                    }
                } else {
                    flags = PIPE_POLL_HUP;
                }
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_STATUS, flags);
            }
            PIPE_CMD_WRITE => {
                let count = self
                    .read_u32_guest(cmd_buf_gpa + CMD_OFF_BUFFERS_COUNT)
                    .unwrap_or(0)
                    .min(MAX_BUFFERS_PER_COMMAND as u32) as usize;
                let mut all_data = Vec::new();
                for i in 0..count {
                    let Some(ptr) = self.read_u64_guest(cmd_buf_gpa + CMD_OFF_PTRS + (i as u64) * 8)
                    else {
                        break;
                    };
                    let Some(sz) = self.read_u32_guest(cmd_buf_gpa + CMD_OFF_SIZES + (i as u64) * 4)
                    else {
                        break;
                    };
                    let start = all_data.len();
                    all_data.resize(start + sz as usize, 0);
                    if self.mem.read_guest(ptr, &mut all_data[start..]).is_err() {
                        all_data.truncate(start);
                        break;
                    }
                }

                let (status, consumed, wake_flags) = if let Some(ch) = inner.pipes.get_mut(&pipe_id) {
                    let st = self.handle_write_data(ch, &all_data);
                    let mut wf = 0u32;
                    if ch.wake_on_read && !ch.read_queue.is_empty() {
                        ch.wake_on_read = false;
                        wf |= PIPE_WAKE_READ;
                    }
                    if ch.closed && ch.read_queue.is_empty() {
                        wf |= PIPE_WAKE_CLOSED;
                    }
                    if st == 0 {
                        (0, all_data.len() as i32, wf)
                    } else {
                        (st, 0, wf)
                    }
                } else {
                    (PIPE_ERROR_INVAL, 0, 0)
                };

                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_CONSUMED_SIZE, consumed);
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_STATUS, status);
                if wake_flags != 0 {
                    inner.signalled.push_back((pipe_id, wake_flags));
                    raise_irq = true;
                }
            }
            PIPE_CMD_READ => {
                let count = self
                    .read_u32_guest(cmd_buf_gpa + CMD_OFF_BUFFERS_COUNT)
                    .unwrap_or(0)
                    .min(MAX_BUFFERS_PER_COMMAND as u32) as usize;
                let (status, consumed) = if let Some(ch) = inner.pipes.get_mut(&pipe_id) {
                    if ch.read_queue.is_empty() {
                        if ch.closed {
                            (0, 0) // EOF
                        } else {
                            (PIPE_ERROR_AGAIN, 0)
                        }
                    } else {
                        let mut total = 0usize;
                        for i in 0..count {
                            if ch.read_queue.is_empty() {
                                break;
                            }
                            let Some(ptr) =
                                self.read_u64_guest(cmd_buf_gpa + CMD_OFF_PTRS + (i as u64) * 8)
                            else {
                                break;
                            };
                            let Some(sz) =
                                self.read_u32_guest(cmd_buf_gpa + CMD_OFF_SIZES + (i as u64) * 4)
                            else {
                                break;
                            };
                            let take = (sz as usize).min(ch.read_queue.len());
                            let chunk: Vec<u8> = ch.read_queue.drain(..take).collect();
                            if self.mem.write_guest(ptr, &chunk).is_err() {
                                break;
                            }
                            total += take;
                        }
                        (0, total as i32)
                    }
                } else {
                    (PIPE_ERROR_INVAL, 0)
                };
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_CONSUMED_SIZE, consumed);
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_STATUS, status);
            }
            PIPE_CMD_WAKE_ON_READ => {
                if let Some(ch) = inner.pipes.get_mut(&pipe_id) {
                    if !ch.read_queue.is_empty() {
                        inner.signalled.push_back((pipe_id, PIPE_WAKE_READ));
                        raise_irq = true;
                    } else if ch.closed {
                        inner.signalled.push_back((pipe_id, PIPE_WAKE_CLOSED));
                        raise_irq = true;
                    } else {
                        ch.wake_on_read = true;
                    }
                }
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_STATUS, 0);
            }
            PIPE_CMD_WAKE_ON_WRITE => {
                if let Some(ch) = inner.pipes.get_mut(&pipe_id) {
                    ch.wake_on_write = false;
                    inner.signalled.push_back((pipe_id, PIPE_WAKE_WRITE));
                    raise_irq = true;
                }
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_STATUS, 0);
            }
            PIPE_CMD_WAKE_ON_DONE_IO | PIPE_CMD_DMA_HOST_MAP | PIPE_CMD_DMA_HOST_UNMAP => {
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_STATUS, 0);
            }
            _ => {
                self.write_i32_guest(cmd_buf_gpa + CMD_OFF_STATUS, PIPE_ERROR_INVAL);
            }
        }

        raise_irq
    }

    pub fn mmio_read(&self, offset: u64, data: &mut [u8]) {
        let mut inner = self.inner.lock().unwrap();
        let val: u32 = match offset {
            REG_VERSION => PIPE_DEVICE_VERSION_V2,
            REG_GET_SIGNALLED => {
                let sig_gpa = ((inner.signal_buf_hi as u64) << 32) | (inner.signal_buf_lo as u64);
                let max_n = inner.signal_buf_count.min(64) as usize;
                let mut count = 0u32;
                while (count as usize) < max_n {
                    let Some((id, flags)) = inner.signalled.pop_front() else {
                        break;
                    };
                    let mut entry = [0u8; 8];
                    entry[0..4].copy_from_slice(&id.to_le_bytes());
                    entry[4..8].copy_from_slice(&flags.to_le_bytes());
                    let _ = self.mem.write_guest(sig_gpa + (count as u64) * 8, &entry);
                    count += 1;
                }
                count
            }
            _ => 0,
        };
        let bytes = val.to_le_bytes();
        let n = data.len().min(4);
        data[..n].copy_from_slice(&bytes[..n]);
    }

    /// Handle MMIO write. Returns `true` if `GOLDFISH_PIPE_GSI` should be raised.
    pub fn mmio_write(&self, offset: u64, data: &[u8]) -> bool {
        let mut bytes = [0u8; 4];
        let n = data.len().min(4);
        bytes[..n].copy_from_slice(&data[..n]);
        let val = u32::from_le_bytes(bytes);

        let mut inner = self.inner.lock().unwrap();
        match offset {
            REG_CMD => {
                let before = inner.buffer_of(val);
                let raise_irq = self.exec_cmd(&mut inner, val);
                let after = inner.buffer_of(val);
                // The graphics library may take a while; other CPUs can use the pipe meanwhile.
                drop(inner);
                self.report_buffer_use(before, after);
                raise_irq
            }
            REG_SIGNAL_BUFFER_HIGH => {
                inner.signal_buf_hi = val;
                false
            }
            REG_SIGNAL_BUFFER => {
                inner.signal_buf_lo = val;
                false
            }
            REG_SIGNAL_BUFFER_COUNT => {
                inner.signal_buf_count = val;
                false
            }
            REG_OPEN_BUFFER_HIGH => {
                inner.open_buf_hi = val;
                false
            }
            REG_OPEN_BUFFER => {
                inner.open_buf_lo = val;
                false
            }
            REG_VERSION => {
                log::info!("goldfish_pipe: guest driver version = {val}");
                false
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockPipeMem(Mutex<Vec<u8>>);

    impl PipeGuestMem for MockPipeMem {
        fn read_guest(&self, gpa: u64, buf: &mut [u8]) -> Result<(), String> {
            let g = self.0.lock().unwrap();
            let s = gpa as usize;
            buf.copy_from_slice(&g[s..s + buf.len()]);
            Ok(())
        }
        fn write_guest(&self, gpa: u64, data: &[u8]) -> Result<(), String> {
            let mut g = self.0.lock().unwrap();
            let s = gpa as usize;
            g[s..s + data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    fn write_reg(pipe: &GoldfishPipe, reg: u64, val: u32) {
        pipe.mmio_write(reg, &val.to_le_bytes());
    }

    fn read_reg(pipe: &GoldfishPipe, reg: u64) -> u32 {
        let mut b = [0u8; 4];
        pipe.mmio_read(reg, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn graphics_buffers_are_held_until_their_pipe_closes() {
        const CMD: u64 = 0x2000;
        const DATA: u64 = 0x4000;
        let mem = Arc::new(MockPipeMem(Mutex::new(vec![0u8; 64 * 1024])));
        let uses = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&uses);
        let pipe = GoldfishPipe::new(Arc::clone(&mem) as Arc<dyn PipeGuestMem>, Vec::new())
            .with_buffer_use_handler(Box::new(move |handle, in_use| {
                log.lock().unwrap().push((handle, in_use));
            }));
        write_reg(&pipe, REG_OPEN_BUFFER_HIGH, 0);
        write_reg(&pipe, REG_OPEN_BUFFER, 0x1000);
        mem.write_guest(0x1000, &CMD.to_le_bytes()).unwrap();
        let run = |command: i32, data: &[u8]| {
            mem.write_guest(DATA, data).unwrap();
            mem.write_guest(CMD + CMD_OFF_CMD, &command.to_le_bytes()).unwrap();
            mem.write_guest(CMD + CMD_OFF_BUFFERS_COUNT, &1u32.to_le_bytes()).unwrap();
            mem.write_guest(CMD + CMD_OFF_PTRS, &DATA.to_le_bytes()).unwrap();
            mem.write_guest(CMD + CMD_OFF_SIZES, &(data.len() as u32).to_le_bytes()).unwrap();
            write_reg(&pipe, REG_CMD, 0);
        };

        run(PIPE_CMD_OPEN, &[]);
        run(PIPE_CMD_WRITE, b"pipe:refcount\0");
        assert!(uses.lock().unwrap().is_empty());
        run(PIPE_CMD_WRITE, &77u32.to_le_bytes());
        assert_eq!(*uses.lock().unwrap(), [(77, true)]);
        run(PIPE_CMD_CLOSE, &[]);
        assert_eq!(*uses.lock().unwrap(), [(77, true), (77, false)]);
    }

    #[test]
    fn gl_process_pipe_and_refcount_work() {
        let mem = Arc::new(MockPipeMem(Mutex::new(vec![0u8; 64 * 1024])));
        let pipe = GoldfishPipe::new(
            Arc::clone(&mem) as Arc<dyn PipeGuestMem>,
            vec!["ro.sf.lcd_density=240".to_string()],
        );

        assert_eq!(read_reg(&pipe, REG_VERSION), PIPE_DEVICE_VERSION_V2);

        let open_gpa = 0x1000u64;
        let cmd_gpa = 0x2000u64;
        let data_gpa = 0x4000u64;
        write_reg(&pipe, REG_OPEN_BUFFER_HIGH, 0);
        write_reg(&pipe, REG_OPEN_BUFFER, open_gpa as u32);

        // Open pipe id 0
        mem.write_guest(open_gpa, &cmd_gpa.to_le_bytes()).unwrap();
        mem.write_guest(cmd_gpa + CMD_OFF_CMD, &PIPE_CMD_OPEN.to_le_bytes())
            .unwrap();
        write_reg(&pipe, REG_CMD, 0);
        let mut st = [0u8; 4];
        mem.read_guest(cmd_gpa + CMD_OFF_STATUS, &mut st).unwrap();
        assert_eq!(i32::from_le_bytes(st), 0);

        // Connect to pipe:GLProcessPipe\0
        let msg = b"pipe:GLProcessPipe\0";
        mem.write_guest(data_gpa, msg).unwrap();
        mem.write_guest(cmd_gpa + CMD_OFF_CMD, &PIPE_CMD_WRITE.to_le_bytes())
            .unwrap();
        mem.write_guest(cmd_gpa + CMD_OFF_BUFFERS_COUNT, &1u32.to_le_bytes())
            .unwrap();
        mem.write_guest(cmd_gpa + CMD_OFF_PTRS, &data_gpa.to_le_bytes())
            .unwrap();
        mem.write_guest(cmd_gpa + CMD_OFF_SIZES, &(msg.len() as u32).to_le_bytes())
            .unwrap();
        write_reg(&pipe, REG_CMD, 0);
        mem.read_guest(cmd_gpa + CMD_OFF_STATUS, &mut st).unwrap();
        assert_eq!(i32::from_le_bytes(st), 0);

        // Write 4-byte confirmInt = 100
        mem.write_guest(data_gpa, &100i32.to_le_bytes()).unwrap();
        mem.write_guest(cmd_gpa + CMD_OFF_SIZES, &4u32.to_le_bytes())
            .unwrap();
        write_reg(&pipe, REG_CMD, 0);

        // Read back 8-byte puid == 1
        mem.write_guest(cmd_gpa + CMD_OFF_CMD, &PIPE_CMD_READ.to_le_bytes())
            .unwrap();
        mem.write_guest(cmd_gpa + CMD_OFF_SIZES, &8u32.to_le_bytes())
            .unwrap();
        write_reg(&pipe, REG_CMD, 0);
        let mut puid_bytes = [0u8; 8];
        mem.read_guest(data_gpa, &mut puid_bytes).unwrap();
        assert_eq!(u64::from_le_bytes(puid_bytes), 1);
    }
}
