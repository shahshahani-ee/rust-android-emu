use crate::pci::PciDevice;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const GOLDFISH_AS_VENDOR_ID: u16 = 0x607D;
pub const GOLDFISH_AS_DEVICE_ID: u16 = 0xF153;
pub const GOLDFISH_AS_REVISION: u8 = 0x01;
pub const GOLDFISH_AS_CONTROL_SIZE: u64 = 0x1000;
/// Default 512 MiB BAR1 shared graphics/gralloc RAM area.
pub const GOLDFISH_AS_DEFAULT_AREA_SIZE: u64 = 512 * 1024 * 1024;
/// Default 64-bit GPA for BAR1 (16 GiB, safely above guest RAM and 3..4 GiB MMIO hole).
pub const GOLDFISH_AS_DEFAULT_AREA_GPA: u64 = 0x4_0000_0000;

// Control BAR0 register offsets (32-bit LE)
const REG_COMMAND: u64 = 0x00;
const REG_STATUS: u64 = 0x04;
const REG_GUEST_PAGE_SIZE: u64 = 0x08;
const REG_BLOCK_SIZE_LOW: u64 = 0x0C;
const REG_BLOCK_SIZE_HIGH: u64 = 0x10;
const REG_BLOCK_OFFSET_LOW: u64 = 0x14;
const REG_BLOCK_OFFSET_HIGH: u64 = 0x18;
const REG_PING: u64 = 0x1C;
const REG_PING_INFO_ADDR_LOW: u64 = 0x20;
const REG_PING_INFO_ADDR_HIGH: u64 = 0x24;
const REG_HANDLE: u64 = 0x28;
const REG_PHYS_START_LOW: u64 = 0x2C;
const REG_PHYS_START_HIGH: u64 = 0x30;
const REG_PING_WITH_DATA: u64 = 0x34;

// Command IDs written to REG_COMMAND
const CMD_ALLOCATE_BLOCK: u32 = 1;
const CMD_DEALLOCATE_BLOCK: u32 = 2;
const CMD_GEN_HANDLE: u32 = 3;
const CMD_DESTROY_HANDLE: u32 = 4;
const CMD_TELL_PING_INFO_ADDR: u32 = 5;

// Linux errno values returned in REG_STATUS (kernel negates them)
const ERR_ENOMEM: u32 = 12;
const ERR_EINVAL: u32 = 22;
const ERR_ENOSYS: u32 = 38;

// AddressSpaceDeviceType values sent in first ping's `metadata`
const DEV_TYPE_HOST_MEMORY_ALLOCATOR: u64 = 5;
const DEV_TYPE_SHARED_SLOTS_HOST_MEMORY_ALLOCATOR: u64 = 6;

// HostMemoryAllocatorCommand values sent in subsequent pings' `metadata`
const HMA_CMD_ALLOCATE: u64 = 1;
const HMA_CMD_UNALLOCATE: u64 = 2;
const HMA_CMD_CHECK_SHARED_SLOTS: u64 = 3;

/// Memory access and BAR1 remapping interface provided by the VMM.
pub trait AddressSpaceMemory: Send + Sync {
    fn read_guest(&self, gpa: u64, buf: &mut [u8]) -> Result<(), String>;
    fn write_guest(&self, gpa: u64, data: &[u8]) -> Result<(), String>;
    fn zero_area(&self, offset: u64, len: u64);
    fn remap_area(&self, old_gpa: u64, new_gpa: u64) -> Result<(), String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceType {
    HostMemoryAllocator,
    SharedSlotsHostMemoryAllocator,
}

#[derive(Default)]
struct HandleState {
    ping_info_gpa: u64,
    device_type: Option<DeviceType>,
    /// For HostMemoryAllocator: gpa -> size
    host_allocs: HashMap<u64, u64>,
    /// For SharedSlotsHostMemoryAllocator: gpa -> (bar1_offset, size)
    shared_allocs: HashMap<u64, (u64, u64)>,
}

/// Best-fit coalescing interval allocator for BAR1 offsets `[0..total_size)`.
struct BlockAllocator {
    free_blocks: Vec<(u64, u64)>, // sorted by offset: (offset, size)
    allocated: HashMap<u64, u64>, // offset -> size
}

impl BlockAllocator {
    fn new(total_size: u64) -> Self {
        Self {
            free_blocks: vec![(0, total_size)],
            allocated: HashMap::new(),
        }
    }

