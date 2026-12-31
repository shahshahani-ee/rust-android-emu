use crate::pci::VirtioDevice;
use crate::queue::{Descriptor, DescriptorChain, VirtQueue, VirtioMem};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

const VIRTIO_ID_BALLOON: u16 = 5;
const VIRTIO_BALLOON_F_MUST_TELL_HOST: u64 = 1 << 0;
const VIRTIO_BALLOON_F_STATS_VQ: u64 = 1 << 1;
const VIRTIO_BALLOON_F_DEFLATE_ON_OOM: u64 = 1 << 2;
const VIRTIO_BALLOON_F_REPORTING: u64 = 1 << 5;

const INFLATE_QUEUE: usize = 0;
const DEFLATE_QUEUE: usize = 1;
pub const STATS_QUEUE: usize = 2;
/// Linux numbers only the queues whose feature was offered, so this follows the stats queue.
const REPORTING_QUEUE: usize = 3;

const PAGE_SIZE: u64 = 4096;
/// Memory goes back to Windows only in blocks of this size. Releasing single pages of a running
/// guest takes about 17 ms each, a whole block well under one.
const PAGES_PER_BLOCK: u64 = 512;
const BLOCK_SIZE: u64 = PAGES_PER_BLOCK * PAGE_SIZE;
/// Linux sends at most 256 page numbers at once; anything much larger is not a real request.
const MAX_PAGE_LIST_BYTES: u32 = 64 * 1024;
const STAT_ENTRY_BYTES: usize = 10;
const STAT_AVAILABLE: u16 = 6;

/// Hands guest-physical memory the guest is not using back to the host.
pub type ReleaseMemory = Arc<dyn Fn(u64, u64) + Send + Sync>;

#[derive(Default)]
struct Stats {
    /// The guest parks one buffer with us; returning it asks for fresh numbers.
    parked: Option<u16>,
    refresh: bool,
    available_bytes: Option<u64>,
}

/// Which pages of one block are in the balloon.
#[derive(Default)]
struct Block([u64; (PAGES_PER_BLOCK / 64) as usize]);

impl Block {
    fn set(&mut self, page: u64, ballooned: bool) {
        let (word, bit) = ((page / 64) as usize, 1u64 << (page % 64));
        if ballooned {
            self.0[word] |= bit;
        } else {
            self.0[word] &= !bit;
        }
    }

    fn is_full(&self) -> bool {
        self.0.iter().all(|word| *word == u64::MAX)
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|word| *word == 0)
    }
}

/// VirtIO memory balloon (VIRTIO_ID_BALLOON = 5). The guest reports pages it has freed, and
/// gives up further pages when the host raises the target.
pub struct VirtioBalloon {
    release: ReleaseMemory,
    /// Page numbers from here on are not guest memory.
    page_limit: u64,
    blocks: Mutex<HashMap<u64, Block>>,
    target_pages: AtomicU32,
    actual_pages: AtomicU32,
    stats: Mutex<Stats>,
    queue_sizes: [u16; 4],
}

impl VirtioBalloon {
    pub fn new(release: ReleaseMemory, memory_end: u64) -> Self {
        Self {
            release,
            page_limit: memory_end / PAGE_SIZE,
            blocks: Mutex::default(),
            target_pages: AtomicU32::new(0),
            actual_pages: AtomicU32::new(0),
            stats: Mutex::new(Stats::default()),
            queue_sizes: [128, 128, 16, 32],
        }
    }

    /// Follow with `VirtioPciDevice::signal_config_change` so the guest notices.
    pub fn set_target_pages(&self, pages: u32) {
        self.target_pages.store(pages, Ordering::Release);
    }

    pub fn actual_pages(&self) -> u32 {
        self.actual_pages.load(Ordering::Acquire)
    }

    /// Follow with `inject_queue_work(STATS_QUEUE)`; the answer arrives a moment later.
    pub fn request_stats(&self) {
        self.stats.lock().unwrap().refresh = true;
    }

    /// Takes the newest "available memory" figure, if one arrived since the last call.
    pub fn take_available_bytes(&self) -> Option<u64> {
        self.stats.lock().unwrap().available_bytes.take()
    }

    fn read_chain(chain: &DescriptorChain, mem: &dyn VirtioMem) -> Vec<u8> {
        let mut data = Vec::new();
        for d in &chain.descriptors {
            if d.is_write_only() || d.len > MAX_PAGE_LIST_BYTES {
                continue;
            }
            let start = data.len();
            data.resize(start + d.len as usize, 0);
            if mem.read_slice(d.addr, &mut data[start..]).is_err() {
                data.truncate(start);
            }
        }
        data
    }

