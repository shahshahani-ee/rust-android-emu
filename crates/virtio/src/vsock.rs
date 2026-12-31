use crate::pci::VirtioDevice;
use crate::queue::{VirtQueue, VirtioMem};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

const VIRTIO_ID_VSOCK: u16 = 19;
const VSOCK_HOST_CID: u64 = 2;
const VSOCK_GUEST_CID: u64 = 3;

const VSOCK_HDR_SIZE: usize = 44;
const VSOCK_TYPE_STREAM: u16 = 1;

const VSOCK_OP_REQUEST: u16 = 1;
const VSOCK_OP_RESPONSE: u16 = 2;
const VSOCK_OP_RST: u16 = 3;
const VSOCK_OP_SHUTDOWN: u16 = 4;
const VSOCK_OP_RW: u16 = 5;
const VSOCK_OP_CREDIT_UPDATE: u16 = 6;
const VSOCK_OP_CREDIT_REQUEST: u16 = 7;

const VSOCK_SHUTDOWN_RCV: u32 = 1 << 0;
const VSOCK_SHUTDOWN_SEND: u32 = 1 << 1;

/// Android Ranchu `qemu_pipe_guest.cpp` vsock data port (`VsockPort::Data = 5000`).
const QEMU_PIPE_VSOCK_DATA_PORT: u32 = 5000;
const HOST_BUF_ALLOC: u32 = 256 * 1024;

#[derive(Clone, Copy, Debug)]
struct VsockHdr {
    src_cid: u64,
    dst_cid: u64,
    src_port: u32,
    dst_port: u32,
    len: u32,
    type_: u16,
    op: u16,
    flags: u32,
    buf_alloc: u32,
    fwd_cnt: u32,
}