    fn alloc(&mut self, size: u64) -> Option<u64> {
        if size == 0 {
            return None;
        }
        // Best-fit search
        let mut best_idx: Option<usize> = None;
        let mut best_size: u64 = u64::MAX;
        for (i, &(_off, sz)) in self.free_blocks.iter().enumerate() {
            if sz >= size && sz < best_size {
                best_idx = Some(i);
                best_size = sz;
            }
        }
        let idx = best_idx?;
        let (off, sz) = self.free_blocks[idx];
        if sz == size {
            self.free_blocks.remove(idx);
        } else {
            self.free_blocks[idx] = (off + size, sz - size);
        }
        self.allocated.insert(off, size);
        Some(off)
    }

    fn free(&mut self, offset: u64) -> bool {
        let Some(size) = self.allocated.remove(&offset) else {
            return false;
        };
        let pos = self
            .free_blocks
            .binary_search_by_key(&offset, |&(o, _)| o)
            .unwrap_or_else(|e| e);
        self.free_blocks.insert(pos, (offset, size));

        // Coalesce with next block
        if pos + 1 < self.free_blocks.len() {
            let (o1, s1) = self.free_blocks[pos];
            let (o2, s2) = self.free_blocks[pos + 1];
            if o1 + s1 == o2 {
                self.free_blocks[pos] = (o1, s1 + s2);
                self.free_blocks.remove(pos + 1);
            }
        }
        // Coalesce with previous block
        if pos > 0 {
            let (o0, s0) = self.free_blocks[pos - 1];
            let (o1, s1) = self.free_blocks[pos];
            if o0 + s0 == o1 {
                self.free_blocks[pos - 1] = (o0, s0 + s1);
                self.free_blocks.remove(pos);
            }
        }
        true
    }
}

struct Registers {
    status: u32,
    guest_page_size: u32,
    size_low: u32,
    size_high: u32,
    offset_low: u32,
    offset_high: u32,
    ping_info_addr_low: u32,
    ping_info_addr_high: u32,
    handle: u32,
    phys_start_low: u32,
    phys_start_high: u32,
}

impl Default for Registers {
    fn default() -> Self {
        Self {
            status: 0,
            guest_page_size: 4096,
            size_low: 0,
            size_high: 0,
            offset_low: 0,
            offset_high: 0,
            ping_info_addr_low: 0,
            ping_info_addr_high: 0,
            handle: 0,
            phys_start_low: 0,
            phys_start_high: 0,
        }
    }
}

struct Inner {
    pci_command: u16,
    bar0_base: u32,
    bar0_sizing: bool,
    bar1_base: u64,
    bar1_lo_sizing: bool,
    bar1_hi_sizing: bool,
    mapped_area_gpa: u64,
    regs: Registers,
    allocator: BlockAllocator,
    next_handle: u32,
    handles: HashMap<u32, HandleState>,
}

/// Goldfish Address Space PCI device (`0x607D:0xF153`, rev 1).
///
/// Provides `/dev/goldfish_address_space` for Android's Ranchu Gralloc 3.0 mapper/allocator
/// (`GoldfishAddressSpaceHostMemoryAllocator`) backed by a pre-mapped 64-bit BAR1 RAM region.
pub struct GoldfishAddressSpace {
    slot: u8,
    irq_line: u8,
    area_size: u64,
    mem: Arc<dyn AddressSpaceMemory>,
    inner: Mutex<Inner>,
}

impl GoldfishAddressSpace {
    pub fn new(
        slot: u8,
        bar0_base: u32,
        area_gpa: u64,
        area_size: u64,
        irq_line: u8,
        mem: Arc<dyn AddressSpaceMemory>,
    ) -> Self {
        assert!(
            area_size.is_power_of_two() && area_size >= 0x1000,
            "BAR1 area_size must be a power of two >= 4 KiB"
        );
        Self {
            slot,
            irq_line,
            area_size,
            mem,
            inner: Mutex::new(Inner {
                pci_command: 0x0002, // Memory Space Enable
                bar0_base: bar0_base & !(GOLDFISH_AS_CONTROL_SIZE as u32 - 1),
                bar0_sizing: false,
                bar1_base: area_gpa & !(area_size - 1),
                bar1_lo_sizing: false,
                bar1_hi_sizing: false,
                mapped_area_gpa: area_gpa & !(area_size - 1),
                regs: Registers::default(),
                allocator: BlockAllocator::new(area_size),
                next_handle: 1,
                handles: HashMap::new(),
            }),
        }
    }