    fn page_numbers(list: &[u8]) -> impl Iterator<Item = u64> {
        list.chunks_exact(4).map(|b| u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
    }

    /// Notes pages entering the balloon and releases every block this completes.
    fn inflate(&self, list: &[u8]) {
        // Held during the release, so that no page of the block can leave the balloon meanwhile.
        let mut blocks = self.blocks.lock().unwrap();
        for page in Self::page_numbers(list).filter(|page| *page < self.page_limit) {
            let number = page / PAGES_PER_BLOCK;
            let block = blocks.entry(number).or_default();
            block.set(page % PAGES_PER_BLOCK, true);
            if block.is_full() {
                (self.release)(number * BLOCK_SIZE, BLOCK_SIZE);
            }
        }
    }

    /// Pages the guest takes back fill themselves in when it touches them.
    fn deflate(&self, list: &[u8]) {
        let mut blocks = self.blocks.lock().unwrap();
        for page in Self::page_numbers(list) {
            let number = page / PAGES_PER_BLOCK;
            if let Some(block) = blocks.get_mut(&number) {
                block.set(page % PAGES_PER_BLOCK, false);
                if block.is_empty() {
                    blocks.remove(&number);
                }
            }
        }
    }

    fn handle_stats(&self, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        let mut st = self.stats.lock().unwrap();
        while let Some(chain) = queue.pop_avail(mem) {
            if let Some(older) = st.parked.replace(chain.head_index) {
                queue.push_used(mem, older, 0);
            }
            let data = Self::read_chain(&chain, mem);
            for entry in data.chunks_exact(STAT_ENTRY_BYTES) {
                if u16::from_le_bytes([entry[0], entry[1]]) == STAT_AVAILABLE {
                    let mut value = [0u8; 8];
                    value.copy_from_slice(&entry[2..]);
                    st.available_bytes = Some(u64::from_le_bytes(value));
                }
            }
        }
        if !std::mem::take(&mut st.refresh) {
            return false;
        }
        let Some(head) = st.parked.take() else {
            return false;
        };
        queue.push_used(mem, head, 0);
        true
    }
}

impl VirtioDevice for VirtioBalloon {
    fn device_type(&self) -> u16 {
        VIRTIO_ID_BALLOON
    }

