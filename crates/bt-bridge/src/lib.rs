pub mod att;
mod crypto;
mod security;
mod simulated;
mod smp;
pub mod winrt_ble;
mod winrt_pairing;

use att::AttServer;
use crypto::PairingAddress;
use security::Peripheral;
use simulated::SimulatedPeripheral;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;
use winrt_ble::{BleAdvertisement, DiscoveredService, WinRtBleScanner, WinRtGattConnection};

// HCI H4 Packet Indicator bytes
const H4_CMD: u8 = 0x01;
const H4_ACL: u8 = 0x02;
const H4_SCO: u8 = 0x03;
const H4_EVT: u8 = 0x04;
const H4_ISO: u8 = 0x05;

// HCI Event Codes
const EVT_INQUIRY_COMPLETE: u8 = 0x01;
const EVT_DISCONNECTION_COMPLETE: u8 = 0x05;
const EVT_ENCRYPTION_CHANGE: u8 = 0x08;
const EVT_ENCRYPTION_KEY_REFRESH_COMPLETE: u8 = 0x30;
const EVT_READ_REMOTE_VERSION_INFO_COMPLETE: u8 = 0x0C;
const EVT_COMMAND_COMPLETE: u8 = 0x0E;
const EVT_COMMAND_STATUS: u8 = 0x0F;
const EVT_NUM_COMPLETED_PACKETS: u8 = 0x13;
const EVT_LE_META: u8 = 0x3E;

// LE Meta Subevent Codes
const LE_SUBEVT_CONN_COMPLETE: u8 = 0x01;
const LE_SUBEVT_ADV_REPORT: u8 = 0x02;
const LE_SUBEVT_CONN_UPDATE_COMPLETE: u8 = 0x03;
const LE_SUBEVT_READ_REMOTE_FEATURES_COMPLETE: u8 = 0x04;
const LE_SUBEVT_DATA_LENGTH_CHANGE: u8 = 0x07;
const LE_SUBEVT_PHY_UPDATE_COMPLETE: u8 = 0x0C;

// L2CAP Fixed Channel IDs
const L2CAP_CID_ATT: u16 = 0x0004;
const L2CAP_CID_LE_SIG: u16 = 0x0005;
const L2CAP_CID_SMP: u16 = 0x0006;

// Advertised LE ACL max data length (matches LE_Read_Buffer_Size 0x2002)
const MAX_LE_ACL_LEN: usize = 251;

pub type HciToGuestCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;

fn fmt_bd_addr(addr: &[u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        addr[5], addr[4], addr[3], addr[2], addr[1], addr[0]
    )
}

struct ActiveConn {
    peer_addr: [u8; 6],
    att_tx: mpsc::Sender<Vec<u8>>,
    security: security::Session,
    l2cap_rx_buf: Vec<u8>,
    l2cap_expected_len: usize,
}

struct ControllerInner {
    h4_rx_buf: Vec<u8>,
    bd_addr: [u8; 6],
    random_addr: [u8; 6],
    local_name: Vec<u8>,
    le_event_mask: u64,
    le_scan_enabled: bool,
    scanner: Option<WinRtBleScanner>,
    filter_accept_list: Vec<(u8, [u8; 6])>,
    recent_advs: HashMap<[u8; 6], (u8, i8, Instant)>,
    pending_connect: Option<Arc<AtomicBool>>,
    next_conn_handle: u16,
    conns: HashMap<u16, ActiveConn>,
    adv_seen_count: u64,
    inquiry_gen: u64,
    /// Pairing state of the simulated sensor, when it is switched on.
    test_device: Option<Arc<AtomicBool>>,
    /// Stops the previous simulated advertiser when scanning restarts.
    scan_generation: u64,
}

/// A connected device, real or simulated, with what it offers.
struct OpenedPeripheral {
    device: Arc<dyn Peripheral>,
    services: Vec<DiscoveredService>,
    max_mtu: u16,
}

/// Sends pairing and encryption results for one connection to Android.
struct GuestLink {
    ctrl: Arc<VirtualBleController>,
    conn_handle: u16,
}

impl GuestLink {
    /// Android must not hear about a connection that has already ended.
    fn is_open(&self) -> bool {
        let inner = self.ctrl.inner.lock().unwrap();
        inner.conns.contains_key(&self.conn_handle)
    }
}

impl security::Link for GuestLink {
    fn send_smp(&self, pdu: &[u8]) {
        if !self.is_open() {
            return;
        }
        self.ctrl
            .send_acl_l2cap(self.conn_handle, L2CAP_CID_SMP, pdu);
    }

    fn encryption_result(&self, status: u8, refreshed: bool) {
        if !self.is_open() {
            return;
        }
        let [low, high] = self.conn_handle.to_le_bytes();
        if refreshed {
            self.ctrl
                .send_event(EVT_ENCRYPTION_KEY_REFRESH_COMPLETE, &[status, low, high]);
        } else {
            let enabled = u8::from(status == security::STATUS_OK);
            self.ctrl
                .send_event(EVT_ENCRYPTION_CHANGE, &[status, low, high, enabled]);
        }
    }
}

/// Virtual Bluetooth 5.0 LE HCI Controller bridged to Windows WinRT BLE.
///
/// Speaks standard HCI H4 over `/dev/bluetooth0` (`bt_vhci_forwarder` -> `/dev/vhci` -> `hci0`
/// -> Android Bluetooth HAL) so Android sees real nearby BLE devices from Windows and can
/// connect/read/write/notify their GATT characteristics.
pub struct VirtualBleController {
    to_guest: HciToGuestCallback,
    acl_tx_lock: Mutex<()>,
    inner: Mutex<ControllerInner>,
}

impl VirtualBleController {
    pub fn new(to_guest: HciToGuestCallback) -> Arc<Self> {
        Self::with_test_device(to_guest, false)
    }

    /// Like [`Self::new`], optionally adding a simulated heart-rate sensor that needs pairing.
    pub fn with_test_device(to_guest: HciToGuestCallback, test_device: bool) -> Arc<Self> {
        let bd_addr = winrt_ble::get_local_adapter_address()
            .unwrap_or([0x11, 0x22, 0x33, 0x44, 0x55, 0xAA]);
        log::info!(
            "VirtualBleController initialized (BD_ADDR {})",
            fmt_bd_addr(&bd_addr)
        );
        Arc::new(Self {
            to_guest,
            acl_tx_lock: Mutex::new(()),
            inner: Mutex::new(ControllerInner {
                h4_rx_buf: Vec::new(),
                bd_addr,
                random_addr: [0; 6],
                local_name: b"Rust Android".to_vec(),
                le_event_mask: 0x0000_0000_0000_001F,
                le_scan_enabled: false,
                scanner: None,
                filter_accept_list: Vec::new(),
                recent_advs: HashMap::new(),
                pending_connect: None,
                next_conn_handle: 0x0040,
                conns: HashMap::new(),
                adv_seen_count: 0,
                inquiry_gen: 0,
                test_device: test_device.then(Arc::default),
                scan_generation: 0,
            }),
        })
    }

