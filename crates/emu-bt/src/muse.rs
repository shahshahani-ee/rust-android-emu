//! Just enough of the Muse protocol to start a stream and check it is complete.
//!
//! Sample values are not decoded. The layouts follow a reference implementation
//! which was checked against real Muse S Gen 2 and Athena headsets.

use std::collections::BTreeMap;

use crate::continuity::{Continuity, Placed};

pub const SERVICE: u128 = 0x0000fe8d_0000_1000_8000_00805f9b34fb;
pub const EEG_HZ: f64 = 256.0;

const CHARACTERISTIC_BASE: u128 = 0x273e0000_4c4d_454d_96be_f03bac821358;
const SHORT_ID_SHIFT: u32 = 96;

pub const CONTROL: u16 = 0x0001;
const CLASSIC_TELEMETRY: u16 = 0x000b;
const CLASSIC_EEG: std::ops::RangeInclusive<u16> = 0x0003..=0x0006;
const CLASSIC_SENSORS: [u16; 10] = [3, 4, 5, 6, 9, 0xa, CLASSIC_TELEMETRY, 0xf, 0x10, 0x11];
const ATHENA_SENSORS: [u16; 2] = [0x0013, 0x0014];

const CLASSIC_PACKET_BYTES: usize = 20;
const CLASSIC_MAX_GAP: u32 = 64;
const CLASSIC_SAMPLES: u64 = 12;
const ATHENA_HEADER_BYTES: usize = 14;
const ATHENA_SUBHEADER_BYTES: usize = 5;
const ATHENA_MAX_GAP: u32 = 32;

/// Full UUID of one of the headset's characteristics.
pub fn characteristic(short_id: u16) -> u128 {
    CHARACTERISTIC_BASE | (u128::from(short_id) << SHORT_ID_SHIFT)
}

/// The inverse of [`characteristic`]; `None` for anything not from Muse.
pub fn short_id(uuid: u128) -> Option<u16> {
    let id = (uuid >> SHORT_ID_SHIFT) as u16;
    (characteristic(id) == uuid).then_some(id)
}

/// Commands are length-prefixed and end with a newline.
pub fn command(text: &str) -> Vec<u8> {
    let length = u8::try_from(text.len() + 1).expect("Muse commands are a few characters");
    [&[length], text.as_bytes(), b"\n"].concat()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    /// Muse 2 and Muse S Gen 2: one characteristic per sensor.
    Classic,
    /// Muse S Athena: every sensor multiplexed into tagged packets.
    Athena,
}

impl Model {
    /// Advertisements look the same, so the characteristics decide.
    pub fn detect(short_ids: &[u16]) -> Self {
        if short_ids.contains(&ATHENA_SENSORS[0]) {
            Self::Athena
        } else {
            Self::Classic
        }
    }

    pub fn sensors(self) -> &'static [u16] {
        match self {
            Self::Classic => &CLASSIC_SENSORS,
            Self::Athena => &ATHENA_SENSORS,
        }
    }

    pub fn start_commands(self) -> &'static [&'static str] {
        match self {
            Self::Classic => &["h", "p61", "s", "d"],
            Self::Athena => &["v6", "s", "h", "p1021", "s", "dc001", "dc001"],
        }
    }
}

/// An EEG packet's place in the recording.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EegTime {
    pub segment: u32,
    /// Seconds since the first sample, on the headset's clock.
    pub seconds: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EegTotals {
    /// Samples per channel.
    pub received: f64,
    pub missing: f64,
    pub late: u64,
    pub resyncs: u64,
}

impl EegTotals {
    pub fn lost_percent(&self) -> f64 {
        let expected = self.received + self.missing;
        if expected == 0.0 {
            0.0
        } else {
            100.0 * self.missing / expected
        }
    }
}

/// Checks a stream of notifications for completeness.
#[derive(Debug)]
pub struct Decoder {
    model: Model,
    /// Keyed by characteristic for Classic, by tag for Athena.
    streams: BTreeMap<u16, Continuity>,
    pub malformed: u64,
    pub unknown_tags: u64,
    pub battery_percent: Option<f64>,
}

impl Decoder {
    pub fn new(model: Model) -> Self {
        Self {
            model,
            streams: BTreeMap::new(),
            malformed: 0,
            unknown_tags: 0,
            battery_percent: None,
        }
    }

