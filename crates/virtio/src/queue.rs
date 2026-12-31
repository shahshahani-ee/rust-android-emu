use std::sync::atomic::{fence, Ordering};

pub const VRING_DESC_F_NEXT: u16 = 1;
pub const VRING_DESC_F_WRITE: u16 = 2;
pub const VRING_DESC_F_INDIRECT: u16 = 4;

/// Guest RAM access abstraction for VirtIO devices.
pub trait VirtioMem: Send + Sync {
    fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<(), String>;
    fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<(), String>;

    /// Optional zero-copy host pointer translation (used by virtio-gpu gfxstream iovecs).
    fn gpa_to_host_ptr(&self, _gpa: u64, _len: usize) -> Option<*mut u8> {
        None
    }

    fn read_u16(&self, gpa: u64) -> Result<u16, String> {
        let mut b = [0u8; 2];
        self.read_slice(gpa, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    fn read_u32(&self, gpa: u64) -> Result<u32, String> {
        let mut b = [0u8; 4];
        self.read_slice(gpa, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&self, gpa: u64) -> Result<u64, String> {
        let mut b = [0u8; 8];
        self.read_slice(gpa, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn write_u16(&self, gpa: u64, val: u16) -> Result<(), String> {
        self.write_slice(gpa, &val.to_le_bytes())
    }

    fn write_u32(&self, gpa: u64, val: u32) -> Result<(), String> {
        self.write_slice(gpa, &val.to_le_bytes())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl Descriptor {
    pub fn is_write_only(&self) -> bool {
        (self.flags & VRING_DESC_F_WRITE) != 0
    }
    pub fn has_next(&self) -> bool {
        (self.flags & VRING_DESC_F_NEXT) != 0
    }
    pub fn is_indirect(&self) -> bool {
        (self.flags & VRING_DESC_F_INDIRECT) != 0
    }
}

#[derive(Debug, Clone)]
pub struct DescriptorChain {
    pub head_index: u16,
    pub descriptors: Vec<Descriptor>,
}

/// VirtIO Split Virtqueue state (VirtIO 1.1 Section 2.6).
#[derive(Debug, Clone)]
pub struct VirtQueue {
    pub max_size: u16,
    pub size: u16,
    pub ready: bool,
    pub desc_table: u64,
    pub avail_ring: u64,
    pub used_ring: u64,
    pub msix_vector: u16,
    pub next_avail: u16,
    pub next_used: u16,
}

impl VirtQueue {
    pub fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            ready: false,
            desc_table: 0,
            avail_ring: 0,
            used_ring: 0,
            msix_vector: 0xFFFF,
            next_avail: 0,
            next_used: 0,
        }
    }

    pub fn reset(&mut self) {
        self.size = self.max_size;
        self.ready = false;
        self.desc_table = 0;
        self.avail_ring = 0;
        self.used_ring = 0;
        self.msix_vector = 0xFFFF;
        self.next_avail = 0;
        self.next_used = 0;
    }

    fn read_desc(mem: &dyn VirtioMem, table_gpa: u64, idx: u16) -> Option<Descriptor> {
        let off = table_gpa.checked_add((idx as u64) * 16)?;
        let mut raw = [0u8; 16];
        mem.read_slice(off, &mut raw).ok()?;
        Some(Descriptor {
            addr: u64::from_le_bytes(raw[0..8].try_into().ok()?),
            len: u32::from_le_bytes(raw[8..12].try_into().ok()?),
            flags: u16::from_le_bytes(raw[12..14].try_into().ok()?),
            next: u16::from_le_bytes(raw[14..16].try_into().ok()?),
        })
    }

    /// Pop the next available descriptor chain from the guest's available ring.
    pub fn pop_avail(&mut self, mem: &dyn VirtioMem) -> Option<DescriptorChain> {
        if !self.ready || self.size == 0 {
            return None;
        }
        let avail_idx = mem.read_u16(self.avail_ring + 2).ok()?;
        fence(Ordering::Acquire);
        if avail_idx == self.next_avail {
            return None;
        }

        let ring_slot = (self.next_avail % self.size) as u64;
        let head_index = mem.read_u16(self.avail_ring + 4 + ring_slot * 2).ok()?;
        self.next_avail = self.next_avail.wrapping_add(1);

        let mut descriptors = Vec::with_capacity(4);
        let mut cur_idx = head_index;
        let mut limit = self.size as usize;

        loop {
            if cur_idx >= self.size || limit == 0 {
                break;
            }
            limit -= 1;
            let desc = Self::read_desc(mem, self.desc_table, cur_idx)?;
            if desc.is_indirect() {
                // Walk indirect descriptor table
                let count = (desc.len / 16) as u16;
                let mut ind_idx = 0u16;
                let mut ind_limit = count as usize;
                while ind_idx < count && ind_limit > 0 {
                    ind_limit -= 1;
                    let ind = Self::read_desc(mem, desc.addr, ind_idx)?;
                    descriptors.push(ind);
                    if ind.has_next() {
                        ind_idx = ind.next;
                    } else {
                        break;
                    }
                }
                break;
            } else {
                descriptors.push(desc);
                if desc.has_next() {
                    cur_idx = desc.next;
                } else {
                    break;
                }
            }
        }

        Some(DescriptorChain {
            head_index,
            descriptors,
        })
    }

    /// Push a completed descriptor chain head and total written byte length to the used ring.
    pub fn push_used(&mut self, mem: &dyn VirtioMem, head_index: u16, len: u32) {
        if !self.ready || self.size == 0 {
            return;
        }
        let slot = (self.next_used % self.size) as u64;
        let elem_gpa = self.used_ring + 4 + slot * 8;
        let _ = mem.write_u32(elem_gpa, head_index as u32);
        let _ = mem.write_u32(elem_gpa + 4, len);
        fence(Ordering::Release);
        self.next_used = self.next_used.wrapping_add(1);
        let _ = mem.write_u16(self.used_ring + 2, self.next_used);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct VecVirtMem(Mutex<Vec<u8>>);
    impl VirtioMem for VecVirtMem {
        fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<(), String> {
            let m = self.0.lock().unwrap();
            let s = gpa as usize;
            buf.copy_from_slice(&m[s..s + buf.len()]);
            Ok(())
        }
        fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<(), String> {
            let mut m = self.0.lock().unwrap();
            let s = gpa as usize;
            m[s..s + data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    #[test]
    fn split_virtqueue_pops_chain_and_pushes_used() {
        let mem = VecVirtMem(Mutex::new(vec![0u8; 65536]));
        let mut q = VirtQueue::new(16);
        q.desc_table = 0x1000;
        q.avail_ring = 0x2000;
        q.used_ring = 0x3000;
        q.ready = true;

        // Desc 0 -> Desc 1
        let mut d0 = [0u8; 16];
        d0[0..8].copy_from_slice(&0x4000u64.to_le_bytes());
        d0[8..12].copy_from_slice(&16u32.to_le_bytes());
        d0[12..14].copy_from_slice(&VRING_DESC_F_NEXT.to_le_bytes());
        d0[14..16].copy_from_slice(&1u16.to_le_bytes());
        mem.write_slice(0x1000, &d0).unwrap();

        let mut d1 = [0u8; 16];
        d1[0..8].copy_from_slice(&0x5000u64.to_le_bytes());
        d1[8..12].copy_from_slice(&1u32.to_le_bytes());
        d1[12..14].copy_from_slice(&VRING_DESC_F_WRITE.to_le_bytes());
        mem.write_slice(0x1010, &d1).unwrap();

        // Avail ring: idx=1, ring[0]=0
        mem.write_u16(0x2002, 1).unwrap();
        mem.write_u16(0x2004, 0).unwrap();

        let chain = q.pop_avail(&mem).unwrap();
        assert_eq!(chain.head_index, 0);
        assert_eq!(chain.descriptors.len(), 2);
        assert!(!chain.descriptors[0].is_write_only());
        assert!(chain.descriptors[1].is_write_only());

        q.push_used(&mem, chain.head_index, 1);
        assert_eq!(mem.read_u16(0x3002).unwrap(), 1);
        assert_eq!(mem.read_u32(0x3004).unwrap(), 0);
        assert_eq!(mem.read_u32(0x3008).unwrap(), 1);
    }
}