    fn align_block_size(page_size: u64, size: u64) -> u64 {
        if size == 0 {
            0
        } else {
            let page = page_size.max(4096);
            ((size + page * 2 - 2) / page) * page
        }
    }

    fn align_up(val: u64, align: u64) -> u64 {
        let a = align.max(4096);
        (val + a - 1) & !(a - 1)
    }

    fn phys_start(inner: &Inner) -> u64 {
        let from_regs =
            ((inner.regs.phys_start_high as u64) << 32) | (inner.regs.phys_start_low as u64);
        if from_regs != 0 {
            from_regs
        } else {
            inner.mapped_area_gpa
        }
    }

    fn run_command(&self, inner: &mut Inner, cmd: u32) -> u32 {
        match cmd {
            CMD_ALLOCATE_BLOCK => {
                let req_size =
                    ((inner.regs.size_high as u64) << 32) | (inner.regs.size_low as u64);
                let aligned =
                    Self::align_block_size(inner.regs.guest_page_size as u64, req_size);
                if aligned == 0 {
                    return ERR_EINVAL;
                }
                match inner.allocator.alloc(aligned) {
                    Some(offset) => {
                        inner.regs.offset_low = offset as u32;
                        inner.regs.offset_high = (offset >> 32) as u32;
                        inner.regs.size_low = aligned as u32;
                        inner.regs.size_high = (aligned >> 32) as u32;
                        0
                    }
                    None => {
                        inner.regs.offset_low = u32::MAX;
                        inner.regs.offset_high = u32::MAX;
                        log::warn!(
                            "goldfish_address_space: OOM allocating {} bytes",
                            aligned
                        );
                        ERR_ENOMEM
                    }
                }
            }
            CMD_DEALLOCATE_BLOCK => {
                let offset =
                    ((inner.regs.offset_high as u64) << 32) | (inner.regs.offset_low as u64);
                if inner.allocator.free(offset) {
                    0
                } else {
                    ERR_EINVAL
                }
            }
            CMD_GEN_HANDLE => {
                let mut h = inner.next_handle;
                if h == 0 || h == u32::MAX {
                    h = 1;
                }
                inner.next_handle = h.wrapping_add(1);
                if inner.next_handle == 0 || inner.next_handle == u32::MAX {
                    inner.next_handle = 1;
                }
                inner.handles.insert(h, HandleState::default());
                inner.regs.handle = h;
                0
            }
            CMD_DESTROY_HANDLE => {
                let h = inner.regs.handle;
                if let Some(state) = inner.handles.remove(&h) {
                    for (_gpa, (offset, _sz)) in state.shared_allocs {
                        inner.allocator.free(offset);
                    }
                }
                0
            }
            CMD_TELL_PING_INFO_ADDR => {
                let h = inner.regs.handle;
                let gpa = ((inner.regs.ping_info_addr_high as u64) << 32)
                    | (inner.regs.ping_info_addr_low as u64);
                inner.handles.entry(h).or_default().ping_info_gpa = gpa;
                0
            }
            _ => {
                log::warn!("goldfish_address_space: unknown command {}", cmd);
                ERR_ENOSYS
            }
        }
    }

