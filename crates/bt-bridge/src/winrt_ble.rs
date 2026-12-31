use crate::security::Peripheral;
use crate::winrt_pairing;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::GUID;
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementType,
    BluetoothLEAdvertisementWatcher, BluetoothLEScanningMode,
};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
    GattCommunicationStatus, GattDeviceService, GattSession, GattValueChangedEventArgs,
    GattWriteOption,
};
use windows::Devices::Bluetooth::{
    BluetoothAdapter, BluetoothAddressType, BluetoothCacheMode, BluetoothConnectionStatus,
    BluetoothLEDevice,
};
use windows::Foundation::{EventRegistrationToken, IReference, TypedEventHandler};
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

/// BLE UUID in standard ATT wire format (2 bytes LE for 16-bit, 16 bytes LE for 128-bit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtUuid {
    Uuid16(u16),
    Uuid128([u8; 16]),
}

impl BtUuid {
    pub fn to_att_bytes(&self) -> Vec<u8> {
        match self {
            BtUuid::Uuid16(u) => u.to_le_bytes().to_vec(),
            BtUuid::Uuid128(b) => b.to_vec(),
        }
    }

    pub fn from_att_bytes(b: &[u8]) -> Option<Self> {
        match b.len() {
            2 => Some(BtUuid::Uuid16(u16::from_le_bytes([b[0], b[1]]))),
            16 => {
                let mut arr = [0u8; 16];
                arr.copy_from_slice(b);
                Some(BtUuid::Uuid128(arr))
            }
            _ => None,
        }
    }
}

/// Convert a Windows WinRT `GUID` to a Bluetooth ATT UUID (16-bit if SIG Base UUID, else 128-bit LE).
pub fn guid_to_bt_uuid(g: &GUID) -> BtUuid {
    const BT_BASE_D4: [u8; 8] = [0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB];
    if g.data2 == 0x0000
        && g.data3 == 0x1000
        && g.data4 == BT_BASE_D4
        && (g.data1 & 0xFFFF_0000) == 0
    {
        return BtUuid::Uuid16(g.data1 as u16);
    }
    let mut be = [0u8; 16];
    be[0..4].copy_from_slice(&g.data1.to_be_bytes());
    be[4..6].copy_from_slice(&g.data2.to_be_bytes());
    be[6..8].copy_from_slice(&g.data3.to_be_bytes());
    be[8..16].copy_from_slice(&g.data4);
    be.reverse(); // BLE ATT wire format is little-endian
    BtUuid::Uuid128(be)
}

pub fn ensure_winrt_init() {
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
}

const ATT_UNLIKELY_ERROR: u8 = 0x0E;
/// Windows may drop and restore the link while it pairs.
const LINK_RETURN_TIME: Duration = Duration::from_secs(10);

/// The device's own ATT error if Windows reports one. Android needs the real code, because
/// "insufficient authentication" is what makes it start pairing.
fn protocol_error(error: windows::core::Result<IReference<u8>>, fallback: u8) -> u8 {
    match error.and_then(|e| e.Value()) {
        Ok(code) if code != 0 => code,
        _ => fallback,
    }
}

/// ATT errors that Windows raises as exceptions have the form 0x8065_00xx.
fn att_code(error: &windows::core::Error) -> u8 {
    const BLUETOOTH_ATT_FACILITY: u32 = 0x8065;
    let code = error.code().0 as u32;
    match (code >> 16, (code & 0xFF) as u8) {
        (BLUETOOTH_ATT_FACILITY, att) if att != 0 => att,
        _ => ATT_UNLIKELY_ERROR,
    }
}

fn read_ibuffer(buf: &IBuffer) -> Result<Vec<u8>, String> {
    let reader = DataReader::FromBuffer(buf).map_err(|e| format!("DataReader::FromBuffer: {e}"))?;
    let len = reader
        .UnconsumedBufferLength()
        .map_err(|e| format!("UnconsumedBufferLength: {e}"))? as usize;
    let mut out = vec![0u8; len];
    if len > 0 {
        reader
            .ReadBytes(&mut out)
            .map_err(|e| format!("ReadBytes: {e}"))?;
    }
    Ok(out)
}

