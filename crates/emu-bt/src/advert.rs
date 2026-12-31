//! Advertising data as received over the air.
//!
//! Everything here comes from unknown radios nearby, so malformed or hostile
//! content must be ignored rather than trusted.

use std::fmt;

const SHORT_NAME: u8 = 0x08;
const COMPLETE_NAME: u8 = 0x09;
const UUID16_PARTIAL: u8 = 0x02;
const UUID16_COMPLETE: u8 = 0x03;
const UUID32_PARTIAL: u8 = 0x04;
const UUID32_COMPLETE: u8 = 0x05;
const UUID128_PARTIAL: u8 = 0x06;
const UUID128_COMPLETE: u8 = 0x07;
const SERVICE_DATA_16: u8 = 0x16;
const MANUFACTURER_DATA: u8 = 0xFF;

/// A 48-bit Bluetooth device address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address(pub u64);

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [_, _, a, b, c, d, e, g] = self.0.to_be_bytes();
        write!(f, "{a:02X}:{b:02X}:{c:02X}:{d:02X}:{e:02X}:{g:02X}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressKind {
    Public,
    /// Random, but fixed at least until the device restarts.
    RandomStatic,
    /// Changes regularly; only a paired host can recognise the device.
    Resolvable,
    /// Changes regularly and cannot be recognised at all.
    NonResolvable,
    Unknown,
}

impl AddressKind {
    /// The top two bits of a random address state which kind it is.
    pub fn from_random(address: Address) -> Self {
        match (address.0 >> 46) & 0b11 {
            0b11 => Self::RandomStatic,
            0b01 => Self::Resolvable,
            0b00 => Self::NonResolvable,
            _ => Self::Unknown,
        }
    }
}

impl fmt::Display for AddressKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Public => "public",
            Self::RandomStatic => "static",
            Self::Resolvable | Self::NonResolvable => "rotating",
            Self::Unknown => "unknown",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ServiceId {
    /// 16- or 32-bit identifier assigned by the Bluetooth SIG.
    Short(u32),
    /// 128-bit vendor identifier.
    Long(u128),
}

impl fmt::Display for ServiceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Short(id) => write!(f, "{id:04X}"),
            Self::Long(id) => {
                let h = format!("{id:032x}");
                let parts = [&h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]];
                f.write_str(&parts.join("-"))
            }
        }
    }
}

/// One typed section of an advertisement, without its length byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub kind: u8,
    pub data: Vec<u8>,
}

/// One received packet.
#[derive(Clone, Debug)]
pub struct Advert {
    pub address: Address,
    pub address_kind: AddressKind,
    pub rssi_dbm: i16,
    pub connectable: bool,
    pub scan_response: bool,
    pub sections: Vec<Section>,
}

impl Advert {
    /// The device name, preferring the complete form over the shortened one.
    pub fn name(&self) -> Option<String> {
        self.name_of(COMPLETE_NAME)
            .or_else(|| self.name_of(SHORT_NAME))
    }

    fn name_of(&self, kind: u8) -> Option<String> {
        let section = self.sections.iter().find(|s| s.kind == kind)?;
        printable(&section.data)
    }

    pub fn services(&self) -> Vec<ServiceId> {
        self.sections.iter().flat_map(section_services).collect()
    }

    /// Company identifier from the manufacturer data, if present.
    pub fn company(&self) -> Option<u16> {
        self.sections
            .iter()
            .filter(|s| s.kind == MANUFACTURER_DATA)
            .find_map(|s| s.data.first_chunk::<2>())
            .map(|bytes| u16::from_le_bytes(*bytes))
    }
}

/// Decodes a name, removing control characters that could drive a terminal.
fn printable(bytes: &[u8]) -> Option<String> {
    let text: String = String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Incomplete trailing identifiers are ignored.
fn section_services(section: &Section) -> Vec<ServiceId> {
    let data = section.data.as_slice();
    match section.kind {
        UUID16_PARTIAL | UUID16_COMPLETE => uuid16s(data),
        UUID32_PARTIAL | UUID32_COMPLETE => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| ServiceId::Short(u32::from_le_bytes(*c)))
            .collect(),
        UUID128_PARTIAL | UUID128_COMPLETE => data
            .as_chunks::<16>()
            .0
            .iter()
            .map(|c| ServiceId::Long(u128::from_le_bytes(*c)))
            .collect(),
        // Only the leading identifier; the rest is the service's payload.
        SERVICE_DATA_16 => uuid16s(data.get(..2).unwrap_or_default()),
        _ => Vec::new(),
    }
}