    fn handle_ping(&self, inner: &mut Inner, handle: u32) {
        let ping_info_gpa = match inner.handles.get(&handle) {
            Some(st) => st.ping_info_gpa,
            None => {
                log::warn!("goldfish_address_space: ping on unknown handle {}", handle);
                return;
            }
        };
        if ping_info_gpa == 0 {
            log::warn!(
                "goldfish_address_space: ping on handle {} with null ping_info_gpa",
                handle
            );
            return;
        }

        let mut buf = [0u8; 40];
        if let Err(e) = self.mem.read_guest(ping_info_gpa, &mut buf) {
            log::warn!(
                "goldfish_address_space: failed reading ping_info @ 0x{:X}: {e}",
                ping_info_gpa
            );
            return;
        }

        let mut phys_addr = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        let mut size = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let mut metadata = u64::from_le_bytes(buf[16..24].try_into().unwrap());

        let area_base = Self::phys_start(inner);
        let page_size = (inner.regs.guest_page_size as u64).max(4096);

        let dev_type = inner.handles.get(&handle).and_then(|s| s.device_type);
        match dev_type {
            None => {
                // First ping establishes the sub-device type
                let new_type = match metadata {
                    DEV_TYPE_HOST_MEMORY_ALLOCATOR => Some(DeviceType::HostMemoryAllocator),
                    DEV_TYPE_SHARED_SLOTS_HOST_MEMORY_ALLOCATOR => {
                        Some(DeviceType::SharedSlotsHostMemoryAllocator)
                    }
                    other => {
                        log::debug!(
                            "goldfish_address_space: unsupported device type {} on handle {}",
                            other,
                            handle
                        );
                        None
                    }
                };
                if let Some(st) = inner.handles.get_mut(&handle) {
                    st.device_type = new_type;
                }
                metadata = if new_type.is_some() { 0 } else { u64::MAX };
            }
            Some(DeviceType::HostMemoryAllocator) => match metadata {
                HMA_CMD_ALLOCATE => {
                    let aligned = Self::align_up(size.max(1), page_size);
                    if phys_addr >= area_base
                        && phys_addr
                            .checked_add(aligned)
                            .is_some_and(|end| end <= area_base + self.area_size)
                    {
                        let offset = phys_addr - area_base;
                        self.mem.zero_area(offset, aligned);
                        if let Some(st) = inner.handles.get_mut(&handle) {
                            st.host_allocs.insert(phys_addr, aligned);
                        }
                        metadata = 0;
                    } else {
                        log::warn!(
                            "goldfish_address_space: HostMemoryAllocator alloc out of BAR1: phys=0x{:X} size=0x{:X} area=[0x{:X}..0x{:X})",
                            phys_addr,
                            aligned,
                            area_base,
                            area_base + self.area_size
                        );
                        metadata = u64::MAX;
                    }
                }
                HMA_CMD_UNALLOCATE => {
                    let removed = inner
                        .handles
                        .get_mut(&handle)
                        .and_then(|st| st.host_allocs.remove(&phys_addr))
                        .is_some();
                    metadata = if removed { 0 } else { u64::MAX };
                }
                _ => {
                    metadata = u64::MAX;
                }
            },
            Some(DeviceType::SharedSlotsHostMemoryAllocator) => match metadata {
                HMA_CMD_CHECK_SHARED_SLOTS => {
                    metadata = 0;
                }
                HMA_CMD_ALLOCATE => {
                    let aligned = Self::align_up(size.max(1), page_size);
                    match inner.allocator.alloc(aligned) {
                        Some(offset) => {
                            self.mem.zero_area(offset, aligned);
                            let gpa = area_base + offset;
                            if let Some(st) = inner.handles.get_mut(&handle) {
                                st.shared_allocs.insert(gpa, (offset, aligned));
                            }
                            // SharedSlots returns BAR1-relative offset in ping_info.phys_addr!
                            phys_addr = offset;
                            size = aligned;
                            metadata = 0;
                        }
                        None => {
                            log::warn!(
                                "goldfish_address_space: SharedSlots OOM allocating {} bytes",
                                aligned
                            );
                            metadata = u64::MAX;
                        }
                    }
                }
                HMA_CMD_UNALLOCATE => {
                    let entry = inner
                        .handles
                        .get_mut(&handle)
                        .and_then(|st| st.shared_allocs.remove(&phys_addr));
                    if let Some((offset, _sz)) = entry {
                        inner.allocator.free(offset);
                        metadata = 0;
                    } else {
                        metadata = u64::MAX;
                    }
                }
                _ => {
                    metadata = u64::MAX;
                }
            },
        }

        buf[0..8].copy_from_slice(&phys_addr.to_le_bytes());
        buf[8..16].copy_from_slice(&size.to_le_bytes());
        buf[16..24].copy_from_slice(&metadata.to_le_bytes());
        if let Err(e) = self.mem.write_guest(ping_info_gpa, &buf) {
            log::warn!(
                "goldfish_address_space: failed writing ping_info @ 0x{:X}: {e}",
                ping_info_gpa
            );
        }
    }
}

impl PciDevice for GoldfishAddressSpace {
    fn device_id_slot(&self) -> u8 {
        self.slot
    }

