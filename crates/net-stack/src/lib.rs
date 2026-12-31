mod wait;

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{
    EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpListenEndpoint, Ipv4Address,
};
use std::collections::{HashMap, VecDeque};
use std::ffi::CStr;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use wait::{PollSet, Waker};

pub const HOST_GW_IP: [u8; 4] = [10, 0, 2, 2];
pub const HOST_DNS_IP: [u8; 4] = [10, 0, 2, 3];
pub const GUEST_IP: [u8; 4] = [10, 0, 2, 15];
pub const GUEST_WIFI_IP: [u8; 4] = [10, 0, 2, 16];
pub const HOST_GW_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x02];
pub const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

const MAX_UDP_NAT_ENTRIES: usize = 512;
const UDP_NAT_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_OUTBOUND_TCP_CONNS: usize = 256;
/// Longest sleep, so timeouts and the stop request are noticed.
const MAX_WAIT: Duration = Duration::from_millis(500);

/// Virtual Ethernet device bridging `smoltcp` with `VirtioNet`.
struct VirtualNic {
    rx_for_smoltcp: VecDeque<Vec<u8>>,
    tx_to_guest: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
}

struct VirtRxToken(Vec<u8>);
impl RxToken for VirtRxToken {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct VirtTxToken(Arc<dyn Fn(Vec<u8>) + Send + Sync>);
impl TxToken for VirtTxToken {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = vec![0u8; len];
        let res = f(&mut buf);
        (self.0)(buf);
        res
    }
}

impl Device for VirtualNic {
    type RxToken<'a> = VirtRxToken where Self: 'a;
    type TxToken<'a> = VirtTxToken where Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let frame = self.rx_for_smoltcp.pop_front()?;
        Some((VirtRxToken(frame), VirtTxToken(Arc::clone(&self.tx_to_guest))))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(VirtTxToken(Arc::clone(&self.tx_to_guest)))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps
    }
}

/// Host -> Guest ADB forwarded TCP connection.
struct ForwardedConn {
    host_stream: TcpStream,
    guest_handle: SocketHandle,
    logged_est: bool,
}

/// 4-tuple identifying a guest-initiated TCP flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TcpFlowKey {
    src_ip: [u8; 4],
    src_port: u16,
    dst_ip: [u8; 4],
    dst_port: u16,
}

enum OutboundHostState {
    Connecting,
    Connected(TcpStream),
    Failed,
}

/// Guest -> Internet NAT TCP connection.
struct OutboundTcpConn {
    key: TcpFlowKey,
    guest_handle: SocketHandle,
    host: OutboundHostState,
    created_at: Instant,
    host_eof_sent: bool,
}

/// 4-tuple identifying a guest-initiated UDP flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UdpFlowKey {
    src_ip: [u8; 4],
    src_port: u16,
    dst_ip: [u8; 4],
    dst_port: u16,
}

struct UdpNatEntry {
    sock: UdpSocket,
    guest_mac: [u8; 6],
    last_active: Instant,
}

/// Pure-Rust user-mode network stack (slirp-style):
/// - ARP responder for gateway `10.0.2.2` & DNS `10.0.2.3` (safe for guest DAD probes)
/// - ICMP Echo responder via `smoltcp`
/// - Built-in RFC 2131 DHCPv4 server (`10.0.2.15` for `eth0`, `10.0.2.16+` for `wlan0` / bridged clients)
/// - Full outbound TCP NAT (transparent L4 proxy to Windows' active network)
/// - Full outbound UDP + DNS NAT (`10.0.2.3:53` -> Windows host DNS, plus direct UDP/QUIC/NTP)
/// - Host TCP port forwarder (`127.0.0.1:<adb_host_port>` -> `10.0.2.15:5555`) for `adb connect`
pub struct UserNetStack {
    rx_from_guest: Arc<Mutex<VecDeque<Vec<u8>>>>,
    waker: Arc<Waker>,
}

impl UserNetStack {
    pub fn start(
        adb_host_port: u16,
        send_to_guest: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
        stop_flag: Arc<AtomicBool>,
    ) -> Self {
        let rx_from_guest = Arc::new(Mutex::new(VecDeque::new()));
        let rx_worker = Arc::clone(&rx_from_guest);
        let waker = Arc::new(Waker::new().expect("loopback socket for the network stack"));
        let waker_worker = Arc::clone(&waker);

        std::thread::Builder::new()
            .name("user-net-stack".into())
            .spawn(move || {
                run_net_loop(adb_host_port, rx_worker, waker_worker, send_to_guest, stop_flag);
            })
            .expect("spawn user-net-stack");

        Self { rx_from_guest, waker }
    }

    /// Push an Ethernet frame transmitted by the guest into the user-mode network stack.
    pub fn push_guest_tx_frame(&self, frame: Vec<u8>) {
        let mut q = self.rx_from_guest.lock().unwrap();
        if q.len() < 4096 {
            q.push_back(frame);
        }
        drop(q);
        self.waker.wake();
    }
}

