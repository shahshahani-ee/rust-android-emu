use crate::pci::VirtioDevice;
use crate::queue::{VirtQueue, VirtioMem};
use std::collections::VecDeque;
use std::sync::Mutex;

// Linux evdev event types
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0;
pub const BTN_TOUCH: u16 = 330;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;

pub const ABS_MAX: i32 = 32767;

// VirtIO-Input config select codes
const VIRTIO_INPUT_CFG_ID_NAME: u8 = 0x01;
const VIRTIO_INPUT_CFG_ID_SERIAL: u8 = 0x02;
const VIRTIO_INPUT_CFG_ID_DEVIDS: u8 = 0x03;
const VIRTIO_INPUT_CFG_PROP_BITS: u8 = 0x10;
const VIRTIO_INPUT_CFG_EV_BITS: u8 = 0x11;
const VIRTIO_INPUT_CFG_ABS_INFO: u8 = 0x12;

#[derive(Debug, Clone, Copy)]
pub struct VirtioInputEvent {
    pub type_: u16,
    pub code: u16,
    pub value: u32,
}

impl VirtioInputEvent {
    pub fn to_bytes(self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0..2].copy_from_slice(&self.type_.to_le_bytes());
        b[2..4].copy_from_slice(&self.code.to_le_bytes());
        b[4..8].copy_from_slice(&self.value.to_le_bytes());
        b
    }
}

#[derive(Clone, Copy)]
enum InputKind {
    Touchscreen,
    Keyboard,
}

struct InputState {
    select: u8,
    subsel: u8,
    pending_events: VecDeque<VirtioInputEvent>,
}

/// VirtIO-Input device (VIRTIO_ID_INPUT = 18) supporting either Touchscreen or Keyboard.
pub struct VirtioInput {
    kind: InputKind,
    name: &'static str,
    serial: &'static str,
    state: Mutex<InputState>,
    queue_sizes: [u16; 2],
}

impl VirtioInput {
    pub fn new_touchscreen() -> Self {
        Self {
            kind: InputKind::Touchscreen,
            name: "RustAndroidTouchscreen",
            serial: "rust-touch-0",
            state: Mutex::new(InputState {
                select: 0,
                subsel: 0,
                pending_events: VecDeque::new(),
            }),
            queue_sizes: [64, 16],
        }
    }

    pub fn new_keyboard() -> Self {
        Self {
            kind: InputKind::Keyboard,
            name: "RustAndroidKeyboard",
            serial: "rust-kbd-0",
            state: Mutex::new(InputState {
                select: 0,
                subsel: 0,
                pending_events: VecDeque::new(),
            }),
            queue_sizes: [64, 16],
        }
    }

    pub fn push_events(&self, events: &[VirtioInputEvent]) {
        let mut st = self.state.lock().unwrap();
        for &ev in events {
            if st.pending_events.len() < 1024 {
                st.pending_events.push_back(ev);
            }
        }
    }

    fn build_config_payload(&self, select: u8, subsel: u8) -> Vec<u8> {
        match select {
            VIRTIO_INPUT_CFG_ID_NAME => self.name.as_bytes().to_vec(),
            VIRTIO_INPUT_CFG_ID_SERIAL => self.serial.as_bytes().to_vec(),
            VIRTIO_INPUT_CFG_ID_DEVIDS => {
                // bustype=6 (VIRTUAL), vendor=0x1AF4, product=1/2, version=1
                let product: u16 = match self.kind {
                    InputKind::Touchscreen => 1,
                    InputKind::Keyboard => 2,
                };
                let mut b = Vec::with_capacity(8);
                b.extend_from_slice(&6u16.to_le_bytes());
                b.extend_from_slice(&0x1AF4u16.to_le_bytes());
                b.extend_from_slice(&product.to_le_bytes());
                b.extend_from_slice(&1u16.to_le_bytes());
                b
            }
            VIRTIO_INPUT_CFG_PROP_BITS => match self.kind {
                // INPUT_PROP_DIRECT = bit 1 (0x02) so Android treats this as a touchscreen!
                InputKind::Touchscreen => vec![0x02],
                InputKind::Keyboard => Vec::new(),
            },
            VIRTIO_INPUT_CFG_EV_BITS => match (self.kind, subsel) {
                (InputKind::Touchscreen, 0x01) => {
                    // EV_KEY: BTN_TOUCH (330)
                    let mut bits = vec![0u8; 48];
                    bits[(BTN_TOUCH / 8) as usize] |= 1 << (BTN_TOUCH % 8);
                    bits
                }
                (InputKind::Touchscreen, 0x03) => {
                    // EV_ABS: ABS_X (0), ABS_Y (1)
                    vec![0x03]
                }
                (InputKind::Keyboard, 0x01) => {
                    // EV_KEY: keys 1..=248 (covers all standard keyboard + Android nav keys)
                    vec![0xFFu8; 32]
                }
                _ => Vec::new(),
            },
            VIRTIO_INPUT_CFG_ABS_INFO => match (self.kind, subsel) {
                (InputKind::Touchscreen, 0) | (InputKind::Touchscreen, 1) => {
                    // { min: 0, max: 32767, fuzz: 0, flat: 0, res: 0 }
                    let mut b = vec![0u8; 20];
                    b[4..8].copy_from_slice(&(ABS_MAX as u32).to_le_bytes());
                    b
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }
}

impl VirtioDevice for VirtioInput {
    fn device_type(&self) -> u16 {
        18 // VIRTIO_ID_INPUT
    }

    fn pci_class(&self) -> u32 {
        0x098000 // Input device controller
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn features(&self) -> u64 {
        0
    }

    fn read_device_config(&self, offset: u64, data: &mut [u8]) {
        let st = self.state.lock().unwrap();
        let payload = self.build_config_payload(st.select, st.subsel);
        let mut cfg = [0u8; 136];
        cfg[0] = st.select;
        cfg[1] = st.subsel;
        cfg[2] = payload.len().min(128) as u8;
        let copy_len = payload.len().min(128);
        cfg[8..8 + copy_len].copy_from_slice(&payload[..copy_len]);

        let start = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(start + i).copied().unwrap_or(0);
        }
    }

    fn write_device_config(&self, offset: u64, data: &[u8]) {
        let mut st = self.state.lock().unwrap();
        for (i, &b) in data.iter().enumerate() {
            match offset + i as u64 {
                0 => st.select = b,
                1 => st.subsel = b,
                _ => {}
            }
        }
    }

    fn handle_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        if queue_idx == 1 {
            // statusq (LEDs etc.) - drain and ignore
            let mut drained = false;
            while let Some(chain) = queue.pop_avail(mem) {
                queue.push_used(mem, chain.head_index, 0);
                drained = true;
            }
            return drained;
        }

        // eventq (queue 0): write pending host events into guest's pre-posted buffers
        let mut st = self.state.lock().unwrap();
        let mut delivered = false;
        while !st.pending_events.is_empty() {
            let Some(chain) = queue.pop_avail(mem) else {
                break;
            };
            let ev = st.pending_events.pop_front().unwrap();
            let raw = ev.to_bytes();
            let mut written = 0u32;
            if let Some(d) = chain.descriptors.first() {
                if d.is_write_only() && d.len >= 8 && mem.write_slice(d.addr, &raw).is_ok() {
                    written = 8;
                }
            }
            queue.push_used(mem, chain.head_index, written);
            delivered = true;
        }
        delivered
    }
}
