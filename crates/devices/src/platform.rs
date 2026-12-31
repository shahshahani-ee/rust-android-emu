use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// ACPI PM Timer runs at 3.579545 MHz.
const PM_TIMER_FREQ_HZ: u128 = 3_579_545;
/// Legacy PIT runs at 1.193182 MHz.
const PIT_FREQ_HZ: u128 = 1_193_182;
/// Later than this, missed interrupts are dropped instead of made up for.
const MAX_PIT_LAG: Duration = Duration::from_millis(50);
/// Longest sleep between checks whether the guest reprogrammed a running timer.
const PIT_CHECK: Duration = Duration::from_millis(2);

struct PitChannel0 {
    reload: u16,
    write_hi: bool,
    /// Modes 0 and 4 fire once; the others repeat.
    one_shot: bool,
    /// When the next interrupt falls due; `None` while the timer is off.
    due: Option<Instant>,
}

impl PitChannel0 {
    fn period(&self) -> Duration {
        let reload = if self.reload == 0 { 65536 } else { u64::from(self.reload) };
        let micros = reload * 1_000_000 / PIT_FREQ_HZ as u64;
        Duration::from_micros(micros.clamp(1_000, 100_000))
    }

    /// Takes the interrupt if it is due and arranges the next one.
    fn take_tick(&mut self, now: Instant) -> bool {
        let Some(due) = self.due.filter(|due| *due <= now) else {
            return false;
        };
        // Counting from the due time, not from now, keeps the rate exact. Linux compares it
        // with the CPU's own timer at boot and gives that one up if they disagree.
        let next = due + self.period();
        let next = if now > next + MAX_PIT_LAG { now + self.period() } else { next };
        self.due = (!self.one_shot).then_some(next);
        true
    }
}

struct PitChannel2 {
    reload: u16,
    latch: u16,
    write_hi: bool,
    read_hi: bool,
    gate_high: bool,
    started_at: Instant,
}

struct PlatformState {
    cmos_index: u8,
    pit_ch0: PitChannel0,
    pit_ch2: PitChannel2,
    pic_imr_master: u8,
    pic_imr_slave: u8,
    pm1a_sts: u16,
    pm1a_en: u16,
    pm1a_cnt: u16,
}

/// Core legacy PC platform stubs required by Linux x86_64 early boot:
/// - ACPI PM1a EVT/CNT (0x600..0x605) and PM Timer (0x608)
/// - PIT Channel 0 (IRQ 0 periodic ticks) & Channel 2 / Port 0x61
/// - CMOS RTC (0x70..=0x71) returning host UTC wall-clock time
/// - 8259 PIC stub (0x20..=0x21, 0xA0..=0xA1)
/// - Reset ports (0x64 / 0xCF9) to trigger clean VM exit
pub struct PlatformDevices {
    boot_time: Instant,
    pm1a_evt_port: u16,
    pm1a_cnt_port: u16,
    pm_tmr_port: u16,
    state: Mutex<PlatformState>,
    pit_started: Condvar,
    shutdown_requested: AtomicBool,
}

impl PlatformDevices {
    pub fn new(pm1a_evt_port: u16, pm1a_cnt_port: u16, pm_tmr_port: u16) -> Self {
        let now = Instant::now();
        Self {
            boot_time: now,
            pm1a_evt_port,
            pm1a_cnt_port,
            pm_tmr_port,
            state: Mutex::new(PlatformState {
                cmos_index: 0,
                pit_ch0: PitChannel0 {
                    reload: 4772, // ~250 Hz default active BIOS timer so Linux check_timer() passes
                    write_hi: false,
                    one_shot: false,
                    due: Some(Instant::now()),
                },
                pit_ch2: PitChannel2 {
                    reload: 0,
                    latch: 0,
                    write_hi: false,
                    read_hi: false,
                    gate_high: false,
                    started_at: now,
                },
                pic_imr_master: 0xFF,
                pic_imr_slave: 0xFF,
                pm1a_sts: 0,
                pm1a_en: 0,
                pm1a_cnt: 0,
            }),
            pit_started: Condvar::new(),
            shutdown_requested: AtomicBool::new(false),
        }
    }

    /// Waits for the next interrupt of channel 0. `false` when the timer stayed off for
    /// `timeout`, or is not due yet and worth another call.
    pub fn wait_pit_tick(&self, timeout: Duration) -> bool {
        let st = self.state.lock().unwrap();
        let (mut st, _) = self
            .pit_started
            .wait_timeout_while(st, timeout, |st| st.pit_ch0.due.is_none())
            .unwrap();
        let now = Instant::now();
        if st.pit_ch0.take_tick(now) {
            return true;
        }
        let Some(due) = st.pit_ch0.due else {
            return false;
        };
        drop(st);
        // Sleeping is far more precise on Windows than a timed wait on the lock.
        std::thread::sleep((due - now).min(PIT_CHECK));
        self.state.lock().unwrap().pit_ch0.take_tick(Instant::now())
    }

