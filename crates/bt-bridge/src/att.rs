use crate::winrt_ble::{BtUuid, DiscoveredService, GattBackend};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;

// ATT Opcodes (Bluetooth Core Spec Vol 3, Part F)
const ATT_ERROR_RSP: u8 = 0x01;
const ATT_EXCHANGE_MTU_REQ: u8 = 0x02;
const ATT_EXCHANGE_MTU_RSP: u8 = 0x03;
const ATT_FIND_INFORMATION_REQ: u8 = 0x04;
const ATT_FIND_INFORMATION_RSP: u8 = 0x05;
const ATT_FIND_BY_TYPE_VALUE_REQ: u8 = 0x06;
const ATT_FIND_BY_TYPE_VALUE_RSP: u8 = 0x07;
const ATT_READ_BY_TYPE_REQ: u8 = 0x08;
const ATT_READ_BY_TYPE_RSP: u8 = 0x09;
const ATT_READ_REQ: u8 = 0x0A;
const ATT_READ_RSP: u8 = 0x0B;
const ATT_READ_BLOB_REQ: u8 = 0x0C;
const ATT_READ_BLOB_RSP: u8 = 0x0D;
const ATT_READ_BY_GROUP_TYPE_REQ: u8 = 0x10;
const ATT_READ_BY_GROUP_TYPE_RSP: u8 = 0x11;
const ATT_WRITE_REQ: u8 = 0x12;
const ATT_WRITE_RSP: u8 = 0x13;
const ATT_PREPARE_WRITE_REQ: u8 = 0x16;
const ATT_PREPARE_WRITE_RSP: u8 = 0x17;
const ATT_EXECUTE_WRITE_REQ: u8 = 0x18;
const ATT_EXECUTE_WRITE_RSP: u8 = 0x19;
const ATT_HANDLE_VALUE_NTF: u8 = 0x1B;
const ATT_HANDLE_VALUE_IND: u8 = 0x1D;
const ATT_HANDLE_VALUE_CFM: u8 = 0x1E;
const ATT_WRITE_CMD: u8 = 0x52;

// Standard GATT Attribute UUIDs
const UUID_PRIMARY_SERVICE: u16 = 0x2800;
const UUID_CHARACTERISTIC: u16 = 0x2803;
const UUID_CCCD: u16 = 0x2902;

// ATT Error Codes
const ERR_INVALID_HANDLE: u8 = 0x01;
const ERR_REQUEST_NOT_SUPPORTED: u8 = 0x06;
const ERR_INVALID_OFFSET: u8 = 0x07;
const ERR_ATTRIBUTE_NOT_FOUND: u8 = 0x0A;

#[derive(Debug, Clone)]
enum AttrKind {
    PrimaryService {
        end_group_handle: u16,
        service_uuid: BtUuid,
    },
    CharDecl {
        properties: u8,
        value_handle: u16,
        char_uuid: BtUuid,
    },
    CharValue {
        winrt_index: usize,
    },
    Cccd {
        winrt_index: usize,
        value_handle: u16,
        current: u16,
    },
}

#[derive(Debug, Clone)]
struct Attribute {
    handle: u16,
    uuid: BtUuid,
    kind: AttrKind,
}

/// Pure-Rust ATT server exposing a real Windows WinRT GATT connection over L2CAP CID `0x0004`.
pub struct AttServer {
    mtu: Arc<AtomicU16>,
    server_mtu: u16,
    attrs: Vec<Attribute>,
    backend: Arc<dyn GattBackend>,
    prepared_writes: Vec<(u16, usize, Vec<u8>)>,
}

impl AttServer {
    pub fn new(services: &[DiscoveredService], backend: Arc<dyn GattBackend>) -> Self {
        Self::with_server_mtu(services, backend, 247)
    }

