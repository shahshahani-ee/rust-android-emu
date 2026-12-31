//! A pretend heart-rate sensor that insists on pairing, for testing without hardware.

use crate::security::Peripheral;
use crate::winrt_ble::{
    BleAdvertisement, BtUuid, DiscoveredCharacteristic, DiscoveredService, GattBackend,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// C2:E5:10:20:30:40, a random static address, in wire order.
pub const ADDRESS: [u8; 6] = [0x40, 0x30, 0x20, 0x10, 0xE5, 0xC2];
pub const ADDRESS_TYPE: u8 = 1;
pub const NAME: &str = "Emulator Test HR";
pub const ADVERTISING_INTERVAL: Duration = Duration::from_millis(300);
pub const MTU: u16 = 247;

const INSUFFICIENT_AUTHENTICATION: u8 = 0x05;
const READ_NOT_PERMITTED: u8 = 0x02;
const WRITE_NOT_PERMITTED: u8 = 0x03;
const PROPERTY_READ: u8 = 0x02;
const PROPERTY_NOTIFY: u8 = 0x10;

const DEVICE_NAME: usize = 0;
const HEART_RATE: usize = 1;
const BATTERY: usize = 2;

/// A connectable advertisement and its scan response. Android ignores the first without the
/// second, because it asked for a response while scanning.
pub fn advertisements() -> [BleAdvertisement; 2] {
    const CONNECTABLE: u8 = 0;
    const SCAN_RESPONSE: u8 = 4;
    let packet = |event_type, ad_data| BleAdvertisement {
        addr: ADDRESS,
        addr_type: ADDRESS_TYPE,
        event_type,
        rssi: -50,
        ad_data,
    };
    let name = [&[NAME.len() as u8 + 1, 0x09], NAME.as_bytes()].concat();
    [
        packet(CONNECTABLE, vec![2, 0x01, 0x06, 3, 0x03, 0x0D, 0x18]),
        packet(SCAN_RESPONSE, name),
    ]
}

pub fn services() -> Vec<DiscoveredService> {
    [
        (0x1800, 0x2A00, PROPERTY_READ, DEVICE_NAME),
        (0x180D, 0x2A37, PROPERTY_NOTIFY, HEART_RATE),
        (0x180F, 0x2A19, PROPERTY_READ, BATTERY),
    ]
    .into_iter()
    .map(
        |(service, characteristic, properties, winrt_index)| DiscoveredService {
            uuid: BtUuid::Uuid16(service),
            characteristics: vec![DiscoveredCharacteristic {
                uuid: BtUuid::Uuid16(characteristic),
                properties,
                winrt_index,
            }],
        },
    )
    .collect()
}

pub struct SimulatedPeripheral {
    /// Shared with the controller, so the bond outlives one connection.
    paired: Arc<AtomicBool>,
    /// Changing this number stops the running notification thread.
    subscription: Arc<AtomicU64>,
    changing: Mutex<()>,
}

impl SimulatedPeripheral {
    pub fn new(paired: Arc<AtomicBool>) -> Self {
        Self {
            paired,
            subscription: Arc::new(AtomicU64::new(0)),
            changing: Mutex::new(()),
        }
    }

    fn require_pairing(&self) -> Result<(), u8> {
        if self.is_paired() {
            Ok(())
        } else {
            Err(INSUFFICIENT_AUTHENTICATION)
        }
    }
}

impl GattBackend for SimulatedPeripheral {
    fn read_char(&self, index: usize) -> Result<Vec<u8>, u8> {
        match index {
            DEVICE_NAME => Ok(NAME.as_bytes().to_vec()),
            BATTERY => self.require_pairing().map(|()| vec![87]),
            _ => Err(READ_NOT_PERMITTED),
        }
    }

    fn write_char(&self, _index: usize, _data: &[u8], _with_response: bool) -> Result<(), u8> {
        Err(WRITE_NOT_PERMITTED)
    }

    fn set_cccd(
        &self,
        index: usize,
        value_handle: u16,
        cccd: u16,
        on_notify: Arc<dyn Fn(u16, Vec<u8>) + Send + Sync>,
    ) -> Result<(), u8> {
        if index != HEART_RATE {
            return Err(WRITE_NOT_PERMITTED);
        }
        self.require_pairing()?;
        let _guard = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = self.subscription.fetch_add(1, Ordering::AcqRel) + 1;
        if cccd & 1 == 0 {
            return Ok(());
        }
        let subscription = Arc::clone(&self.subscription);
        std::thread::spawn(move || {
            let mut rate = 60u8;
            while subscription.load(Ordering::Acquire) == mine {
                on_notify(value_handle, vec![0x00, rate]);
                rate = if rate >= 100 { 60 } else { rate + 1 };
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        Ok(())
    }
}

impl Peripheral for SimulatedPeripheral {
    fn is_paired(&self) -> bool {
        self.paired.load(Ordering::Acquire)
    }

    fn pair(&self, _cancelled: &AtomicBool) -> Result<(), String> {
        self.paired.store(true, Ordering::Release);
        Ok(())
    }
}

impl Drop for SimulatedPeripheral {
    fn drop(&mut self) {
        self.subscription.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn protected_data_needs_pairing() {
        let device = SimulatedPeripheral::new(Arc::default());
        assert!(device.read_char(DEVICE_NAME).is_ok());
        assert_eq!(device.read_char(BATTERY), Err(0x05));
        assert_eq!(
            device.set_cccd(HEART_RATE, 5, 1, Arc::new(|_, _| {})),
            Err(0x05)
        );
        device
            .pair(&AtomicBool::new(false))
            .expect("always succeeds");
        assert_eq!(device.read_char(BATTERY), Ok(vec![87]));
    }

    #[test]
    fn notifications_arrive_after_subscribing() {
        let device = SimulatedPeripheral::new(Arc::new(AtomicBool::new(true)));
        let (tx, rx) = mpsc::channel();
        let sink = Arc::new(move |handle, value| {
            let _ = tx.send((handle, value));
        });
        device.set_cccd(HEART_RATE, 5, 1, sink).expect("paired");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok((5, vec![0, 60]))
        );
    }

    #[test]
    fn advertisement_is_well_formed() {
        for BleAdvertisement { ad_data, .. } in advertisements() {
            assert!(ad_data.len() <= 31);
            let mut rest = &ad_data[..];
            while let Some((&length, tail)) = rest.split_first() {
                rest = &tail[usize::from(length)..];
            }
        }
    }
}