    pub fn shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::Relaxed)
    }

    pub fn io_read(&self, port: u16) -> Option<u32> {
        if port == self.pm_tmr_port {
            let elapsed_ns = self.boot_time.elapsed().as_nanos();
            let ticks = ((elapsed_ns * PM_TIMER_FREQ_HZ) / 1_000_000_000) as u32;
            return Some(ticks);
        }
        if port == self.pm1a_evt_port {
            return Some(self.state.lock().unwrap().pm1a_sts as u32);
        }
        if port == self.pm1a_evt_port + 2 {
            return Some(self.state.lock().unwrap().pm1a_en as u32);
        }
        if port == self.pm1a_cnt_port {
            return Some(self.state.lock().unwrap().pm1a_cnt as u32);
        }

        let mut st = self.state.lock().unwrap();
        match port {
            // 8259 PIC
            0x20 => Some(0x00),
            0x21 => Some(st.pic_imr_master as u32),
            0xA0 => Some(0x00),
            0xA1 => Some(st.pic_imr_slave as u32),

            // PIT channel 2 counter
            0x42 => {
                let val = if st.pit_ch2.read_hi {
                    st.pit_ch2.read_hi = false;
                    (st.pit_ch2.latch >> 8) as u8
                } else {
                    st.pit_ch2.read_hi = true;
                    (st.pit_ch2.latch & 0xFF) as u8
                };
                Some(val as u32)
            }

            // Port 0x61 (NMI Status & Control / PIT Ch2 output bit 5)
            0x61 => {
                let mut v = if st.pit_ch2.gate_high { 0x01 } else { 0x00 };
                let reload = if st.pit_ch2.reload == 0 {
                    65536u128
                } else {
                    st.pit_ch2.reload as u128
                };
                let elapsed_ticks =
                    (st.pit_ch2.started_at.elapsed().as_nanos() * PIT_FREQ_HZ) / 1_000_000_000;
                if st.pit_ch2.gate_high && elapsed_ticks >= reload {
                    v |= 0x20; // OUT2 high: countdown finished!
                }
                Some(v as u32)
            }

            // i8042 keyboard controller status
            0x64 => Some(0x00),

            // CMOS RTC data
            0x71 => Some(read_cmos_rtc(st.cmos_index & 0x7F) as u32),

            _ => None,
        }
    }

    pub fn io_write(&self, port: u16, val: u32) -> bool {
        if port == self.pm1a_evt_port {
            let mut st = self.state.lock().unwrap();
            st.pm1a_sts &= !(val as u16); // write-1-to-clear
            return true;
        }
        if port == self.pm1a_evt_port + 2 {
            self.state.lock().unwrap().pm1a_en = val as u16;
            return true;
        }
        if port == self.pm1a_cnt_port {
            let v = val as u16;
            self.state.lock().unwrap().pm1a_cnt = v;
            if (v & (1 << 13)) != 0 {
                // SLP_EN -> ACPI poweroff
                self.shutdown_requested.store(true, Ordering::SeqCst);
            }
            return true;
        }

        let mut st = self.state.lock().unwrap();
        let b = val as u8;
        match port {
            0x20 | 0xA0 => true,
            0x21 => {
                st.pic_imr_master = b;
                true
            }
            0xA1 => {
                st.pic_imr_slave = b;
                true
            }
            // PIT command register
            0x43 => {
                let channel = (b >> 6) & 3;
                if channel == 0 && (b & 0x30) != 0 {
                    // Counting starts once the new count is written. Linux switches the timer
                    // off by selecting mode 0, so it must not keep ticking here.
                    st.pit_ch0.write_hi = false;
                    st.pit_ch0.due = None;
                    st.pit_ch0.one_shot = matches!((b >> 1) & 7, 0 | 4);
                } else if channel == 2 {
                    if (b & 0x30) == 0 {
                        // Latch counter
                        let elapsed = (st.pit_ch2.started_at.elapsed().as_nanos() * PIT_FREQ_HZ)
                            / 1_000_000_000;
                        let reload = if st.pit_ch2.reload == 0 {
                            65536u128
                        } else {
                            st.pit_ch2.reload as u128
                        };
                        let rem = reload.saturating_sub(elapsed) as u16;
                        st.pit_ch2.latch = rem;
                        st.pit_ch2.read_hi = false;
                    } else {
                        st.pit_ch2.write_hi = false;
                        st.pit_ch2.read_hi = false;
                    }
                }
                true
            }
            0x40 => {
                if !st.pit_ch0.write_hi {
                    st.pit_ch0.reload = (st.pit_ch0.reload & 0xFF00) | (b as u16);
                    st.pit_ch0.write_hi = true;
                } else {
                    st.pit_ch0.reload = (st.pit_ch0.reload & 0x00FF) | ((b as u16) << 8);
                    st.pit_ch0.write_hi = false;
                    st.pit_ch0.due = Some(Instant::now() + st.pit_ch0.period());
                    self.pit_started.notify_all();
                }
                true
            }
            0x41 => true,
            0x42 => {
                if !st.pit_ch2.write_hi {
                    st.pit_ch2.reload = (st.pit_ch2.reload & 0xFF00) | (b as u16);
                    st.pit_ch2.write_hi = true;
                } else {
                    st.pit_ch2.reload = (st.pit_ch2.reload & 0x00FF) | ((b as u16) << 8);
                    st.pit_ch2.write_hi = false;
                    st.pit_ch2.started_at = Instant::now();
                }
                true
            }
            0x61 => {
                let new_gate = (b & 1) != 0;
                if new_gate && !st.pit_ch2.gate_high {
                    st.pit_ch2.started_at = Instant::now();
                }
                st.pit_ch2.gate_high = new_gate;
                true
            }
            0x64 => {
                if b == 0xFE {
                    // i8042 CPU reset
                    self.shutdown_requested.store(true, Ordering::SeqCst);
                }
                true
            }
            0x70 => {
                st.cmos_index = b;
                true
            }
            0x71 => true,
            0xCF9 => {
                if (b & 0x06) != 0 {
                    self.shutdown_requested.store(true, Ordering::SeqCst);
                }
                true
            }
            _ => false,
        }
    }
}