fn uuid16s(data: &[u8]) -> Vec<ServiceId> {
    data.as_chunks::<2>()
        .0
        .iter()
        .map(|c| ServiceId::Short(u16::from_le_bytes(*c).into()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn advert(sections: &[(u8, &[u8])]) -> Advert {
        Advert {
            address: Address(0xC0_11_22_33_44_55),
            address_kind: AddressKind::RandomStatic,
            rssi_dbm: -50,
            connectable: true,
            scan_response: false,
            sections: sections
                .iter()
                .map(|(kind, data)| Section {
                    kind: *kind,
                    data: data.to_vec(),
                })
                .collect(),
        }
    }

    #[test]
    fn formats_address_most_significant_byte_first() {
        assert_eq!(
            Address(0x0A_1B_2C_3D_4E_5F).to_string(),
            "0A:1B:2C:3D:4E:5F"
        );
    }

    #[test]
    fn classifies_random_addresses_by_top_bits() {
        let kind = |top: u64| AddressKind::from_random(Address(top << 40));
        assert_eq!(kind(0xC0), AddressKind::RandomStatic);
        assert_eq!(kind(0x40), AddressKind::Resolvable);
        assert_eq!(kind(0x00), AddressKind::NonResolvable);
        assert_eq!(kind(0x80), AddressKind::Unknown);
    }

    #[test]
    fn prefers_complete_name_over_short_name() {
        let ad = advert(&[(SHORT_NAME, b"Mus"), (COMPLETE_NAME, b"Muse-1234")]);
        assert_eq!(ad.name().as_deref(), Some("Muse-1234"));
    }

    #[test]
    fn falls_back_to_short_name_when_complete_name_is_blank() {
        let ad = advert(&[(COMPLETE_NAME, b"\0\0"), (SHORT_NAME, b"Mus")]);
        assert_eq!(ad.name().as_deref(), Some("Mus"));
    }

    #[test]
    fn strips_terminal_control_characters_from_names() {
        let ad = advert(&[(COMPLETE_NAME, b"\x1b[31mEvil\x07\r\n")]);
        assert_eq!(ad.name().as_deref(), Some("[31mEvil"));
    }

    #[test]
    fn survives_names_that_are_not_utf8() {
        let ad = advert(&[(COMPLETE_NAME, &[0xFF, b'A'])]);
        assert_eq!(ad.name().as_deref(), Some("\u{FFFD}A"));
    }

    #[test]
    fn reads_services_of_every_width_little_endian() {
        let long: Vec<u8> = (0u8..16).collect();
        let ad = advert(&[
            (UUID16_COMPLETE, &[0x0D, 0x18, 0x0F, 0x18]),
            (UUID32_COMPLETE, &[0x78, 0x56, 0x34, 0x12]),
            (UUID128_COMPLETE, &long),
        ]);
        let text: Vec<String> = ad.services().iter().map(ToString::to_string).collect();
        assert_eq!(
            text,
            [
                "180D",
                "180F",
                "12345678",
                "0f0e0d0c-0b0a-0908-0706-050403020100"
            ]
        );
    }

    #[test]
    fn service_data_yields_only_its_identifier() {
        let ad = advert(&[(SERVICE_DATA_16, &[0x8D, 0xFE, 1, 2, 3, 4])]);
        assert_eq!(ad.services(), [ServiceId::Short(0xFE8D)]);
    }

    #[test]
    fn ignores_truncated_sections() {
        let ad = advert(&[
            (UUID16_COMPLETE, &[0x0D]),
            (UUID128_COMPLETE, &[1, 2, 3]),
            (SERVICE_DATA_16, &[0x8D]),
            (MANUFACTURER_DATA, &[0x4C]),
            (COMPLETE_NAME, &[]),
        ]);
        assert!(ad.services().is_empty());
        assert_eq!(ad.company(), None);
        assert_eq!(ad.name(), None);
    }

    #[test]
    fn reads_company_identifier() {
        let ad = advert(&[(MANUFACTURER_DATA, &[0x6B, 0x00, 0x72])]);
        assert_eq!(ad.company(), Some(0x006B));
    }
}