    pub fn with_server_mtu(
        services: &[DiscoveredService],
        backend: Arc<dyn GattBackend>,
        server_mtu: u16,
    ) -> Self {
        let mut attrs = Vec::new();
        let mut next_handle: u16 = 1;

        for svc in services {
            let svc_handle = next_handle;
            next_handle = next_handle.saturating_add(1);
            let svc_idx = attrs.len();
            attrs.push(Attribute {
                handle: svc_handle,
                uuid: BtUuid::Uuid16(UUID_PRIMARY_SERVICE),
                kind: AttrKind::PrimaryService {
                    end_group_handle: svc_handle,
                    service_uuid: svc.uuid.clone(),
                },
            });

            for ch in &svc.characteristics {
                let decl_handle = next_handle;
                let val_handle = next_handle.saturating_add(1);
                next_handle = next_handle.saturating_add(2);

                attrs.push(Attribute {
                    handle: decl_handle,
                    uuid: BtUuid::Uuid16(UUID_CHARACTERISTIC),
                    kind: AttrKind::CharDecl {
                        properties: ch.properties,
                        value_handle: val_handle,
                        char_uuid: ch.uuid.clone(),
                    },
                });
                attrs.push(Attribute {
                    handle: val_handle,
                    uuid: ch.uuid.clone(),
                    kind: AttrKind::CharValue {
                        winrt_index: ch.winrt_index,
                    },
                });

                // Add CCCD (0x2902) if characteristic supports Notify (0x10) or Indicate (0x20)
                if (ch.properties & 0x30) != 0 {
                    let cccd_handle = next_handle;
                    next_handle = next_handle.saturating_add(1);
                    attrs.push(Attribute {
                        handle: cccd_handle,
                        uuid: BtUuid::Uuid16(UUID_CCCD),
                        kind: AttrKind::Cccd {
                            winrt_index: ch.winrt_index,
                            value_handle: val_handle,
                            current: 0,
                        },
                    });
                }
            }

            let end_handle = next_handle.saturating_sub(1).max(svc_handle);
            if let AttrKind::PrimaryService {
                ref mut end_group_handle,
                ..
            } = attrs[svc_idx].kind
            {
                *end_group_handle = end_handle;
            }
        }

        Self {
            mtu: Arc::new(AtomicU16::new(23)),
            server_mtu: server_mtu.clamp(23, 517),
            attrs,
            backend,
            prepared_writes: Vec::new(),
        }
    }

    pub fn build_notification(value_handle: u16, value: &[u8], max_mtu: u16) -> Vec<u8> {
        let max_val = (max_mtu as usize).saturating_sub(3);
        let take = value.len().min(max_val);
        let mut pdu = Vec::with_capacity(3 + take);
        pdu.push(ATT_HANDLE_VALUE_NTF);
        pdu.extend_from_slice(&value_handle.to_le_bytes());
        pdu.extend_from_slice(&value[..take]);
        pdu
    }

    pub fn build_indication(value_handle: u16, value: &[u8], max_mtu: u16) -> Vec<u8> {
        let max_val = (max_mtu as usize).saturating_sub(3);
        let take = value.len().min(max_val);
        let mut pdu = Vec::with_capacity(3 + take);
        pdu.push(ATT_HANDLE_VALUE_IND);
        pdu.extend_from_slice(&value_handle.to_le_bytes());
        pdu.extend_from_slice(&value[..take]);
        pdu
    }

    pub fn mtu(&self) -> u16 {
        self.mtu.load(Ordering::Relaxed)
    }

    pub fn mtu_handle(&self) -> Arc<AtomicU16> {
        Arc::clone(&self.mtu)
    }

    fn error_rsp(req_opcode: u8, handle: u16, code: u8) -> Vec<u8> {
        vec![
            ATT_ERROR_RSP,
            req_opcode,
            (handle & 0xFF) as u8,
            (handle >> 8) as u8,
            code,
        ]
    }

    fn read_attr_value(&self, attr: &Attribute) -> Result<Vec<u8>, u8> {
        match &attr.kind {
            AttrKind::PrimaryService { service_uuid, .. } => Ok(service_uuid.to_att_bytes()),
            AttrKind::CharDecl {
                properties,
                value_handle,
                char_uuid,
            } => {
                let mut v = Vec::with_capacity(3 + 16);
                v.push(*properties);
                v.extend_from_slice(&value_handle.to_le_bytes());
                v.extend_from_slice(&char_uuid.to_att_bytes());
                Ok(v)
            }
            AttrKind::CharValue { winrt_index } => self.backend.read_char(*winrt_index),
            AttrKind::Cccd { current, .. } => Ok(current.to_le_bytes().to_vec()),
        }
    }

