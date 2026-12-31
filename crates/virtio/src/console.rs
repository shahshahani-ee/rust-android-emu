use crate::pci::VirtioDevice;
use crate::queue::{VirtQueue, VirtioMem};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

pub type ConsoleTxCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;

// VirtIO Console feature bits & control message opcodes (VirtIO 1.1 Section 5.3)
const VIRTIO_CONSOLE_F_MULTIPORT: u64 = 1 << 1;
const VIRTIO_CONSOLE_DEVICE_READY: u16 = 0;
const VIRTIO_CONSOLE_DEVICE_ADD: u16 = 1;
const VIRTIO_CONSOLE_PORT_READY: u16 = 3;
const VIRTIO_CONSOLE_PORT_OPEN: u16 = 6;
const VIRTIO_CONSOLE_PORT_NAME: u16 = 7;

fn make_ctrl_msg(id: u32, event: u16, value: u16, extra: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(8 + extra.len());
    msg.extend_from_slice(&id.to_le_bytes());
    msg.extend_from_slice(&event.to_le_bytes());
    msg.extend_from_slice(&value.to_le_bytes());
    msg.extend_from_slice(extra);
    msg
}

enum ConsoleSink {
    Stdout,
    Discard,
    File(Mutex<File>),
    Callback(ConsoleTxCallback),
}

/// VirtIO Console / Serial Port device (VIRTIO_ID_CONSOLE = 3).
///
/// - Single-port console mode (`new`/`to_file`/`with_callback`): exposes `/dev/hvcN`
///   with Queue 0 (`receiveq`) and Queue 1 (`transmitq`).
/// - Multiport generic serial port mode (`new_serial_port`): advertises
///   `VIRTIO_CONSOLE_F_MULTIPORT` and queues 0..3 (`rx0`, `tx0`, `ctrl_rx`, `ctrl_tx`),
///   exposing an openable non-console `/dev/vport<N>p0` char device (required by Android's
///   `bt_vhci_forwarder`, since Linux returns `-ENXIO` when opening a console port via `/dev/vport*`).
pub struct VirtioConsole {
    sink: ConsoleSink,
    multiport: bool,
    port_name: Option<String>,
    rx_buf: Mutex<VecDeque<u8>>,
    ctrl_rx_buf: Mutex<VecDeque<Vec<u8>>>,
    queue_sizes: Vec<u16>,
}

impl VirtioConsole {
    pub fn new() -> Self {
        Self {
            sink: ConsoleSink::Stdout,
            multiport: false,
            port_name: None,
            rx_buf: Mutex::new(VecDeque::new()),
            ctrl_rx_buf: Mutex::new(VecDeque::new()),
            queue_sizes: vec![64, 64],
        }
    }

    /// A console whose output nobody needs, so guest services that insist on one keep running.
    pub fn discarding() -> Self {
        Self { sink: ConsoleSink::Discard, ..Self::new() }
    }