impl VsockHdr {
    fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < VSOCK_HDR_SIZE {
            return None;
        }
        Some(Self {
            src_cid: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            dst_cid: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            src_port: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            dst_port: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
            len: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            type_: u16::from_le_bytes(buf[28..30].try_into().unwrap()),
            op: u16::from_le_bytes(buf[30..32].try_into().unwrap()),
            flags: u32::from_le_bytes(buf[32..36].try_into().unwrap()),
            buf_alloc: u32::from_le_bytes(buf[36..40].try_into().unwrap()),
            fwd_cnt: u32::from_le_bytes(buf[40..44].try_into().unwrap()),
        })
    }

    fn encode(&self) -> [u8; VSOCK_HDR_SIZE] {
        let mut b = [0u8; VSOCK_HDR_SIZE];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        b[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..30].copy_from_slice(&self.type_.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        b[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        b
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ConnKey {
    guest_port: u32,
    host_port: u32,
}

/// Eight hex digits of length, then `ok:` and one camera per line.
const NO_CAMERAS: &[u8] = b"00000005ok:\n\0";

enum PipeService {
    Connecting(Vec<u8>),
    BootProperties { rx_buf: Vec<u8> },
    Sensors { rx_buf: Vec<u8> },
    MiscPipe,
    Camera,
    /// Open idle pipe (e.g. `clipboard`) that stays connected silently without EOF-spinning guests.
    IdleSink,
}

struct VsockConn {
    service: PipeService,
    rx_fwd_cnt: u32,
    pending_close: bool,
}

struct RxPacket {
    hdr: VsockHdr,
    payload: Vec<u8>,
}

struct State {
    conns: HashMap<ConnKey, VsockConn>,
    rx_queue: VecDeque<RxPacket>,
}

/// VirtIO-VSOCK device (`VIRTIO_ID_VSOCK = 19`, guest CID = 3) serving Android 14+
/// Ranchu `qemu_pipe` services over `AF_VSOCK` port `5000`:
/// - `qemud:boot-properties` (`ro.sf.lcd_density`, `vendor.qemu.vport.bluetooth`, etc.)
/// - `qemud:sensors` (`list-sensors` -> `"0"` so `vendor.sensors-hal-multihal` registers cleanly)
/// - `QemuMiscPipe` (`bootcomplete` handshake)
///
/// Port `5001` (`VsockPort::Ping`) is intentionally rejected with `VSOCK_OP_RST`, as expected
/// by Android's `qemu_pipe_guest.cpp`.
pub struct VirtioVsock {
    boot_properties: Vec<String>,
    state: Mutex<State>,
    queue_sizes: [u16; 3],
}

impl VirtioVsock {
    pub fn new(boot_properties: Vec<String>) -> Self {
        Self {
            boot_properties,
            state: Mutex::new(State {
                conns: HashMap::new(),
                rx_queue: VecDeque::new(),
            }),
            queue_sizes: [128, 128, 16],
        }
    }

    fn push_qemud_frame(out: &mut Vec<u8>, payload: &[u8]) {
        let hdr = format!("{:04x}", payload.len());
        out.extend_from_slice(hdr.as_bytes());
        out.extend_from_slice(payload);
    }

    fn reply_hdr(key: &ConnKey, op: u16, flags: u32, len: u32, fwd_cnt: u32) -> VsockHdr {
        VsockHdr {
            src_cid: VSOCK_HOST_CID,
            dst_cid: VSOCK_GUEST_CID,
            src_port: key.host_port,
            dst_port: key.guest_port,
            len,
            type_: VSOCK_TYPE_STREAM,
            op,
            flags,
            buf_alloc: HOST_BUF_ALLOC,
            fwd_cnt,
        }
    }

    fn enqueue_payload_chunks(
        rx_queue: &mut VecDeque<RxPacket>,
        key: &ConnKey,
        data: &[u8],
        fwd_cnt: u32,
    ) {
        const MAX_CHUNK: usize = 3584; // fits safely inside Linux's 4096-byte RX buffers + 44B hdr
        for chunk in data.chunks(MAX_CHUNK) {
            rx_queue.push_back(RxPacket {
                hdr: Self::reply_hdr(key, VSOCK_OP_RW, 0, chunk.len() as u32, fwd_cnt),
                payload: chunk.to_vec(),
            });
        }
    }

    fn handle_service_data(
        boot_properties: &[String],
        conn: &mut VsockConn,
        data: &[u8],
        reply_out: &mut Vec<u8>,
    ) -> Result<(), ()> {
        match &mut conn.service {
            PipeService::Connecting(acc) => {
                acc.extend_from_slice(data);
                if let Some(nul_pos) = acc.iter().position(|&b| b == 0) {
                    let raw = String::from_utf8_lossy(&acc[..nul_pos]).to_string();
                    let svc = raw.strip_prefix("pipe:").unwrap_or(&raw);
                    let trailing = acc[nul_pos + 1..].to_vec();
                    match svc {
                        "qemud:boot-properties" => {
                            log::info!("virtio-vsock: connected 'qemud:boot-properties'");
                            conn.service = PipeService::BootProperties { rx_buf: Vec::new() };
                        }
                        "qemud:sensors" => {
                            log::info!("virtio-vsock: connected 'qemud:sensors'");
                            conn.service = PipeService::Sensors { rx_buf: Vec::new() };
                        }
                        "QemuMiscPipe" => {
                            log::info!("virtio-vsock: connected 'QemuMiscPipe'");
                            conn.service = PipeService::MiscPipe;
                        }
                        // Like the fingerprint service below, it never stops asking when refused.
                        "qemud:camera" => {
                            log::info!("virtio-vsock: connected 'qemud:camera'");
                            conn.service = PipeService::Camera;
                        }
                        // The fingerprint service retries without a pause when refused, which
                        // would keep one CPU core busy for good.
                        "clipboard" | "qemud:clipboard" | "fingerprintlisten"
                        | "qemud:fingerprintlisten" => {
                            log::debug!("virtio-vsock: connected '{svc}' (idle sink)");
                            conn.service = PipeService::IdleSink;
                        }
                        other => {
                            log::debug!("virtio-vsock: rejecting unsupported pipe service '{other}'");
                            return Err(());
                        }
                    }
                    if !trailing.is_empty() {
                        return Self::handle_service_data(
                            boot_properties,
                            conn,
                            &trailing,
                            reply_out,
                        );
                    }
                }
                Ok(())
            }
            PipeService::BootProperties { rx_buf } => {
                rx_buf.extend_from_slice(data);
                let text = String::from_utf8_lossy(rx_buf);
                if text.contains("list") {
                    rx_buf.clear();
                    for prop in boot_properties {
                        Self::push_qemud_frame(reply_out, prop.as_bytes());
                    }
                    Self::push_qemud_frame(reply_out, b"");
                    conn.pending_close = true;
                }
                Ok(())
            }
            PipeService::Sensors { rx_buf } => {
                rx_buf.extend_from_slice(data);
                while rx_buf.len() >= 4 {
                    let Ok(hdr) = std::str::from_utf8(&rx_buf[..4]) else {
                        rx_buf.clear();
                        break;
                    };
                    let Ok(len) = usize::from_str_radix(hdr, 16) else {
                        rx_buf.clear();
                        break;
                    };
                    if rx_buf.len() < 4 + len {
                        break;
                    }
                    let payload = rx_buf[4..4 + len].to_vec();
                    rx_buf.drain(..4 + len);
                    if payload.as_slice() == b"list-sensors" {
                        Self::push_qemud_frame(reply_out, b"0");
                    }
                }
                Ok(())
            }
            PipeService::MiscPipe => {
                // Acknowledge any misc pipe message (e.g., `bootcomplete` -> `ok`)
                if !data.is_empty() {
                    reply_out.extend_from_slice(b"ok\0");
                }
                Ok(())
            }
            PipeService::Camera => {
                // Every query ends in NUL. The answer to "list" is an empty list; nothing else
                // is ever asked without a camera.
                for _ in data.iter().filter(|b| **b == 0) {
                    reply_out.extend_from_slice(NO_CAMERAS);
                }
                Ok(())
            }
            PipeService::IdleSink => Ok(()),
        }
    }

    fn handle_tx_packet(&self, st: &mut State, raw: &[u8]) {
        let Some(hdr) = VsockHdr::decode(raw) else {
            return;
        };
        let key = ConnKey {
            guest_port: hdr.src_port,
            host_port: hdr.dst_port,
        };
        let payload_len = (hdr.len as usize).min(raw.len().saturating_sub(VSOCK_HDR_SIZE));
        let payload = &raw[VSOCK_HDR_SIZE..VSOCK_HDR_SIZE + payload_len];

        match hdr.op {
            VSOCK_OP_REQUEST => {
                if hdr.dst_cid == VSOCK_HOST_CID
                    && hdr.type_ == VSOCK_TYPE_STREAM
                    && hdr.dst_port == QEMU_PIPE_VSOCK_DATA_PORT
                {
                    st.conns.insert(
                        key.clone(),
                        VsockConn {
                            service: PipeService::Connecting(Vec::new()),
                            rx_fwd_cnt: 0,
                            pending_close: false,
                        },
                    );
                    st.rx_queue.push_back(RxPacket {
                        hdr: Self::reply_hdr(&key, VSOCK_OP_RESPONSE, 0, 0, 0),
                        payload: Vec::new(),
                    });
                } else {
                    // Reject unknown ports (including VsockPort::Ping = 5001) with RST
                    st.rx_queue.push_back(RxPacket {
                        hdr: Self::reply_hdr(&key, VSOCK_OP_RST, 0, 0, 0),
                        payload: Vec::new(),
                    });
                }
            }
            VSOCK_OP_RW => {
                let mut reply_bytes = Vec::new();
                let mut reject = false;
                let mut pending_close = false;
                let mut fwd_cnt = 0u32;

                if let Some(conn) = st.conns.get_mut(&key) {
                    conn.rx_fwd_cnt = conn.rx_fwd_cnt.wrapping_add(payload.len() as u32);
                    fwd_cnt = conn.rx_fwd_cnt;
                    if Self::handle_service_data(
                        &self.boot_properties,
                        conn,
                        payload,
                        &mut reply_bytes,
                    )
                    .is_err()
                    {
                        reject = true;
                    }
                    pending_close = conn.pending_close;
                } else {
                    reject = true;
                }

                if reject {
                    st.conns.remove(&key);
                    st.rx_queue.push_back(RxPacket {
                        hdr: Self::reply_hdr(&key, VSOCK_OP_RST, 0, 0, fwd_cnt),
                        payload: Vec::new(),
                    });
                } else {
                    if !reply_bytes.is_empty() {
                        Self::enqueue_payload_chunks(
                            &mut st.rx_queue,
                            &key,
                            &reply_bytes,
                            fwd_cnt,
                        );
                    } else {
                        st.rx_queue.push_back(RxPacket {
                            hdr: Self::reply_hdr(&key, VSOCK_OP_CREDIT_UPDATE, 0, 0, fwd_cnt),
                            payload: Vec::new(),
                        });
                    }
                    if pending_close {
                        st.rx_queue.push_back(RxPacket {
                            hdr: Self::reply_hdr(
                                &key,
                                VSOCK_OP_SHUTDOWN,
                                VSOCK_SHUTDOWN_RCV | VSOCK_SHUTDOWN_SEND,
                                0,
                                fwd_cnt,
                            ),
                            payload: Vec::new(),
                        });
                    }
                }
            }
            VSOCK_OP_SHUTDOWN => {
                let fwd_cnt = st.conns.remove(&key).map(|c| c.rx_fwd_cnt).unwrap_or(0);
                st.rx_queue.push_back(RxPacket {
                    hdr: Self::reply_hdr(&key, VSOCK_OP_RST, 0, 0, fwd_cnt),
                    payload: Vec::new(),
                });
            }
            VSOCK_OP_RST => {
                st.conns.remove(&key);
            }
            VSOCK_OP_CREDIT_REQUEST => {
                let fwd_cnt = st.conns.get(&key).map(|c| c.rx_fwd_cnt).unwrap_or(0);
                st.rx_queue.push_back(RxPacket {
                    hdr: Self::reply_hdr(&key, VSOCK_OP_CREDIT_UPDATE, 0, 0, fwd_cnt),
                    payload: Vec::new(),
                });
            }
            _ => {}
        }
    }
}

impl VirtioDevice for VirtioVsock {
    fn device_type(&self) -> u16 {
        VIRTIO_ID_VSOCK
    }

    fn pci_class(&self) -> u32 {
        0x078000 // Communication controller
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn features(&self) -> u64 {
        0
    }

    fn read_device_config(&self, offset: u64, data: &mut [u8]) {
        let cfg = VSOCK_GUEST_CID.to_le_bytes();
        let start = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(start + i).copied().unwrap_or(0);
        }
    }

    fn secondary_kick_queue(&self, queue_idx: usize) -> Option<usize> {
        if queue_idx == 1 {
            Some(0) // Immediately pump RX replies after processing guest TX
        } else {
            None
        }
    }

    fn handle_queue(&self, queue_idx: usize, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        let mut st = self.state.lock().unwrap();
        match queue_idx {
            // Queue 0: RX (host -> guest)
            0 => {
                let mut completed = false;
                while let Some(pkt) = st.rx_queue.front() {
                    let Some(chain) = queue.pop_avail(mem) else {
                        break;
                    };
                    let hdr_bytes = pkt.hdr.encode();
                    let mut full = Vec::with_capacity(VSOCK_HDR_SIZE + pkt.payload.len());
                    full.extend_from_slice(&hdr_bytes);
                    full.extend_from_slice(&pkt.payload);

                    let mut written = 0usize;
                    for d in &chain.descriptors {
                        if !d.is_write_only() || written >= full.len() {
                            continue;
                        }
                        let take = (d.len as usize).min(full.len() - written);
                        let _ = mem.write_slice(d.addr, &full[written..written + take]);
                        written += take;
                    }
                    st.rx_queue.pop_front();
                    queue.push_used(mem, chain.head_index, written as u32);
                    completed = true;
                }
                completed
            }
            // Queue 1: TX (guest -> host)
            1 => {
                let mut completed = false;
                while let Some(chain) = queue.pop_avail(mem) {
                    let mut raw = Vec::new();
                    for d in &chain.descriptors {
                        if !d.is_write_only() && d.len > 0 {
                            let old = raw.len();
                            raw.resize(old + d.len as usize, 0);
                            let _ = mem.read_slice(d.addr, &mut raw[old..]);
                        }
                    }
                    self.handle_tx_packet(&mut st, &raw);
                    queue.push_used(mem, chain.head_index, 0);
                    completed = true;
                }
                completed
            }
            // Queue 2: Event queue (host holds descriptors until transport reset)
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tx(src_port: u32, dst_port: u32, op: u16, payload: &[u8]) -> Vec<u8> {
        let hdr = VsockHdr {
            src_cid: VSOCK_GUEST_CID,
            dst_cid: VSOCK_HOST_CID,
            src_port,
            dst_port,
            len: payload.len() as u32,
            type_: VSOCK_TYPE_STREAM,
            op,
            flags: 0,
            buf_alloc: 65536,
            fwd_cnt: 0,
        };
        let mut out = hdr.encode().to_vec();
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn vsock_serves_boot_properties_and_sensors_and_rejects_ping_port() {
        let dev = VirtioVsock::new(vec![
            "ro.sf.lcd_density=240".to_string(),
            "vendor.qemu.vport.bluetooth=/dev/vport10p0".to_string(),
        ]);
        let mut st = dev.state.lock().unwrap();

        // Port 5001 (VsockPort::Ping) must fail with RST
        dev.handle_tx_packet(&mut st, &make_tx(1000, 5001, VSOCK_OP_REQUEST, &[]));
        let rst = st.rx_queue.pop_front().unwrap();
        assert_eq!(rst.hdr.op, VSOCK_OP_RST);

        // Port 5000 (VsockPort::Data) -> qemud:boot-properties
        dev.handle_tx_packet(&mut st, &make_tx(1001, 5000, VSOCK_OP_REQUEST, &[]));
        assert_eq!(st.rx_queue.pop_front().unwrap().hdr.op, VSOCK_OP_RESPONSE);

        dev.handle_tx_packet(
            &mut st,
            &make_tx(1001, 5000, VSOCK_OP_RW, b"pipe:qemud:boot-properties\0"),
        );
        assert_eq!(
            st.rx_queue.pop_front().unwrap().hdr.op,
            VSOCK_OP_CREDIT_UPDATE
        );

        dev.handle_tx_packet(&mut st, &make_tx(1001, 5000, VSOCK_OP_RW, b"0004list"));
        let data_pkt = st.rx_queue.pop_front().unwrap();
        assert_eq!(data_pkt.hdr.op, VSOCK_OP_RW);
        let text = String::from_utf8(data_pkt.payload).unwrap();
        assert!(text.contains("ro.sf.lcd_density=240"));
        assert!(text.contains("vendor.qemu.vport.bluetooth=/dev/vport10p0"));
        assert!(text.ends_with("0000"));
        assert_eq!(st.rx_queue.pop_front().unwrap().hdr.op, VSOCK_OP_SHUTDOWN);

        // Port 5000 -> qemud:sensors
        dev.handle_tx_packet(&mut st, &make_tx(1002, 5000, VSOCK_OP_REQUEST, &[]));
        assert_eq!(st.rx_queue.pop_front().unwrap().hdr.op, VSOCK_OP_RESPONSE);
        dev.handle_tx_packet(
            &mut st,
            &make_tx(1002, 5000, VSOCK_OP_RW, b"pipe:qemud:sensors\0000clist-sensors"),
        );
        let sens = st.rx_queue.pop_front().unwrap();
        assert_eq!(sens.hdr.op, VSOCK_OP_RW);
        assert_eq!(sens.payload, b"00010");
    }

    #[test]
    fn camera_service_is_told_there_are_no_cameras() {
        let dev = VirtioVsock::new(Vec::new());
        let mut st = dev.state.lock().unwrap();
        dev.handle_tx_packet(&mut st, &make_tx(1, 5000, VSOCK_OP_REQUEST, &[]));
        dev.handle_tx_packet(&mut st, &make_tx(1, 5000, VSOCK_OP_RW, b"pipe:qemud:camera\0"));
        dev.handle_tx_packet(&mut st, &make_tx(1, 5000, VSOCK_OP_RW, b"list\0"));
        assert_eq!(st.rx_queue.back().map(|p| p.payload.as_slice()), Some(NO_CAMERAS));
    }

    #[test]
    fn fingerprint_service_stays_connected() {
        let dev = VirtioVsock::new(Vec::new());
        let mut st = dev.state.lock().unwrap();
        for (port, name) in [(1u32, "pipe:qemud:fingerprintlisten\0"), (2, "pipe:fingerprintlisten\0")] {
            dev.handle_tx_packet(&mut st, &make_tx(port, 5000, VSOCK_OP_REQUEST, &[]));
            dev.handle_tx_packet(&mut st, &make_tx(port, 5000, VSOCK_OP_RW, name.as_bytes()));
        }
        assert_eq!(st.conns.len(), 2);
        assert!(st.rx_queue.iter().all(|p| p.hdr.op != VSOCK_OP_RST));
    }
}
