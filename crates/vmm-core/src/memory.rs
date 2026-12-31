//! Keeps the emulator's memory close to what Android really uses.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use virtio::balloon::STATS_QUEUE;
use virtio::{VirtioBalloon, VirtioPciDevice};

const PAGES_PER_MIB: u64 = 256;
const MIB: u64 = 1024 * 1024;
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Memory above this stays idle in Android, so Windows can have it.
const PLENTY_MIB: u64 = 900;
/// Below this Android starts closing background apps, so it gets memory back.
const SCARCE_MIB: u64 = 650;
const STEP_MIB: u64 = 128;
/// Android starts with this much and always keeps it. Withholding the rest from the start works
/// far better than taking it back later: used memory is too scattered to be returned.
const START_MIB: u64 = 2048;

/// The next balloon size in MiB. `target` is the size asked for, `actual` the one reached, and
/// `available` what Android could still use.
fn next_size(target: u64, actual: u64, available: u64, total: u64) -> u64 {
    if available > PLENTY_MIB {
        let step = (available - PLENTY_MIB).min(STEP_MIB);
        (target + step).min(largest_size(total))
    } else if available < SCARCE_MIB {
        actual.min(target).saturating_sub(SCARCE_MIB - available + STEP_MIB)
    } else {
        target
    }
}

fn largest_size(total: u64) -> u64 {
    total.saturating_sub(START_MIB)
}

/// Call before Android starts, so that it finds the balloon size when it loads the driver.
pub fn start(
    balloon: Arc<VirtioBalloon>,
    pci: Arc<VirtioPciDevice>,
    total_mib: u64,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let mut target = largest_size(total_mib);
    balloon.set_target_pages((target * PAGES_PER_MIB) as u32);
    std::thread::Builder::new().name("memory-balloon".into()).spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if let Some(available) = balloon.take_available_bytes() {
                let available = available / MIB;
                let actual = u64::from(balloon.actual_pages()) / PAGES_PER_MIB;
                let next = next_size(target, actual, available, total_mib);
                if next != target {
                    log::debug!("balloon: {available} MiB available, {actual} -> {next} MiB");
                    target = next;
                    balloon.set_target_pages((next * PAGES_PER_MIB) as u32);
                    pci.signal_config_change();
                }
            }
            balloon.request_stats();
            pci.inject_queue_work(STATS_QUEUE);
            std::thread::sleep(CHECK_INTERVAL);
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_in_steps_while_memory_is_plentiful() {
        assert_eq!(next_size(0, 0, 1600, 3072), 128);
        assert_eq!(next_size(500, 400, 910, 3072), 510);
    }

    #[test]
    fn never_takes_what_android_started_with() {
        assert_eq!(next_size(1000, 1000, 2000, 3072), 1024);
        assert_eq!(next_size(0, 0, 1400, 2048), 0);
        assert_eq!(largest_size(1024), 0);
    }

    #[test]
    fn gives_memory_back_when_scarce() {
        assert_eq!(next_size(700, 700, 600, 3072), 522);
        assert_eq!(next_size(1000, 700, 600, 3072), 522, "counts from the size reached");
        assert_eq!(next_size(100, 100, 100, 3072), 0);
    }

    #[test]
    fn holds_still_in_between() {
        assert_eq!(next_size(700, 300, 800, 3072), 700);
    }
}
