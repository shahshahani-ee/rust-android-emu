use crate::queue::{VirtQueue, VirtioMem};
use devices::pci::PciDevice;
use std::sync::{Arc, Mutex};

/// VirtIO 1.0 feature bit: VIRTIO_F_VERSION_1 (bit 32).
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

/// Interrupt injection callback for VirtIO-PCI (supports both MSI-X and legacy INTx fallback).
pub trait VirtioIrqSender: Send + Sync {
    fn send_msix(&self, msg_addr: u64, msg_data: u32);
    fn send_legacy_gsi(&self, gsi: u8);
}

/// Device-specific backend trait plugged into `VirtioPciDevice`.
pub trait VirtioDevice: Send + Sync {
    /// VirtIO device type ID (e.g., 1=net, 2=blk, 3=console, 4=rng, 16=gpu, 18=input).
    fn device_type(&self) -> u16;
    /// PCI class/subclass/prog-if (e.g., 0x010000 for mass storage, 0x038000 for display).
    fn pci_class(&self) -> u32;
    /// Number of virtqueues and max size of each.
    fn queue_max_sizes(&self) -> &[u16];
    /// 64-bit feature bits supported by the device (VIRTIO_F_VERSION_1 is added automatically).
    fn features(&self) -> u64;
    /// Read device-specific configuration space (BAR0 + 0x3000).
    fn read_device_config(&self, offset: u64, data: &mut [u8]);
    /// Write device-specific configuration space.
    fn write_device_config(&self, _offset: u64, _data: &[u8]) {}
    /// Called when the guest kicks queue `queue_idx`. Returns `true` if the device pushed used buffers and wants an interrupt.
    fn handle_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool;
    /// Optional companion queue to pump immediately after `kicked_queue` completes (e.g., ctrl_tx -> ctrl_rx).
    fn secondary_kick_queue(&self, _kicked_queue: usize) -> Option<usize> {
        None
    }
    /// Called on device reset (status == 0).
    fn reset(&self) {}
}

// BAR0 layout (16 KiB = 0x4000)
const BAR0_SIZE: u64 = 0x4000;
const COMMON_CFG_OFF: u64 = 0x0000;
const NOTIFY_CFG_OFF: u64 = 0x1000;
const ISR_CFG_OFF: u64 = 0x2000;
const DEVICE_CFG_OFF: u64 = 0x3000;
const MSIX_TABLE_OFF: u64 = 0x3800;
const MSIX_PBA_OFF: u64 = 0x3C00;
const MSIX_NUM_VECTORS: usize = 8;

#[derive(Clone, Copy, Default)]
struct MsixEntry {
    msg_addr_lo: u32,
    msg_addr_hi: u32,
    msg_data: u32,
    vector_ctrl: u32, // bit 0 = masked
}

struct VirtioPciState {
    pci_command: u16,
    bar0_addr: u32,
    bar0_sizing: bool,
    msix_ctrl: u16, // bit 15 = enable, bit 14 = function mask
    msix_table: [MsixEntry; MSIX_NUM_VECTORS],

    // VirtIO Common Config state
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    msix_config_vec: u16,
    device_status: u8,
    config_generation: u8,
    queue_select: u16,
    isr_status: u8,

    queues: Vec<VirtQueue>,
}

/// Generic VirtIO 1.0 Modern PCI device with built-in MSI-X and legacy INTx fallback.
pub struct VirtioPciDevice {
    slot: u8,
    legacy_gsi: u8,
    mem: Arc<dyn VirtioMem>,
    irq: Arc<dyn VirtioIrqSender>,
    backend: Arc<dyn VirtioDevice>,
    state: Mutex<VirtioPciState>,
}