    /// Process a single ATT PDU from Android and return an optional response PDU.
    ///
    /// `on_notify(value_handle, data, is_indication)` is invoked asynchronously from WinRT
    /// whenever the peripheral sends a GATT Notification or Indication.
    pub fn handle_pdu(
        &mut self,
        pdu: &[u8],
        on_notify: Arc<dyn Fn(u16, Vec<u8>, bool) + Send + Sync>,
    ) -> Option<Vec<u8>> {
        let &opcode = pdu.first()?;
        let cur_mtu = self.mtu() as usize;
        match opcode {
            ATT_EXCHANGE_MTU_REQ if pdu.len() >= 3 => {
                let client_mtu = u16::from_le_bytes([pdu[1], pdu[2]]);
                let negotiated = client_mtu.min(self.server_mtu).max(23);
                self.mtu.store(negotiated, Ordering::Relaxed);
                log::debug!(
                    "att: Exchange MTU client={} server={} -> negotiated={}",
                    client_mtu,
                    self.server_mtu,
                    negotiated
                );
                Some(vec![
                    ATT_EXCHANGE_MTU_RSP,
                    (self.server_mtu & 0xFF) as u8,
                    (self.server_mtu >> 8) as u8,
                ])
            }

            ATT_READ_BY_GROUP_TYPE_REQ if pdu.len() >= 7 => {
                let start = u16::from_le_bytes([pdu[1], pdu[2]]);
                let end = u16::from_le_bytes([pdu[3], pdu[4]]);
                let Some(group_uuid) = BtUuid::from_att_bytes(&pdu[5..]) else {
                    return Some(Self::error_rsp(opcode, start, ERR_ATTRIBUTE_NOT_FOUND));
                };
                if group_uuid != BtUuid::Uuid16(UUID_PRIMARY_SERVICE) {
                    return Some(Self::error_rsp(opcode, start, ERR_ATTRIBUTE_NOT_FOUND));
                }

                let mut resp = vec![ATT_READ_BY_GROUP_TYPE_RSP, 0];
                let mut item_len: Option<usize> = None;
                for attr in &self.attrs {
                    if attr.handle < start || attr.handle > end {
                        continue;
                    }
                    if let AttrKind::PrimaryService {
                        end_group_handle,
                        service_uuid,
                    } = &attr.kind
                    {
                        let ubytes = service_uuid.to_att_bytes();
                        let entry_len = 4 + ubytes.len();
                        if let Some(expected) = item_len {
                            if entry_len != expected {
                                break;
                            }
                        } else {
                            item_len = Some(entry_len);
                            resp[1] = entry_len as u8;
                        }
                        if resp.len() + entry_len > cur_mtu {
                            break;
                        }
                        resp.extend_from_slice(&attr.handle.to_le_bytes());
                        resp.extend_from_slice(&end_group_handle.to_le_bytes());
                        resp.extend_from_slice(&ubytes);
                    }
                }
                if resp.len() == 2 {
                    Some(Self::error_rsp(opcode, start, ERR_ATTRIBUTE_NOT_FOUND))
                } else {
                    Some(resp)
                }
            }

            ATT_FIND_BY_TYPE_VALUE_REQ if pdu.len() >= 7 => {
                let start = u16::from_le_bytes([pdu[1], pdu[2]]);
                let end = u16::from_le_bytes([pdu[3], pdu[4]]);
                let attr_type = u16::from_le_bytes([pdu[5], pdu[6]]);
                let target_val = &pdu[7..];
                if attr_type != UUID_PRIMARY_SERVICE {
                    return Some(Self::error_rsp(opcode, start, ERR_ATTRIBUTE_NOT_FOUND));
                }
                let mut resp = vec![ATT_FIND_BY_TYPE_VALUE_RSP];
                for attr in &self.attrs {
                    if attr.handle < start || attr.handle > end {
                        continue;
                    }
                    if let AttrKind::PrimaryService {
                        end_group_handle,
                        service_uuid,
                    } = &attr.kind
                    {
                        if service_uuid.to_att_bytes().as_slice() == target_val {
                            if resp.len() + 4 > cur_mtu {
                                break;
                            }
                            resp.extend_from_slice(&attr.handle.to_le_bytes());
                            resp.extend_from_slice(&end_group_handle.to_le_bytes());
                        }
                    }
                }
                if resp.len() == 1 {
                    Some(Self::error_rsp(opcode, start, ERR_ATTRIBUTE_NOT_FOUND))
                } else {
                    Some(resp)
                }
            }

            ATT_READ_BY_TYPE_REQ if pdu.len() >= 7 => {
                let start = u16::from_le_bytes([pdu[1], pdu[2]]);
                let end = u16::from_le_bytes([pdu[3], pdu[4]]);
                let Some(req_uuid) = BtUuid::from_att_bytes(&pdu[5..]) else {
                    return Some(Self::error_rsp(opcode, start, ERR_ATTRIBUTE_NOT_FOUND));
                };

                let mut resp = vec![ATT_READ_BY_TYPE_RSP, 0];
                let mut item_len: Option<usize> = None;
                for attr in &self.attrs {
                    if attr.handle < start || attr.handle > end || attr.uuid != req_uuid {
                        continue;
                    }
                    let val = match self.read_attr_value(attr) {
                        Ok(v) => v,
                        Err(code) => {
                            if resp.len() == 2 {
                                return Some(Self::error_rsp(opcode, attr.handle, code));
                            }
                            break;
                        }
                    };
                    // Length field in ATT_READ_BY_TYPE_RSP is 1 byte (max 255 -> max value 253)
                    let max_val = cur_mtu.saturating_sub(4).min(253);
                    let take = val.len().min(max_val);
                    let entry_len = 2 + take;
                    if let Some(expected) = item_len {
                        if entry_len != expected {
                            break;
                        }
                    } else {
                        item_len = Some(entry_len);
                        resp[1] = entry_len as u8;
                    }
                    if resp.len() + entry_len > cur_mtu {
                        break;
                    }
                    resp.extend_from_slice(&attr.handle.to_le_bytes());
                    resp.extend_from_slice(&val[..take]);
                }
                if resp.len() == 2 {
                    Some(Self::error_rsp(opcode, start, ERR_ATTRIBUTE_NOT_FOUND))
                } else {
                    Some(resp)
                }
            }

            ATT_FIND_INFORMATION_REQ if pdu.len() >= 5 => {
                let start = u16::from_le_bytes([pdu[1], pdu[2]]);
                let end = u16::from_le_bytes([pdu[3], pdu[4]]);
                let mut resp = vec![ATT_FIND_INFORMATION_RSP, 0];
                let mut fmt: Option<u8> = None;
                for attr in &self.attrs {
                    if attr.handle < start || attr.handle > end {
                        continue;
                    }
                    let (this_fmt, ubytes) = match &attr.uuid {
                        BtUuid::Uuid16(u) => (0x01u8, u.to_le_bytes().to_vec()),
                        BtUuid::Uuid128(b) => (0x02u8, b.to_vec()),
                    };
                    if let Some(expected) = fmt {
                        if this_fmt != expected {
                            break;
                        }
                    } else {
                        fmt = Some(this_fmt);
                        resp[1] = this_fmt;
                    }
                    if resp.len() + 2 + ubytes.len() > cur_mtu {
                        break;
                    }
                    resp.extend_from_slice(&attr.handle.to_le_bytes());
                    resp.extend_from_slice(&ubytes);
                }
                if resp.len() == 2 {
                    Some(Self::error_rsp(opcode, start, ERR_ATTRIBUTE_NOT_FOUND))
                } else {
                    Some(resp)
                }
            }

            ATT_READ_REQ if pdu.len() >= 3 => {
                let handle = u16::from_le_bytes([pdu[1], pdu[2]]);
                let Some(attr) = self.attrs.iter().find(|a| a.handle == handle) else {
                    return Some(Self::error_rsp(opcode, handle, ERR_INVALID_HANDLE));
                };
                match self.read_attr_value(attr) {
                    Ok(val) => {
                        let take = val.len().min(cur_mtu.saturating_sub(1));
                        let mut resp = Vec::with_capacity(1 + take);
                        resp.push(ATT_READ_RSP);
                        resp.extend_from_slice(&val[..take]);
                        Some(resp)
                    }
                    Err(code) => Some(Self::error_rsp(opcode, handle, code)),
                }
            }

            ATT_READ_BLOB_REQ if pdu.len() >= 5 => {
                let handle = u16::from_le_bytes([pdu[1], pdu[2]]);
                let offset = u16::from_le_bytes([pdu[3], pdu[4]]) as usize;
                let Some(attr) = self.attrs.iter().find(|a| a.handle == handle) else {
                    return Some(Self::error_rsp(opcode, handle, ERR_INVALID_HANDLE));
                };
                match self.read_attr_value(attr) {
                    Ok(val) => {
                        if offset > val.len() {
                            return Some(Self::error_rsp(opcode, handle, ERR_INVALID_OFFSET));
                        }
                        let rest = &val[offset..];
                        let take = rest.len().min(cur_mtu.saturating_sub(1));
                        let mut resp = Vec::with_capacity(1 + take);
                        resp.push(ATT_READ_BLOB_RSP);
                        resp.extend_from_slice(&rest[..take]);
                        Some(resp)
                    }
                    Err(code) => Some(Self::error_rsp(opcode, handle, code)),
                }
            }

            ATT_WRITE_REQ | ATT_WRITE_CMD if pdu.len() >= 3 => {
                let handle = u16::from_le_bytes([pdu[1], pdu[2]]);
                let data = &pdu[3..];
                let with_resp = opcode == ATT_WRITE_REQ;
                let Some(attr) = self.attrs.iter_mut().find(|a| a.handle == handle) else {
                    return with_resp
                        .then(|| Self::error_rsp(opcode, handle, ERR_INVALID_HANDLE));
                };
                let res = match &mut attr.kind {
                    AttrKind::CharValue { winrt_index } => {
                        self.backend.write_char(*winrt_index, data, with_resp)
                    }
                    AttrKind::Cccd {
                        winrt_index,
                        value_handle,
                        current,
                    } => {
                        let cccd = if data.len() >= 2 {
                            u16::from_le_bytes([data[0], data[1]])
                        } else {
                            0
                        };
                        let is_ind = (cccd & 0x0002) != 0 && (cccd & 0x0001) == 0;
                        let cb = Arc::clone(&on_notify);
                        let wrapped: Arc<dyn Fn(u16, Vec<u8>) + Send + Sync> =
                            Arc::new(move |vh, bytes| cb(vh, bytes, is_ind));
                        let r = self
                            .backend
                            .set_cccd(*winrt_index, *value_handle, cccd, wrapped);
                        if r.is_ok() {
                            *current = cccd;
                        }
                        r
                    }
                    _ => Err(0x03), // Write Not Permitted
                };
                if with_resp {
                    match res {
                        Ok(()) => Some(vec![ATT_WRITE_RSP]),
                        Err(code) => Some(Self::error_rsp(opcode, handle, code)),
                    }
                } else {
                    None
                }
            }

            ATT_PREPARE_WRITE_REQ if pdu.len() >= 5 => {
                let handle = u16::from_le_bytes([pdu[1], pdu[2]]);
                let offset = u16::from_le_bytes([pdu[3], pdu[4]]) as usize;
                let data = pdu[5..].to_vec();
                self.prepared_writes.push((handle, offset, data));
                let mut resp = Vec::with_capacity(pdu.len());
                resp.push(ATT_PREPARE_WRITE_RSP);
                resp.extend_from_slice(&pdu[1..]);
                Some(resp)
            }

            ATT_EXECUTE_WRITE_REQ if pdu.len() >= 2 => {
                let flags = pdu[1];
                let queued = std::mem::take(&mut self.prepared_writes);
                if flags == 0x01 && !queued.is_empty() {
                    let handle = queued[0].0;
                    let mut assembled = Vec::new();
                    for (h, off, chunk) in queued {
                        if h != handle {
                            continue;
                        }
                        if assembled.len() < off + chunk.len() {
                            assembled.resize(off + chunk.len(), 0);
                        }
                        assembled[off..off + chunk.len()].copy_from_slice(&chunk);
                    }
                    if let Some(AttrKind::CharValue { winrt_index }) = self
                        .attrs
                        .iter()
                        .find(|a| a.handle == handle)
                        .map(|a| &a.kind)
                    {
                        if let Err(code) = self.backend.write_char(*winrt_index, &assembled, true) {
                            return Some(Self::error_rsp(opcode, handle, code));
                        }
                    }
                }
                Some(vec![ATT_EXECUTE_WRITE_RSP])
            }

            ATT_HANDLE_VALUE_CFM => None,

            _ => Some(Self::error_rsp(opcode, 0, ERR_REQUEST_NOT_SUPPORTED)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::winrt_ble::DiscoveredCharacteristic;
    use std::sync::Mutex;

    struct MockGatt {
        value: Mutex<Vec<u8>>,
        last_cccd: Mutex<u16>,
    }

    impl GattBackend for MockGatt {
        fn read_char(&self, _idx: usize) -> Result<Vec<u8>, u8> {
            Ok(self.value.lock().unwrap().clone())
        }
        fn write_char(&self, _idx: usize, data: &[u8], _wr: bool) -> Result<(), u8> {
            *self.value.lock().unwrap() = data.to_vec();
            Ok(())
        }
        fn set_cccd(
            &self,
            _idx: usize,
            _vh: u16,
            cccd: u16,
            _cb: Arc<dyn Fn(u16, Vec<u8>) + Send + Sync>,
        ) -> Result<(), u8> {
            *self.last_cccd.lock().unwrap() = cccd;
            Ok(())
        }
    }

    #[test]
    fn att_discovers_services_reads_writes_and_subscribes() {
        let backend = Arc::new(MockGatt {
            value: Mutex::new(vec![0x42, 0x99]),
            last_cccd: Mutex::new(0),
        });
        let services = vec![DiscoveredService {
            uuid: BtUuid::Uuid16(0x180D), // Heart Rate Service
            characteristics: vec![DiscoveredCharacteristic {
                uuid: BtUuid::Uuid16(0x2A37), // Heart Rate Measurement
                properties: 0x1A,             // Read | Write | Notify
                winrt_index: 0,
            }],
        }];
        let mut att = AttServer::new(&services, Arc::clone(&backend) as Arc<dyn GattBackend>);
        let noop: Arc<dyn Fn(u16, Vec<u8>, bool) + Send + Sync> = Arc::new(|_, _, _| {});

        // Exchange MTU
        let rsp = att.handle_pdu(&[0x02, 0xF7, 0x00], Arc::clone(&noop)).unwrap();
        assert_eq!(rsp, vec![0x03, 0xF7, 0x00]);
        assert_eq!(att.mtu(), 247);

        // Discover primary services (0x2800)
        let rsp = att
            .handle_pdu(&[0x10, 0x01, 0x00, 0xFF, 0xFF, 0x00, 0x28], Arc::clone(&noop))
            .unwrap();
        assert_eq!(rsp, vec![0x11, 0x06, 0x01, 0x00, 0x04, 0x00, 0x0D, 0x18]);

        // Find By Type Value (0x06) for Heart Rate Service 0x180D
        let rsp = att
            .handle_pdu(
                &[0x06, 0x01, 0x00, 0xFF, 0xFF, 0x00, 0x28, 0x0D, 0x18],
                Arc::clone(&noop),
            )
            .unwrap();
        assert_eq!(rsp, vec![0x07, 0x01, 0x00, 0x04, 0x00]);

        // Read characteristic value at handle 0x0003
        let rsp = att.handle_pdu(&[0x0A, 0x03, 0x00], Arc::clone(&noop)).unwrap();
        assert_eq!(rsp, vec![0x0B, 0x42, 0x99]);

        // Enable notifications on CCCD handle 0x0004
        let rsp = att
            .handle_pdu(&[0x12, 0x04, 0x00, 0x01, 0x00], Arc::clone(&noop))
            .unwrap();
        assert_eq!(rsp, vec![0x13]);
        assert_eq!(*backend.last_cccd.lock().unwrap(), 1);

        // Indication confirmation returns None (never error)
        assert!(att.handle_pdu(&[0x1E], Arc::clone(&noop)).is_none());
    }
}