    pub fn to_file<P: AsRef<Path>>(path: P) -> std::io::Result<Self> {
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            sink: ConsoleSink::File(Mutex::new(f)),
            multiport: false,
            port_name: None,
            rx_buf: Mutex::new(VecDeque::new()),
            ctrl_rx_buf: Mutex::new(VecDeque::new()),
            queue_sizes: vec![64, 64],
        })
    }

    pub fn with_callback(cb: ConsoleTxCallback) -> Self {
        Self {
            sink: ConsoleSink::Callback(cb),
            multiport: false,
            port_name: None,
            rx_buf: Mutex::new(VecDeque::new()),
            ctrl_rx_buf: Mutex::new(VecDeque::new()),
            queue_sizes: vec![128, 128],
        }
    }

    /// Creates a multiport non-console VirtIO serial port (`/dev/vport<N>p0`) with a named port 0.
    pub fn new_serial_port(name: impl Into<String>, cb: ConsoleTxCallback) -> Self {
        Self {
            sink: ConsoleSink::Callback(cb),
            multiport: true,
            port_name: Some(name.into()),
            rx_buf: Mutex::new(VecDeque::new()),
            ctrl_rx_buf: Mutex::new(VecDeque::new()),
            queue_sizes: vec![128, 128, 32, 32],
        }
    }

    pub fn enqueue_rx(&self, bytes: &[u8]) {
        let mut q = self.rx_buf.lock().unwrap();
        for &b in bytes {
            if q.len() < 65536 {
                q.push_back(b);
            }
        }
    }

    fn handle_ctrl_tx(&self, pkt: &[u8]) {
        if pkt.len() < 8 {
            return;
        }
        let id = u32::from_le_bytes([pkt[0], pkt[1], pkt[2], pkt[3]]);
        let event = u16::from_le_bytes([pkt[4], pkt[5]]);
        let value = u16::from_le_bytes([pkt[6], pkt[7]]);
        let mut ctrl = self.ctrl_rx_buf.lock().unwrap();
        match event {
            VIRTIO_CONSOLE_DEVICE_READY if value == 1 => {
                log::info!("virtio-console multiport: guest DEVICE_READY -> adding port 0");
                ctrl.push_back(make_ctrl_msg(0, VIRTIO_CONSOLE_DEVICE_ADD, 1, &[]));
            }
            VIRTIO_CONSOLE_PORT_READY if id == 0 && value == 1 => {
                log::info!("virtio-console multiport: guest PORT_READY(0) -> opening host port 0");
                if let Some(name) = &self.port_name {
                    let mut extra = name.as_bytes().to_vec();
                    extra.push(0);
                    ctrl.push_back(make_ctrl_msg(0, VIRTIO_CONSOLE_PORT_NAME, 1, &extra));
                }
                ctrl.push_back(make_ctrl_msg(0, VIRTIO_CONSOLE_PORT_OPEN, 1, &[]));
            }
            VIRTIO_CONSOLE_PORT_OPEN => {
                log::debug!(
                    "virtio-console multiport: guest PORT_OPEN(id={}, value={})",
                    id,
                    value
                );
            }
            _ => {}
        }
    }
}

impl Default for VirtioConsole {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioDevice for VirtioConsole {
    fn device_type(&self) -> u16 {
        3 // VIRTIO_ID_CONSOLE
    }

    fn pci_class(&self) -> u32 {
        0x078000 // Simple communication controller
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn features(&self) -> u64 {
        if self.multiport {
            VIRTIO_CONSOLE_F_MULTIPORT
        } else {
            0
        }
    }

    fn read_device_config(&self, offset: u64, data: &mut [u8]) {
        // cols=80, rows=25, max_nr_ports=1 (when multiport)
        let mut cfg = [0u8; 16];
        cfg[0..2].copy_from_slice(&80u16.to_le_bytes());
        cfg[2..4].copy_from_slice(&25u16.to_le_bytes());
        if self.multiport {
            cfg[4..8].copy_from_slice(&1u32.to_le_bytes());
        }
        let start = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(start + i).copied().unwrap_or(0);
        }
    }

    fn secondary_kick_queue(&self, kicked_queue: usize) -> Option<usize> {
        if self.multiport && kicked_queue == 3 {
            Some(2)
        } else {
            None
        }
    }

    fn reset(&self) {
        self.rx_buf.lock().unwrap().clear();
        self.ctrl_rx_buf.lock().unwrap().clear();
    }