impl VirtioPciDevice {
    pub fn new(
        slot: u8,
        bar0_default_addr: u32,
        legacy_gsi: u8,
        mem: Arc<dyn VirtioMem>,
        irq: Arc<dyn VirtioIrqSender>,
        backend: Arc<dyn VirtioDevice>,
    ) -> Self {
        let queues = backend
            .queue_max_sizes()
            .iter()
            .map(|&sz| VirtQueue::new(sz))
            .collect();
        let mut msix_table = [MsixEntry::default(); MSIX_NUM_VECTORS];
        for e in &mut msix_table {
            e.vector_ctrl = 1; // masked by default per PCI spec
        }
        Self {
            slot,
            legacy_gsi,
            mem,
            irq,
            backend,
            state: Mutex::new(VirtioPciState {
                pci_command: 0x0002, // Memory space enabled
                bar0_addr: bar0_default_addr & !0xF,
                bar0_sizing: false,
                msix_ctrl: (MSIX_NUM_VECTORS as u16) - 1,
                msix_table,
                device_feature_select: 0,
                driver_feature_select: 0,
                driver_features: 0,
                msix_config_vec: 0xFFFF,
                device_status: 0,
                config_generation: 0,
                queue_select: 0,
                isr_status: 0,
                queues,
            }),
        }
    }

    fn signal_queue_irq(&self, st: &mut VirtioPciState, queue_idx: usize) {
        let msix_enabled = (st.msix_ctrl & 0x8000) != 0 && (st.msix_ctrl & 0x4000) == 0;
        if msix_enabled {
            let vec_idx = st.queues[queue_idx].msix_vector as usize;
            if vec_idx < MSIX_NUM_VECTORS {
                let entry = st.msix_table[vec_idx];
                if (entry.vector_ctrl & 1) == 0 {
                    let addr = ((entry.msg_addr_hi as u64) << 32) | (entry.msg_addr_lo as u64);
                    self.irq.send_msix(addr, entry.msg_data);
                    return;
                }
            }
        }
        // Fallback to legacy INTx
        st.isr_status |= 0x01;
        self.irq.send_legacy_gsi(self.legacy_gsi);
    }

    /// Trigger asynchronous host-to-guest queue processing (used by virtio-input, virtio-net RX, etc.).
    pub fn inject_queue_work(&self, queue_idx: usize) {
        let mut st = self.state.lock().unwrap();
        if queue_idx < st.queues.len() && st.queues[queue_idx].ready {
            let needs_irq = self.backend.handle_queue(
                queue_idx,
                &mut st.queues[queue_idx],
                self.mem.as_ref(),
            );
            if needs_irq {
                self.signal_queue_irq(&mut st, queue_idx);
            }
        }
    }

    /// Tells the guest that the device-specific configuration changed.
    pub fn signal_config_change(&self) {
        let mut st = self.state.lock().unwrap();
        st.config_generation = st.config_generation.wrapping_add(1);
        let msix_enabled = (st.msix_ctrl & 0xC000) == 0x8000;
        if let Some(entry) = st.msix_table.get(st.msix_config_vec as usize).copied()
            && msix_enabled
            && (entry.vector_ctrl & 1) == 0
        {
            let addr = (u64::from(entry.msg_addr_hi) << 32) | u64::from(entry.msg_addr_lo);
            self.irq.send_msix(addr, entry.msg_data);
            return;
        }
        st.isr_status |= 0x02;
        self.irq.send_legacy_gsi(self.legacy_gsi);
    }