/// Discover Windows' active IPv4 upstream DNS server via `iphlpapi.dll!GetNetworkParams`,
/// falling back to `8.8.8.8`.
fn discover_windows_dns() -> Ipv4Addr {
    #[cfg(target_os = "windows")]
    {
        if let Some(ip) = query_windows_dns_iphlpapi() {
            return ip;
        }
    }
    Ipv4Addr::new(8, 8, 8, 8)
}

#[cfg(target_os = "windows")]
fn query_windows_dns_iphlpapi() -> Option<Ipv4Addr> {
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetNetworkParams(p_fixed_info: *mut u8, p_out_buf_len: *mut u32) -> u32;
    }

    // FIXED_INFO layout on x86_64 Windows:
    //   HostName[132] (0..132)
    //   DomainName[132] (132..264)
    //   CurrentDnsServer: *const IP_ADDR_STRING (264..272, 8-byte aligned)
    //   DnsServerList: IP_ADDR_STRING (starts at 272):
    //     Next: *const IP_ADDR_STRING (272..280)
    //     IpAddress.String: [u8; 16] (280..296)
    let mut len: u32 = 0;
    let _ = unsafe { GetNetworkParams(std::ptr::null_mut(), &mut len) };
    if len < 300 || len > 65536 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    let rc = unsafe { GetNetworkParams(buf.as_mut_ptr(), &mut len) };
    if rc != 0 {
        return None;
    }

    let parse_cstr_ip = |slice: &[u8]| -> Option<Ipv4Addr> {
        let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        let s = CStr::from_bytes_with_nul(&slice[..=nul.min(slice.len() - 1)])
            .ok()?
            .to_str()
            .ok()?
            .trim();
        let ip: Ipv4Addr = s.parse().ok()?;
        if ip.is_unspecified() || ip.is_loopback() {
            None
        } else {
            Some(ip)
        }
    };

    if buf.len() >= 296 {
        if let Some(ip) = parse_cstr_ip(&buf[280..296]) {
            return Some(ip);
        }
    }
    None
}

