use std::sync::Mutex;

/// Trait implemented by PCI devices plugged into `PciBus` (e.g. VirtIO-PCI devices).
pub trait PciDevice: Send + Sync {
    fn device_id_slot(&self) -> u8;
    fn read_config(&self, offset: u16) -> u32;
    fn write_config(&self, offset: u16, data: u32, mask: u32);
    fn mmio_range(&self) -> Option<(u64, u64)>;
    fn mmio_read(&self, offset: u64, data: &mut [u8]);
    fn mmio_write(&self, offset: u64, data: &[u8]);
}

/// Legacy PCI Configuration Mechanism #1 (`0xCF8`/`0xCFC..=0xCFF`) + MMIO BAR dispatcher.
pub struct PciBus {
    config_addr: Mutex<u32>,
    devices: Vec<std::sync::Arc<dyn PciDevice>>,
}

impl PciBus {
    pub fn new() -> Self {
        Self {
            config_addr: Mutex::new(0),
            devices: Vec::new(),
        }
    }

    pub fn add_device(&mut self, dev: std::sync::Arc<dyn PciDevice>) {
        self.devices.push(dev);
    }

    pub fn io_read(&self, port: u16, size: u16) -> Option<u32> {
        match port {
            0xCF8 => Some(*self.config_addr.lock().unwrap()),
            0xCFC..=0xCFF => {
                let addr = *self.config_addr.lock().unwrap();
                if (addr & 0x8000_0000) == 0 {
                    return Some(0xFFFF_FFFF);
                }
                let bus = (addr >> 16) & 0xFF;
                let dev = ((addr >> 11) & 0x1F) as u8;
                let func = (addr >> 8) & 0x07;
                let reg = ((addr & 0xFC) + ((port - 0xCFC) as u32)) as u16;
                let dword = self.read_config_dword(bus, dev, func, reg & !3);
                let shift = (reg & 3) * 8;
                let mask = match size {
                    1 => 0xFF,
                    2 => 0xFFFF,
                    _ => 0xFFFF_FFFF,
                };
                Some((dword >> shift) & mask)
            }
            _ => None,
        }
    }

    pub fn io_write(&self, port: u16, size: u16, val: u32) -> bool {
        match port {
            0xCF8 => {
                *self.config_addr.lock().unwrap() = val;
                true
            }
            0xCFC..=0xCFF => {
                let addr = *self.config_addr.lock().unwrap();
                if (addr & 0x8000_0000) != 0 {
                    let bus = (addr >> 16) & 0xFF;
                    let dev = ((addr >> 11) & 0x1F) as u8;
                    let func = (addr >> 8) & 0x07;
                    let reg = ((addr & 0xFC) + ((port - 0xCFC) as u32)) as u16;
                    let shift = (reg & 3) * 8;
                    let mask: u32 = match size {
                        1 => 0xFFu32 << shift,
                        2 => 0xFFFFu32 << shift,
                        _ => 0xFFFF_FFFF,
                    };
                    let shifted_val = (val << shift) & mask;
                    self.write_config_dword(bus, dev, func, reg & !3, shifted_val, mask);
                }
                true
            }
            _ => false,
        }
    }

    pub fn mmio_read(&self, gpa: u64, data: &mut [u8]) -> bool {
        for dev in &self.devices {
            if let Some((base, size)) = dev.mmio_range() {
                if gpa >= base && gpa + (data.len() as u64) <= base + size {
                    dev.mmio_read(gpa - base, data);
                    return true;
                }
            }
        }
        false
    }

    pub fn mmio_write(&self, gpa: u64, data: &[u8]) -> bool {
        for dev in &self.devices {
            if let Some((base, size)) = dev.mmio_range() {
                if gpa >= base && gpa + (data.len() as u64) <= base + size {
                    dev.mmio_write(gpa - base, data);
                    return true;
                }
            }
        }
        false
    }

    fn read_config_dword(&self, bus: u32, dev: u8, func: u32, offset: u16) -> u32 {
        if bus != 0 || func != 0 {
            return 0xFFFF_FFFF;
        }
        if dev == 0 {
            return match offset {
                0x00 => 0x1237_8086, // Intel 440FX Host Bridge
                0x04 => 0x0000_0000,
                0x08 => 0x0600_0000, // Host Bridge class
                0x0C => 0x0000_0000,
                _ => 0x0000_0000,
            };
        }
        for d in &self.devices {
            if d.device_id_slot() == dev {
                return d.read_config(offset);
            }
        }
        0xFFFF_FFFF
    }

    fn write_config_dword(&self, bus: u32, dev: u8, func: u32, offset: u16, val: u32, mask: u32) {
        if bus != 0 || func != 0 || dev == 0 {
            return;
        }
        for d in &self.devices {
            if d.device_id_slot() == dev {
                d.write_config(offset, val, mask);
                return;
            }
        }
    }
}

impl Default for PciBus {
    fn default() -> Self {
        Self::new()
    }
}