    fn read_common_cfg(&self, st: &VirtioPciState, off: u64, size: usize) -> u64 {
        let dev_features = self.backend.features() | VIRTIO_F_VERSION_1;
        let q = st.queues.get(st.queue_select as usize);
        let val: u64 = match off {
            0x00 => st.device_feature_select as u64,
            0x04 => {
                if st.device_feature_select == 0 {
                    (dev_features & 0xFFFF_FFFF) as u64
                } else if st.device_feature_select == 1 {
                    (dev_features >> 32) & 0xFFFF_FFFF
                } else {
                    0
                }
            }
            0x08 => st.driver_feature_select as u64,
            0x0C => {
                if st.driver_feature_select == 0 {
                    st.driver_features & 0xFFFF_FFFF
                } else if st.driver_feature_select == 1 {
                    (st.driver_features >> 32) & 0xFFFF_FFFF
                } else {
                    0
                }
            }
            0x10 => st.msix_config_vec as u64,
            0x12 => st.queues.len() as u64,
            0x14 => st.device_status as u64,
            0x15 => st.config_generation as u64,
            0x16 => st.queue_select as u64,
            0x18 => q.map(|q| q.size as u64).unwrap_or(0),
            0x1A => q.map(|q| q.msix_vector as u64).unwrap_or(0xFFFF),
            0x1C => q.map(|q| if q.ready { 1 } else { 0 }).unwrap_or(0),
            0x1E => st.queue_select as u64, // queue_notify_off
            0x20 => q.map(|q| q.desc_table & 0xFFFF_FFFF).unwrap_or(0),
            0x24 => q.map(|q| q.desc_table >> 32).unwrap_or(0),
            0x28 => q.map(|q| q.avail_ring & 0xFFFF_FFFF).unwrap_or(0),
            0x2C => q.map(|q| q.avail_ring >> 32).unwrap_or(0),
            0x30 => q.map(|q| q.used_ring & 0xFFFF_FFFF).unwrap_or(0),
            0x34 => q.map(|q| q.used_ring >> 32).unwrap_or(0),
            _ => 0,
        };
        let _ = size;
        val
    }

    fn write_common_cfg(&self, st: &mut VirtioPciState, off: u64, val: u64) {
        let qidx = st.queue_select as usize;
        match off {
            0x00 => st.device_feature_select = val as u32,
            0x08 => st.driver_feature_select = val as u32,
            0x0C => {
                if st.driver_feature_select == 0 {
                    st.driver_features =
                        (st.driver_features & 0xFFFF_FFFF_0000_0000) | (val & 0xFFFF_FFFF);
                } else if st.driver_feature_select == 1 {
                    st.driver_features =
                        (st.driver_features & 0x0000_0000_FFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32);
                }
            }
            0x10 => st.msix_config_vec = val as u16,
            0x14 => {
                st.device_status = val as u8;
                if st.device_status == 0 {
                    // Device reset
                    for q in &mut st.queues {
                        q.reset();
                    }
                    st.isr_status = 0;
                    st.driver_features = 0;
                    st.msix_config_vec = 0xFFFF;
                    self.backend.reset();
                }
            }
            0x16 => st.queue_select = val as u16,
            0x18 => {
                if let Some(q) = st.queues.get_mut(qidx) {
                    q.size = (val as u16).min(q.max_size);
                }
            }
            0x1A => {
                if let Some(q) = st.queues.get_mut(qidx) {
                    q.msix_vector = val as u16;
                }
            }
            0x1C => {
                if let Some(q) = st.queues.get_mut(qidx) {
                    q.ready = (val & 1) != 0;
                }
            }
            0x20 => {
                if let Some(q) = st.queues.get_mut(qidx) {
                    q.desc_table = (q.desc_table & 0xFFFF_FFFF_0000_0000) | (val & 0xFFFF_FFFF);
                }
            }
            0x24 => {
                if let Some(q) = st.queues.get_mut(qidx) {
                    q.desc_table =
                        (q.desc_table & 0x0000_0000_FFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32);
                }
            }
            0x28 => {
                if let Some(q) = st.queues.get_mut(qidx) {
                    q.avail_ring = (q.avail_ring & 0xFFFF_FFFF_0000_0000) | (val & 0xFFFF_FFFF);
                }
            }
            0x2C => {
                if let Some(q) = st.queues.get_mut(qidx) {
                    q.avail_ring =
                        (q.avail_ring & 0x0000_0000_FFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32);
                }
            }
            0x30 => {
                if let Some(q) = st.queues.get_mut(qidx) {
                    q.used_ring = (q.used_ring & 0xFFFF_FFFF_0000_0000) | (val & 0xFFFF_FFFF);
                }
            }
            0x34 => {
                if let Some(q) = st.queues.get_mut(qidx) {
                    q.used_ring =
                        (q.used_ring & 0x0000_0000_FFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32);
                }
            }
            _ => {}
        }
    }
}

impl PciDevice for VirtioPciDevice {
    fn device_id_slot(&self) -> u8 {
        self.slot
    }