fn run_net_loop(
    adb_host_port: u16,
    rx_from_guest: Arc<Mutex<VecDeque<Vec<u8>>>>,
    waker: Arc<Waker>,
    send_to_guest: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
    stop_flag: Arc<AtomicBool>,
) {
    let upstream_dns = discover_windows_dns();
    log::info!(
        "UserNetStack ready: gw=10.0.2.2 dns=10.0.2.3->{} (TCP/UDP/DNS NAT enabled)",
        upstream_dns
    );

    let mut nic = VirtualNic {
        rx_for_smoltcp: VecDeque::new(),
        tx_to_guest: Arc::clone(&send_to_guest),
    };

    let config = Config::new(HardwareAddress::Ethernet(EthernetAddress(HOST_GW_MAC)));
    let mut iface = Interface::new(config, &mut nic, SmolInstant::now());
    iface.set_any_ip(true);
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(
            IpAddress::Ipv4(Ipv4Address::from(HOST_GW_IP)),
            24,
        ));
    });
    // Required by smoltcp 0.12's any_ip check: routes.lookup(dst) must resolve to a local IP.
    let _ = iface
        .routes_mut()
        .add_default_ipv4_route(Ipv4Address::from(HOST_GW_IP));

    let mut sockets = SocketSet::new(vec![]);

    // Host ADB TCP listener (127.0.0.1:<adb_host_port>)
    let listener = match TcpListener::bind(("127.0.0.1", adb_host_port)) {
        Ok(l) => {
            let _ = l.set_nonblocking(true);
            log::info!(
                "ADB TCP forwarder listening on 127.0.0.1:{adb_host_port} -> 10.0.2.15:5555"
            );
            Some(l)
        }
        Err(e) => {
            log::warn!("Could not bind host ADB port 127.0.0.1:{adb_host_port}: {e}");
            None
        }
    };

    let mut adb_conns: Vec<ForwardedConn> = Vec::new();
    let mut next_ephemeral_port: u16 = 40000;

    let mut tcp_nat: Vec<OutboundTcpConn> = Vec::new();
    let (tcp_connect_tx, tcp_connect_rx) = mpsc::channel::<(SocketHandle, TcpFlowKey, std::io::Result<TcpStream>)>();

    let mut udp_nat: HashMap<UdpFlowKey, UdpNatEntry> = HashMap::new();
    let mut dhcp_leases: HashMap<[u8; 6], [u8; 4]> = HashMap::new();
    dhcp_leases.insert(GUEST_MAC, GUEST_IP);
    let mut next_dhcp_octet: u8 = 16;

    let mut buf = vec![0u8; 65536];
    let mut udp_buf = vec![0u8; 65536];
    let mut ip_id_counter: u16 = 1;
    let mut last_cleanup = Instant::now();
    let mut poll_set = PollSet::default();

    while !stop_flag.load(Ordering::Relaxed) {
        let mut did_work = false;
        waker.clear();

        // 0. Drain completed async Windows TcpStream::connect results
        while let Ok((handle, key, res)) = tcp_connect_rx.try_recv() {
            did_work = true;
            // Handles are reused, so a late result must match the flow as well
            let conn = tcp_nat.iter_mut().find(|c| c.guest_handle == handle && c.key == key);
            if let Some(conn) = conn {
                match res {
                    Ok(stream) => {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        conn.host = OutboundHostState::Connected(stream);
                    }
                    Err(e) => {
                        log::debug!(
                            "TCP NAT connect failed to {:?}:{}: {}",
                            conn.key.dst_ip,
                            conn.key.dst_port,
                            e
                        );
                        conn.host = OutboundHostState::Failed;
                    }
                }
            }
        }

        // 1. Pull incoming Ethernet frames from guest and classify
        loop {
            let frame = {
                let mut q = rx_from_guest.lock().unwrap();
                q.pop_front()
            };
            let Some(frame) = frame else {
                break;
            };
            did_work = true;

            if frame.len() < 14 {
                continue;
            }
            let ethertype = u16::from_be_bytes([frame[12], frame[13]]);

            // --- Case A: ARP (0x0806) ---
            if ethertype == 0x0806 {
                if let Some(reply) = handle_arp_frame(&frame) {
                    (send_to_guest)(reply);
                    continue;
                }
                // Only forward ARP replies (op == 2) to smoltcp so it learns guest MACs;
                // drop unhandled ARP requests (like guest DAD probes for 10.0.2.15/10.0.2.16)
                // so smoltcp's any_ip does not falsely claim guest IPs!
                if frame.len() >= 22 && u16::from_be_bytes([frame[20], frame[21]]) == 2 {
                    nic.rx_for_smoltcp.push_back(frame);
                }
                continue;
            }

            // --- Case B & C: IPv4 (0x0800) ---
            if ethertype == 0x0800 && frame.len() >= 34 && (frame[14] >> 4) == 4 {
                let ihl = ((frame[14] & 0x0F) as usize) * 4;
                if ihl < 20 || frame.len() < 14 + ihl {
                    continue;
                }
                let proto = frame[14 + 9];
                let mut src_mac = [0u8; 6];
                src_mac.copy_from_slice(&frame[6..12]);
                let src_ip = [frame[26], frame[27], frame[28], frame[29]];
                let dst_ip = [frame[30], frame[31], frame[32], frame[33]];
                let l4 = &frame[14 + ihl..];

                // --- UDP (proto 17) ---
                if proto == 17 && l4.len() >= 8 {
                    let src_port = u16::from_be_bytes([l4[0], l4[1]]);
                    let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
                    let udp_len = u16::from_be_bytes([l4[4], l4[5]]) as usize;
                    if udp_len < 8 || l4.len() < udp_len {
                        continue;
                    }
                    let payload = &l4[8..udp_len];

                    // DHCPv4 Client -> Server (UDP 67)
                    if dst_port == 67 {
                        if let Some((client_mac, yiaddr, bcast, dhcp_resp)) =
                            build_dhcp_reply(payload, &mut dhcp_leases, &mut next_dhcp_octet)
                        {
                            let dst_mac = if bcast { [0xFF; 6] } else { client_mac };
                            let reply_dst_ip = if bcast { [255, 255, 255, 255] } else { yiaddr };
                            ip_id_counter = ip_id_counter.wrapping_add(1);
                            let eth = build_ipv4_udp_frame(
                                HOST_GW_MAC,
                                dst_mac,
                                HOST_GW_IP,
                                reply_dst_ip,
                                67,
                                68,
                                &dhcp_resp,
                                ip_id_counter,
                            );
                            log::info!(
                                "DHCPv4: assigned {}.{}.{}.{} to {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                                yiaddr[0], yiaddr[1], yiaddr[2], yiaddr[3],
                                client_mac[0], client_mac[1], client_mac[2],
                                client_mac[3], client_mac[4], client_mac[5]
                            );
                            (send_to_guest)(eth);
                        }
                        continue;
                    }

                    // Outbound UDP NAT (skip broadcast/multicast)
                    if dst_ip[0] < 224 && dst_ip != [255, 255, 255, 255] && dst_ip != HOST_GW_IP {
                        let key = UdpFlowKey {
                            src_ip,
                            src_port,
                            dst_ip,
                            dst_port,
                        };
                        let real_ip = if dst_ip == HOST_DNS_IP && dst_port == 53 {
                            upstream_dns
                        } else {
                            Ipv4Addr::from(dst_ip)
                        };
                        let real_dst = SocketAddrV4::new(real_ip, dst_port);

                        if !udp_nat.contains_key(&key) {
                            if udp_nat.len() >= MAX_UDP_NAT_ENTRIES {
                                prune_udp_nat(&mut udp_nat);
                            }
                            if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
                                let _ = sock.set_nonblocking(true);
                                udp_nat.insert(
                                    key,
                                    UdpNatEntry {
                                        sock,
                                        guest_mac: src_mac,
                                        last_active: Instant::now(),
                                    },
                                );
                            }
                        }
                        if let Some(entry) = udp_nat.get_mut(&key) {
                            entry.guest_mac = src_mac;
                            entry.last_active = Instant::now();
                            if dst_port == 53 {
                                log::debug!(
                                    "UDP NAT DNS TX: {}.{}.{}.{}:{} -> {}.{}.{}.{}:53 (real {}) len={}",
                                    src_ip[0], src_ip[1], src_ip[2], src_ip[3], src_port,
                                    dst_ip[0], dst_ip[1], dst_ip[2], dst_ip[3], real_dst, payload.len()
                                );
                            }
                            if let Err(e) = entry.sock.send_to(payload, real_dst) {
                                log::debug!("UDP NAT send_to {} failed: {}", real_dst, e);
                            }
                        }
                    }
                    continue;
                }

                // --- TCP (proto 6): detect new outbound SYN to external IP (or 10.0.2.3:53) ---
                if proto == 6 && l4.len() >= 20 {
                    let src_port = u16::from_be_bytes([l4[0], l4[1]]);
                    let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
                    let flags = l4[13];
                    let is_syn_only = (flags & 0x02) != 0 && (flags & 0x10) == 0;
                    let is_local_guest_or_gw = dst_ip == HOST_GW_IP
                        || (dst_ip[0] == 10 && dst_ip[1] == 0 && dst_ip[2] == 2 && dst_ip[3] >= 15);

                    if is_syn_only && !is_local_guest_or_gw && tcp_nat.len() < MAX_OUTBOUND_TCP_CONNS
                    {
                        let key = TcpFlowKey {
                            src_ip,
                            src_port,
                            dst_ip,
                            dst_port,
                        };
                        if !tcp_nat.iter().any(|c| c.key == key) {
                            let rx_buf = tcp::SocketBuffer::new(vec![0u8; 64 * 1024]);
                            let tx_buf = tcp::SocketBuffer::new(vec![0u8; 64 * 1024]);
                            let mut gsock = tcp::Socket::new(rx_buf, tx_buf);
                            let listen_ep = IpListenEndpoint {
                                addr: Some(IpAddress::Ipv4(Ipv4Address::from(dst_ip))),
                                port: dst_port,
                            };
                            if gsock.listen(listen_ep).is_ok() {
                                let handle = sockets.add(gsock);
                                tcp_nat.push(OutboundTcpConn {
                                    key,
                                    guest_handle: handle,
                                    host: OutboundHostState::Connecting,
                                    created_at: Instant::now(),
                                    host_eof_sent: false,
                                });
                                let real_ip = if dst_ip == HOST_DNS_IP && dst_port == 53 {
                                    upstream_dns
                                } else {
                                    Ipv4Addr::from(dst_ip)
                                };
                                let tx = tcp_connect_tx.clone();
                                let connect_waker = Arc::clone(&waker);
                                log::debug!(
                                    "TCP NAT SYN: {}.{}.{}.{}:{} -> {}.{}.{}.{}:{} (real {}:{})",
                                    src_ip[0], src_ip[1], src_ip[2], src_ip[3], src_port,
                                    dst_ip[0], dst_ip[1], dst_ip[2], dst_ip[3], dst_port,
                                    real_ip, dst_port
                                );
                                std::thread::spawn(move || {
                                    let target = SocketAddr::V4(SocketAddrV4::new(real_ip, dst_port));
                                    let res = TcpStream::connect_timeout(&target, Duration::from_secs(10));
                                    let _ = tx.send((handle, key, res));
                                    connect_waker.wake();
                                });

                                // Feed this SYN immediately into smoltcp so the new Listen socket
                                // claims this exact 4-tuple before any next SYN to the same dst!
                                nic.rx_for_smoltcp.push_back(frame);
                                iface.poll(SmolInstant::now(), &mut nic, &mut sockets);
                                continue;
                            }
                        }
                    }
                }
            }

            // Everything else (TCP data/ACKs, ICMP Echo, ADB packets) goes to smoltcp
            nic.rx_for_smoltcp.push_back(frame);
        }

        // 2. Poll smoltcp
        if matches!(
            iface.poll(SmolInstant::now(), &mut nic, &mut sockets),
            smoltcp::iface::PollResult::SocketStateChanged
        ) {
            did_work = true;
        }

        // 3. Poll outbound UDP NAT sockets for replies from Windows -> Guest
        for (key, entry) in udp_nat.iter_mut() {
            while let Ok((n, _from)) = entry.sock.recv_from(&mut udp_buf) {
                did_work = true;
                entry.last_active = Instant::now();
                if key.dst_port == 53 {
                    log::debug!(
                        "UDP NAT DNS RX: {}.{}.{}.{}:53 -> {}.{}.{}.{}:{} len={}",
                        key.dst_ip[0], key.dst_ip[1], key.dst_ip[2], key.dst_ip[3],
                        key.src_ip[0], key.src_ip[1], key.src_ip[2], key.src_ip[3],
                        key.src_port, n
                    );
                }
                ip_id_counter = ip_id_counter.wrapping_add(1);
                let eth = build_ipv4_udp_frame(
                    HOST_GW_MAC,
                    entry.guest_mac,
                    key.dst_ip,
                    key.src_ip,
                    key.dst_port,
                    key.src_port,
                    &udp_buf[..n],
                    ip_id_counter,
                );
                (send_to_guest)(eth);
            }
        }

        // 4. Relay bytes on outbound TCP NAT connections (Guest <-> Windows Internet)
        let mut t = 0;
        while t < tcp_nat.len() {
            let mut drop_conn = false;
            {
                let conn = &mut tcp_nat[t];
                let gsock = sockets.get_mut::<tcp::Socket>(conn.guest_handle);

                match &mut conn.host {
                    OutboundHostState::Connecting => {
                        if conn.created_at.elapsed() > Duration::from_secs(15) {
                            gsock.abort();
                            drop_conn = true;
                        }
                    }
                    OutboundHostState::Failed => {
                        gsock.abort();
                        drop_conn = true;
                    }
                    OutboundHostState::Connected(stream) => {
                        // Windows Internet -> Guest (strict backpressure)
                        if gsock.can_send() && !conn.host_eof_sent {
                            let avail = gsock
                                .send_capacity()
                                .saturating_sub(gsock.send_queue())
                                .min(buf.len());
                            if avail > 0 {
                                match stream.read(&mut buf[..avail]) {
                                    Ok(0) => {
                                        gsock.close();
                                        conn.host_eof_sent = true;
                                        did_work = true;
                                    }
                                    Ok(n) => {
                                        did_work = true;
                                        let _ = gsock.send_slice(&buf[..n]);
                                    }
                                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => {}
                                    Err(_) => {
                                        gsock.abort();
                                        drop_conn = true;
                                    }
                                }
                            }
                        }

                        // Guest -> Windows Internet
                        if gsock.can_recv() {
                            let _ = gsock.recv(|data| {
                                if data.is_empty() {
                                    return (0, ());
                                }
                                match stream.write(data) {
                                    Ok(n) => {
                                        if n > 0 {
                                            did_work = true;
                                        }
                                        (n, ())
                                    }
                                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => (0, ()),
                                    Err(_) => {
                                        drop_conn = true;
                                        (0, ())
                                    }
                                }
                            });
                        }

                        // If guest sent FIN and we drained its recv queue, shutdown host write side
                        if gsock.state() == tcp::State::CloseWait && !gsock.can_recv() {
                            let _ = stream.shutdown(std::net::Shutdown::Write);
                        }
                    }
                }

                if !gsock.is_active() {
                    drop_conn = true;
                }
            }

            if drop_conn {
                let removed = tcp_nat.swap_remove(t);
                sockets.remove(removed.guest_handle);
            } else {
                t += 1;
            }
        }

        // 5. Accept new host ADB connections -> open smoltcp TCP socket to 10.0.2.15:5555
        if let Some(ref l) = listener {
            while let Ok((stream, _peer)) = l.accept() {
                did_work = true;
                let _ = stream.set_nonblocking(true);
                let _ = stream.set_nodelay(true);
                let rx_buf = tcp::SocketBuffer::new(vec![0u8; 256 * 1024]);
                let tx_buf = tcp::SocketBuffer::new(vec![0u8; 256 * 1024]);
                let mut gsock = tcp::Socket::new(rx_buf, tx_buf);
                let local_port = next_ephemeral_port;
                next_ephemeral_port = if next_ephemeral_port >= 60000 {
                    40000
                } else {
                    next_ephemeral_port + 1
                };
                let remote = (Ipv4Address::from(GUEST_IP), 5555u16);
                if gsock.connect(iface.context(), remote, local_port).is_ok() {
                    log::info!(
                        "ADB forward: accepted host conn -> connecting 10.0.2.2:{local_port} -> 10.0.2.15:5555"
                    );
                    let handle = sockets.add(gsock);
                    adb_conns.push(ForwardedConn {
                        host_stream: stream,
                        guest_handle: handle,
                        logged_est: false,
                    });
                }
            }
        }

        // 6. Relay bytes bidirectionally on active host->guest ADB connections
        let mut i = 0;
        while i < adb_conns.len() {
            let mut drop_conn = false;
            {
                let conn = &mut adb_conns[i];
                let gsock = sockets.get_mut::<tcp::Socket>(conn.guest_handle);

                if !conn.logged_est && gsock.state() == tcp::State::Established {
                    conn.logged_est = true;
                    log::info!("ADB forward: guest TCP connection ESTABLISHED!");
                }

                if gsock.can_send() {
                    let avail = gsock
                        .send_capacity()
                        .saturating_sub(gsock.send_queue())
                        .min(buf.len());
                    if avail > 0 {
                        match conn.host_stream.read(&mut buf[..avail]) {
                            Ok(0) => {
                                gsock.close();
                                drop_conn = true;
                            }
                            Ok(n) => {
                                did_work = true;
                                let _ = gsock.send_slice(&buf[..n]);
                            }
                            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {}
                            Err(_) => {
                                gsock.abort();
                                drop_conn = true;
                            }
                        }
                    }
                }

                if gsock.can_recv() {
                    let _ = gsock.recv(|data| {
                        if data.is_empty() {
                            return (0, ());
                        }
                        match conn.host_stream.write(data) {
                            Ok(n) => {
                                if n > 0 {
                                    did_work = true;
                                }
                                (n, ())
                            }
                            Err(ref e) if e.kind() == ErrorKind::WouldBlock => (0, ()),
                            Err(_) => {
                                drop_conn = true;
                                (0, ())
                            }
                        }
                    });
                }

                if !gsock.is_active() {
                    drop_conn = true;
                }
            }

            if drop_conn {
                let removed = adb_conns.swap_remove(i);
                sockets.remove(removed.guest_handle);
            } else {
                i += 1;
            }
        }

        // 7. Final smoltcp flush & periodic UDP NAT pruning
        if matches!(
            iface.poll(SmolInstant::now(), &mut nic, &mut sockets),
            smoltcp::iface::PollResult::SocketStateChanged
        ) {
            did_work = true;
        }
        if last_cleanup.elapsed() >= Duration::from_secs(10) {
            prune_udp_nat(&mut udp_nat);
            last_cleanup = Instant::now();
        }
        if did_work {
            continue;
        }

        // 8. Nothing left to do: sleep until a socket, the guest or a TCP timer needs us
        poll_set.clear();
        poll_set.add_raw(waker.raw(), true, false);
        if let Some(l) = &listener {
            poll_set.add(l, true, false);
        }
        for entry in udp_nat.values() {
            poll_set.add(&entry.sock, true, false);
        }
        for conn in &tcp_nat {
            if let OutboundHostState::Connected(stream) = &conn.host {
                let gsock = sockets.get::<tcp::Socket>(conn.guest_handle);
                let wants_data = has_send_room(gsock) && !conn.host_eof_sent;
                poll_set.add(stream, wants_data, gsock.can_recv());
            }
        }
        for conn in &adb_conns {
            let gsock = sockets.get::<tcp::Socket>(conn.guest_handle);
            poll_set.add(&conn.host_stream, has_send_room(gsock), gsock.can_recv());
        }
        let tcp_timer = iface
            .poll_delay(SmolInstant::now(), &sockets)
            .map_or(MAX_WAIT, |delay| Duration::from_micros(delay.total_micros()));
        poll_set.wait(tcp_timer.min(MAX_WAIT));
    }
}

