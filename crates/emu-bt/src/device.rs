//! Devices assembled from the separate packets each one sends.

use std::collections::{BTreeMap, BTreeSet};

use crate::advert::{Address, AddressKind, Advert, ServiceId};

/// What is known about one device after some number of packets.
#[derive(Clone, Debug)]
pub struct Device {
    pub address: Address,
    pub address_kind: AddressKind,
    pub name: Option<String>,
    pub company: Option<u16>,
    pub services: BTreeSet<ServiceId>,
    pub connectable: bool,
    pub strongest_rssi_dbm: i16,
    pub packets: u32,
}

impl Device {
    fn first_seen(advert: &Advert) -> Self {
        Self {
            address: advert.address,
            address_kind: advert.address_kind,
            name: None,
            company: None,
            services: BTreeSet::new(),
            connectable: false,
            strongest_rssi_dbm: advert.rssi_dbm,
            packets: 0,
        }
    }

    /// Returns the device updated with one more packet.
    ///
    /// Names and services often arrive only in the scan response, so earlier
    /// knowledge is kept when a packet does not repeat it.
    fn with(self, advert: &Advert) -> Self {
        Self {
            name: advert.name().or(self.name),
            company: advert.company().or(self.company),
            services: self.services.into_iter().chain(advert.services()).collect(),
            connectable: self.connectable || advert.connectable,
            strongest_rssi_dbm: self.strongest_rssi_dbm.max(advert.rssi_dbm),
            packets: self.packets.saturating_add(1),
            ..self
        }
    }
}

#[derive(Debug, Default)]
pub struct DeviceTable {
    devices: BTreeMap<Address, Device>,
}

impl DeviceTable {
    pub fn record(&mut self, advert: &Advert) {
        let known = self.devices.remove(&advert.address);
        let device = known.unwrap_or_else(|| Device::first_seen(advert));
        self.devices.insert(advert.address, device.with(advert));
    }

    /// All devices, strongest signal first.
    pub fn by_signal(&self) -> Vec<&Device> {
        let mut devices: Vec<&Device> = self.devices.values().collect();
        devices.sort_by_key(|d| std::cmp::Reverse(d.strongest_rssi_dbm));
        devices
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::advert::Section;

    fn packet(address: u64, rssi_dbm: i16, sections: Vec<Section>) -> Advert {
        Advert {
            address: Address(address),
            address_kind: AddressKind::Public,
            rssi_dbm,
            connectable: false,
            scan_response: false,
            sections,
        }
    }

    fn section(kind: u8, data: &[u8]) -> Section {
        Section {
            kind,
            data: data.to_vec(),
        }
    }

    #[test]
    fn merges_advertisement_and_scan_response_of_one_device() {
        let mut table = DeviceTable::default();
        table.record(&Advert {
            connectable: true,
            ..packet(1, -70, vec![section(0x03, &[0x0D, 0x18])])
        });
        table.record(&Advert {
            scan_response: true,
            ..packet(1, -60, vec![section(0x09, b"Sensor")])
        });

        let devices = table.by_signal();
        assert_eq!(devices.len(), 1);
        let device = devices[0];
        assert_eq!(device.name.as_deref(), Some("Sensor"));
        assert!(device.services.contains(&ServiceId::Short(0x180D)));
        assert!(device.connectable);
        assert_eq!(device.strongest_rssi_dbm, -60);
        assert_eq!(device.packets, 2);
    }

    #[test]
    fn keeps_a_known_name_when_later_packets_omit_it() {
        let mut table = DeviceTable::default();
        table.record(&packet(1, -60, vec![section(0x09, b"Sensor")]));
        table.record(&packet(1, -60, vec![]));
        assert_eq!(table.by_signal()[0].name.as_deref(), Some("Sensor"));
    }

    #[test]
    fn lists_strongest_signal_first() {
        let mut table = DeviceTable::default();
        table.record(&packet(1, -90, vec![]));
        table.record(&packet(2, -40, vec![]));
        let order: Vec<u64> = table.by_signal().iter().map(|d| d.address.0).collect();
        assert_eq!(order, [2, 1]);
    }
}