    fn read_config(&self, offset: u16) -> u32 {
        let st = self.state.lock().unwrap();
        let dev_type = self.backend.device_type();
        let pci_dev_id = 0x1040u32 + (dev_type as u32);
        match offset {
            0x00 => (pci_dev_id << 16) | 0x1AF4, // Vendor=1AF4 (Red Hat / VirtIO)
            0x04 => (0x0010u32 << 16) | (st.pci_command as u32), // Status: Cap List present
            0x08 => (self.backend.pci_class() << 8) | 0x01, // Revision 1 (VirtIO 1.0 modern)
            0x0C => 0x0000_0000,                 // Header type 0
            0x10 => {
                if st.bar0_sizing {
                    !((BAR0_SIZE as u32) - 1) // 32-bit non-prefetchable MMIO BAR size mask
                } else {
                    st.bar0_addr & !0xF
                }
            }
            0x14..=0x24 => 0, // Unused BARs
            0x2C => ((dev_type as u32) << 16) | 0x1AF4, // Subsystem ID / Vendor
            0x34 => 0x40,     // Capabilities Pointer -> 0x40
            0x3C => (0x01u32 << 8) | (self.legacy_gsi as u32), // Interrupt Pin=INTA#, Line=gsi

            // Cap 1 @ 0x40: VIRTIO_PCI_CAP_COMMON_CFG (type=1, next=0x50, len=16)
            0x40 => 0x01_10_50_09,
            0x44 => 0x0000_0000, // BAR 0
            0x48 => COMMON_CFG_OFF as u32,
            0x4C => 0x1000,

            // Cap 2 @ 0x50: VIRTIO_PCI_CAP_NOTIFY_CFG (type=2, next=0x64, len=20, mult=4)
            0x50 => 0x02_14_64_09,
            0x54 => 0x0000_0000, // BAR 0
            0x58 => NOTIFY_CFG_OFF as u32,
            0x5C => 0x1000,
            0x60 => 4, // notify_off_multiplier = 4 bytes per queue

            // Cap 3 @ 0x64: VIRTIO_PCI_CAP_ISR_CFG (type=3, next=0x74, len=16)
            0x64 => 0x03_10_74_09,
            0x68 => 0x0000_0000,
            0x6C => ISR_CFG_OFF as u32,
            0x70 => 0x1000,

            // Cap 4 @ 0x74: VIRTIO_PCI_CAP_DEVICE_CFG (type=4, next=0x84, len=16)
            0x74 => 0x04_10_84_09,
            0x78 => 0x0000_0000,
            0x7C => DEVICE_CFG_OFF as u32,
            0x80 => 0x0800,

            // Cap 5 @ 0x84: PCI MSI-X Capability (ID=0x11, next=0x00)
            0x84 => ((st.msix_ctrl as u32) << 16) | 0x0011,
            0x88 => (MSIX_TABLE_OFF as u32) | 0, // Table offset in BAR 0
            0x8C => (MSIX_PBA_OFF as u32) | 0,   // PBA offset in BAR 0

            _ => 0,
        }
    }

    fn write_config(&self, offset: u16, data: u32, mask: u32) {
        let mut st = self.state.lock().unwrap();
        match offset {
            0x04 => {
                let cur = st.pci_command as u32;
                let new_val = (cur & !mask) | (data & mask);
                st.pci_command = (new_val & 0xFFFF) as u16;
            }
            0x10 => {
                if (data & mask) == (0xFFFF_FFFF & mask) && mask == 0xFFFF_FFFF {
                    st.bar0_sizing = true;
                } else {
                    st.bar0_sizing = false;
                    let cur = st.bar0_addr;
                    st.bar0_addr = ((cur & !mask) | (data & mask)) & !((BAR0_SIZE as u32) - 1);
                }
            }
            0x84 => {
                // MSI-X Message Control is in upper 16 bits of dword 0x84
                let hi_mask = (mask >> 16) as u16;
                let hi_data = (data >> 16) as u16;
                // Only bits 15 (Enable) and 14 (Function Mask) are writable
                let rw_bits = 0xC000 & hi_mask;
                st.msix_ctrl = (st.msix_ctrl & !rw_bits) | (hi_data & rw_bits);
            }
            _ => {}
        }
    }

