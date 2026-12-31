//! A connection to one device through the Windows GATT API.

use std::fmt;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattCharacteristicProperties,
    GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus, GattSession,
    GattSessionStatus, GattValueChangedEventArgs, GattWriteOption,
};
use windows::Devices::Bluetooth::{
    BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice,
    BluetoothLEPreferredConnectionParameters, BluetoothLEPreferredConnectionParametersRequest,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataReader, DataWriter};
use windows::core::{GUID, Ref};

use crate::advert::Address;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_POLL: Duration = Duration::from_millis(50);
const INTERVAL_UNIT_MS: f64 = 1.25;

#[derive(Debug)]
pub enum LinkError {
    Windows(windows::core::Error),
    /// The device did not answer; often another phone or app is holding it.
    Unreachable,
    MissingService,
    MissingCharacteristic(u128),
    /// The device or Windows refused a request.
    Refused(GattCommunicationStatus),
}

impl From<windows::core::Error> for LinkError {
    fn from(error: windows::core::Error) -> Self {
        Self::Windows(error)
    }
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Windows(error) => write!(f, "Windows reported: {error}"),
            Self::Unreachable => f.write_str(
                "The device did not answer. Close any phone or PC app that is using it, then try again.",
            ),
            Self::MissingService => f.write_str("The device does not offer the expected service."),
            Self::MissingCharacteristic(id) => {
                write!(f, "The device has no characteristic {id:032x}.")
            }
            Self::Refused(status) => write!(f, "The request was refused ({status:?})."),
        }
    }
}

impl std::error::Error for LinkError {}

type Result<T> = std::result::Result<T, LinkError>;

#[derive(Debug)]
pub enum LinkEvent {
    Notification {
        at: Instant,
        characteristic: u128,
        data: Vec<u8>,
    },
    Unreadable(windows::core::Error),
    Disconnected,
}

/// A held-open connection to one service. Closes when dropped.
pub struct Link {
    device: BluetoothLEDevice,
    session: GattSession,
    characteristics: Vec<GattCharacteristic>,
    events: Receiver<LinkEvent>,
    sender: Sender<LinkEvent>,
    /// The faster connection lasts only as long as this is kept.
    fast_request: Option<BluetoothLEPreferredConnectionParametersRequest>,
}

impl Link {
    pub fn open(address: Address, service: u128) -> Result<Self> {
        let device = BluetoothLEDevice::FromBluetoothAddressAsync(address.0)?.join()?;
        let session = GattSession::FromDeviceIdAsync(&device.BluetoothDeviceId()?)?.join()?;
        // Windows links to an unpaired device only while something holds it.
        session.SetMaintainConnection(true)?;
        let (sender, events) = channel();
        let mut link = Self {
            device,
            session,
            characteristics: Vec::new(),
            events,
            sender,
            fast_request: None,
        };
        link.wait_until_active()?;
        link.characteristics = link.find_characteristics(service)?;
        link.watch_connection()?;
        Ok(link)
    }

    pub fn events(&self) -> &Receiver<LinkEvent> {
        &self.events
    }

    pub fn characteristic_ids(&self) -> Result<Vec<u128>> {
        self.characteristics
            .iter()
            .map(|c| Ok(c.Uuid()?.to_u128()))
            .collect()
    }

    /// Asks Windows for a short connection interval.
    pub fn request_fast_connection(&mut self) -> Result<()> {
        let fastest = BluetoothLEPreferredConnectionParameters::ThroughputOptimized()?;
        let request = self.device.RequestPreferredConnectionParameters(&fastest)?;
        self.fast_request = Some(request);
        Ok(())
    }

    pub fn connection_interval_ms(&self) -> Result<f64> {
        let units = self
            .device
            .GetConnectionParameters()?
            .ConnectionInterval()?;
        Ok(f64::from(units) * INTERVAL_UNIT_MS)
    }

