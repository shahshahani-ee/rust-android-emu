use std::sync::Mutex;

pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
pub const IOAPIC_SIZE: u64 = 0x1000;
pub const IOAPIC_NUM_PINS: usize = 24;

/// Callback used by IoApic to deliver a routed interrupt vector to the hypervisor.
pub trait IrqSink: Send + Sync {
    fn deliver_irq(
        &self,
        destination: u32,
        vector: u8,
        delivery_mode: u8,
        dest_logical: bool,
        level_triggered: bool,
    );
}

struct IoApicState {
    ioregsel: u32,
    id: u32,
    redtbl: [u64; IOAPIC_NUM_PINS],
}

pub struct IoApic {
    state: Mutex<IoApicState>,
}

impl IoApic {
    pub fn new() -> Self {
        // All pins masked by default (bit 16 = 1)
        Self {
            state: Mutex::new(IoApicState {
                ioregsel: 0,
                id: 0,
                redtbl: [1 << 16; IOAPIC_NUM_PINS],
            }),
        }
    }

    pub fn mmio_read(&self, offset: u64) -> u32 {
        let st = self.state.lock().unwrap();
        match offset {
            0x00 => st.ioregsel,
            0x10 => match st.ioregsel {
                0x00 => st.id,
                0x01 => (((IOAPIC_NUM_PINS as u32) - 1) << 16) | 0x11, // IOAPICVER
                0x02 => 0,                                             // IOAPICARB
                r if (0x10..0x10 + (IOAPIC_NUM_PINS as u32) * 2).contains(&r) => {
                    let pin = ((r - 0x10) / 2) as usize;
                    if (r & 1) == 0 {
                        st.redtbl[pin] as u32
                    } else {
                        (st.redtbl[pin] >> 32) as u32
                    }
                }
                _ => 0,
            },
            _ => 0,
        }
    }

    pub fn mmio_write(&self, offset: u64, val: u32) {
        let mut st = self.state.lock().unwrap();
        match offset {
            0x00 => st.ioregsel = val & 0xFF,
            0x10 => match st.ioregsel {
                0x00 => st.id = val & 0x0F00_0000,
                r if (0x10..0x10 + (IOAPIC_NUM_PINS as u32) * 2).contains(&r) => {
                    let pin = ((r - 0x10) / 2) as usize;
                    if (r & 1) == 0 {
                        st.redtbl[pin] = (st.redtbl[pin] & 0xFFFF_FFFF_0000_0000) | (val as u64);
                    } else {
                        st.redtbl[pin] =
                            (st.redtbl[pin] & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// Assert a GSI pin and deliver the configured vector to `sink` if unmasked.
    pub fn raise_irq(&self, pin: u8, sink: &dyn IrqSink) {
        let entry = {
            let st = self.state.lock().unwrap();
            let idx = pin as usize;
            if idx >= IOAPIC_NUM_PINS {
                return;
            }
            st.redtbl[idx]
        };

        let masked = (entry & (1 << 16)) != 0;
        if masked {
            return;
        }
        let vector = (entry & 0xFF) as u8;
        if vector < 0x10 {
            return;
        }
        let delivery_mode = ((entry >> 8) & 0x7) as u8;
        let dest_logical = (entry & (1 << 11)) != 0;
        let level_triggered = (entry & (1 << 15)) != 0;
        let dest = ((entry >> 56) & 0xFF) as u32;
        sink.deliver_irq(dest, vector, delivery_mode, dest_logical, level_triggered);
    }
}

impl Default for IoApic {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TestSink(AtomicU32);
    impl IrqSink for TestSink {
        fn deliver_irq(
            &self,
            _dest: u32,
            vector: u8,
            _delivery_mode: u8,
            _dest_logical: bool,
            _level: bool,
        ) {
            self.0.store(vector as u32, Ordering::SeqCst);
        }
    }

    #[test]
    fn ioapic_routes_unmasked_pin() {
        let ioapic = IoApic::new();
        let sink = TestSink(AtomicU32::new(0));

        // Masked by default
        ioapic.raise_irq(4, &sink);
        assert_eq!(sink.0.load(Ordering::SeqCst), 0);

        // Configure pin 4 -> vector 0x34, unmasked
        ioapic.mmio_write(0x00, 0x10 + 4 * 2);
        ioapic.mmio_write(0x10, 0x34);
        ioapic.mmio_write(0x00, 0x10 + 4 * 2 + 1);
        ioapic.mmio_write(0x10, 0);

        ioapic.raise_irq(4, &sink);
        assert_eq!(sink.0.load(Ordering::SeqCst), 0x34);
    }
}