    fn handle_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        if queue_idx == 0 {
            // Queue 0 (receiveq): deliver pending host->guest bytes into pre-posted guest buffers
            let mut rx = self.rx_buf.lock().unwrap();
            let mut delivered = false;
            while !rx.is_empty() {
                let Some(chain) = queue.pop_avail(mem) else {
                    break;
                };
                let mut written = 0u32;
                for d in &chain.descriptors {
                    if d.is_write_only() && d.len > 0 && !rx.is_empty() {
                        let take = (d.len as usize).min(rx.len());
                        let chunk: Vec<u8> = rx.drain(..take).collect();
                        if mem.write_slice(d.addr, &chunk).is_ok() {
                            written += take as u32;
                        }
                    }
                }
                queue.push_used(mem, chain.head_index, written);
                delivered = true;
            }
            return delivered;
        }
        if queue_idx == 2 && self.multiport {
            // Queue 2 (ctrl_rx): deliver one control message per descriptor chain
            let mut ctrl = self.ctrl_rx_buf.lock().unwrap();
            let mut delivered = false;
            while !ctrl.is_empty() {
                let Some(chain) = queue.pop_avail(mem) else {
                    break;
                };
                let msg = ctrl.pop_front().unwrap();
                let mut off = 0usize;
                for d in &chain.descriptors {
                    if d.is_write_only() && d.len > 0 && off < msg.len() {
                        let take = (d.len as usize).min(msg.len() - off);
                        if mem.write_slice(d.addr, &msg[off..off + take]).is_ok() {
                            off += take;
                        }
                    }
                }
                queue.push_used(mem, chain.head_index, off as u32);
                delivered = true;
            }
            return delivered;
        }
        if queue_idx == 3 && self.multiport {
            // Queue 3 (ctrl_tx): process guest control messages
            let mut completed = false;
            while let Some(chain) = queue.pop_avail(mem) {
                let mut pkt = Vec::new();
                for d in &chain.descriptors {
                    if !d.is_write_only() && d.len > 0 {
                        let mut buf = vec![0u8; d.len as usize];
                        if mem.read_slice(d.addr, &mut buf).is_ok() {
                            pkt.extend_from_slice(&buf);
                        }
                    }
                }
                self.handle_ctrl_tx(&pkt);
                queue.push_used(mem, chain.head_index, 0);
                completed = true;
            }
            return completed;
        }
        if queue_idx != 1 {
            return false;
        }
        let mut completed = false;
        while let Some(chain) = queue.pop_avail(mem) {
            for d in &chain.descriptors {
                if !d.is_write_only() && d.len > 0 {
                    let mut buf = vec![0u8; d.len as usize];
                    if mem.read_slice(d.addr, &mut buf).is_ok() {
                        match &self.sink {
                            ConsoleSink::Stdout => {
                                let _ = io::stdout().write_all(&buf);
                                let _ = io::stdout().flush();
                            }
                            ConsoleSink::Discard => {}
                            ConsoleSink::File(f) => {
                                if let Ok(mut guard) = f.lock() {
                                    let _ = guard.write_all(&buf);
                                    let _ = guard.flush();
                                }
                            }
                            ConsoleSink::Callback(cb) => {
                                cb(&buf);
                            }
                        }
                    }
                }
            }
            queue.push_used(mem, chain.head_index, 0);
            completed = true;
        }
        completed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiport_control_handshake_enqueues_add_name_open() {
        let con = VirtioConsole::new_serial_port("bluetooth", Arc::new(|_| {}));
        assert_eq!(con.features(), VIRTIO_CONSOLE_F_MULTIPORT);
        assert_eq!(con.queue_max_sizes().len(), 4);
        assert_eq!(con.secondary_kick_queue(3), Some(2));

        let mut cfg = [0u8; 8];
        con.read_device_config(0, &mut cfg);
        assert_eq!(u32::from_le_bytes(cfg[4..8].try_into().unwrap()), 1);

        // Guest sends DEVICE_READY(value=1)
        con.handle_ctrl_tx(&make_ctrl_msg(0, VIRTIO_CONSOLE_DEVICE_READY, 1, &[]));
        {
            let mut q = con.ctrl_rx_buf.lock().unwrap();
            let add = q.pop_front().expect("expected DEVICE_ADD");
            assert_eq!(add, make_ctrl_msg(0, VIRTIO_CONSOLE_DEVICE_ADD, 1, &[]));
        }

        // Guest sends PORT_READY(id=0, value=1)
        con.handle_ctrl_tx(&make_ctrl_msg(0, VIRTIO_CONSOLE_PORT_READY, 1, &[]));
        {
            let mut q = con.ctrl_rx_buf.lock().unwrap();
            let name_msg = q.pop_front().expect("expected PORT_NAME");
            assert_eq!(
                name_msg,
                make_ctrl_msg(0, VIRTIO_CONSOLE_PORT_NAME, 1, b"bluetooth\0")
            );
            let open_msg = q.pop_front().expect("expected PORT_OPEN");
            assert_eq!(open_msg, make_ctrl_msg(0, VIRTIO_CONSOLE_PORT_OPEN, 1, &[]));
        }
    }
}
