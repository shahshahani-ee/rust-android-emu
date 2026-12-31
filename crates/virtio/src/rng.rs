use crate::pci::VirtioDevice;
use crate::queue::{VirtQueue, VirtioMem};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::Mutex;

/// VirtIO Entropy device (VIRTIO_ID_RNG = 4) providing fast entropy to Android keystore/crypto.
pub struct VirtioRng {
    state: Mutex<u64>,
    queue_sizes: [u16; 1],
}

impl VirtioRng {
    pub fn new() -> Self {
        let seed = RandomState::new().build_hasher().finish() ^ 0x9E37_79B9_7F4A_7C15;
        Self {
            state: Mutex::new(if seed == 0 { 1 } else { seed }),
            queue_sizes: [64],
        }
    }

    fn next_u64(state: &mut u64) -> u64 {
        // SplitMix64
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

impl Default for VirtioRng {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioDevice for VirtioRng {
    fn device_type(&self) -> u16 {
        4 // VIRTIO_ID_RNG
    }

    fn pci_class(&self) -> u32 {
        0x00FF00
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn features(&self) -> u64 {
        0
    }

    fn read_device_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn handle_queue(&self, _queue_idx: usize, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        let mut completed = false;
        let mut st = self.state.lock().unwrap();

        while let Some(chain) = queue.pop_avail(mem) {
            let mut total = 0u32;
            for d in &chain.descriptors {
                if d.is_write_only() {
                    let len = d.len as usize;
                    let mut buf = vec![0u8; len];
                    for chunk in buf.chunks_mut(8) {
                        let r = Self::next_u64(&mut st).to_le_bytes();
                        chunk.copy_from_slice(&r[..chunk.len()]);
                    }
                    if mem.write_slice(d.addr, &buf).is_ok() {
                        total += d.len;
                    }
                }
            }
            queue.push_used(mem, chain.head_index, total);
            completed = true;
        }
        completed
    }
}