fn write_ibuffer(data: &[u8]) -> Result<IBuffer, String> {
    let writer = DataWriter::new().map_err(|e| format!("DataWriter::new: {e}"))?;
    if !data.is_empty() {
        writer
            .WriteBytes(data)
            .map_err(|e| format!("WriteBytes: {e}"))?;
    }
    writer
        .DetachBuffer()
        .map_err(|e| format!("DetachBuffer: {e}"))
}

/// Query the host Windows Bluetooth adapter's 6-byte BD_ADDR (LE), if present.
///
/// Runs on a short-lived helper thread so the caller's thread (e.g. `winit`'s main GUI thread,
/// which requires STA COM via `OleInitialize` for drag-and-drop) is never switched to MTA.
pub fn get_local_adapter_address() -> Option<[u8; 6]> {
    std::thread::spawn(|| {
        ensure_winrt_init();
        let op = BluetoothAdapter::GetDefaultAsync().ok()?;
        let adapter = op.get().ok()?;
        let addr = adapter.BluetoothAddress().ok()?;
        if addr == 0 {
            return None;
        }
        let b = addr.to_le_bytes();
        Some([b[0], b[1], b[2], b[3], b[4], b[5]])
    })
    .join()
    .ok()
    .flatten()
}

/// Real BLE advertisement packet captured from Windows WinRT.
#[derive(Debug, Clone)]
pub struct BleAdvertisement {
    /// 6-byte Bluetooth address in HCI little-endian byte order.
    pub addr: [u8; 6],
    /// 0 = Public, 1 = Random.
    pub addr_type: u8,
    /// HCI LE Advertising Report event type (0=ADV_IND, 2=ADV_SCAN_IND, 3=ADV_NONCONN_IND, 4=SCAN_RSP).
    pub event_type: u8,
    /// Signal strength in dBm.
    pub rssi: i8,
    /// Raw BLE AD structures (length, type, data...).
    pub ad_data: Vec<u8>,
}

/// Active Windows WinRT BLE advertisement watcher.
pub struct WinRtBleScanner {
    watcher: BluetoothLEAdvertisementWatcher,
    token: EventRegistrationToken,
}

unsafe impl Send for WinRtBleScanner {}