    /// Feed raw H4 bytes arriving from the guest (`/dev/bluetooth0` -> `VirtioConsole` TX).
    pub fn feed_from_guest(self: &Arc<Self>, bytes: &[u8]) {
        let mut packets = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap();
            inner.h4_rx_buf.extend_from_slice(bytes);
            while let Some((pkt_type, payload)) = pop_h4_packet(&mut inner.h4_rx_buf) {
                packets.push((pkt_type, payload));
            }
        }
        for (pkt_type, payload) in packets {
            match pkt_type {
                H4_CMD => self.handle_hci_command(&payload),
                H4_ACL => self.handle_hci_acl(&payload),
                _ => {}
            }
        }
    }

    fn send_h4(&self, pkt_type: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(1 + payload.len());
        frame.push(pkt_type);
        frame.extend_from_slice(payload);
        (self.to_guest)(&frame);
    }

    fn send_event(&self, evt_code: u8, params: &[u8]) {
        let mut pkt = Vec::with_capacity(2 + params.len());
        pkt.push(evt_code);
        pkt.push(params.len() as u8);
        pkt.extend_from_slice(params);
        self.send_h4(H4_EVT, &pkt);
    }

    fn send_cmd_complete(&self, opcode: u16, ret_params: &[u8]) {
        let mut params = Vec::with_capacity(3 + ret_params.len());
        params.push(1); // Num_HCI_Command_Packets = 1
        params.extend_from_slice(&opcode.to_le_bytes());
        params.extend_from_slice(ret_params);
        self.send_event(EVT_COMMAND_COMPLETE, &params);
    }

    fn send_cmd_complete_status(&self, opcode: u16, status: u8) {
        self.send_cmd_complete(opcode, &[status]);
    }

    fn send_cmd_status(&self, opcode: u16, status: u8) {
        let mut params = Vec::with_capacity(4);
        params.push(status);
        params.push(1); // Num_HCI_Command_Packets = 1
        params.extend_from_slice(&opcode.to_le_bytes());
        self.send_event(EVT_COMMAND_STATUS, &params);
    }

    fn send_acl_l2cap(&self, conn_handle: u16, cid: u16, payload: &[u8]) {
        let l2cap_len = payload.len() as u16;
        let mut l2cap = Vec::with_capacity(4 + payload.len());
        l2cap.extend_from_slice(&l2cap_len.to_le_bytes());
        l2cap.extend_from_slice(&cid.to_le_bytes());
        l2cap.extend_from_slice(payload);

        let _guard = self.acl_tx_lock.lock().unwrap();
        let mut offset = 0usize;
        while offset < l2cap.len() {
            let chunk_len = (l2cap.len() - offset).min(MAX_LE_ACL_LEN);
            // PB=0b10 (first automatically flushable) for first fragment, PB=0b01 for continuations
            let pb: u16 = if offset == 0 { 0x02 } else { 0x01 };
            let handle_flags = (conn_handle & 0x0FFF) | (pb << 12);
            let mut acl = Vec::with_capacity(4 + chunk_len);
            acl.extend_from_slice(&handle_flags.to_le_bytes());
            acl.extend_from_slice(&(chunk_len as u16).to_le_bytes());
            acl.extend_from_slice(&l2cap[offset..offset + chunk_len]);
            self.send_h4(H4_ACL, &acl);
            offset += chunk_len;
        }
    }

    fn emit_le_conn_complete(
        &self,
        status: u8,
        conn_handle: u16,
        peer_addr_type: u8,
        peer_addr: [u8; 6],
        conn_interval: u16,
    ) {
        let mut ev = Vec::with_capacity(19);
        ev.push(LE_SUBEVT_CONN_COMPLETE);
        ev.push(status);
        ev.extend_from_slice(&conn_handle.to_le_bytes());
        ev.push(0x00); // Role = Central
        ev.push(peer_addr_type);
        ev.extend_from_slice(&peer_addr);
        ev.extend_from_slice(&conn_interval.to_le_bytes());
        ev.extend_from_slice(&0u16.to_le_bytes()); // Latency
        ev.extend_from_slice(&0x00C8u16.to_le_bytes()); // Supervision timeout (2s)
        ev.push(0x00); // Central clock accuracy
        self.send_event(EVT_LE_META, &ev);
    }

    fn emit_le_adv_report(&self, adv: &BleAdvertisement) {
        // Legacy HCI_LE_Advertising_Report supports up to 31 bytes per report.
        // Fit whole AD structures into <= 31 bytes so Android's parser never sees a truncated AD field.
        let (chunk1, chunk2) = split_ad_structures(&adv.ad_data, 31);
        self.send_single_adv_report(adv.event_type, adv.addr_type, adv.addr, &chunk1, adv.rssi);
        if !chunk2.is_empty() && adv.event_type != 4 {
            // Emit overflow AD structures (e.g. long local name / UUIDs) as a Scan Response report
            self.send_single_adv_report(4, adv.addr_type, adv.addr, &chunk2, adv.rssi);
        }
    }

    fn send_single_adv_report(
        &self,
        event_type: u8,
        addr_type: u8,
        addr: [u8; 6],
        data: &[u8],
        rssi: i8,
    ) {
        let mut params = Vec::with_capacity(12 + data.len());
        params.push(LE_SUBEVT_ADV_REPORT);
        params.push(1); // Num_Reports = 1
        params.push(event_type);
        params.push(addr_type);
        params.extend_from_slice(&addr);
        params.push(data.len() as u8);
        params.extend_from_slice(data);
        params.push(rssi as u8);
        self.send_event(EVT_LE_META, &params);
    }

    fn on_advertisement(&self, adv: &BleAdvertisement) {
        {
            let mut st = self.inner.lock().unwrap();
            st.recent_advs
                .insert(adv.addr, (adv.addr_type, adv.rssi, Instant::now()));
            if !st.le_scan_enabled {
                return;
            }
            st.adv_seen_count += 1;
            if st.adv_seen_count == 1 || st.adv_seen_count % 50 == 0 {
                log::info!(
                    "bt-bridge: forwarded {} BLE advertisement(s) (latest {} rssi={}dBm)",
                    st.adv_seen_count,
                    fmt_bd_addr(&adv.addr),
                    adv.rssi
                );
            }
        }
        self.emit_le_adv_report(adv);
    }

    fn spawn_test_advertiser(self: &Arc<Self>, generation: u64) {
        let ctrl = Arc::clone(self);
        std::thread::spawn(move || {
            let packets = simulated::advertisements();
            while ctrl.inner.lock().unwrap().scan_generation == generation {
                packets.iter().for_each(|adv| ctrl.on_advertisement(adv));
                std::thread::sleep(simulated::ADVERTISING_INTERVAL);
            }
        });
    }

    fn set_le_scanning(self: &Arc<Self>, enable: bool) {
        let mut inner = self.inner.lock().unwrap();
        if enable == inner.le_scan_enabled {
            return;
        }
        inner.le_scan_enabled = enable;
        inner.scan_generation = inner.scan_generation.wrapping_add(1);
        if enable {
            if inner.test_device.is_some() {
                self.spawn_test_advertiser(inner.scan_generation);
            }
            let ctrl = Arc::clone(self);
            match WinRtBleScanner::start(Arc::new(move |adv| {
                ctrl.on_advertisement(&adv);
            })) {
                Ok(scanner) => {
                    log::info!("bt-bridge: Windows WinRT BLE scanner STARTED");
                    inner.scanner = Some(scanner);
                }
                Err(e) => {
                    log::warn!("bt-bridge: could not start Windows WinRT BLE scanner: {e}");
                }
            }
        } else {
            if let Some(s) = inner.scanner.take() {
                s.stop();
                log::info!("bt-bridge: Windows WinRT BLE scanner STOPPED");
            }
        }
    }

    fn handle_hci_command(self: &Arc<Self>, payload: &[u8]) {
        if payload.len() < 3 {
            return;
        }
        let opcode = u16::from_le_bytes([payload[0], payload[1]]);
        let plen = payload[2] as usize;
        let params = if payload.len() >= 3 + plen {
            &payload[3..3 + plen]
        } else {
            &payload[3..]
        };

        match opcode {
            // --- Link Control (OGF 0x01) ---
            0x0401 => {
                // Inquiry: params = [LAP(3), Inquiry_Length(1, units of 1.28s), Num_Responses(1)].
                // Wait for the requested window before sending Inquiry_Complete so Android keeps
                // its concurrent LE scan active for the full discovery window (e.g. Settings -> Pair).
                let units = params.get(3).copied().unwrap_or(8).clamp(1, 24) as u64;
                let total_ms = units * 1280;
                let gen_id = {
                    let mut st = self.inner.lock().unwrap();
                    st.inquiry_gen = st.inquiry_gen.wrapping_add(1);
                    st.inquiry_gen
                };
                self.send_cmd_status(opcode, 0x00);
                let ctrl = Arc::clone(self);
                std::thread::spawn(move || {
                    let mut elapsed = 0u64;
                    while elapsed < total_ms {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        elapsed += 100;
                        if ctrl.inner.lock().unwrap().inquiry_gen != gen_id {
                            return;
                        }
                    }
                    if ctrl.inner.lock().unwrap().inquiry_gen == gen_id {
                        ctrl.send_event(EVT_INQUIRY_COMPLETE, &[0x00]);
                    }
                });
            }
            0x0402 => {
                // Inquiry_Cancel
                let mut st = self.inner.lock().unwrap();
                st.inquiry_gen = st.inquiry_gen.wrapping_add(1);
                drop(st);
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x0406 if params.len() >= 3 => {
                // Disconnect
                let conn_handle = u16::from_le_bytes([params[0], params[1]]) & 0x0FFF;
                let reason = params[2];
                self.send_cmd_status(opcode, 0x00);
                let removed = self.inner.lock().unwrap().conns.remove(&conn_handle).is_some();
                if removed {
                    log::info!("bt-bridge: disconnected BLE handle 0x{conn_handle:04X}");
                    let mut ev = Vec::with_capacity(4);
                    ev.push(0x00); // Status
                    ev.extend_from_slice(&conn_handle.to_le_bytes());
                    ev.push(reason);
                    self.send_event(EVT_DISCONNECTION_COMPLETE, &ev);
                }
            }
            0x041D if params.len() >= 2 => {
                // Read_Remote_Version_Information: expects Command Status + Read_Remote_Version_Info_Complete (0x0C)
                let conn_handle = u16::from_le_bytes([params[0], params[1]]) & 0x0FFF;
                self.send_cmd_status(opcode, 0x00);
                let mut ev = Vec::with_capacity(8);
                ev.push(0x00); // Status = Success
                ev.extend_from_slice(&conn_handle.to_le_bytes());
                ev.push(0x09); // BT 5.0
                ev.extend_from_slice(&0x00E0u16.to_le_bytes()); // Company ID
                ev.extend_from_slice(&0x0000u16.to_le_bytes()); // Subversion
                self.send_event(EVT_READ_REMOTE_VERSION_INFO_COMPLETE, &ev);
            }

            // --- Link Policy (OGF 0x02) ---
            0x080F => {
                // Write_Default_Link_Policy_Settings
                self.send_cmd_complete_status(opcode, 0x00);
            }

            // --- Controller & Baseband (OGF 0x03) ---
            0x0C03 => {
                // Reset
                self.set_le_scanning(false);
                {
                    let mut st = self.inner.lock().unwrap();
                    if let Some(cancel) = st.pending_connect.take() {
                        cancel.store(true, Ordering::Release);
                    }
                    st.conns.clear();
                    st.filter_accept_list.clear();
                    st.le_event_mask = 0x0000_0000_0000_001F;
                    st.inquiry_gen = st.inquiry_gen.wrapping_add(1);
                }
                log::info!("bt-bridge: HCI_Reset from Android Bluetooth stack");
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x0C13 => {
                // Write_Local_Name
                let end = params.iter().position(|&b| b == 0).unwrap_or(params.len());
                self.inner.lock().unwrap().local_name = params[..end].to_vec();
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x0C14 => {
                // Read_Local_Name (status + 248 bytes)
                let mut ret = vec![0u8; 249];
                let name = self.inner.lock().unwrap().local_name.clone();
                let n = name.len().min(248);
                ret[1..1 + n].copy_from_slice(&name[..n]);
                self.send_cmd_complete(opcode, &ret);
            }
            0x0C17 => {
                // Read_Page_Timeout (default 0x2000 slots)
                self.send_cmd_complete(opcode, &[0x00, 0x00, 0x20]);
            }
            0x0C19 => {
                // Read_Scan_Enable
                self.send_cmd_complete(opcode, &[0x00, 0x00]);
            }
            0x0C1B => {
                // Read_Page_Scan_Activity (status + interval 0x0800 + window 0x0012 = 5 bytes)
                self.send_cmd_complete(opcode, &[0x00, 0x00, 0x08, 0x12, 0x00]);
            }
            0x0C1D => {
                // Read_Inquiry_Scan_Activity (status + interval 0x1000 + window 0x0012 = 5 bytes)
                self.send_cmd_complete(opcode, &[0x00, 0x00, 0x10, 0x12, 0x00]);
            }
            0x0C42 | 0x0C44 | 0x0C46 => {
                // Read_Inquiry_Scan_Type / Read_Inquiry_Mode / Read_Page_Scan_Type (status + 1 byte)
                self.send_cmd_complete(opcode, &[0x00, 0x00]);
            }
            0x0C23 => {
                // Read_Class_Of_Device
                self.send_cmd_complete(opcode, &[0x00, 0x0C, 0x02, 0x5A]);
            }
            0x0C5A => {
                // Read_Simple_Pairing_Mode (enabled = 1)
                self.send_cmd_complete(opcode, &[0x00, 0x01]);
            }
            0x0C25 => {
                // Read_Voice_Setting
                self.send_cmd_complete(opcode, &[0x00, 0x60, 0x00]);
            }
            0x0C38 => {
                // Read_Number_Of_Supported_IAC
                self.send_cmd_complete(opcode, &[0x00, 0x01]);
            }
            0x0C39 => {
                // Read_Current_IAC_LAP (GIAC 0x9E8B33)
                self.send_cmd_complete(opcode, &[0x00, 0x01, 0x33, 0x8B, 0x9E]);
            }
            0x0C58 => {
                // Read_Inquiry_Response_Transmit_Power_Level
                self.send_cmd_complete(opcode, &[0x00, 0x04]);
            }
            0x0C01 | 0x0C05 | 0x0C16 | 0x0C18 | 0x0C1A | 0x0C1C | 0x0C1E | 0x0C24 | 0x0C26
            | 0x0C31 | 0x0C33 | 0x0C3A | 0x0C43 | 0x0C45 | 0x0C47 | 0x0C52 | 0x0C56 | 0x0C63
            | 0x0C6D | 0x0C79 => {
                self.send_cmd_complete_status(opcode, 0x00);
            }

            // --- Informational Parameters (OGF 0x04) ---
            0x1001 => {
                // Read_Local_Version_Information: BT 5.0 (HCI 0x09, LMP 0x09), Google (0x00E0)
                self.send_cmd_complete(
                    opcode,
                    &[0x00, 0x09, 0x00, 0x00, 0x09, 0xE0, 0x00, 0x00, 0x00],
                );
            }
            0x1002 => {
                // Read_Local_Supported_Commands (status + 64 bytes)
                let mut ret = [0u8; 65];
                ret[0] = 0x00;
                // Mark standard commands + Legacy LE commands supported
                ret[1 + 0] = 0x23; // Inquiry, Inquiry_Cancel, Disconnect
                ret[1 + 5] = 0xC0; // Set_Event_Mask, Reset
                ret[1 + 6] = 0x01; // Set_Event_Filter
                ret[1 + 7] = 0x3C; // Write/Read Local Name, Scan Enable, Page Timeout
                ret[1 + 8] = 0x3F; // Scan Activity, Class of Device, Voice Setting
                ret[1 + 10] = 0xE6; // Flow Control, Host Buffer Size, IAC
                ret[1 + 12] = 0x30; // Inquiry Mode, Page Scan Type
                ret[1 + 14] = 0xF8; // Local Version, Commands, Features, Ext Features, Buffer Size
                ret[1 + 15] = 0x02; // Read_BD_ADDR
                ret[1 + 17] = 0x30; // EIR, Simple Pairing
                ret[1 + 18] = 0x04; // Inquiry Response TX Power
                ret[1 + 22] = 0x04; // Set_Event_Mask_Page_2
                ret[1 + 24] = 0x60; // Write_LE_Host_Support
                ret[1 + 25] = 0xF7; // LE Set Event Mask, Read Buf Size, Read Features, Set Rand Addr, Adv
                ret[1 + 26] = 0xFF; // LE Scan Params/Enable, Create Conn/Cancel, Filter Accept List
                ret[1 + 27] = 0xFF; // LE Conn Update, Read Remote Features, Encrypt, Rand
                ret[1 + 28] = 0x09; // LE Enable Encryption, Read Supported States
                ret[1 + 32] = 0x04; // Write_Secure_Connections_Host_Support
                ret[1 + 33] = 0x30; // LE Set Data Length, Suggested Default Data Length
                ret[1 + 34] = 0x01; // LE Write Suggested Default Data Length
                ret[1 + 35] = 0x0C; // LE Read Max Data Length
                self.send_cmd_complete(opcode, &ret);
            }
            0x1003 => {
                // Read_Local_Supported_Features (page 0): LE Supported (bit 38) + Extended Features (bit 63)
                let features: u64 = (1 << 38) | (1 << 48) | (1 << 51) | (1 << 63);
                let mut ret = [0u8; 9];
                ret[0] = 0x00;
                ret[1..9].copy_from_slice(&features.to_le_bytes());
                self.send_cmd_complete(opcode, &ret);
            }
            0x1004 => {
                // Read_Local_Extended_Features
                let page = params.first().copied().unwrap_or(0);
                let max_page = 2u8;
                let feat: u64 = match page {
                    0 => (1 << 38) | (1 << 48) | (1 << 51) | (1 << 63),
                    1 => 0x03, // SSP Host + LE Host
                    2 => 0x00,
                    _ => 0x00,
                };
                let mut ret = [0u8; 11];
                ret[0] = 0x00;
                ret[1] = page;
                ret[2] = max_page;
                ret[3..11].copy_from_slice(&feat.to_le_bytes());
                self.send_cmd_complete(opcode, &ret);
            }
            0x1005 => {
                // Read_Buffer_Size: ACL 1021, SCO 255, ACL num 16, SCO num 8
                self.send_cmd_complete(opcode, &[0x00, 0xFD, 0x03, 0xFF, 0x10, 0x00, 0x08, 0x00]);
            }
            0x1009 => {
                // Read_BD_ADDR
                let bd = self.inner.lock().unwrap().bd_addr;
                let mut ret = [0u8; 7];
                ret[0] = 0x00;
                ret[1..7].copy_from_slice(&bd);
                self.send_cmd_complete(opcode, &ret);
            }

            // --- Status Parameters (OGF 0x05) ---
            0x1405 if params.len() >= 2 => {
                // Read_RSSI -> status + handle(2) + rssi(1)
                let conn_handle = u16::from_le_bytes([params[0], params[1]]) & 0x0FFF;
                let rssi = {
                    let st = self.inner.lock().unwrap();
                    st.conns
                        .get(&conn_handle)
                        .and_then(|c| st.recent_advs.get(&c.peer_addr).map(|(_, r, _)| *r))
                        .unwrap_or(-55i8)
                };
                self.send_cmd_complete(opcode, &[0x00, params[0], params[1], rssi as u8]);
            }

            // --- LE Controller (OGF 0x08) ---
            0x2001 if params.len() >= 8 => {
                // LE_Set_Event_Mask
                let mask = u64::from_le_bytes([
                    params[0], params[1], params[2], params[3], params[4], params[5], params[6],
                    params[7],
                ]);
                self.inner.lock().unwrap().le_event_mask = mask;
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x2001 | 0x2006 | 0x2008 | 0x2009 | 0x200A | 0x200B | 0x2024 | 0x202D | 0x202E
            | 0x2041 => {
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x2002 => {
                // LE_Read_Buffer_Size: ACL len=251, total_num=16
                self.send_cmd_complete(opcode, &[0x00, 0xFB, 0x00, 0x10]);
            }
            0x2003 => {
                // LE_Read_Local_Supported_Features: Encryption (0) | Conn Param Req (1) | Data Length Ext (5)
                let le_feat: u64 = (1 << 0) | (1 << 1) | (1 << 5);
                let mut ret = [0u8; 9];
                ret[0] = 0x00;
                ret[1..9].copy_from_slice(&le_feat.to_le_bytes());
                self.send_cmd_complete(opcode, &ret);
            }
            0x2005 if params.len() >= 6 => {
                // LE_Set_Random_Address
                self.inner
                    .lock()
                    .unwrap()
                    .random_addr
                    .copy_from_slice(&params[0..6]);
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x2007 => {
                // LE_Read_Advertising_Physical_Channel_Tx_Power
                self.send_cmd_complete(opcode, &[0x00, 0x00]);
            }
            0x200C => {
                // LE_Set_Scan_Enable
                let enable = params.first().copied().unwrap_or(0) != 0;
                self.set_le_scanning(enable);
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x2042 => {
                // LE_Set_Extended_Scan_Enable (just in case)
                let enable = params.first().copied().unwrap_or(0) != 0;
                self.set_le_scanning(enable);
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x200D if params.len() >= 12 => {
                // LE_Create_Connection:
                // [0..2]=Scan_Interval, [2..4]=Scan_Window, [4]=Initiator_Filter_Policy,
                // [5]=Peer_Address_Type, [6..12]=Peer_Address, [12]=Own_Address_Type,
                // [13..15]=Conn_Interval_Min, [15..17]=Conn_Interval_Max
                let filter_policy = params[4];
                let peer_addr_type = params[5];
                let mut peer_addr = [0u8; 6];
                peer_addr.copy_from_slice(&params[6..12]);
                let conn_interval = if params.len() >= 17 {
                    u16::from_le_bytes([params[15], params[16]]).max(0x0018)
                } else {
                    0x0018
                };
                let own_addr_type = params.get(12).copied().unwrap_or(0);
                self.start_le_connect(
                    opcode,
                    filter_policy,
                    own_addr_type,
                    peer_addr_type,
                    peer_addr,
                    conn_interval,
                );
            }
            0x2043 if params.len() >= 9 => {
                // LE_Extended_Create_Connection:
                // [0]=Initiator_Filter_Policy, [1]=Own_Address_Type,
                // [2]=Peer_Address_Type, [3..9]=Peer_Address
                let filter_policy = params[0];
                let peer_addr_type = params[2];
                let mut peer_addr = [0u8; 6];
                peer_addr.copy_from_slice(&params[3..9]);
                self.start_le_connect(
                    opcode,
                    filter_policy,
                    params[1],
                    peer_addr_type,
                    peer_addr,
                    0x0018,
                );
            }
            0x200E => {
                // LE_Create_Connection_Cancel:
                // Per BT Core Spec Vol 4 Part E 7.8.13:
                // - If pending: Command Complete (0x00) + LE_Connection_Complete (status 0x02 Unknown Connection ID)
                // - If not pending: Command Complete (0x0C Command Disallowed)
                let pending = self.inner.lock().unwrap().pending_connect.take();
                if let Some(cancel) = pending {
                    cancel.store(true, Ordering::Release);
                    log::info!("bt-bridge: LE_Create_Connection_Cancel -> cancelled pending connect");
                    self.send_cmd_complete_status(opcode, 0x00);
                    self.emit_le_conn_complete(0x02, 0x0000, 0x00, [0u8; 6], 0x0000);
                } else {
                    self.send_cmd_complete_status(opcode, 0x0C);
                }
            }
            0x200F => {
                // LE_Read_Filter_Accept_List_Size
                self.send_cmd_complete(opcode, &[0x00, 0x10]);
            }
            0x2010 => {
                // LE_Clear_Filter_Accept_List
                self.inner.lock().unwrap().filter_accept_list.clear();
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x2011 if params.len() >= 7 => {
                // LE_Add_Device_To_Filter_Accept_List
                let addr_type = params[0];
                let mut addr = [0u8; 6];
                addr.copy_from_slice(&params[1..7]);
                {
                    let mut st = self.inner.lock().unwrap();
                    if !st.filter_accept_list.iter().any(|(_, a)| *a == addr) {
                        st.filter_accept_list.push((addr_type, addr));
                    }
                }
                log::info!(
                    "bt-bridge: Filter Accept List ADD {} (type={})",
                    fmt_bd_addr(&addr),
                    addr_type
                );
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x2012 if params.len() >= 7 => {
                // LE_Remove_Device_From_Filter_Accept_List
                let mut addr = [0u8; 6];
                addr.copy_from_slice(&params[1..7]);
                self.inner
                    .lock()
                    .unwrap()
                    .filter_accept_list
                    .retain(|(_, a)| *a != addr);
                log::info!(
                    "bt-bridge: Filter Accept List REMOVE {}",
                    fmt_bd_addr(&addr)
                );
                self.send_cmd_complete_status(opcode, 0x00);
            }
            0x2013 if params.len() >= 10 => {
                // LE_Connection_Update
                let conn_handle = u16::from_le_bytes([params[0], params[1]]) & 0x0FFF;
                let interval = u16::from_le_bytes([params[4], params[5]]).max(0x0018);
                let latency = u16::from_le_bytes([params[6], params[7]]);
                let timeout = u16::from_le_bytes([params[8], params[9]]).max(0x00C8);
                self.send_cmd_status(opcode, 0x00);
                let mut ev = Vec::with_capacity(10);
                ev.push(LE_SUBEVT_CONN_UPDATE_COMPLETE);
                ev.push(0x00);
                ev.extend_from_slice(&conn_handle.to_le_bytes());
                ev.extend_from_slice(&interval.to_le_bytes());
                ev.extend_from_slice(&latency.to_le_bytes());
                ev.extend_from_slice(&timeout.to_le_bytes());
                self.send_event(EVT_LE_META, &ev);
            }
            0x2016 if params.len() >= 2 => {
                // LE_Read_Remote_Features
                let conn_handle = u16::from_le_bytes([params[0], params[1]]) & 0x0FFF;
                self.send_cmd_status(opcode, 0x00);
                let mut ev = Vec::with_capacity(12);
                ev.push(LE_SUBEVT_READ_REMOTE_FEATURES_COMPLETE);
                ev.push(0x00);
                ev.extend_from_slice(&conn_handle.to_le_bytes());
                let feat: u64 = (1 << 0) | (1 << 5);
                ev.extend_from_slice(&feat.to_le_bytes());
                self.send_event(EVT_LE_META, &ev);
            }
            0x2017 if params.len() >= 32 => {
                // LE_Encrypt: AES-128 of one block
                let block = |at: usize| std::array::from_fn(|i| params[at + i]);
                match crypto::encrypt(&block(0), &block(16)) {
                    Ok(out) => self.send_cmd_complete(opcode, &[&[0x00], &out[..]].concat()),
                    Err(e) => self.report_crypto_failure::<17>(opcode, e),
                }
            }
            0x2018 => {
                // LE_Rand: status + 8 bytes. Fewer bytes overflow bt_stack's BT_HDR end canary.
                match crypto::random::<8>() {
                    Ok(out) => self.send_cmd_complete(opcode, &[&[0x00], &out[..]].concat()),
                    Err(e) => self.report_crypto_failure::<9>(opcode, e),
                }
            }
            0x2019 if params.len() >= 28 => self.start_encryption(opcode, params),
            0x201C => {
                // LE_Read_Supported_States
                self.send_cmd_complete(
                    opcode,
                    &[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x03, 0x00, 0x00],
                );
            }
            0x2022 if params.len() >= 2 => {
                // LE_Set_Data_Length -> status + conn_handle, plus LE_Data_Length_Change if unmasked
                self.send_cmd_complete(opcode, &[0x00, params[0], params[1]]);
                let mask = self.inner.lock().unwrap().le_event_mask;
                if (mask & (1 << 6)) != 0 {
                    let ev = [
                        LE_SUBEVT_DATA_LENGTH_CHANGE,
                        params[0],
                        params[1],
                        0xFB,
                        0x00, // MaxTxOctets = 251
                        0x48,
                        0x08, // MaxTxTime = 2120 us
                        0xFB,
                        0x00, // MaxRxOctets = 251
                        0x48,
                        0x08, // MaxRxTime = 2120 us
                    ];
                    self.send_event(EVT_LE_META, &ev);
                }
            }
            0x2023 => {
                // LE_Read_Suggested_Default_Data_Length: 251 bytes, 2120 us
                self.send_cmd_complete(opcode, &[0x00, 0xFB, 0x00, 0x48, 0x08]);
            }
            0x202A => {
                // LE_Read_Resolving_List_Size
                self.send_cmd_complete(opcode, &[0x00, 0x00]);
            }
            0x202F => {
                // LE_Read_Maximum_Data_Length: tx=251/2120, rx=251/2120
                self.send_cmd_complete(
                    opcode,
                    &[0x00, 0xFB, 0x00, 0x48, 0x08, 0xFB, 0x00, 0x48, 0x08],
                );
            }
            0x2030 if params.len() >= 2 => {
                // LE_Read_PHY -> status + handle + TX_PHY(1M) + RX_PHY(1M)
                self.send_cmd_complete(opcode, &[0x00, params[0], params[1], 0x01, 0x01]);
            }
            0x2032 if params.len() >= 2 => {
                // LE_Set_PHY -> Command Status + LE_PHY_Update_Complete
                self.send_cmd_status(opcode, 0x00);
                let mask = self.inner.lock().unwrap().le_event_mask;
                if (mask & (1 << 11)) != 0 {
                    let ev = [
                        LE_SUBEVT_PHY_UPDATE_COMPLETE,
                        0x00,
                        params[0],
                        params[1],
                        0x01,
                        0x01,
                    ];
                    self.send_event(EVT_LE_META, &ev);
                }
            }

            // Vendor-specific Android HCI commands (0xFC00..=0xFFFF) -> Unknown HCI Command so GD skips cleanly
            0xFC00..=0xFFFF => {
                log::debug!("bt-bridge: skipping vendor HCI opcode 0x{opcode:04X}");
                self.send_cmd_complete_status(opcode, 0x01);
            }

            other => {
                log::debug!("bt-bridge: unhandled HCI opcode 0x{other:04X} -> OK");
                self.send_cmd_complete_status(opcode, 0x00);
            }
        }
    }

    fn report_crypto_failure<const LEN: usize>(&self, opcode: u16, error: crypto::CryptoError) {
        const HARDWARE_FAILURE: u8 = 0x03;
        log::error!("bt-bridge: {error}");
        let mut ret = [0u8; LEN];
        ret[0] = HARDWARE_FAILURE;
        self.send_cmd_complete(opcode, &ret);
    }

    /// LE_Enable_Encryption: handle(2), random(8), encrypted diversifier(2), key(16).
    fn start_encryption(&self, opcode: u16, params: &[u8]) {
        const UNKNOWN_CONNECTION: u8 = 0x02;
        let conn_handle = u16::from_le_bytes([params[0], params[1]]) & 0x0FFF;
        let security_tx = self
            .inner
            .lock()
            .unwrap()
            .conns
            .get(&conn_handle)
            .map(|conn| conn.security.sender());
        let Some(security_tx) = security_tx else {
            self.send_cmd_status(opcode, UNKNOWN_CONNECTION);
            return;
        };
        self.send_cmd_status(opcode, 0x00);
        let _ = security_tx.send(security::Request::StartEncryption {
            random: std::array::from_fn(|i| params[2 + i]),
            diversifier: u16::from_le_bytes([params[10], params[11]]),
            key: std::array::from_fn(|i| params[12 + i]),
        });
    }

    /// Android's own address for a connection, which pairing mixes into its check values.
    fn own_address(inner: &ControllerInner, own_addr_type: u8) -> PairingAddress {
        // Types 2 and 3 ask for a resolvable address, falling back to 0 and 1. The resolving
        // list is always empty, so the fallback applies.
        let random = own_addr_type & 1 != 0;
        PairingAddress {
            random,
            bytes: if random { inner.random_addr } else { inner.bd_addr },
        }
    }

    fn open_peripheral(
        &self,
        addr: [u8; 6],
        addr_type: u8,
        on_disconnect: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<OpenedPeripheral, String> {
        let test_device = self.inner.lock().unwrap().test_device.clone();
        if let Some(paired) = test_device
            && addr == simulated::ADDRESS
        {
            return Ok(OpenedPeripheral {
                device: Arc::new(SimulatedPeripheral::new(paired)),
                services: simulated::services(),
                max_mtu: simulated::MTU,
            });
        }
        let (gatt, services, max_mtu) =
            WinRtGattConnection::connect(addr, addr_type, on_disconnect)?;
        Ok(OpenedPeripheral {
            device: Arc::new(gatt),
            services,
            max_mtu,
        })
    }

    fn start_le_connect(
        self: &Arc<Self>,
        opcode: u16,
        filter_policy: u8,
        own_addr_type: u8,
        peer_addr_type: u8,
        peer_addr: [u8; 6],
        conn_interval: u16,
    ) {
        let (cancel_flag, own_addr) = {
            let mut inner = self.inner.lock().unwrap();
            if inner.pending_connect.is_some() {
                drop(inner);
                self.send_cmd_status(opcode, 0x0C); // Command Disallowed (already connecting)
                return;
            }
            let flag = Arc::new(AtomicBool::new(false));
            inner.pending_connect = Some(Arc::clone(&flag));
            (flag, Self::own_address(&inner, own_addr_type))
        };

        self.send_cmd_status(opcode, 0x00);
        self.spawn_ble_connect(
            filter_policy,
            own_addr,
            peer_addr_type,
            peer_addr,
            conn_interval,
            cancel_flag,
        );
    }

    fn register_connected_gatt(
        self: &Arc<Self>,
        cancel_flag: &Arc<AtomicBool>,
        own_addr: PairingAddress,
        peer_addr_type: u8,
        peer_addr: [u8; 6],
        conn_interval: u16,
        opened: OpenedPeripheral,
        disconnect_handle_slot: Arc<Mutex<Option<u16>>>,
    ) -> bool {
        let OpenedPeripheral {
            device,
            services,
            max_mtu,
        } = opened;
        let (conn_handle, att_tx) = {
            let mut inner = self.inner.lock().unwrap();
            if cancel_flag.load(Ordering::Acquire) {
                return false;
            }
            // Only clear pending_connect if it is still this request
            if let Some(ref cur) = inner.pending_connect {
                if Arc::ptr_eq(cur, cancel_flag) {
                    inner.pending_connect = None;
                }
            }

            let mut h = inner.next_conn_handle;
            for _ in 0..0x00B0 {
                if !inner.conns.contains_key(&h) {
                    break;
                }
                h = if h >= 0x00EF { 0x0040 } else { h + 1 };
            }
            inner.next_conn_handle = if h >= 0x00EF { 0x0040 } else { h + 1 };

            let (tx, rx) = mpsc::channel::<Vec<u8>>();
            let gatt = Arc::clone(&device) as Arc<dyn winrt_ble::GattBackend>;
            let mut att = AttServer::with_server_mtu(&services, gatt, max_mtu);
            let mtu_atomic = att.mtu_handle();
            let ctrl_worker = Arc::clone(self);

            std::thread::Builder::new()
                .name(format!("bt-att-{h:04x}"))
                .spawn(move || {
                    while let Ok(att_pdu) = rx.recv() {
                        let ctrl_ntf = Arc::clone(&ctrl_worker);
                        let mtu_ntf = Arc::clone(&mtu_atomic);
                        let on_notify: Arc<dyn Fn(u16, Vec<u8>, bool) + Send + Sync> =
                            Arc::new(move |val_handle, val, is_ind| {
                                let mtu = mtu_ntf.load(Ordering::Relaxed);
                                let pkt = if is_ind {
                                    AttServer::build_indication(val_handle, &val, mtu)
                                } else {
                                    AttServer::build_notification(val_handle, &val, mtu)
                                };
                                ctrl_ntf.send_acl_l2cap(h, L2CAP_CID_ATT, &pkt);
                            });
                        if let Some(rsp_pdu) = att.handle_pdu(&att_pdu, on_notify) {
                            ctrl_worker.send_acl_l2cap(h, L2CAP_CID_ATT, &rsp_pdu);
                        }
                    }
                })
                .expect("spawn bt-att worker");

            let link = GuestLink {
                ctrl: Arc::clone(self),
                conn_handle: h,
            };
            let responder = smp::Responder::new(
                own_addr,
                PairingAddress {
                    random: peer_addr_type & 1 != 0,
                    bytes: peer_addr,
                },
            );
            let name = format!("bt-smp-{h:04x}");
            let security = security::Session::start(name, responder, device, link)
                .expect("spawn bt-smp worker");

            inner.conns.insert(
                h,
                ActiveConn {
                    peer_addr,
                    att_tx: tx.clone(),
                    security,
                    l2cap_rx_buf: Vec::new(),
                    l2cap_expected_len: 0,
                },
            );
            (h, tx)
        };

        let _ = att_tx; // kept alive inside inner.conns
        *disconnect_handle_slot.lock().unwrap() = Some(conn_handle);

        log::info!(
            "bt-bridge: GATT connected {} handle=0x{conn_handle:04X} ({} service(s), max_mtu={})",
            fmt_bd_addr(&peer_addr),
            services.len(),
            max_mtu
        );
        self.emit_le_conn_complete(0x00, conn_handle, peer_addr_type, peer_addr, conn_interval);
        true
    }

    fn spawn_ble_connect(
        self: &Arc<Self>,
        filter_policy: u8,
        own_addr: PairingAddress,
        peer_addr_type: u8,
        peer_addr: [u8; 6],
        conn_interval: u16,
        cancel_flag: Arc<AtomicBool>,
    ) {
        let ctrl = Arc::clone(self);
        std::thread::Builder::new()
            .name("bt-le-connect".into())
            .spawn(move || {
                if filter_policy == 0 {
                    // Direct connect to explicit peer address
                    log::info!(
                        "bt-bridge: direct LE connect to {} (type={})...",
                        fmt_bd_addr(&peer_addr),
                        peer_addr_type
                    );
                    let disc_slot: Arc<Mutex<Option<u16>>> = Arc::new(Mutex::new(None));
                    let on_disc = Self::make_remote_disconnect_cb(Arc::clone(&ctrl), Arc::clone(&disc_slot));
                    match ctrl.open_peripheral(peer_addr, peer_addr_type, on_disc) {
                        Ok(opened) => {
                            let _ = ctrl.register_connected_gatt(
                                &cancel_flag,
                                own_addr,
                                peer_addr_type,
                                peer_addr,
                                conn_interval,
                                opened,
                                disc_slot,
                            );
                        }
                        Err(e) => {
                            log::warn!(
                                "bt-bridge: WinRT GATT connect to {} failed: {e}",
                                fmt_bd_addr(&peer_addr)
                            );
                            let mut should_emit = false;
                            {
                                let mut inner = ctrl.inner.lock().unwrap();
                                if !cancel_flag.load(Ordering::Acquire) {
                                    if let Some(ref cur) = inner.pending_connect {
                                        if Arc::ptr_eq(cur, &cancel_flag) {
                                            inner.pending_connect = None;
                                        }
                                    }
                                    should_emit = true;
                                }
                            }
                            if should_emit {
                                ctrl.emit_le_conn_complete(
                                    0x3E,
                                    0x0000,
                                    peer_addr_type,
                                    peer_addr,
                                    0x0000,
                                );
                            }
                        }
                    }
                    return;
                }

                // filter_policy == 1: Use Filter Accept List (Android 14 Fluoride/GD default!)
                // Stay armed until a listed device connects or Android sends LE_Create_Connection_Cancel (0x200E).
                log::info!("bt-bridge: LE connect armed via Filter Accept List");
                while !cancel_flag.load(Ordering::Acquire) {
                    let candidates: Vec<(u8, [u8; 6])> = {
                        let inner = ctrl.inner.lock().unwrap();
                        let mut list: Vec<(u8, [u8; 6], Option<Instant>)> = inner
                            .filter_accept_list
                            .iter()
                            .filter(|(_, a)| !inner.conns.values().any(|c| c.peer_addr == *a))
                            .map(|&(t, a)| {
                                let seen = inner.recent_advs.get(&a).map(|(_, _, ts)| *ts);
                                (t, a, seen)
                            })
                            .collect();
                        // Prefer most recently advertised devices first; otherwise newest added first
                        list.reverse();
                        list.sort_by(|a, b| b.2.cmp(&a.2));
                        list.into_iter().map(|(t, a, _)| (t, a)).collect()
                    };

                    if candidates.is_empty() {
                        for _ in 0..5 {
                            if cancel_flag.load(Ordering::Acquire) {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(40));
                        }
                        continue;
                    }

                    for (cand_type, cand_addr) in candidates {
                        if cancel_flag.load(Ordering::Acquire) {
                            return;
                        }
                        log::info!(
                            "bt-bridge: connecting via Windows WinRT GATT to Filter Accept List device {} (type={})...",
                            fmt_bd_addr(&cand_addr),
                            cand_type
                        );
                        let disc_slot: Arc<Mutex<Option<u16>>> = Arc::new(Mutex::new(None));
                        let on_disc = Self::make_remote_disconnect_cb(
                            Arc::clone(&ctrl),
                            Arc::clone(&disc_slot),
                        );
                        match ctrl.open_peripheral(cand_addr, cand_type, on_disc) {
                            Ok(opened) => {
                                let _ = ctrl.register_connected_gatt(
                                    &cancel_flag,
                                    own_addr,
                                    cand_type,
                                    cand_addr,
                                    conn_interval,
                                    opened,
                                    disc_slot,
                                );
                                return;
                            }
                            Err(e) => {
                                log::warn!(
                                    "bt-bridge: WinRT GATT connect to {} failed: {e}",
                                    fmt_bd_addr(&cand_addr)
                                );
                            }
                        }
                    }

                    // Brief backoff before retrying Filter Accept List candidates
                    for _ in 0..10 {
                        if cancel_flag.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            })
            .expect("spawn bt-le-connect");
    }

    fn make_remote_disconnect_cb(
        ctrl: Arc<Self>,
        handle_slot: Arc<Mutex<Option<u16>>>,
    ) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(move || {
            let Some(conn_handle) = *handle_slot.lock().unwrap() else {
                return;
            };
            let removed = ctrl.inner.lock().unwrap().conns.remove(&conn_handle).is_some();
            if removed {
                log::info!(
                    "bt-bridge: remote BLE device disconnected handle 0x{conn_handle:04X}"
                );
                let mut ev = Vec::with_capacity(4);
                ev.push(0x00); // Status
                ev.extend_from_slice(&conn_handle.to_le_bytes());
                ev.push(0x13); // Remote User Terminated Connection
                ctrl.send_event(EVT_DISCONNECTION_COMPLETE, &ev);
            }
        })
    }

    fn handle_l2cap_signaling(&self, conn_handle: u16, pdu: &[u8]) {
        if pdu.len() < 4 {
            return;
        }
        let code = pdu[0];
        let id = pdu[1];
        match code {
            0x12 => {
                // Connection Parameter Update Request -> Accept (0x0000)
                let rsp = [0x13, id, 0x02, 0x00, 0x00, 0x00];
                self.send_acl_l2cap(conn_handle, L2CAP_CID_LE_SIG, &rsp);
            }
            0x14 => {
                // LE Credit Based Connection Request -> LE_PSM Not Supported (0x0002)
                let rsp = [
                    0x15, id, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
                    0x00,
                ];
                self.send_acl_l2cap(conn_handle, L2CAP_CID_LE_SIG, &rsp);
            }
            0x01 | 0x13 | 0x15 | 0x18 => {
                // Response packets from peer; ignore
            }
            _ => {
                // Reject unsupported signaling requests (including EATT 0x17) immediately so
                // Android falls back to standard ATT (CID 0x0004) without waiting for RTX timeout.
                log::debug!(
                    "bt-bridge: L2CAP LE Signaling code=0x{code:02X} id={id} -> Command Reject"
                );
                let rsp = [0x01, id, 0x02, 0x00, 0x00, 0x00];
                self.send_acl_l2cap(conn_handle, L2CAP_CID_LE_SIG, &rsp);
            }
        }
    }

    fn handle_hci_acl(self: &Arc<Self>, payload: &[u8]) {
        if payload.len() < 4 {
            return;
        }
        let handle_flags = u16::from_le_bytes([payload[0], payload[1]]);
        let conn_handle = handle_flags & 0x0FFF;
        let pb = (handle_flags >> 12) & 0x03;
        let acl_len = u16::from_le_bytes([payload[2], payload[3]]) as usize;
        let frag = if payload.len() >= 4 + acl_len {
            &payload[4..4 + acl_len]
        } else {
            &payload[4..]
        };

        // Immediately return ACL credit to Android so TX never stalls
        let mut ncp = Vec::with_capacity(5);
        ncp.push(1); // Number_Of_Handles
        ncp.extend_from_slice(&conn_handle.to_le_bytes());
        ncp.extend_from_slice(&1u16.to_le_bytes());
        self.send_event(EVT_NUM_COMPLETED_PACKETS, &ncp);

        // Reassemble possibly fragmented L2CAP PDU for this connection
        let completed = {
            let mut inner = self.inner.lock().unwrap();
            let Some(conn) = inner.conns.get_mut(&conn_handle) else {
                return;
            };
            if pb == 0x00 || pb == 0x02 {
                // Start of a new L2CAP packet
                conn.l2cap_rx_buf.clear();
                conn.l2cap_rx_buf.extend_from_slice(frag);
                if conn.l2cap_rx_buf.len() >= 4 {
                    let l2cap_len =
                        u16::from_le_bytes([conn.l2cap_rx_buf[0], conn.l2cap_rx_buf[1]]) as usize;
                    conn.l2cap_expected_len = 4 + l2cap_len;
                } else {
                    conn.l2cap_expected_len = 0;
                }
            } else if pb == 0x01 {
                // Continuation fragment
                conn.l2cap_rx_buf.extend_from_slice(frag);
                if conn.l2cap_expected_len == 0 && conn.l2cap_rx_buf.len() >= 4 {
                    let l2cap_len =
                        u16::from_le_bytes([conn.l2cap_rx_buf[0], conn.l2cap_rx_buf[1]]) as usize;
                    conn.l2cap_expected_len = 4 + l2cap_len;
                }
            } else {
                return;
            }

            if conn.l2cap_expected_len >= 4 && conn.l2cap_rx_buf.len() >= conn.l2cap_expected_len {
                let cid = u16::from_le_bytes([conn.l2cap_rx_buf[2], conn.l2cap_rx_buf[3]]);
                let sdu = conn.l2cap_rx_buf[4..conn.l2cap_expected_len].to_vec();
                conn.l2cap_rx_buf.clear();
                conn.l2cap_expected_len = 0;
                Some((cid, sdu, conn.att_tx.clone(), conn.security.sender()))
            } else {
                None
            }
        };

        let Some((cid, sdu, att_tx, security_tx)) = completed else {
            return;
        };

        match cid {
            L2CAP_CID_ATT => {
                let _ = att_tx.send(sdu);
            }
            L2CAP_CID_SMP => {
                let _ = security_tx.send(security::Request::Smp(sdu));
            }
            L2CAP_CID_LE_SIG => {
                self.handle_l2cap_signaling(conn_handle, &sdu);
            }
            _ => {}
        }
    }
}

/// Extract one complete HCI H4 packet from `buf`, leaving any partial tail bytes intact.
fn pop_h4_packet(buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    if buf.is_empty() {
        return None;
    }
    let pkt_type = buf[0];
    let total_len = match pkt_type {
        H4_CMD => {
            if buf.len() < 4 {
                return None;
            }
            1 + 3 + (buf[3] as usize)
        }
        H4_ACL => {
            if buf.len() < 5 {
                return None;
            }
            let dlen = u16::from_le_bytes([buf[3], buf[4]]) as usize;
            1 + 4 + dlen
        }
        H4_SCO => {
            if buf.len() < 4 {
                return None;
            }
            1 + 3 + (buf[3] as usize)
        }
        H4_EVT => {
            if buf.len() < 3 {
                return None;
            }
            1 + 2 + (buf[2] as usize)
        }
        H4_ISO => {
            if buf.len() < 5 {
                return None;
            }
            let dlen = (u16::from_le_bytes([buf[3], buf[4]]) & 0x3FFF) as usize;
            1 + 4 + dlen
        }
        _ => {
            // Resync on unexpected leading byte
            buf.remove(0);
            return None;
        }
    };

    if buf.len() < total_len {
        return None;
    }
    let pkt: Vec<u8> = buf.drain(..total_len).collect();
    Some((pkt_type, pkt[1..].to_vec()))
}

/// Split concatenated BLE AD structures cleanly at AD boundaries into `<= max_len` chunks.
fn split_ad_structures(ad: &[u8], max_len: usize) -> (Vec<u8>, Vec<u8>) {
    let mut first = Vec::new();
    let mut second = Vec::new();
    let mut i = 0;
    while i < ad.len() {
        let len = ad[i] as usize;
        if len == 0 || i + 1 + len > ad.len() {
            break;
        }
        let item = &ad[i..i + 1 + len];
        if first.len() + item.len() <= max_len {
            first.extend_from_slice(item);
        } else if second.len() + item.len() <= max_len {
            second.extend_from_slice(item);
        }
        i += 1 + len;
    }
    (first, second)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h4_reset_and_read_version_succeed() {
        let out = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let out_c = Arc::clone(&out);
        let ctrl = VirtualBleController::new(Arc::new(move |bytes| {
            out_c.lock().unwrap().push(bytes.to_vec());
        }));

        // Feed fragmented HCI_Reset (0x0C03) + Read_Local_Version (0x1001)
        ctrl.feed_from_guest(&[0x01, 0x03]);
        assert!(out.lock().unwrap().is_empty());
        ctrl.feed_from_guest(&[0x0C, 0x00, 0x01, 0x01, 0x10, 0x00]);

        let frames = out.lock().unwrap();
        assert_eq!(frames.len(), 2);
        // Command Complete for Reset (0x0C03, status=0)
        assert_eq!(frames[0], vec![0x04, 0x0E, 0x04, 0x01, 0x03, 0x0C, 0x00]);
        // Command Complete for Read_Local_Version (0x1001, status=0, HCI ver=0x09)
        assert_eq!(frames[1][0..7], [0x04, 0x0E, 0x0C, 0x01, 0x01, 0x10, 0x00]);
        assert_eq!(frames[1][7], 0x09);
    }

    #[test]
    fn splits_ad_structures_on_clean_boundaries() {
        let mut ad = vec![2, 0x01, 0x06]; // Flags (3 bytes)
        ad.push(21);
        ad.push(0x09);
        ad.extend_from_slice(b"MyHeartRateSensor123"); // 22 bytes (total 25 <= 31)
        ad.push(11);
        ad.push(0xFF);
        ad.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]); // 12 bytes -> spills to chunk2

        let (c1, c2) = split_ad_structures(&ad, 31);
        assert_eq!(c1.len(), 25);
        assert_eq!(c2.len(), 12);
    }

    #[test]
    fn filter_accept_list_and_cancel_emits_unknown_conn_id() {
        let out = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let out_c = Arc::clone(&out);
        let ctrl = VirtualBleController::new(Arc::new(move |bytes| {
            out_c.lock().unwrap().push(bytes.to_vec());
        }));

        // LE_Add_Device_To_Filter_Accept_List (0x2011) with the made-up address 00:55:DA:10:20:30
        let add_cmd = [
            H4_CMD, 0x11, 0x20, 0x07, 0x00, 0x30, 0x20, 0x10, 0xDA, 0x55, 0x00,
        ];
        ctrl.feed_from_guest(&add_cmd);
        assert_eq!(
            ctrl.inner.lock().unwrap().filter_accept_list,
            vec![(0x00, [0x30, 0x20, 0x10, 0xDA, 0x55, 0x00])]
        );

        // Cancel when NOT pending -> Command Disallowed (0x0C)
        out.lock().unwrap().clear();
        ctrl.feed_from_guest(&[H4_CMD, 0x0E, 0x20, 0x00]);
        {
            let frames = out.lock().unwrap();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0], vec![H4_EVT, EVT_COMMAND_COMPLETE, 0x04, 0x01, 0x0E, 0x20, 0x0C]);
        }

        // Remove & clear filter accept list, then arm LE_Create_Connection (filter_policy=1) with empty list
        ctrl.feed_from_guest(&[H4_CMD, 0x10, 0x20, 0x00]);
        assert!(ctrl.inner.lock().unwrap().filter_accept_list.is_empty());

        out.lock().unwrap().clear();
        let mut create_cmd = vec![H4_CMD, 0x0D, 0x20, 25];
        create_cmd.extend_from_slice(&[
            0x60, 0x00, // scan interval
            0x30, 0x00, // scan window
            0x01, // filter_policy = 1 (Filter Accept List)
            0x00, // peer addr type (ignored)
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // peer addr (ignored)
            0x00, // own addr type
            0x18, 0x00, // conn interval min
            0x28, 0x00, // conn interval max
            0x00, 0x00, // latency
            0xC8, 0x00, // timeout
            0x00, 0x00, 0x00, 0x00,
        ]);
        ctrl.feed_from_guest(&create_cmd);
        // Cancel while pending -> Command Complete (0x00) + LE_Connection_Complete (status 0x02)
        ctrl.feed_from_guest(&[H4_CMD, 0x0E, 0x20, 0x00]);

        let frames = out.lock().unwrap();
        assert_eq!(frames.len(), 3);
        // 0: Command Status for 0x200D
        assert_eq!(frames[0], vec![H4_EVT, EVT_COMMAND_STATUS, 0x04, 0x00, 0x01, 0x0D, 0x20]);
        // 1: Command Complete for 0x200E (status 0x00)
        assert_eq!(frames[1], vec![H4_EVT, EVT_COMMAND_COMPLETE, 0x04, 0x01, 0x0E, 0x20, 0x00]);
        // 2: LE Meta Event -> LE_Connection_Complete (subevent 0x01, status 0x02 Unknown Connection ID)
        assert_eq!(frames[2][0..5], [H4_EVT, EVT_LE_META, 19, LE_SUBEVT_CONN_COMPLETE, 0x02]);
    }

    #[test]
    fn read_remote_version_info_emits_status_and_complete_event() {
        let out = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let out_c = Arc::clone(&out);
        let ctrl = VirtualBleController::new(Arc::new(move |bytes| {
            out_c.lock().unwrap().push(bytes.to_vec());
        }));

        // HCI_Read_Remote_Version_Information (0x041D) for handle 0x0040
        ctrl.feed_from_guest(&[H4_CMD, 0x1D, 0x04, 0x02, 0x40, 0x00]);
        let frames = out.lock().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], vec![H4_EVT, EVT_COMMAND_STATUS, 0x04, 0x00, 0x01, 0x1D, 0x04]);
        assert_eq!(
            frames[1],
            vec![H4_EVT, EVT_READ_REMOTE_VERSION_INFO_COMPLETE, 0x08, 0x00, 0x40, 0x00, 0x09, 0xE0, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn l2cap_signaling_and_acl_fragmentation_work() {
        let out = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let out_c = Arc::clone(&out);
        let ctrl = VirtualBleController::new(Arc::new(move |bytes| {
            out_c.lock().unwrap().push(bytes.to_vec());
        }));

        // Insert a dummy connection to test L2CAP signaling + RX reassembly
        let (tx, rx) = mpsc::channel();
        let address = PairingAddress { random: false, bytes: [0; 6] };
        let security = security::Session::start(
            "test".into(),
            smp::Responder::new(address, address),
            Arc::new(SimulatedPeripheral::new(Arc::default())),
            GuestLink { ctrl: Arc::clone(&ctrl), conn_handle: 0x0040 },
        )
        .expect("thread");
        ctrl.inner.lock().unwrap().conns.insert(
            0x0040,
            ActiveConn {
                peer_addr: [0x30, 0x20, 0x10, 0xDA, 0x55, 0x00],
                att_tx: tx,
                security,
                l2cap_rx_buf: Vec::new(),
                l2cap_expected_len: 0,
            },
        );

        // Send L2CAP Credit Based Connection Request (EATT, code 0x17, id 0x03) on CID 0x0005
        let eatt_req = [
            H4_ACL, 0x40, 0x20, 0x08, 0x00, // handle 0x0040, PB=0b10, acl_len=8
            0x04, 0x00, 0x05, 0x00, // l2cap_len=4, CID=0x0005
            0x17, 0x03, 0x00, 0x00, // code=0x17, id=3, len=0
        ];
        ctrl.feed_from_guest(&eatt_req);
        {
            let frames = out.lock().unwrap();
            assert_eq!(frames.len(), 2); // NCP + Command Reject
            assert_eq!(frames[1][0], H4_ACL);
            // L2CAP payload: code=0x01 (Command Reject), id=3, len=2, reason=0x0000
            assert_eq!(&frames[1][9..], &[0x01, 0x03, 0x02, 0x00, 0x00, 0x00]);
        }

        // Send fragmented ATT write over two ACL packets (PB=0b00 then PB=0b01)
        let frag1 = [
            H4_ACL, 0x40, 0x00, 0x06, 0x00, // handle 0x0040, PB=0b00, acl_len=6
            0x05, 0x00, 0x04, 0x00, // l2cap_len=5, CID=0x0004 (ATT)
            0x52, 0x03, // first 2 bytes of ATT payload
        ];
        let frag2 = [
            H4_ACL, 0x40, 0x10, 0x03, 0x00, // handle 0x0040, PB=0b01 (continuation), acl_len=3
            0x00, 0xAA, 0xBB, // remaining 3 bytes of ATT payload
        ];
        ctrl.feed_from_guest(&frag1);
        assert!(rx.try_recv().is_err());
        ctrl.feed_from_guest(&frag2);
        assert_eq!(rx.recv().unwrap(), vec![0x52, 0x03, 0x00, 0xAA, 0xBB]);

        // Verify TX fragmentation when payload + 4 > MAX_LE_ACL_LEN (251)
        out.lock().unwrap().clear();
        let big = vec![0x5A; 300];
        ctrl.send_acl_l2cap(0x0040, L2CAP_CID_ATT, &big);
        let frames = out.lock().unwrap();
        assert_eq!(frames.len(), 2);
        // First fragment: PB=0b10 (0x2040), acl_len = 251
        assert_eq!(&frames[0][1..5], &[0x40, 0x20, 0xFB, 0x00]);
        // Second fragment: PB=0b01 (0x1040), acl_len = 304 - 251 = 53
        assert_eq!(&frames[1][1..5], &[0x40, 0x10, 53, 0x00]);
    }

    /// Reads frames until one matches, so slower worker threads get time to answer.
    fn wait_for(rx: &mpsc::Receiver<Vec<u8>>, wanted: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let frame = rx.recv_timeout(left).expect("expected frame never came");
            if wanted(&frame) {
                return frame;
            }
        }
    }

    fn command(opcode: u16, params: &[u8]) -> Vec<u8> {
        let mut out = vec![H4_CMD];
        out.extend_from_slice(&opcode.to_le_bytes());
        out.push(params.len() as u8);
        out.extend_from_slice(params);
        out
    }

    fn acl(handle: u16, cid: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![H4_ACL];
        out.extend_from_slice(&handle.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u16 + 4).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(&cid.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Payload of the next message on one L2CAP channel.
    fn next_on(rx: &mpsc::Receiver<Vec<u8>>, cid: u16) -> Vec<u8> {
        wait_for(rx, |f| f[0] == H4_ACL && f[7..9] == cid.to_le_bytes())[9..].to_vec()
    }

    fn connect_test_device(ctrl: &Arc<VirtualBleController>, rx: &mpsc::Receiver<Vec<u8>>) -> u16 {
        let mut params = vec![0u8; 25];
        params[5] = simulated::ADDRESS_TYPE;
        params[6..12].copy_from_slice(&simulated::ADDRESS);
        params[12] = 1; // Android uses its random address
        ctrl.feed_from_guest(&command(0x200D, &params));
        let event = wait_for(rx, |f| f[1] == EVT_LE_META && f[3] == LE_SUBEVT_CONN_COMPLETE);
        assert_eq!(event[4], 0);
        u16::from_le_bytes([event[5], event[6]])
    }

    #[test]
    fn simulated_sensor_pairs_and_then_gives_protected_data() {
        const ANDROID: [u8; 6] = [1, 2, 3, 4, 5, 0x46];
        const REQUEST: [u8; 7] = [0x01, 0x04, 0x00, 0x01, 0x10, 0x00, 0x01];
        let (tx, rx) = mpsc::channel();
        let ctrl = VirtualBleController::with_test_device(
            Arc::new(move |bytes| {
                let _ = tx.send(bytes.to_vec());
            }),
            true,
        );
        ctrl.feed_from_guest(&command(0x2005, &ANDROID));
        let handle = connect_test_device(&ctrl, &rx);
        let read_battery = acl(handle, L2CAP_CID_ATT, &[0x0A, 0x0A, 0x00]);
        ctrl.feed_from_guest(&read_battery);
        assert_eq!(next_on(&rx, L2CAP_CID_ATT), [0x01, 0x0A, 0x0A, 0x00, 0x05]);

        let smp = |pdu: &[u8]| {
            ctrl.feed_from_guest(&acl(handle, L2CAP_CID_SMP, pdu));
            next_on(&rx, L2CAP_CID_SMP)
        };
        let response: [u8; 7] = smp(&REQUEST).try_into().expect("pairing response");
        let ours = [7u8; 16];
        let confirm = crypto::confirm_value(
            &[0; 16],
            &ours,
            &REQUEST,
            &response,
            PairingAddress { random: true, bytes: ANDROID },
            PairingAddress { random: true, bytes: simulated::ADDRESS },
        )
        .expect("crypto");
        assert_eq!(smp(&[&[0x03], &confirm[..]].concat())[0], 0x03);
        let random = smp(&[&[0x04], &ours[..]].concat());
        assert_eq!(random[0], 0x04, "confirm value was refused");
        let theirs = random[1..].try_into().expect("16 bytes");
        let key = crypto::short_term_key(&[0; 16], &theirs, &ours).expect("crypto");

        let mut params = handle.to_le_bytes().to_vec();
        params.extend_from_slice(&[0; 10]);
        params.extend_from_slice(&key);
        ctrl.feed_from_guest(&command(0x2019, &params));
        let event = wait_for(&rx, |f| f[0] == H4_EVT && f[1] == EVT_ENCRYPTION_CHANGE);
        assert_eq!((event[3], event[6]), (0, 1));
        assert_eq!(next_on(&rx, L2CAP_CID_SMP)[0], 0x06);
        assert_eq!(next_on(&rx, L2CAP_CID_SMP)[0], 0x07);

        ctrl.feed_from_guest(&read_battery);
        assert_eq!(next_on(&rx, L2CAP_CID_ATT), [0x0B, 87]);
    }

    #[test]
    fn encryption_on_an_unknown_connection_is_refused() {
        let (tx, rx) = mpsc::channel();
        let ctrl = VirtualBleController::new(Arc::new(move |bytes| {
            let _ = tx.send(bytes.to_vec());
        }));
        ctrl.feed_from_guest(&command(0x2019, &[0; 28]));
        assert_eq!(
            rx.recv().expect("answer"),
            [H4_EVT, EVT_COMMAND_STATUS, 4, 0x02, 1, 0x19, 0x20]
        );
    }
}
