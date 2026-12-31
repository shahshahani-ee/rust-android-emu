use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::Mutex;

/// Standard COM1 16550A UART (I/O ports 0x3F8..=0x3FF, IRQ 4).
pub const COM1_BASE: u16 = 0x3F8;
pub const COM1_IRQ: u8 = 4;

const LSR_DATA_READY: u8 = 0x01;
const LSR_THRE: u8 = 0x20;
const LSR_TEMT: u8 = 0x40;

const IER_RX_AVAIL: u8 = 0x01;
const IER_THRE: u8 = 0x02;

struct SerialState {
    ier: u8,
    fcr: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    thre_ip: bool,
    rx_fifo: VecDeque<u8>,
    tx_line_buf: Vec<u8>,
}

pub struct Serial16550 {
    state: Mutex<SerialState>,
}

impl Serial16550 {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SerialState {
                ier: 0,
                fcr: 0,
                lcr: 0x03, // 8N1
                mcr: 0,
                scr: 0,
                dll: 0x0C, // 9600 baud default
                dlm: 0,
                thre_ip: false,
                rx_fifo: VecDeque::new(),
                tx_line_buf: Vec::with_capacity(256),
            }),
        }
    }

    /// Enqueue host keyboard input bytes for the guest to read. Returns `true` if IRQ 4 should fire.
    pub fn enqueue_rx(&self, bytes: &[u8]) -> bool {
        let mut st = self.state.lock().unwrap();
        for &b in bytes {
            if st.rx_fifo.len() < 4096 {
                st.rx_fifo.push_back(b);
            }
        }
        (st.ier & IER_RX_AVAIL) != 0 && !st.rx_fifo.is_empty()
    }

    /// Read a byte from offset `0..=7`. Returns `(value, raise_irq)`.
    pub fn read(&self, offset: u16) -> u8 {
        let mut st = self.state.lock().unwrap();
        let dlab = (st.lcr & 0x80) != 0;
        match offset {
            0 => {
                if dlab {
                    st.dll
                } else {
                    st.rx_fifo.pop_front().unwrap_or(0)
                }
            }
            1 => {
                if dlab {
                    st.dlm
                } else {
                    st.ier
                }
            }
            2 => {
                // IIR: prioritize RX available over THRE
                let fifo_bits = if (st.fcr & 1) != 0 { 0xC0 } else { 0x00 };
                if (st.ier & IER_RX_AVAIL) != 0 && !st.rx_fifo.is_empty() {
                    fifo_bits | 0x04
                } else if (st.ier & IER_THRE) != 0 && st.thre_ip {
                    st.thre_ip = false;
                    fifo_bits | 0x02
                } else {
                    fifo_bits | 0x01 // no interrupt pending
                }
            }
            3 => st.lcr,
            4 => st.mcr,
            5 => {
                // LSR: transmitter always ready
                let mut lsr = LSR_THRE | LSR_TEMT;
                if !st.rx_fifo.is_empty() {
                    lsr |= LSR_DATA_READY;
                }
                lsr
            }
            6 => 0xB0, // MSR: DCD | DSR | CTS asserted
            7 => st.scr,
            _ => 0xFF,
        }
    }

    /// Write a byte to offset `0..=7`. Returns `true` if COM1 IRQ should be asserted.
    pub fn write(&self, offset: u16, val: u8) -> bool {
        let mut st = self.state.lock().unwrap();
        let dlab = (st.lcr & 0x80) != 0;
        match offset {
            0 => {
                if dlab {
                    st.dll = val;
                    false
                } else if (st.mcr & 0x10) != 0 {
                    // Loopback mode (Linux 8250 probe tests loopback!)
                    st.rx_fifo.push_back(val);
                    (st.ier & IER_RX_AVAIL) != 0
                } else {
                    st.tx_line_buf.push(val);
                    if val == b'\n' || st.tx_line_buf.len() >= 128 {
                        let _ = io::stdout().write_all(&st.tx_line_buf);
                        let _ = io::stdout().flush();
                        st.tx_line_buf.clear();
                    }
                    st.thre_ip = true;
                    (st.ier & IER_THRE) != 0
                }
            }
            1 => {
                if dlab {
                    st.dlm = val;
                    false
                } else {
                    let prev_thre = (st.ier & IER_THRE) != 0;
                    st.ier = val & 0x0F;
                    if !prev_thre && (st.ier & IER_THRE) != 0 {
                        st.thre_ip = true;
                    }
                    ((st.ier & IER_THRE) != 0 && st.thre_ip)
                        || ((st.ier & IER_RX_AVAIL) != 0 && !st.rx_fifo.is_empty())
                }
            }
            2 => {
                st.fcr = val;
                if (val & 0x02) != 0 {
                    st.rx_fifo.clear();
                }
                false
            }
            3 => {
                st.lcr = val;
                false
            }
            4 => {
                st.mcr = val;
                false
            }
            7 => {
                st.scr = val;
                false
            }
            _ => false,
        }
    }

    pub fn flush(&self) {
        let mut st = self.state.lock().unwrap();
        if !st.tx_line_buf.is_empty() {
            let _ = io::stdout().write_all(&st.tx_line_buf);
            let _ = io::stdout().flush();
            st.tx_line_buf.clear();
        }
    }
}

impl Default for Serial16550 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_loopback_and_rx_fifo() {
        let uart = Serial16550::new();
        // Enable loopback
        uart.write(4, 0x10);
        uart.write(0, b'A');
        assert_eq!(uart.read(5) & LSR_DATA_READY, LSR_DATA_READY);
        assert_eq!(uart.read(0), b'A');
        assert_eq!(uart.read(5) & LSR_DATA_READY, 0);
    }
}