impl WinRtBleScanner {
    pub fn start(on_adv: Arc<dyn Fn(BleAdvertisement) + Send + Sync>) -> Result<Self, String> {
        ensure_winrt_init();
        let watcher = BluetoothLEAdvertisementWatcher::new()
            .map_err(|e| format!("BluetoothLEAdvertisementWatcher::new: {e}"))?;
        let _ = watcher.SetScanningMode(BluetoothLEScanningMode::Active);

        let handler = TypedEventHandler::<
            BluetoothLEAdvertisementWatcher,
            BluetoothLEAdvertisementReceivedEventArgs,
        >::new(move |_sender, args_opt| {
            let Some(args) = args_opt.as_ref() else {
                return Ok(());
            };
            let Ok(addr_u64) = args.BluetoothAddress() else {
                return Ok(());
            };
            let raw_addr = addr_u64.to_le_bytes();
            let addr = [
                raw_addr[0],
                raw_addr[1],
                raw_addr[2],
                raw_addr[3],
                raw_addr[4],
                raw_addr[5],
            ];
            let addr_type = match args.BluetoothAddressType() {
                Ok(BluetoothAddressType::Random) => 1u8,
                _ => 0u8,
            };
            let event_type = match args.AdvertisementType() {
                Ok(BluetoothLEAdvertisementType::ConnectableUndirected) => 0u8,
                Ok(BluetoothLEAdvertisementType::ConnectableDirected) => 1u8,
                Ok(BluetoothLEAdvertisementType::ScannableUndirected) => 2u8,
                Ok(BluetoothLEAdvertisementType::NonConnectableUndirected) => 3u8,
                Ok(BluetoothLEAdvertisementType::ScanResponse) => 4u8,
                _ => 0u8,
            };
            let rssi = args
                .RawSignalStrengthInDBm()
                .map(|r| r.clamp(-127, 20) as i8)
                .unwrap_or(-60);

            let mut ad_data = Vec::new();
            let mut has_name = false;
            if let Ok(adv) = args.Advertisement() {
                if let Ok(sections) = adv.DataSections() {
                    if let Ok(count) = sections.Size() {
                        for i in 0..count {
                            if let Ok(sec) = sections.GetAt(i) {
                                if let (Ok(dtype), Ok(buf)) = (sec.DataType(), sec.Data()) {
                                    if dtype == 0x08 || dtype == 0x09 {
                                        has_name = true;
                                    }
                                    if let Ok(bytes) = read_ibuffer(&buf) {
                                        if bytes.len() <= 250 {
                                            ad_data.push((bytes.len() + 1) as u8);
                                            ad_data.push(dtype);
                                            ad_data.extend_from_slice(&bytes);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if !has_name {
                    if let Ok(name_hstr) = adv.LocalName() {
                        let name = name_hstr.to_string_lossy();
                        if !name.is_empty() && name.len() <= 29 {
                            ad_data.push((name.len() + 1) as u8);
                            ad_data.push(0x09); // Complete Local Name
                            ad_data.extend_from_slice(name.as_bytes());
                        }
                    }
                }
            }

            on_adv(BleAdvertisement {
                addr,
                addr_type,
                event_type,
                rssi,
                ad_data,
            });
            Ok(())
        });

        let token = watcher
            .Received(&handler)
            .map_err(|e| format!("watcher.Received: {e}"))?;
        watcher
            .Start()
            .map_err(|e| format!("watcher.Start: {e}"))?;

        Ok(Self { watcher, token })
    }

    pub fn stop(&self) {
        let _ = self.watcher.Stop();
        let _ = self.watcher.RemoveReceived(self.token);
    }
}

impl Drop for WinRtBleScanner {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Discovered GATT characteristic descriptor for ATT table construction.
#[derive(Debug, Clone)]
pub struct DiscoveredCharacteristic {
    pub uuid: BtUuid,
    pub properties: u8,
    pub winrt_index: usize,
}

/// Discovered GATT service for ATT table construction.
#[derive(Debug, Clone)]
pub struct DiscoveredService {
    pub uuid: BtUuid,
    pub characteristics: Vec<DiscoveredCharacteristic>,
}

/// Live GATT connection backed by Windows WinRT `BluetoothLEDevice`.
pub trait GattBackend: Send + Sync {
    fn read_char(&self, winrt_index: usize) -> Result<Vec<u8>, u8>;
    fn write_char(&self, winrt_index: usize, data: &[u8], with_response: bool) -> Result<(), u8>;
    fn set_cccd(
        &self,
        winrt_index: usize,
        value_handle: u16,
        cccd: u16,
        on_notify: Arc<dyn Fn(u16, Vec<u8>) + Send + Sync>,
    ) -> Result<(), u8>;
}

pub struct WinRtGattConnection {
    device: BluetoothLEDevice,
    _session: Option<GattSession>,
    services: Vec<GattDeviceService>,
    characteristics: Vec<GattCharacteristic>,
    notify_tokens: Mutex<HashMap<usize, EventRegistrationToken>>,
    conn_status_token: Option<EventRegistrationToken>,
    /// While set, a dropped link is expected and not reported.
    pairing: Arc<AtomicBool>,
    report_disconnect: Arc<dyn Fn() + Send + Sync>,
}

unsafe impl Send for WinRtGattConnection {}
unsafe impl Sync for WinRtGattConnection {}

impl WinRtGattConnection {
    /// Connect to a real BLE peripheral by its 6-byte LE address and address type
    /// (`0` = Public, `1` = Random) and discover its GATT services.
    ///
    /// Returns `(connection, discovered_services, negotiated_max_mtu)`.
    pub fn connect(
        addr: [u8; 6],
        addr_type: u8,
        on_disconnect: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(Self, Vec<DiscoveredService>, u16), String> {
        ensure_winrt_init();
        let mut arr = [0u8; 8];
        arr[0..6].copy_from_slice(&addr);
        let addr_u64 = u64::from_le_bytes(arr);

        let bt_addr_type = if addr_type == 1 {
            BluetoothAddressType::Random
        } else {
            BluetoothAddressType::Public
        };

        let device = match BluetoothLEDevice::FromBluetoothAddressWithBluetoothAddressTypeAsync(
            addr_u64,
            bt_addr_type,
        ) {
            Ok(op) => match op.get() {
                Ok(dev) => dev,
                Err(_) => {
                    let fallback = BluetoothLEDevice::FromBluetoothAddressAsync(addr_u64)
                        .map_err(|e| format!("FromBluetoothAddressAsync: {e}"))?;
                    fallback
                        .get()
                        .map_err(|e| format!("FromBluetoothAddressAsync.get: {e}"))?
                }
            },
            Err(_) => {
                let fallback = BluetoothLEDevice::FromBluetoothAddressAsync(addr_u64)
                    .map_err(|e| format!("FromBluetoothAddressAsync: {e}"))?;
                fallback
                    .get()
                    .map_err(|e| format!("FromBluetoothAddressAsync.get: {e}"))?
            }
        };

        // Open a GattSession and request MaintainConnection so Windows keeps the BLE link alive
        // and exposes the true negotiated ATT MTU (MaxPduSize).
        let mut session_opt: Option<GattSession> = None;
        let mut max_mtu: u16 = 247;
        if let Ok(dev_id) = device.BluetoothDeviceId() {
            if let Ok(sess_op) = GattSession::FromDeviceIdAsync(&dev_id) {
                if let Ok(sess) = sess_op.get() {
                    let _ = sess.SetMaintainConnection(true);
                    if let Ok(pdu) = sess.MaxPduSize() {
                        if pdu >= 23 {
                            max_mtu = pdu.clamp(23, 517);
                        }
                    }
                    session_opt = Some(sess);
                }
            }
        }

        let svc_op = device
            .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached)
            .map_err(|e| format!("GetGattServicesAsync: {e}"))?;
        let svc_res = svc_op
            .get()
            .map_err(|e| format!("GetGattServicesAsync.get: {e}"))?;
        if svc_res.Status().ok() != Some(GattCommunicationStatus::Success) {
            let status = svc_res.Status();
            let _ = device.Close();
            return Err(format!("GATT service discovery failed: {status:?}"));
        }

        // Re-read MaxPduSize after service discovery (Windows updates it once connected)
        if let Some(ref sess) = session_opt {
            if let Ok(pdu) = sess.MaxPduSize() {
                if pdu >= 23 {
                    max_mtu = pdu.clamp(23, 517);
                }
            }
        }

        let mut services_out = Vec::new();
        let mut services_store = Vec::new();
        let mut chars_store = Vec::new();
        if let Ok(svcs) = svc_res.Services() {
            let count = svcs.Size().unwrap_or(0);
            for i in 0..count {
                let Ok(svc) = svcs.GetAt(i) else { continue };
                let Ok(svc_guid) = svc.Uuid() else { continue };
                let svc_uuid = guid_to_bt_uuid(&svc_guid);

                let mut chars_out = Vec::new();
                if let Ok(ch_op) = svc.GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached) {
                    if let Ok(ch_res) = ch_op.get() {
                        if let Ok(chs) = ch_res.Characteristics() {
                            let ch_cnt = chs.Size().unwrap_or(0);
                            for j in 0..ch_cnt {
                                let Ok(ch) = chs.GetAt(j) else { continue };
                                let Ok(ch_guid) = ch.Uuid() else { continue };
                                let props = ch
                                    .CharacteristicProperties()
                                    .map(|p| (p.0 & 0xFF) as u8)
                                    .unwrap_or(0);
                                let idx = chars_store.len();
                                chars_store.push(ch);
                                chars_out.push(DiscoveredCharacteristic {
                                    uuid: guid_to_bt_uuid(&ch_guid),
                                    properties: props,
                                    winrt_index: idx,
                                });
                            }
                        }
                    }
                }
                services_store.push(svc);
                services_out.push(DiscoveredService {
                    uuid: svc_uuid,
                    characteristics: chars_out,
                });
            }
        }

        // Watch for unexpected remote disconnects from Windows
        let disconnect_fired = AtomicBool::new(false);
        let report_disconnect: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if !disconnect_fired.swap(true, Ordering::AcqRel) {
                on_disconnect();
            }
        });
        let pairing = Arc::new(AtomicBool::new(false));
        let pairing_now = Arc::clone(&pairing);
        let report = Arc::clone(&report_disconnect);
        let conn_status_handler = TypedEventHandler::<
            BluetoothLEDevice,
            windows::core::IInspectable,
        >::new(move |sender_opt, _| {
            if let Some(dev) = sender_opt.as_ref()
                && dev.ConnectionStatus().ok() == Some(BluetoothConnectionStatus::Disconnected)
                && !pairing_now.load(Ordering::Acquire)
            {
                report();
            }
            Ok(())
        });
        let conn_status_token = device.ConnectionStatusChanged(&conn_status_handler).ok();

        Ok((
            Self {
                device,
                _session: session_opt,
                services: services_store,
                characteristics: chars_store,
                notify_tokens: Mutex::new(HashMap::new()),
                conn_status_token,
                pairing,
                report_disconnect,
            },
            services_out,
            max_mtu,
        ))
    }
}

impl GattBackend for WinRtGattConnection {
    fn read_char(&self, winrt_index: usize) -> Result<Vec<u8>, u8> {
        ensure_winrt_init();
        let ch = self.characteristics.get(winrt_index).ok_or(0x01u8)?;
        let op = ch
            .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)
            .map_err(|e| {
                log::warn!("bt-bridge: read_char[{winrt_index}] async start failed: {e}");
                0x0Eu8
            })?;
        let res = op.get().map_err(|e| {
            log::warn!("bt-bridge: read_char[{winrt_index}] get failed: {e}");
            att_code(&e)
        })?;
        if res.Status().ok() != Some(GattCommunicationStatus::Success) {
            log::warn!(
                "bt-bridge: read_char[{winrt_index}] status={:?}",
                res.Status()
            );
            return Err(protocol_error(res.ProtocolError(), 0x02)); // Read Not Permitted
        }
        let val = res.Value().map_err(|_| 0x0Eu8)?;
        read_ibuffer(&val).map_err(|_| 0x0Eu8)
    }

    fn write_char(&self, winrt_index: usize, data: &[u8], with_response: bool) -> Result<(), u8> {
        ensure_winrt_init();
        let ch = self.characteristics.get(winrt_index).ok_or(0x01u8)?;
        let ibuf = write_ibuffer(data).map_err(|_| 0x0Eu8)?;
        let opt = if with_response {
            GattWriteOption::WriteWithResponse
        } else {
            GattWriteOption::WriteWithoutResponse
        };
        let op = ch.WriteValueWithResultAndOptionAsync(&ibuf, opt).map_err(|e| {
            log::warn!("bt-bridge: write_char[{winrt_index}] async start failed: {e}");
            0x0Eu8
        })?;
        let result = op.get().map_err(|e| {
            log::warn!("bt-bridge: write_char[{winrt_index}] get failed: {e}");
            att_code(&e)
        })?;
        let status = result.Status().map_err(|e| att_code(&e))?;
        if status == GattCommunicationStatus::Success {
            Ok(())
        } else {
            log::warn!(
                "bt-bridge: write_char[{winrt_index}] (resp={with_response}, len={}) status={status:?}",
                data.len()
            );
            Err(protocol_error(result.ProtocolError(), 0x03)) // Write Not Permitted
        }
    }

    fn set_cccd(
        &self,
        winrt_index: usize,
        value_handle: u16,
        cccd: u16,
        on_notify: Arc<dyn Fn(u16, Vec<u8>) + Send + Sync>,
    ) -> Result<(), u8> {
        ensure_winrt_init();
        let ch = self.characteristics.get(winrt_index).ok_or(0x01u8)?;

        // Remove any previous handler
        if let Some(old_tok) = self.notify_tokens.lock().unwrap().remove(&winrt_index) {
            let _ = ch.RemoveValueChanged(old_tok);
        }

        let val = match cccd & 0x0003 {
            0x0001 => GattClientCharacteristicConfigurationDescriptorValue::Notify,
            0x0002 => GattClientCharacteristicConfigurationDescriptorValue::Indicate,
            0x0003 => GattClientCharacteristicConfigurationDescriptorValue::Notify,
            _ => GattClientCharacteristicConfigurationDescriptorValue::None,
        };

        if (cccd & 0x0003) != 0 {
            let handler =
                TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
                    move |_sender, args_opt| {
                        if let Some(args) = args_opt.as_ref() {
                            if let Ok(buf) = args.CharacteristicValue() {
                                if let Ok(bytes) = read_ibuffer(&buf) {
                                    on_notify(value_handle, bytes);
                                }
                            }
                        }
                        Ok(())
                    },
                );
            if let Ok(tok) = ch.ValueChanged(&handler) {
                self.notify_tokens.lock().unwrap().insert(winrt_index, tok);
            }
        }

        let op = ch
            .WriteClientCharacteristicConfigurationDescriptorWithResultAsync(val)
            .map_err(|e| {
                log::warn!("bt-bridge: set_cccd[{winrt_index}] async start failed: {e}");
                0x0Eu8
            })?;
        let result = op.get().map_err(|e| {
            log::warn!("bt-bridge: set_cccd[{winrt_index}] get failed: {e}");
            att_code(&e)
        })?;
        let status = result.Status().map_err(|e| att_code(&e))?;
        if status == GattCommunicationStatus::Success {
            log::debug!(
                "bt-bridge: set_cccd[{winrt_index}] handle=0x{value_handle:04X} cccd=0x{cccd:04X} OK"
            );
            Ok(())
        } else {
            log::warn!(
                "bt-bridge: set_cccd[{winrt_index}] handle=0x{value_handle:04X} cccd=0x{cccd:04X} status={status:?}"
            );
            Err(protocol_error(result.ProtocolError(), 0x03))
        }
    }
}

impl WinRtGattConnection {
    fn is_connected(&self) -> bool {
        self.device.ConnectionStatus().ok() == Some(BluetoothConnectionStatus::Connected)
    }

    /// True once the link has been down for longer than pairing explains.
    fn is_lost(&self, last_seen: &Cell<Instant>) -> bool {
        if self.is_connected() {
            last_seen.set(Instant::now());
        }
        last_seen.get().elapsed() >= LINK_RETURN_TIME
    }
}

impl Peripheral for WinRtGattConnection {
    fn is_paired(&self) -> bool {
        ensure_winrt_init();
        winrt_pairing::is_paired(&self.device)
    }

    fn pair(&self, cancelled: &AtomicBool) -> Result<(), String> {
        ensure_winrt_init();
        self.pairing.store(true, Ordering::Release);
        let last_seen = Cell::new(Instant::now());
        let should_stop = || cancelled.load(Ordering::Acquire) || self.is_lost(&last_seen);
        let result = winrt_pairing::pair(&self.device, &should_stop);
        while !self.is_connected() && !should_stop() {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.pairing.store(false, Ordering::Release);
        // Checked after clearing the flag, so a drop at any moment is reported exactly once.
        if !self.is_connected() {
            (self.report_disconnect)();
            return result.and(Err("the device did not reconnect after pairing".to_string()));
        }
        result
    }
}

impl Drop for WinRtGattConnection {
    fn drop(&mut self) {
        if let Some(tok) = self.conn_status_token.take() {
            let _ = self.device.RemoveConnectionStatusChanged(tok);
        }
        let tokens = std::mem::take(&mut *self.notify_tokens.lock().unwrap());
        for (idx, tok) in tokens {
            if let Some(ch) = self.characteristics.get(idx) {
                let _ = ch.RemoveValueChanged(tok);
            }
        }
        for svc in &self.services {
            let _ = svc.Close();
        }
        if let Some(ref sess) = self._session {
            let _ = sess.SetMaintainConnection(false);
            let _ = sess.Close();
        }
        let _ = self.device.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::{Error, HRESULT};

    #[test]
    fn windows_att_exceptions_keep_their_code() {
        let error = |code: u32| Error::from_hresult(HRESULT(code as i32));
        assert_eq!(att_code(&error(0x8065_0005)), 0x05);
        assert_eq!(att_code(&error(0x8065_000F)), 0x0F);
        assert_eq!(att_code(&error(0x8000_4005)), ATT_UNLIKELY_ERROR);
    }

    #[test]
    fn missing_protocol_error_uses_the_fallback() {
        assert_eq!(protocol_error(Err(Error::empty()), 0x03), 0x03);
    }
}