fn to_bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

fn read_cmos_rtc(reg: u8) -> u8 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Simple UTC breakdown (good enough for RTC boot time)
    let sec = (secs % 60) as u8;
    let min = ((secs / 60) % 60) as u8;
    let hour = ((secs / 3600) % 24) as u8;
    let days = (secs / 86400) as i64;
    let (year, month, day) = civil_from_days(days);

    match reg {
        0x00 => to_bcd(sec),
        0x02 => to_bcd(min),
        0x04 => to_bcd(hour),
        0x06 => ((days + 4).rem_euclid(7) + 1) as u8, // Day of week 1..7
        0x07 => to_bcd(day),
        0x08 => to_bcd(month),
        0x09 => to_bcd((year % 100) as u8),
        0x32 => to_bcd((year / 100) as u8), // Century
        0x0A => 0x26,                       // Status A (not updating)
        0x0B => 0x02,                       // Status B (24-hour BCD mode)
        0x0C => 0x00,
        0x0D => 0x80, // Battery valid
        _ => 0x00,
    }
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 -> Y, M, D).
fn civil_from_days(z: i64) -> (i64, u8, u8) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u8, d as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Duration = Duration::ZERO;

    fn program(platform: &PlatformDevices, command: u32, count: u16) {
        platform.io_write(0x43, command);
        platform.io_write(0x40, u32::from(count & 0xFF));
        platform.io_write(0x40, u32::from(count >> 8));
    }

    fn count_ticks(platform: &PlatformDevices, time: Duration) -> u32 {
        let end = Instant::now() + time;
        let mut ticks = 0;
        while Instant::now() < end {
            ticks += u32::from(platform.wait_pit_tick(NOW));
        }
        ticks
    }

    #[test]
    fn periodic_ticks_keep_the_programmed_rate() {
        let platform = PlatformDevices::new(0x600, 0x604, 0x608);
        program(&platform, 0x34, 4773);
        // 4 ms each. Linux allows two ticks of difference in 25.
        let ticks = count_ticks(&platform, Duration::from_millis(400));
        assert!((98..=101).contains(&ticks), "{ticks} ticks");
    }

    #[test]
    fn a_one_shot_fires_once() {
        let platform = PlatformDevices::new(0x600, 0x604, 0x608);
        program(&platform, 0x30, 1193);
        assert_eq!(count_ticks(&platform, Duration::from_millis(50)), 1);
    }

    #[test]
    fn choosing_a_mode_stops_the_timer_until_a_count_arrives() {
        let platform = PlatformDevices::new(0x600, 0x604, 0x608);
        program(&platform, 0x30, 1193);
        platform.io_write(0x43, 0x34);
        assert_eq!(count_ticks(&platform, Duration::from_millis(20)), 0);
    }

    #[test]
    fn a_long_pause_does_not_cause_a_burst() {
        let mut channel =
            PitChannel0 { reload: 4773, write_hi: false, one_shot: false, due: None };
        let start = Instant::now();
        channel.due = Some(start);
        let late = start + Duration::from_secs(1);
        assert!(channel.take_tick(late));
        assert!(!channel.take_tick(late));
    }
}