    fn mmio_range(&self) -> Option<(u64, u64)> {
        let st = self.state.lock().unwrap();
        if (st.pci_command & 0x02) == 0 || st.bar0_addr == 0 {
            return None;
        }
        Some((st.bar0_addr as u64, BAR0_SIZE))
    }

    fn mmio_read(&self, offset: u64, data: &mut [u8]) {
        let mut st = self.state.lock().unwrap();
        if offset < NOTIFY_CFG_OFF {
            let val = self.read_common_cfg(&st, offset - COMMON_CFG_OFF, data.len());
            let bytes = val.to_le_bytes();
            let n = data.len().min(8);
            data[..n].copy_from_slice(&bytes[..n]);
        } else if offset < ISR_CFG_OFF {
            data.fill(0);
        } else if offset < DEVICE_CFG_OFF {
            // Reading ISR clears it per VirtIO spec
            let isr = st.isr_status;
            st.isr_status = 0;
            data.fill(0);
            if !data.is_empty() {
                data[0] = isr;
            }
        } else if offset < MSIX_TABLE_OFF {
            self.backend.read_device_config(offset - DEVICE_CFG_OFF, data);
        } else if offset < MSIX_PBA_OFF {
            let rel = (offset - MSIX_TABLE_OFF) as usize;
            let idx = rel / 16;
            let field = rel % 16;
            let val = if idx < MSIX_NUM_VECTORS {
                match field {
                    0 => st.msix_table[idx].msg_addr_lo,
                    4 => st.msix_table[idx].msg_addr_hi,
                    8 => st.msix_table[idx].msg_data,
                    12 => st.msix_table[idx].vector_ctrl,
                    _ => 0,
                }
            } else {
                0
            };
            let bytes = val.to_le_bytes();
            let n = data.len().min(4);
            data[..n].copy_from_slice(&bytes[..n]);
        } else {
            data.fill(0);
        }
    }

    fn mmio_write(&self, offset: u64, data: &[u8]) {
        let mut buf = [0u8; 8];
        let n = data.len().min(8);
        buf[..n].copy_from_slice(&data[..n]);
        let val = u64::from_le_bytes(buf);

        let mut st = self.state.lock().unwrap();
        if offset < NOTIFY_CFG_OFF {
            self.write_common_cfg(&mut st, offset - COMMON_CFG_OFF, val);
        } else if offset < ISR_CFG_OFF {
            // Queue kick! queue_idx is (offset - NOTIFY_CFG_OFF) / 4 (or val as queue index)
            let qidx = ((offset - NOTIFY_CFG_OFF) / 4) as usize;
            if qidx < st.queues.len() {
                let needs_irq = self.backend.handle_queue(
                    qidx,
                    &mut st.queues[qidx],
                    self.mem.as_ref(),
                );
                if needs_irq {
                    self.signal_queue_irq(&mut st, qidx);
                }
                if let Some(other_q) = self.backend.secondary_kick_queue(qidx) {
                    if other_q < st.queues.len() && st.queues[other_q].ready {
                        let other_irq = self.backend.handle_queue(
                            other_q,
                            &mut st.queues[other_q],
                            self.mem.as_ref(),
                        );
                        if other_irq {
                            self.signal_queue_irq(&mut st, other_q);
                        }
                    }
                }
            }
        } else if offset < DEVICE_CFG_OFF {
            // ISR is read-only
        } else if offset < MSIX_TABLE_OFF {
            self.backend.write_device_config(offset - DEVICE_CFG_OFF, data);
        } else if offset < MSIX_PBA_OFF {
            let rel = (offset - MSIX_TABLE_OFF) as usize;
            let idx = rel / 16;
            let field = rel % 16;
            let v32 = val as u32;
            if idx < MSIX_NUM_VECTORS {
                match field {
                    0 => st.msix_table[idx].msg_addr_lo = v32,
                    4 => st.msix_table[idx].msg_addr_hi = v32,
                    8 => st.msix_table[idx].msg_data = v32,
                    12 => st.msix_table[idx].vector_ctrl = v32,
                    _ => {}
                }
            }
        }
    }
}