    /// Largest packet the two sides agreed on, in bytes.
    pub fn max_packet_bytes(&self) -> Result<u16> {
        Ok(self.session.MaxPduSize()?)
    }

    pub fn subscribe(&self, id: u128) -> Result<()> {
        let characteristic = self.characteristic(id)?;
        let sender = self.sender.clone();
        // The callback only copies. Send fails only once the link is dropped.
        characteristic.ValueChanged(&TypedEventHandler::new(
            move |_, args: Ref<GattValueChangedEventArgs>| {
                let at = Instant::now();
                let event = match args.ok().and_then(read_value) {
                    Ok(data) => LinkEvent::Notification {
                        at,
                        characteristic: id,
                        data,
                    },
                    Err(error) => LinkEvent::Unreadable(error),
                };
                let _ = sender.send(event);
                Ok(())
            },
        ))?;
        let status = characteristic
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            )?
            .join()?;
        check(status)
    }

    pub fn write(&self, id: u128, data: &[u8]) -> Result<()> {
        let characteristic = self.characteristic(id)?;
        let quick = characteristic
            .CharacteristicProperties()?
            .contains(GattCharacteristicProperties::WriteWithoutResponse);
        let option = if quick {
            GattWriteOption::WriteWithoutResponse
        } else {
            GattWriteOption::WriteWithResponse
        };
        let writer = DataWriter::new()?;
        writer.WriteBytes(data)?;
        let status = characteristic
            .WriteValueWithOptionAsync(&writer.DetachBuffer()?, option)?
            .join()?;
        check(status)
    }

    fn characteristic(&self, id: u128) -> Result<&GattCharacteristic> {
        self.characteristics
            .iter()
            .find(|c| c.Uuid().is_ok_and(|uuid| uuid.to_u128() == id))
            .ok_or(LinkError::MissingCharacteristic(id))
    }

    fn wait_until_active(&self) -> Result<()> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        while self.session.SessionStatus()? != GattSessionStatus::Active {
            if Instant::now() >= deadline {
                return Err(LinkError::Unreachable);
            }
            std::thread::sleep(CONNECT_POLL);
        }
        Ok(())
    }

    fn find_characteristics(&self, service: u128) -> Result<Vec<GattCharacteristic>> {
        let services = self
            .device
            .GetGattServicesForUuidWithCacheModeAsync(
                GUID::from_u128(service),
                BluetoothCacheMode::Uncached,
            )?
            .join()?;
        check(services.Status()?)?;
        let service = services
            .Services()?
            .into_iter()
            .next()
            .ok_or(LinkError::MissingService)?;
        let found = service
            .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached)?
            .join()?;
        check(found.Status()?)?;
        Ok(found.Characteristics()?.into_iter().collect())
    }

    fn watch_connection(&self) -> Result<()> {
        let sender = self.sender.clone();
        self.device
            .ConnectionStatusChanged(&TypedEventHandler::new(
                move |device: Ref<BluetoothLEDevice>, _| {
                    if device.ok()?.ConnectionStatus()? == BluetoothConnectionStatus::Disconnected {
                        let _ = sender.send(LinkEvent::Disconnected);
                    }
                    Ok(())
                },
            ))?;
        Ok(())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // Closing is best effort: a failure means the link is already gone.
        let _ = self.session.SetMaintainConnection(false);
        let _ = self.session.Close();
        let _ = self.device.Close();
    }
}

fn check(status: GattCommunicationStatus) -> Result<()> {
    match status {
        GattCommunicationStatus::Success => Ok(()),
        GattCommunicationStatus::Unreachable => Err(LinkError::Unreachable),
        other => Err(LinkError::Refused(other)),
    }
}

fn read_value(args: &GattValueChangedEventArgs) -> windows::core::Result<Vec<u8>> {
    let buffer = args.CharacteristicValue()?;
    let mut data = vec![0; buffer.Length()? as usize];
    DataReader::FromBuffer(&buffer)?.ReadBytes(&mut data)?;
    Ok(data)
}
