//! Finding lost and delayed packets in a numbered stream.

use std::collections::BTreeMap;

/// Where a packet belongs in its stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    /// Increases whenever the numbering jumped too far to bridge.
    pub segment: u32,
    /// Packets since the start of the stream, counting missing ones.
    pub position: u64,
}

/// Follows a counter that wraps around, and counts what is missing from it.
#[derive(Clone, Debug)]
pub struct Continuity {
    modulus: u32,
    max_gap: u32,
    last: Option<u32>,
    placed: Placed,
    pub received: u64,
    pub missing: u64,
    pub late: u64,
    pub resyncs: u64,
}

impl Continuity {
    /// `modulus` is the number of distinct counter values. A gap of more than
    /// `max_gap` packets is treated as a restart rather than as loss.
    pub fn new(modulus: u32, max_gap: u32) -> Self {
        Self {
            modulus,
            max_gap,
            last: None,
            placed: Placed {
                segment: 0,
                position: 0,
            },
            received: 0,
            missing: 0,
            late: 0,
            resyncs: 0,
        }
    }

    /// Records a packet. Returns `None` if it is a repeat or arrived too late.
    pub fn push(&mut self, index: u32) -> Option<Placed> {
        if let Some(last) = self.last {
            let step = (index + self.modulus - last) % self.modulus;
            if step == 0 || step >= self.modulus / 2 {
                self.late += 1;
                return None;
            }
            if step > self.max_gap + 1 {
                self.resyncs += 1;
                self.placed.segment += 1;
                self.placed.position += 1;
            } else {
                self.missing += u64::from(step - 1);
                self.placed.position += u64::from(step);
            }
        }
        self.last = Some(index);
        self.received += 1;
        Some(self.placed)
    }
}

/// How late data arrives compared with the quickest data around it.
///
/// The sensor and the PC have separate clocks, so absolute delay is unknown.
/// Comparing within one-minute windows also cancels the drift between them.
#[derive(Debug, Default)]
pub struct Lateness {
    offsets: BTreeMap<(u32, u64), Vec<f64>>,
}

const WINDOW_SECONDS: f64 = 60.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LatenessSummary {
    pub median_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

impl Lateness {
    /// `sampled` and `arrived` are seconds on the sensor's and the PC's clock.
    pub fn record(&mut self, segment: u32, sampled: f64, arrived: f64) {
        let window = (arrived / WINDOW_SECONDS) as u64;
        self.offsets
            .entry((segment, window))
            .or_default()
            .push(arrived - sampled);
    }

    pub fn summary(&self) -> Option<LatenessSummary> {
        let mut late_ms: Vec<f64> = self
            .offsets
            .values()
            .flat_map(|window| {
                let quickest = window.iter().copied().fold(f64::INFINITY, f64::min);
                window.iter().map(move |offset| (offset - quickest) * 1e3)
            })
            .collect();
        late_ms.sort_by(f64::total_cmp);
        let last = late_ms.len().checked_sub(1)?;
        let at = |share: f64| late_ms[(last as f64 * share) as usize];
        Some(LatenessSummary {
            median_ms: at(0.5),
            p99_ms: at(0.99),
            max_ms: at(1.0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn byte_counter(indexes: &[u32]) -> Continuity {
        let mut stream = Continuity::new(256, 32);
        for index in indexes {
            stream.push(*index);
        }
        stream
    }

    #[test]
    fn unbroken_stream_loses_nothing_across_a_wrap() {
        let stream = byte_counter(&[254, 255, 0, 1]);
        assert_eq!((stream.received, stream.missing), (4, 0));
    }

    #[test]
    fn counts_every_packet_in_a_gap_even_across_a_wrap() {
        assert_eq!(byte_counter(&[254, 2]).missing, 3);
    }

    #[test]
    fn fills_the_longest_allowed_gap_and_resyncs_beyond_it() {
        let filled = byte_counter(&[0, 33]);
        assert_eq!((filled.missing, filled.resyncs), (32, 0));
        let jumped = byte_counter(&[0, 34]);
        assert_eq!((jumped.missing, jumped.resyncs), (0, 1));
    }

    #[test]
    fn drops_repeats_and_packets_from_the_past() {
        let mut stream = byte_counter(&[10, 11]);
        assert_eq!(stream.push(11), None);
        assert_eq!(stream.push(9), None);
        assert_eq!((stream.late, stream.received), (2, 2));
    }

    #[test]
    fn positions_leave_room_for_missing_packets() {
        let mut stream = byte_counter(&[5, 6]);
        let expected = Placed {
            segment: 0,
            position: 4,
        };
        assert_eq!(stream.push(9), Some(expected));
    }

    #[test]
    fn lateness_is_relative_to_the_quickest_arrival() {
        let mut lateness = Lateness::default();
        for (sampled, arrived) in [(0.0, 5.0), (1.0, 6.05), (2.0, 7.0)] {
            lateness.record(0, sampled, arrived);
        }
        let summary = lateness.summary().expect("has data");
        assert!((summary.max_ms - 50.0).abs() < 1e-6);
        assert!(summary.median_ms.abs() < 1e-6);
    }

    #[test]
    fn clock_drift_between_minutes_is_not_lateness() {
        let mut lateness = Lateness::default();
        lateness.record(0, 0.0, 1.0);
        lateness.record(0, 600.0, 601.5);
        assert_eq!(lateness.summary().map(|s| s.max_ms), Some(0.0));
    }

    #[test]
    fn no_data_has_no_summary() {
        assert_eq!(Lateness::default().summary(), None);
    }
}