    /// Takes one notification and returns the EEG packets found in it.
    ///
    /// For Classic only the first EEG channel is reported, as all four share
    /// the same timing.
    pub fn push(&mut self, short_id: u16, data: &[u8]) -> Vec<EegTime> {
        if short_id == CONTROL {
            return Vec::new();
        }
        match self.model {
            Model::Classic => self.push_classic(short_id, data).into_iter().collect(),
            Model::Athena => self.push_athena(data),
        }
    }

    pub fn eeg(&self) -> EegTotals {
        let streams: Vec<(f64, &Continuity)> = self
            .streams
            .iter()
            .filter_map(|(key, stream)| Some((self.samples_per_packet(*key)? as f64, stream)))
            .collect();
        let channels = match self.model {
            Model::Classic => streams.len().max(1) as f64,
            Model::Athena => 1.0,
        };
        EegTotals {
            received: streams
                .iter()
                .map(|(n, s)| n * s.received as f64)
                .sum::<f64>()
                / channels,
            missing: streams
                .iter()
                .map(|(n, s)| n * s.missing as f64)
                .sum::<f64>()
                / channels,
            late: streams.iter().map(|(_, s)| s.late).sum(),
            resyncs: streams.iter().map(|(_, s)| s.resyncs).sum(),
        }
    }

    /// Samples per channel in one EEG packet; `None` for other sensors.
    fn samples_per_packet(&self, key: u16) -> Option<u64> {
        match (self.model, key) {
            (Model::Classic, key) if CLASSIC_EEG.contains(&key) => Some(CLASSIC_SAMPLES),
            (Model::Athena, 0x11) => Some(4),
            (Model::Athena, 0x12) => Some(2),
            _ => None,
        }
    }

    fn place(&mut self, key: u16, modulus: u32, max_gap: u32, index: u32) -> Option<EegTime> {
        let stream = self
            .streams
            .entry(key)
            .or_insert_with(|| Continuity::new(modulus, max_gap));
        let Placed { segment, position } = stream.push(index)?;
        let samples = self.samples_per_packet(key)?;
        Some(EegTime {
            segment,
            seconds: (position * samples) as f64 / EEG_HZ,
        })
    }

    fn push_classic(&mut self, short_id: u16, data: &[u8]) -> Option<EegTime> {
        if data.len() != CLASSIC_PACKET_BYTES {
            self.malformed += 1;
            return None;
        }
        if short_id == CLASSIC_TELEMETRY {
            self.battery_percent = Some(f64::from(u16::from_be_bytes([data[2], data[3]])) / 512.0);
        }
        let sequence = u16::from_be_bytes([data[0], data[1]]);
        self.place(short_id, 1 << 16, CLASSIC_MAX_GAP, sequence.into())
            .filter(|_| short_id == *CLASSIC_EEG.start())
    }

    fn push_athena(&mut self, mut data: &[u8]) -> Vec<EegTime> {
        let mut found = Vec::new();
        while let Some(&length) = data.first() {
            let length = usize::from(length);
            if length < ATHENA_HEADER_BYTES || length > data.len() {
                self.malformed += 1;
                break;
            }
            let (packet, rest) = data.split_at(length);
            self.walk_athena_packet(packet, &mut found);
            data = rest;
        }
        found
    }

    fn walk_athena_packet(&mut self, packet: &[u8], found: &mut Vec<EegTime>) {
        let (mut tag, mut index) = (packet[9], packet[10]);
        let mut body = &packet[ATHENA_HEADER_BYTES..];
        loop {
            // Without a known length nothing after this point can be located.
            let Some(length) = athena_payload_bytes(tag) else {
                self.unknown_tags += 1;
                return;
            };
            let Some((payload, rest)) = body.split_at_checked(length) else {
                self.malformed += 1;
                return;
            };
            if tag == 0x88 || tag == 0x98 {
                let raw = u16::from_le_bytes([payload[0], payload[1]]);
                self.battery_percent = Some(f64::from(raw) / 256.0);
            } else if self.samples_per_packet(tag.into()).is_some() {
                found.extend(self.place(tag.into(), 1 << 8, ATHENA_MAX_GAP, index.into()));
            }
            if rest.is_empty() {
                return;
            }
            let Some((header, next)) = rest.split_at_checked(ATHENA_SUBHEADER_BYTES) else {
                self.malformed += 1;
                return;
            };
            (tag, index, body) = (header[0], header[1], next);
        }
    }
}