fn has_send_room(socket: &tcp::Socket) -> bool {
    socket.can_send() && socket.send_queue() < socket.send_capacity()
}

fn prune_udp_nat(udp_nat: &mut HashMap<UdpFlowKey, UdpNatEntry>) {
    let now = Instant::now();
    udp_nat.retain(|_, v| now.duration_since(v.last_active) < UDP_NAT_IDLE_TIMEOUT);
}

/// Answer ARP requests for `10.0.2.2` (gateway) and `10.0.2.3` (DNS) with `HOST_GW_MAC`.
/// Returns `None` for all other IPs so guest DAD probes for `10.0.2.15`/`10.0.2.16` succeed.
fn handle_arp_frame(frame: &[u8]) -> Option<Vec<u8>> {
    if frame.len() < 42 {
        return None;
    }
    let htype = u16::from_be_bytes([frame[14], frame[15]]);
    let ptype = u16::from_be_bytes([frame[16], frame[17]]);
    let op = u16::from_be_bytes([frame[20], frame[21]]);
    if htype != 1 || ptype != 0x0800 || op != 1 {
        return None;
    }
    let tpa = [frame[38], frame[39], frame[40], frame[41]];
    if tpa != HOST_GW_IP && tpa != HOST_DNS_IP {
        return None;
    }
    let sha = &frame[22..28];
    let spa = &frame[28..32];

    let mut reply = vec![0u8; 42];
    reply[0..6].copy_from_slice(sha);
    reply[6..12].copy_from_slice(&HOST_GW_MAC);
    reply[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    reply[14..16].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
    reply[16..18].copy_from_slice(&0x0800u16.to_be_bytes()); // IPv4
    reply[18] = 6;
    reply[19] = 4;
    reply[20..22].copy_from_slice(&2u16.to_be_bytes()); // ARP Reply
    reply[22..28].copy_from_slice(&HOST_GW_MAC);
    reply[28..32].copy_from_slice(&tpa);
    reply[32..38].copy_from_slice(sha);
    reply[38..42].copy_from_slice(spa);
    Some(reply)
}

fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += (last as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

#[allow(clippy::too_many_arguments)]
fn build_ipv4_udp_frame(
    src_mac: [u8; 6],
    dst_mac: [u8; 6],
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
    ip_id: u16,
) -> Vec<u8> {
    let udp_len = (8 + payload.len()) as u16;
    let ip_len = 20u16 + udp_len;
    let mut frame = vec![0u8; 14 + ip_len as usize];

    // Ethernet header
    frame[0..6].copy_from_slice(&dst_mac);
    frame[6..12].copy_from_slice(&src_mac);
    frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());

    // IPv4 header (20 bytes)
    let ip = &mut frame[14..34];
    ip[0] = 0x45; // v4, IHL=5
    ip[1] = 0x00;
    ip[2..4].copy_from_slice(&ip_len.to_be_bytes());
    ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
    ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes()); // Don't Fragment
    ip[8] = 64; // TTL
    ip[9] = 17; // UDP
    ip[10..12].copy_from_slice(&[0, 0]);
    ip[12..16].copy_from_slice(&src_ip);
    ip[16..20].copy_from_slice(&dst_ip);
    let ip_csum = internet_checksum(ip);
    ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    // UDP header + payload
    let udp_off = 34;
    frame[udp_off..udp_off + 2].copy_from_slice(&src_port.to_be_bytes());
    frame[udp_off + 2..udp_off + 4].copy_from_slice(&dst_port.to_be_bytes());
    frame[udp_off + 4..udp_off + 6].copy_from_slice(&udp_len.to_be_bytes());
    frame[udp_off + 6..udp_off + 8].copy_from_slice(&[0, 0]);
    frame[udp_off + 8..].copy_from_slice(payload);

    // UDP checksum with IPv4 pseudo-header
    let mut sum = 0u32;
    for pair in [
        u16::from_be_bytes([src_ip[0], src_ip[1]]),
        u16::from_be_bytes([src_ip[2], src_ip[3]]),
        u16::from_be_bytes([dst_ip[0], dst_ip[1]]),
        u16::from_be_bytes([dst_ip[2], dst_ip[3]]),
        17u16,
        udp_len,
    ] {
        sum += pair as u32;
    }
    let udp_slice = &frame[udp_off..];
    let mut chunks = udp_slice.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += (last as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    let mut udp_csum = !(sum as u16);
    if udp_csum == 0 {
        udp_csum = 0xFFFF;
    }
    frame[udp_off + 6..udp_off + 8].copy_from_slice(&udp_csum.to_be_bytes());
    frame
}

/// Minimal RFC 2131 DHCPv4 responder (DISCOVER -> OFFER, REQUEST -> ACK).
/// Assigns `10.0.2.15` to `GUEST_MAC` (`eth0`/`br0`) and `10.0.2.16+` per unique client MAC (`wlan0`).
fn build_dhcp_reply(
    req: &[u8],
    leases: &mut HashMap<[u8; 6], [u8; 4]>,
    next_octet: &mut u8,
) -> Option<([u8; 6], [u8; 4], bool, Vec<u8>)> {
    if req.len() < 244 || req[0] != 1 {
        return None;
    }
    // Check DHCP magic cookie 99.130.83.99 at offset 236
    if &req[236..240] != &[99, 130, 83, 99] {
        return None;
    }

    // Parse Option 53 (DHCP Message Type)
    let mut msg_type = 0u8;
    let mut pos = 240;
    while pos < req.len() {
        let opt = req[pos];
        if opt == 255 {
            break;
        }
        if opt == 0 {
            pos += 1;
            continue;
        }
        if pos + 1 >= req.len() {
            break;
        }
        let len = req[pos + 1] as usize;
        if opt == 53 && len >= 1 && pos + 2 < req.len() {
            msg_type = req[pos + 2];
        }
        pos += 2 + len;
    }

    let reply_type = match msg_type {
        1 => 2u8, // DISCOVER -> OFFER
        3 => 5u8, // REQUEST -> ACK
        _ => return None,
    };

    let mut client_mac = [0u8; 6];
    client_mac.copy_from_slice(&req[28..34]);
    let yiaddr = *leases.entry(client_mac).or_insert_with(|| {
        let oct = *next_octet;
        *next_octet = if *next_octet >= 200 { 16 } else { *next_octet + 1 };
        [10, 0, 2, oct]
    });
    let bcast = (req[10] & 0x80) != 0;

    let mut resp = vec![0u8; 300];
    resp[0] = 2; // BOOTREPLY
    resp[1] = 1; // Ethernet
    resp[2] = 6; // MAC len
    resp[4..8].copy_from_slice(&req[4..8]); // xid
    resp[10..12].copy_from_slice(&req[10..12]); // echo flags
    resp[16..20].copy_from_slice(&yiaddr); // yiaddr
    resp[20..24].copy_from_slice(&HOST_GW_IP); // siaddr = 10.0.2.2
    resp[28..34].copy_from_slice(&client_mac); // chaddr
    resp[236..240].copy_from_slice(&[99, 130, 83, 99]); // magic cookie

    let opts: &[u8] = &[
        53, 1, reply_type, // DHCP Message Type
        54, 4, HOST_GW_IP[0], HOST_GW_IP[1], HOST_GW_IP[2], HOST_GW_IP[3], // Server ID
        51, 4, 0, 0, 0x0E, 0x10, // Lease time = 3600s
        1, 4, 255, 255, 255, 0, // Subnet mask
        3, 4, HOST_GW_IP[0], HOST_GW_IP[1], HOST_GW_IP[2], HOST_GW_IP[3], // Router
        6, 8, HOST_DNS_IP[0], HOST_DNS_IP[1], HOST_DNS_IP[2], HOST_DNS_IP[3], 8, 8, 8, 8, // DNS: 10.0.2.3 + 8.8.8.8
        255, // End
    ];
    resp[240..240 + opts.len()].copy_from_slice(opts);
    Some((client_mac, yiaddr, bcast, resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dhcp_assigns_distinct_ips_for_eth0_and_wlan0() {
        let mut leases = HashMap::new();
        leases.insert(GUEST_MAC, GUEST_IP);
        let mut next_oct = 16u8;

        let make_discover = |mac: [u8; 6]| {
            let mut req = vec![0u8; 250];
            req[0] = 1;
            req[4..8].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
            req[28..34].copy_from_slice(&mac);
            req[236..240].copy_from_slice(&[99, 130, 83, 99]);
            req[240..243].copy_from_slice(&[53, 1, 1]); // DISCOVER
            req[243] = 255;
            req
        };

        let (_, ip1, _, reply1) =
            build_dhcp_reply(&make_discover(GUEST_MAC), &mut leases, &mut next_oct)
                .expect("eth0 OFFER");
        assert_eq!(ip1, GUEST_IP);
        assert_eq!(reply1[242], 2);

        let wlan_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00];
        let (_, ip2, _, _) =
            build_dhcp_reply(&make_discover(wlan_mac), &mut leases, &mut next_oct)
                .expect("wlan0 OFFER");
        assert_eq!(ip2, GUEST_WIFI_IP);
    }

    #[test]
    fn arp_answers_gateway_and_dns_but_ignores_guest_dad() {
        let make_arp_req = |tpa: [u8; 4]| {
            let mut f = vec![0u8; 42];
            f[0..6].copy_from_slice(&[0xFF; 6]);
            f[6..12].copy_from_slice(&[0x02, 0, 0, 0, 0, 0]);
            f[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
            f[14..16].copy_from_slice(&1u16.to_be_bytes());
            f[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
            f[18] = 6;
            f[19] = 4;
            f[20..22].copy_from_slice(&1u16.to_be_bytes());
            f[22..28].copy_from_slice(&[0x02, 0, 0, 0, 0, 0]);
            f[28..32].copy_from_slice(&[0, 0, 0, 0]);
            f[38..42].copy_from_slice(&tpa);
            f
        };

        assert!(handle_arp_frame(&make_arp_req(HOST_GW_IP)).is_some());
        assert!(handle_arp_frame(&make_arp_req(HOST_DNS_IP)).is_some());
        assert!(handle_arp_frame(&make_arp_req(GUEST_WIFI_IP)).is_none());
        assert!(handle_arp_frame(&make_arp_req(GUEST_IP)).is_none());
    }

    #[test]
    fn ipv4_udp_frame_has_valid_header_checksum() {
        let frame = build_ipv4_udp_frame(
            HOST_GW_MAC,
            GUEST_MAC,
            HOST_DNS_IP,
            GUEST_WIFI_IP,
            53,
            54321,
            b"hello",
            42,
        );
        assert_eq!(frame.len(), 14 + 20 + 8 + 5);
        // Checksum over valid IPv4 header (including checksum field) must equal 0
        assert_eq!(internet_checksum(&frame[14..34]), 0);
    }
}
