use crate::pci::VirtioDevice;
use crate::queue::{VirtQueue, VirtioMem};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
const VIRTIO_NET_S_LINK_UP: u16 = 1;
const VIRTIO_NET_HDR_LEN: usize = 12;

/// Callback invoked whenever the guest transmits an Ethernet frame.
pub trait NetTxCallback: Send + Sync {
    fn on_tx_frame(&self, frame: Vec<u8>);
}

/// VirtIO Network device (VIRTIO_ID_NET = 1, PCI Device ID 0x1041).
/// Queue 0 = RX (host -> guest), Queue 1 = TX (guest -> host).
pub struct VirtioNet {
    mac: [u8; 6],
    tx_cb: Arc<dyn NetTxCallback>,
    rx_frames: Mutex<VecDeque<Vec<u8>>>,
    queue_sizes: [u16; 2],
}

impl VirtioNet {
    pub fn new(mac: [u8; 6], tx_cb: Arc<dyn NetTxCallback>) -> Self {
        Self {
            mac,
            tx_cb,
            rx_frames: Mutex::new(VecDeque::new()),
            queue_sizes: [256, 256],
        }
    }

    pub fn enqueue_rx_frame(&self, frame: Vec<u8>) {
        let mut q = self.rx_frames.lock().unwrap();
        if q.len() < 512 {
            q.push_back(frame);
        }
    }
}

impl VirtioDevice for VirtioNet {
    fn device_type(&self) -> u16 {
        1 // VIRTIO_ID_NET
    }

    fn pci_class(&self) -> u32 {
        0x020000 // Network / Ethernet controller
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn features(&self) -> u64 {
        VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS
    }

    fn read_device_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 16];
        cfg[0..6].copy_from_slice(&self.mac);
        cfg[6..8].copy_from_slice(&VIRTIO_NET_S_LINK_UP.to_le_bytes());
        let start = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(start + i).copied().unwrap_or(0);
        }
    }

    fn handle_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        if queue_idx == 0 {
            // RX queue: deliver queued host -> guest Ethernet frames
            let mut rx = self.rx_frames.lock().unwrap();
            let mut delivered = false;
            while !rx.is_empty() {
                let Some(chain) = queue.pop_avail(mem) else {
                    break;
                };
                let frame = rx.pop_front().unwrap();
                let mut pkt = Vec::with_capacity(VIRTIO_NET_HDR_LEN + frame.len());
                pkt.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
                pkt.extend_from_slice(&frame);

                let mut written = 0usize;
                for d in &chain.descriptors {
                    if d.is_write_only() && written < pkt.len() {
                        let take = (d.len as usize).min(pkt.len() - written);
                        if mem.write_slice(d.addr, &pkt[written..written + take]).is_ok() {
                            written += take;
                        }
                    }
                }
                queue.push_used(mem, chain.head_index, written as u32);
                delivered = true;
            }
            return delivered;
        }

        if queue_idx == 1 {
            // TX queue: read guest -> host Ethernet frames
            let mut completed = false;
            while let Some(chain) = queue.pop_avail(mem) {
                let mut pkt = Vec::new();
                for d in &chain.descriptors {
                    if !d.is_write_only() && d.len > 0 {
                        let old = pkt.len();
                        pkt.resize(old + d.len as usize, 0);
                        let _ = mem.read_slice(d.addr, &mut pkt[old..]);
                    }
                }
                if pkt.len() > VIRTIO_NET_HDR_LEN {
                    self.tx_cb.on_tx_frame(pkt[VIRTIO_NET_HDR_LEN..].to_vec());
                }
                queue.push_used(mem, chain.head_index, 0);
                completed = true;
            }
            return completed;
        }

        false
    }
}