    fn read_config(&self, offset: u16) -> u32 {
        let inner = self.inner.lock().unwrap();
        let area_mask = !(self.area_size - 1);
        match offset {
            0x00 => ((GOLDFISH_AS_DEVICE_ID as u32) << 16) | (GOLDFISH_AS_VENDOR_ID as u32),
            0x04 => inner.pci_command as u32,
            0x08 => 0xFF00_0000 | (GOLDFISH_AS_REVISION as u32),
            0x0C => 0x0000_0000,
            // BAR0: 32-bit MMIO, 4 KiB
            0x10 => {
                if inner.bar0_sizing {
                    !(GOLDFISH_AS_CONTROL_SIZE as u32 - 1)
                } else {
                    inner.bar0_base
                }
            }
            // BAR1 low: 64-bit MMIO (type = 0x4)
            0x14 => {
                if inner.bar1_lo_sizing {
                    ((area_mask as u32) & !0xF) | 0x4
                } else {
                    ((inner.bar1_base as u32) & !0xF) | 0x4
                }
            }
            // BAR1 high: upper 32 bits of 64-bit MMIO BAR1
            0x18 => {
                if inner.bar1_hi_sizing {
                    (area_mask >> 32) as u32
                } else {
                    (inner.bar1_base >> 32) as u32
                }
            }
            0x2C => ((GOLDFISH_AS_DEVICE_ID as u32) << 16) | (GOLDFISH_AS_VENDOR_ID as u32),
            0x3C => (1u32 << 8) | (self.irq_line as u32),
            _ => 0,
        }
    }

    fn write_config(&self, offset: u16, data: u32, mask: u32) {
        let mut inner = self.inner.lock().unwrap();
        let area_mask = !(self.area_size - 1);
        match offset {
            0x04 => {
                let cur = inner.pci_command as u32;
                let next = (cur & !mask) | (data & mask);
                inner.pci_command = (next & 0xFFFF) as u16;
            }
            0x10 => {
                if data == 0xFFFF_FFFF && mask == 0xFFFF_FFFF {
                    inner.bar0_sizing = true;
                } else {
                    inner.bar0_sizing = false;
                    let cur = inner.bar0_base;
                    let next = (cur & !mask) | (data & mask);
                    inner.bar0_base = next & !(GOLDFISH_AS_CONTROL_SIZE as u32 - 1);
                }
            }
            0x14 => {
                if data == 0xFFFF_FFFF && mask == 0xFFFF_FFFF {
                    inner.bar1_lo_sizing = true;
                } else {
                    inner.bar1_lo_sizing = false;
                    let cur_lo = inner.bar1_base as u32;
                    let next_lo = ((cur_lo & !mask) | (data & mask)) & (area_mask as u32);
                    inner.bar1_base = (inner.bar1_base & 0xFFFF_FFFF_0000_0000) | (next_lo as u64);
                }
            }
            0x18 => {
                if data == 0xFFFF_FFFF && mask == 0xFFFF_FFFF {
                    inner.bar1_hi_sizing = true;
                } else {
                    inner.bar1_hi_sizing = false;
                    let cur_hi = (inner.bar1_base >> 32) as u32;
                    let next_hi = ((cur_hi & !mask) | (data & mask)) & ((area_mask >> 32) as u32);
                    inner.bar1_base =
                        (inner.bar1_base & 0x0000_0000_FFFF_FFFF) | ((next_hi as u64) << 32);
                }
            }
            _ => {}
        }
    }

    fn mmio_range(&self) -> Option<(u64, u64)> {
        let inner = self.inner.lock().unwrap();
        Some((inner.bar0_base as u64, GOLDFISH_AS_CONTROL_SIZE))
    }