fn athena_payload_bytes(tag: u8) -> Option<usize> {
    match tag {
        0x11 | 0x12 => Some(28),
        0x34 => Some(30),
        0x35 | 0x36 => Some(40),
        0x47 => Some(36),
        0x53 => Some(24),
        0x88 | 0x98 => Some(20),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classic(sequence: u16) -> Vec<u8> {
        let mut data = vec![0; CLASSIC_PACKET_BYTES];
        data[..2].copy_from_slice(&sequence.to_be_bytes());
        data
    }

    /// Builds one Athena packet from `(tag, block index, payload)` parts.
    fn athena(parts: &[(u8, u8, Vec<u8>)]) -> Vec<u8> {
        let mut packet = vec![0; 9];
        for (i, (tag, index, payload)) in parts.iter().enumerate() {
            packet.extend([*tag, *index, 0, 0, 0]);
            assert!(i > 0 || packet.len() == ATHENA_HEADER_BYTES);
            packet.extend(payload);
        }
        packet[0] = packet.len() as u8;
        packet
    }

    #[test]
    fn converts_between_short_and_full_identifiers() {
        assert_eq!(characteristic(0x13) >> 96, 0x273e_0013);
        assert_eq!(short_id(characteristic(0x13)), Some(0x13));
        assert_eq!(short_id(SERVICE), None);
    }

    #[test]
    fn frames_commands_with_length_and_newline() {
        assert_eq!(command("p61"), b"\x04p61\n");
    }

    #[test]
    fn detects_athena_by_its_data_characteristic() {
        assert_eq!(Model::detect(&[1, 0x13, 0x14]), Model::Athena);
        assert_eq!(Model::detect(&[1, 3, 4, 5, 6]), Model::Classic);
    }

    #[test]
    fn classic_counts_loss_per_channel_and_averages_it() {
        let mut decoder = Decoder::new(Model::Classic);
        for channel in CLASSIC_EEG {
            decoder.push(channel, &classic(0));
            if channel != 6 {
                decoder.push(channel, &classic(1));
            }
            decoder.push(channel, &classic(2));
        }
        let eeg = decoder.eeg();
        assert_eq!(eeg.missing, 3.0);
        assert_eq!(eeg.received, 33.0);
    }

    #[test]
    fn classic_loss_in_other_sensors_is_not_eeg_loss() {
        let mut decoder = Decoder::new(Model::Classic);
        decoder.push(9, &classic(0));
        decoder.push(9, &classic(5));
        assert_eq!(decoder.eeg(), EegTotals::default());
    }

    #[test]
    fn classic_time_follows_the_sequence_number() {
        let mut decoder = Decoder::new(Model::Classic);
        decoder.push(3, &classic(0xFFFF));
        let time = decoder.push(3, &classic(1));
        assert_eq!(time[0].seconds, 24.0 / EEG_HZ);
    }

    #[test]
    fn athena_finds_eeg_after_a_status_block() {
        let status = [&[0x00, 0x50][..], &[0; 18]].concat();
        let mut decoder = Decoder::new(Model::Athena);
        let found = decoder.push(
            0x13,
            &athena(&[
                (0x11, 7, vec![0; 28]),
                (0x88, 0, status),
                (0x11, 8, vec![0; 28]),
            ]),
        );
        assert_eq!(found.len(), 2);
        assert_eq!(decoder.eeg().missing, 0.0);
        assert_eq!(decoder.battery_percent, Some(80.0));
    }

    #[test]
    fn athena_reads_several_packets_in_one_notification() {
        let one = athena(&[(0x11, 1, vec![0; 28])]);
        let two = athena(&[(0x47, 0, vec![0; 36]), (0x11, 3, vec![0; 28])]);
        let mut decoder = Decoder::new(Model::Athena);
        decoder.push(0x13, &[one, two].concat());
        assert_eq!(decoder.eeg().received, 8.0);
        assert_eq!(decoder.eeg().missing, 4.0);
    }

    #[test]
    fn athena_reports_damage_without_panicking() {
        let mut decoder = Decoder::new(Model::Athena);
        decoder.push(0x13, &[3, 0, 0]);
        decoder.push(0x13, &[200, 0, 0]);
        decoder.push(0x13, &athena(&[(0x11, 0, vec![0; 5])]));
        decoder.push(0x13, &athena(&[(0x11, 0, vec![0; 30])]));
        assert_eq!(decoder.malformed, 4);
        decoder.push(0x13, &athena(&[(0x77, 0, vec![0; 5])]));
        assert_eq!(decoder.unknown_tags, 1);
    }

    #[test]
    fn ignores_control_replies() {
        let mut decoder = Decoder::new(Model::Classic);
        assert!(decoder.push(CONTROL, b"{").is_empty());
        assert_eq!(decoder.malformed, 0);
    }
}