    fn pci_class(&self) -> u32 {
        0x00FF00
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn features(&self) -> u64 {
        VIRTIO_BALLOON_F_MUST_TELL_HOST
            | VIRTIO_BALLOON_F_STATS_VQ
            | VIRTIO_BALLOON_F_DEFLATE_ON_OOM
            | VIRTIO_BALLOON_F_REPORTING
    }

    fn read_device_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 8];
        cfg[..4].copy_from_slice(&self.target_pages.load(Ordering::Acquire).to_le_bytes());
        cfg[4..].copy_from_slice(&self.actual_pages().to_le_bytes());
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(offset as usize + i).copied().unwrap_or(0);
        }
    }

    fn write_device_config(&self, offset: u64, data: &[u8]) {
        if let (4, Ok(bytes)) = (offset, <[u8; 4]>::try_from(data)) {
            self.actual_pages.store(u32::from_le_bytes(bytes), Ordering::Release);
        }
    }

    fn handle_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        if queue_idx == STATS_QUEUE {
            return self.handle_stats(queue, mem);
        }
        let mut completed = false;
        while let Some(chain) = queue.pop_avail(mem) {
            match queue_idx {
                INFLATE_QUEUE => self.inflate(&Self::read_chain(&chain, mem)),
                REPORTING_QUEUE => {
                    let large = |d: &&Descriptor| u64::from(d.len) >= BLOCK_SIZE;
                    for d in chain.descriptors.iter().filter(|d| d.is_write_only()).filter(large) {
                        (self.release)(d.addr, u64::from(d.len));
                    }
                }
                DEFLATE_QUEUE => self.deflate(&Self::read_chain(&chain, mem)),
                _ => {}
            }
            // Only now may the guest reuse the pages, so this must come after the release.
            queue.push_used(mem, chain.head_index, 0);
            completed = true;
        }
        completed
    }

    fn reset(&self) {
        *self.stats.lock().unwrap() = Stats::default();
        self.blocks.lock().unwrap().clear();
        self.actual_pages.store(0, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x2000;
    const USED: u64 = 0x3000;
    const DATA: u64 = 0x4000;
    const WRITE_ONLY: u16 = 2;

    struct Ram(Mutex<Vec<u8>>);
    impl VirtioMem for Ram {
        fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<(), String> {
            let ram = self.0.lock().unwrap();
            let at = gpa as usize;
            buf.copy_from_slice(ram.get(at..at + buf.len()).ok_or("out of range")?);
            Ok(())
        }
        fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<(), String> {
            let mut ram = self.0.lock().unwrap();
            let at = gpa as usize;
            ram.get_mut(at..at + data.len()).ok_or("out of range")?.copy_from_slice(data);
            Ok(())
        }
    }

    type Released = Arc<Mutex<Vec<(u64, u64)>>>;

    fn setup() -> (VirtioBalloon, Released, Ram, VirtQueue) {
        let released = Released::default();
        let log = Arc::clone(&released);
        let balloon = VirtioBalloon::new(Arc::new(move |gpa, len| {
            log.lock().unwrap().push((gpa, len));
        }), 1 << 30);
        let mut queue = VirtQueue::new(16);
        queue.ready = true;
        (queue.desc_table, queue.avail_ring, queue.used_ring) = (DESC, AVAIL, USED);
        (balloon, released, Ram(Mutex::new(vec![0; 0x8000])), queue)
    }

    fn offer(ram: &Ram, nth: u16, addr: u64, len: u32, flags: u16) {
        let slot = DESC + u64::from(nth) * 16;
        ram.write_slice(slot, &addr.to_le_bytes()).unwrap();
        ram.write_u32(slot + 8, len).unwrap();
        ram.write_u16(slot + 12, flags).unwrap();
        ram.write_u16(AVAIL + 4 + u64::from(nth) * 2, nth).unwrap();
        ram.write_u16(AVAIL + 2, nth + 1).unwrap();
    }

    fn page_list(pages: impl Iterator<Item = u32>) -> Vec<u8> {
        pages.flat_map(u32::to_le_bytes).collect()
    }

    #[test]
    fn only_complete_blocks_are_released() {
        let (balloon, released, ram, mut queue) = setup();
        ram.write_slice(DATA, &page_list(512..1023)).unwrap();
        offer(&ram, 0, DATA, 511 * 4, 0);
        assert!(balloon.handle_queue(INFLATE_QUEUE, &mut queue, &ram));
        assert!(released.lock().unwrap().is_empty());

        ram.write_u32(DATA, 1023).unwrap();
        offer(&ram, 1, DATA, 4, 0);
        assert!(balloon.handle_queue(INFLATE_QUEUE, &mut queue, &ram));
        assert_eq!(*released.lock().unwrap(), [(BLOCK_SIZE, BLOCK_SIZE)]);
        assert_eq!(ram.read_u16(USED + 2), Ok(2));
    }

    #[test]
    fn a_block_with_a_page_taken_back_is_not_released() {
        let (balloon, released, ..) = setup();
        balloon.inflate(&page_list(0..511));
        balloon.deflate(&page_list(7..8));
        balloon.inflate(&page_list(511..512));
        assert!(released.lock().unwrap().is_empty());
        balloon.inflate(&page_list(7..8));
        assert_eq!(*released.lock().unwrap(), [(0, BLOCK_SIZE)]);
        balloon.deflate(&page_list(0..512));
        assert!(balloon.blocks.lock().unwrap().is_empty());
    }

    #[test]
    fn page_numbers_outside_guest_memory_are_ignored() {
        let (balloon, released, ..) = setup();
        balloon.inflate(&page_list(u32::MAX - 511..=u32::MAX));
        assert!(released.lock().unwrap().is_empty());
        assert!(balloon.blocks.lock().unwrap().is_empty());
    }

    #[test]
    fn reported_free_ranges_are_released() {
        let (balloon, released, ram, mut queue) = setup();
        offer(&ram, 0, 0x20_0000, 0x40_0000, WRITE_ONLY);
        assert!(balloon.handle_queue(REPORTING_QUEUE, &mut queue, &ram));
        assert_eq!(*released.lock().unwrap(), [(0x20_0000, 0x40_0000)]);
    }

    #[test]
    fn pages_given_back_to_the_guest_are_not_released() {
        let (balloon, released, ram, mut queue) = setup();
        offer(&ram, 0, DATA, 4, 0);
        assert!(balloon.handle_queue(DEFLATE_QUEUE, &mut queue, &ram));
        assert!(released.lock().unwrap().is_empty());
    }

    #[test]
    fn statistics_buffer_is_returned_only_on_request() {
        let (balloon, _, ram, mut queue) = setup();
        ram.write_u16(DATA, STAT_AVAILABLE).unwrap();
        ram.write_slice(DATA + 2, &123_456u64.to_le_bytes()).unwrap();
        offer(&ram, 0, DATA, STAT_ENTRY_BYTES as u32, 0);
        assert!(!balloon.handle_queue(STATS_QUEUE, &mut queue, &ram));
        assert_eq!(balloon.take_available_bytes(), Some(123_456));
        assert_eq!(balloon.take_available_bytes(), None);
        balloon.request_stats();
        assert!(balloon.handle_queue(STATS_QUEUE, &mut queue, &ram));
        assert!(!balloon.handle_queue(STATS_QUEUE, &mut queue, &ram));
    }

    #[test]
    fn target_is_readable_and_actual_is_writable() {
        let (balloon, ..) = setup();
        balloon.set_target_pages(512);
        balloon.write_device_config(4, &77u32.to_le_bytes());
        let mut cfg = [0u8; 8];
        balloon.read_device_config(0, &mut cfg);
        assert_eq!(cfg, [0, 2, 0, 0, 77, 0, 0, 0]);
        assert_eq!(balloon.actual_pages(), 77);
    }
}