    fn mmio_read(&self, offset: u64, data: &mut [u8]) {
        let inner = self.inner.lock().unwrap();
        let val: u32 = match offset {
            REG_COMMAND => 0,
            REG_STATUS => inner.regs.status,
            REG_GUEST_PAGE_SIZE => inner.regs.guest_page_size,
            REG_BLOCK_SIZE_LOW => inner.regs.size_low,
            REG_BLOCK_SIZE_HIGH => inner.regs.size_high,
            REG_BLOCK_OFFSET_LOW => inner.regs.offset_low,
            REG_BLOCK_OFFSET_HIGH => inner.regs.offset_high,
            REG_PING => 0,
            REG_PING_INFO_ADDR_LOW => inner.regs.ping_info_addr_low,
            REG_PING_INFO_ADDR_HIGH => inner.regs.ping_info_addr_high,
            REG_HANDLE => inner.regs.handle,
            REG_PHYS_START_LOW => inner.regs.phys_start_low,
            REG_PHYS_START_HIGH => inner.regs.phys_start_high,
            _ => 0,
        };
        let bytes = val.to_le_bytes();
        let n = data.len().min(4);
        data[..n].copy_from_slice(&bytes[..n]);
    }

    fn mmio_write(&self, offset: u64, data: &[u8]) {
        let mut bytes = [0u8; 4];
        let n = data.len().min(4);
        bytes[..n].copy_from_slice(&data[..n]);
        let val = u32::from_le_bytes(bytes);

        let mut inner = self.inner.lock().unwrap();
        match offset {
            REG_COMMAND => {
                inner.regs.status = self.run_command(&mut inner, val);
            }
            REG_STATUS => {}
            REG_GUEST_PAGE_SIZE => {
                inner.regs.guest_page_size = val.max(4096);
            }
            REG_BLOCK_SIZE_LOW => inner.regs.size_low = val,
            REG_BLOCK_SIZE_HIGH => inner.regs.size_high = val,
            REG_BLOCK_OFFSET_LOW => inner.regs.offset_low = val,
            REG_BLOCK_OFFSET_HIGH => inner.regs.offset_high = val,
            REG_PING | REG_PING_WITH_DATA => {
                self.handle_ping(&mut inner, val);
            }
            REG_PING_INFO_ADDR_LOW => inner.regs.ping_info_addr_low = val,
            REG_PING_INFO_ADDR_HIGH => inner.regs.ping_info_addr_high = val,
            REG_HANDLE => inner.regs.handle = val,
            REG_PHYS_START_LOW => inner.regs.phys_start_low = val,
            REG_PHYS_START_HIGH => {
                inner.regs.phys_start_high = val;
                let phys = ((inner.regs.phys_start_high as u64) << 32)
                    | (inner.regs.phys_start_low as u64);
                if phys != 0 && phys != inner.mapped_area_gpa {
                    log::info!(
                        "goldfish_address_space: remapping BAR1 area 0x{:X} -> 0x{:X}",
                        inner.mapped_area_gpa,
                        phys
                    );
                    if let Err(e) = self.mem.remap_area(inner.mapped_area_gpa, phys) {
                        log::error!("goldfish_address_space: BAR1 remap failed: {e}");
                    } else {
                        inner.mapped_area_gpa = phys;
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockMem {
        guest: Mutex<Vec<u8>>,
    }

    impl MockMem {
        fn new() -> Self {
            Self {
                guest: Mutex::new(vec![0u8; 64 * 1024]),
            }
        }
    }

    impl AddressSpaceMemory for MockMem {
        fn read_guest(&self, gpa: u64, buf: &mut [u8]) -> Result<(), String> {
            let g = self.guest.lock().unwrap();
            let s = gpa as usize;
            buf.copy_from_slice(&g[s..s + buf.len()]);
            Ok(())
        }
        fn write_guest(&self, gpa: u64, data: &[u8]) -> Result<(), String> {
            let mut g = self.guest.lock().unwrap();
            let s = gpa as usize;
            g[s..s + data.len()].copy_from_slice(data);
            Ok(())
        }
        fn zero_area(&self, _offset: u64, _len: u64) {}
        fn remap_area(&self, _old_gpa: u64, _new_gpa: u64) -> Result<(), String> {
            Ok(())
        }
    }

    fn write_reg(dev: &GoldfishAddressSpace, reg: u64, val: u32) {
        dev.mmio_write(reg, &val.to_le_bytes());
    }

    fn read_reg(dev: &GoldfishAddressSpace, reg: u64) -> u32 {
        let mut b = [0u8; 4];
        dev.mmio_read(reg, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn host_memory_allocator_lifecycle() {
        let mem = Arc::new(MockMem::new());
        let area_gpa = 0x4_0000_0000u64;
        let dev = GoldfishAddressSpace::new(
            13,
            0xD00A_0000,
            area_gpa,
            64 * 1024 * 1024,
            15,
            Arc::clone(&mem) as Arc<dyn AddressSpaceMemory>,
        );

        // Verify PCI IDs and revision 1
        assert_eq!(dev.read_config(0x00), 0xF153_607D);
        assert_eq!(dev.read_config(0x08) & 0xFF, 1);

        // Initialize driver registers
        write_reg(&dev, REG_GUEST_PAGE_SIZE, 4096);
        write_reg(&dev, REG_PHYS_START_LOW, area_gpa as u32);
        write_reg(&dev, REG_PHYS_START_HIGH, (area_gpa >> 32) as u32);

        // Open handle and register ping_info buffer at GPA 0x1000
        write_reg(&dev, REG_COMMAND, CMD_GEN_HANDLE);
        assert_eq!(read_reg(&dev, REG_STATUS), 0);
        let handle = read_reg(&dev, REG_HANDLE);
        assert!(handle >= 1);

        let ping_gpa = 0x1000u64;
        write_reg(&dev, REG_HANDLE, handle);
        write_reg(&dev, REG_PING_INFO_ADDR_LOW, ping_gpa as u32);
        write_reg(&dev, REG_PING_INFO_ADDR_HIGH, (ping_gpa >> 32) as u32);
        write_reg(&dev, REG_COMMAND, CMD_TELL_PING_INFO_ADDR);
        assert_eq!(read_reg(&dev, REG_STATUS), 0);

        // Establish HostMemoryAllocator (type 5)
        let mut ping = [0u8; 40];
        ping[16..24].copy_from_slice(&DEV_TYPE_HOST_MEMORY_ALLOCATOR.to_le_bytes());
        mem.write_guest(ping_gpa, &ping).unwrap();
        write_reg(&dev, REG_PING, handle);
        mem.read_guest(ping_gpa, &mut ping).unwrap();
        assert_eq!(u64::from_le_bytes(ping[16..24].try_into().unwrap()), 0);

        // Allocate a block via MMIO command
        write_reg(&dev, REG_BLOCK_SIZE_LOW, 256);
        write_reg(&dev, REG_BLOCK_SIZE_HIGH, 0);
        write_reg(&dev, REG_COMMAND, CMD_ALLOCATE_BLOCK);
        assert_eq!(read_reg(&dev, REG_STATUS), 0);
        let offset = (read_reg(&dev, REG_BLOCK_OFFSET_LOW) as u64)
            | ((read_reg(&dev, REG_BLOCK_OFFSET_HIGH) as u64) << 32);
        let alloc_size = (read_reg(&dev, REG_BLOCK_SIZE_LOW) as u64)
            | ((read_reg(&dev, REG_BLOCK_SIZE_HIGH) as u64) << 32);
        assert_eq!(offset, 0);
        // QEMU's address_space_align_size((256 + 2*4096 - 2) / 4096 * 4096) == 8192
        assert_eq!(alloc_size, 8192);

        // Ping Allocate (cmd 1)
        let phys = area_gpa + offset;
        ping[0..8].copy_from_slice(&phys.to_le_bytes());
        ping[8..16].copy_from_slice(&alloc_size.to_le_bytes());
        ping[16..24].copy_from_slice(&HMA_CMD_ALLOCATE.to_le_bytes());
        mem.write_guest(ping_gpa, &ping).unwrap();
        write_reg(&dev, REG_PING, handle);
        mem.read_guest(ping_gpa, &mut ping).unwrap();
        assert_eq!(u64::from_le_bytes(ping[16..24].try_into().unwrap()), 0);

        // Ping Unallocate (cmd 2)
        ping[16..24].copy_from_slice(&HMA_CMD_UNALLOCATE.to_le_bytes());
        mem.write_guest(ping_gpa, &ping).unwrap();
        write_reg(&dev, REG_PING, handle);
        mem.read_guest(ping_gpa, &mut ping).unwrap();
        assert_eq!(u64::from_le_bytes(ping[16..24].try_into().unwrap()), 0);

        // Destroy handle
        write_reg(&dev, REG_HANDLE, handle);
        write_reg(&dev, REG_COMMAND, CMD_DESTROY_HANDLE);
        assert_eq!(read_reg(&dev, REG_STATUS), 0);
    }
}
