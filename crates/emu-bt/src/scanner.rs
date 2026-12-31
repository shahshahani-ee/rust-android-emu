//! Scanning through the Windows Bluetooth LE API.

use std::sync::mpsc::{Receiver, Sender, channel};

use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementDataSection, BluetoothLEAdvertisementReceivedEventArgs,
    BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementWatcherStoppedEventArgs,
    BluetoothLEScanningMode,
};
use windows::Devices::Bluetooth::{BluetoothAddressType, BluetoothError};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataReader;
use windows::core::Result;

use crate::advert::{Address, AddressKind, Advert, Section};

#[derive(Debug)]
pub enum ScanEvent {
    Advert(Advert),
    /// A packet arrived but Windows could not hand over its contents.
    Unreadable(windows::core::Error),
    /// Windows ended the scan, for example because Bluetooth was turned off.
    Stopped(BluetoothError),
}

/// An active scan, which stops when dropped.
pub struct Scanner {
    watcher: BluetoothLEAdvertisementWatcher,
    events: Receiver<ScanEvent>,
}

impl Scanner {
    pub fn start() -> Result<Self> {
        let (sender, events) = channel();
        let watcher = BluetoothLEAdvertisementWatcher::new()?;
        // Active scanning also asks for scan responses, where names often are.
        watcher.SetScanningMode(BluetoothLEScanningMode::Active)?;
        subscribe(&watcher, sender)?;
        watcher.Start()?;
        Ok(Self { watcher, events })
    }

    pub fn events(&self) -> &Receiver<ScanEvent> {
        &self.events
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        // Fails only if the scan has already ended, which is the goal here.
        let _ = self.watcher.Stop();
    }
}

/// Handlers ignore send errors: they mean the scanner was already dropped.
fn subscribe(watcher: &BluetoothLEAdvertisementWatcher, sender: Sender<ScanEvent>) -> Result<()> {
    let stopped = sender.clone();
    watcher.Received(&TypedEventHandler::new(
        move |_, args: windows::core::Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
            let event = match args.ok().and_then(read_advert) {
                Ok(advert) => ScanEvent::Advert(advert),
                Err(error) => ScanEvent::Unreadable(error),
            };
            let _ = sender.send(event);
            Ok(())
        },
    ))?;
    watcher.Stopped(&TypedEventHandler::new(
        move |_, args: windows::core::Ref<BluetoothLEAdvertisementWatcherStoppedEventArgs>| {
            let _ = stopped.send(ScanEvent::Stopped(args.ok()?.Error()?));
            Ok(())
        },
    ))?;
    Ok(())
}

fn read_advert(args: &BluetoothLEAdvertisementReceivedEventArgs) -> Result<Advert> {
    let address = Address(args.BluetoothAddress()?);
    let sections = args
        .Advertisement()?
        .DataSections()?
        .into_iter()
        .map(|section| read_section(&section))
        .collect::<Result<_>>()?;
    Ok(Advert {
        address,
        address_kind: address_kind(address, args.BluetoothAddressType()?),
        rssi_dbm: args.RawSignalStrengthInDBm()?,
        connectable: args.IsConnectable()?,
        scan_response: args.IsScanResponse()?,
        sections,
    })
}

fn address_kind(address: Address, kind: BluetoothAddressType) -> AddressKind {
    match kind {
        BluetoothAddressType::Public => AddressKind::Public,
        BluetoothAddressType::Random => AddressKind::from_random(address),
        _ => AddressKind::Unknown,
    }
}

fn read_section(section: &BluetoothLEAdvertisementDataSection) -> Result<Section> {
    let buffer = section.Data()?;
    let mut data = vec![0; buffer.Length()? as usize];
    DataReader::FromBuffer(&buffer)?.ReadBytes(&mut data)?;
    Ok(Section {
        kind: section.DataType()?,
        data,
    })
}
