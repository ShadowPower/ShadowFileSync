//! On-demand LAN peer discovery combining v2 UDP multicast/broadcast beacons (`SFS2`)
//! and lightweight mDNS (`_shadowfilesync._tcp.local.`), with host network interface
//! injection for Android 11+ SELinux compatibility.
use crate::platform::MutexExt;
use serde::{Deserialize, Serialize};
use sfs_protocol::identity::{DeviceForm, PeerOs};
use sfs_protocol::wire::{PROTOCOL_VERSION, local_capabilities};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_TCP_PORT: u16 = 47621;
pub const BEACON_UDP_PORT: u16 = 47620;
const BEACON_MCAST_V4: Ipv4Addr = Ipv4Addr::new(239, 255, 77, 88);
const MDNS_MCAST_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const BEACON_MAGIC: &[u8; 4] = b"SFS2";
const PEER_TTL: Duration = Duration::from_secs(8);

/// Optional host-injected `(local_ipv4, broadcast_ipv4)` pairs (critical on Android 11+
/// where SELinux restricts netlink/getifaddrs for non-system apps).
static EXTERNAL_IFACES: LazyLock<RwLock<Vec<(Ipv4Addr, Ipv4Addr)>>> =
    LazyLock::new(|| RwLock::new(Vec::new()));
static EXTERNAL_IFACES_GEN: AtomicU64 = AtomicU64::new(0);

pub fn set_external_ipv4_interfaces(ifaces: Vec<(Ipv4Addr, Ipv4Addr)>) {
    *EXTERNAL_IFACES.write().unwrap_or_else(|e| e.into_inner()) = ifaces;
    EXTERNAL_IFACES_GEN.fetch_add(1, Relaxed);
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BeaconPacket {
    v: u8,
    caps: u64,
    id: String,
    name: String,
    os: PeerOs,
    #[serde(default)]
    form: DeviceForm,
    port: u16,
    addrs: Vec<String>,
    #[serde(default)]
    bye: bool,
}

#[derive(Clone, Debug)]
pub struct DiscoveredPeer {
    pub device_id: String,
    pub device_name: String,
    pub os: PeerOs,
    pub form: DeviceForm,
    pub tcp_port: u16,
    pub addrs: Vec<SocketAddr>,
    pub last_seen: Instant,
    pub capabilities: u64,
}

#[derive(Clone)]
pub struct LocalAdvertisement {
    pub device_id: String,
    pub device_name: String,
    pub os: PeerOs,
    pub form: DeviceForm,
    pub tcp_port: u16,
}

/// Active LAN discovery handle. Dropping stops all beacon/mDNS threads and sends BYE.
pub struct DiscoveryHandle {
    stop: Arc<AtomicBool>,
    peers: Arc<Mutex<HashMap<String, DiscoveredPeer>>>,
    adv: Arc<Mutex<LocalAdvertisement>>,
    threads: Vec<JoinHandle<()>>,
}

impl DiscoveryHandle {
    pub fn start(adv: LocalAdvertisement) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let peers = Arc::new(Mutex::new(HashMap::new()));
        let adv = Arc::new(Mutex::new(adv));
        let mut threads = Vec::new();

        {
            let stop = stop.clone();
            let peers = peers.clone();
            let adv = adv.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name("peer-beacon".into())
                .spawn(move || run_beacon_loop(stop, peers, adv))
            {
                threads.push(h);
            }
        }

        {
            let stop = stop.clone();
            let peers = peers.clone();
            let adv = adv.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name("peer-mdns".into())
                .spawn(move || run_mdns_loop(stop, peers, adv))
            {
                threads.push(h);
            }
        }

        Self {
            stop,
            peers,
            adv,
            threads,
        }
    }

    pub fn update_device_name(&self, name: String) {
        self.adv.lock_ok().device_name = name;
    }

    /// Inject a peer discovered by platform-native discovery (e.g. Android NsdManager).
    pub fn inject_peer(
        &self,
        device_id: String,
        device_name: String,
        os: PeerOs,
        form: DeviceForm,
        tcp_port: u16,
        addrs: Vec<SocketAddr>,
    ) {
        let my_id = self.adv.lock_ok().device_id.clone();
        if device_id.is_empty() || device_id == my_id || tcp_port == 0 {
            return;
        }
        let mut map = self.peers.lock_ok();
        merge_peer(
            &mut map,
            device_id,
            device_name,
            os,
            form,
            tcp_port,
            local_capabilities(),
            addrs,
        );
    }

    pub fn snapshot(&self) -> Vec<DiscoveredPeer> {
        let now = Instant::now();
        let mut map = self.peers.lock_ok();
        map.retain(|_, p| now.duration_since(p.last_seen) <= PEER_TTL);
        let mut list: Vec<_> = map.values().cloned().collect();
        list.sort_by(|a, b| {
            a.device_name
                .to_lowercase()
                .cmp(&b.device_name.to_lowercase())
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        list
    }

    pub fn find_by_id(&self, device_id: &str) -> Option<DiscoveredPeer> {
        let now = Instant::now();
        let mut map = self.peers.lock_ok();
        map.retain(|_, p| now.duration_since(p.last_seen) <= PEER_TTL);
        map.get(device_id).cloned()
    }
}

impl Drop for DiscoveryHandle {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

fn bind_reusable_udp(port: u16, multicast: Option<Ipv4Addr>) -> std::io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_reuse_address(true);
    #[cfg(unix)]
    let _ = sock.set_reuse_port(true);
    let _ = sock.set_broadcast(true);
    let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    sock.bind(&addr.into())?;
    let udp: UdpSocket = sock.into();
    let _ = udp.set_read_timeout(Some(Duration::from_millis(120)));
    if let Some(group) = multicast {
        let _ = udp.set_multicast_loop_v4(true);
        let _ = udp.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED);
        for ip in local_ipv4_addrs() {
            let _ = udp.join_multicast_v4(&group, &ip);
        }
    }
    Ok(udp)
}

fn encode_beacon(adv: &LocalAdvertisement, bye: bool) -> Vec<u8> {
    let ips: Vec<String> = local_lan_ips()
        .into_iter()
        .take(8)
        .map(|ip| ip.to_string())
        .collect();
    let pkt = BeaconPacket {
        v: PROTOCOL_VERSION,
        caps: local_capabilities(),
        id: adv.device_id.clone(),
        name: adv.device_name.clone(),
        os: adv.os,
        form: adv.form,
        port: adv.tcp_port,
        addrs: ips,
        bye,
    };
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(BEACON_MAGIC);
    if let Ok(json) = serde_json::to_vec(&pkt) {
        out.extend_from_slice(&json);
    }
    out
}

fn send_beacon(sock: &UdpSocket, payload: &[u8]) {
    let mcast = SocketAddrV4::new(BEACON_MCAST_V4, BEACON_UDP_PORT);
    let _ = sock.send_to(payload, mcast);
    let bcast = SocketAddrV4::new(Ipv4Addr::BROADCAST, BEACON_UDP_PORT);
    let _ = sock.send_to(payload, bcast);
    for baddr in local_broadcast_v4() {
        let _ = sock.send_to(payload, SocketAddrV4::new(baddr, BEACON_UDP_PORT));
    }
}

fn run_beacon_loop(
    stop: Arc<AtomicBool>,
    peers: Arc<Mutex<HashMap<String, DiscoveredPeer>>>,
    adv: Arc<Mutex<LocalAdvertisement>>,
) {
    let recv_sock = bind_reusable_udp(BEACON_UDP_PORT, Some(BEACON_MCAST_V4))
        .or_else(|_| UdpSocket::bind("0.0.0.0:0"));
    let Ok(sock) = recv_sock else {
        return;
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(120)));

    let mut next_send = Instant::now();
    let mut burst = 3u8;
    let mut last_gen = EXTERNAL_IFACES_GEN.load(Relaxed);
    let mut buf = [0u8; 2048];

    while !stop.load(Relaxed) {
        let cur_gen = EXTERNAL_IFACES_GEN.load(Relaxed);
        if cur_gen != last_gen {
            last_gen = cur_gen;
            for ip in local_ipv4_addrs() {
                let _ = sock.join_multicast_v4(&BEACON_MCAST_V4, &ip);
            }
            burst = 3;
            next_send = Instant::now();
        }
        let now = Instant::now();
        if now >= next_send {
            peers
                .lock_ok()
                .retain(|_, peer| now.duration_since(peer.last_seen) <= PEER_TTL);
            let snap = adv.lock_ok().clone();
            let bytes = encode_beacon(&snap, false);
            send_beacon(&sock, &bytes);
            if burst > 1 {
                burst -= 1;
                next_send = now + Duration::from_millis(250);
            } else {
                next_send = now + Duration::from_millis(1500);
            }
        }

        if let Ok((n, src)) = sock.recv_from(&mut buf)
            && n > 4
            && &buf[..4] == BEACON_MAGIC
            && let Ok(pkt) = serde_json::from_slice::<BeaconPacket>(&buf[4..n])
        {
            if pkt.v != PROTOCOL_VERSION {
                continue;
            }
            let my_id = adv.lock_ok().device_id.clone();
            if pkt.id.is_empty() || pkt.id == my_id || pkt.port == 0 {
                continue;
            }
            let mut map = peers.lock_ok();
            if pkt.bye {
                map.remove(&pkt.id);
                continue;
            }
            let mut candidate_addrs = Vec::new();
            candidate_addrs.push(SocketAddr::new(src.ip(), pkt.port));
            for raw in &pkt.addrs {
                if let Ok(ip) = raw.parse::<IpAddr>()
                    && !ip.is_unspecified()
                {
                    let sa = SocketAddr::new(ip, pkt.port);
                    if !candidate_addrs.contains(&sa) {
                        candidate_addrs.push(sa);
                    }
                }
            }
            merge_peer(
                &mut map,
                pkt.id,
                pkt.name,
                pkt.os,
                pkt.form,
                pkt.port,
                pkt.caps,
                candidate_addrs,
            );
        }
    }

    let snap = adv.lock_ok().clone();
    let bye = encode_beacon(&snap, true);
    send_beacon(&sock, &bye);
}

const MAX_DISCOVERED_PEERS: usize = 128;

#[allow(clippy::too_many_arguments)]
fn merge_peer(
    map: &mut HashMap<String, DiscoveredPeer>,
    device_id: String,
    device_name: String,
    os: PeerOs,
    form: DeviceForm,
    tcp_port: u16,
    capabilities: u64,
    new_addrs: Vec<SocketAddr>,
) {
    let now = Instant::now();
    if !map.contains_key(&device_id)
        && map.len() >= MAX_DISCOVERED_PEERS
        && let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, p)| p.last_seen)
            .map(|(k, _)| k.clone())
    {
        map.remove(&oldest_key);
    }
    let entry = map
        .entry(device_id.clone())
        .or_insert_with(|| DiscoveredPeer {
            device_id,
            device_name: device_name.clone(),
            os,
            form,
            tcp_port,
            addrs: Vec::new(),
            last_seen: now,
            capabilities,
        });
    if !device_name.is_empty() {
        entry.device_name = device_name;
    }
    if os != PeerOs::Other {
        entry.os = os;
    }
    if form != DeviceForm::Other {
        entry.form = if entry.os.is_mobile() && form == DeviceForm::Desktop {
            DeviceForm::Phone
        } else {
            form
        };
    }
    entry.tcp_port = tcp_port;
    entry.capabilities = capabilities;
    entry.last_seen = now;
    let mut addresses = Vec::with_capacity(12);
    for addr in new_addrs.into_iter().chain(entry.addrs.iter().copied()) {
        if addr.port() == tcp_port && !addresses.contains(&addr) {
            addresses.push(addr);
            if addresses.len() == 12 {
                break;
            }
        }
    }
    entry.addrs = addresses;
}

// --- Lightweight mDNS responder & querier (`_shadowfilesync._tcp.local.`) ---

const MDNS_SERVICE: &str = "_shadowfilesync._tcp.local";

fn encode_dns_name(out: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let b = label.as_bytes();
        let len = b.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(&b[..len]);
    }
    out.push(0);
}

fn build_mdns_query() -> Vec<u8> {
    let mut pkt = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    encode_dns_name(&mut pkt, MDNS_SERVICE);
    pkt.extend_from_slice(&12u16.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt
}

fn build_mdns_response(adv: &LocalAdvertisement, ttl: u32) -> Vec<u8> {
    let instance = format!(
        "sfs-{}.{MDNS_SERVICE}",
        &adv.device_id[..adv.device_id.len().min(12)]
    );
    let host_target = format!(
        "sfs-{}.local",
        &adv.device_id[..adv.device_id.len().min(12)]
    );
    let ips = local_ipv4_addrs();
    let answer_count = (3 + ips.len().min(4)) as u16;
    let mut pkt = vec![0, 0, 0x84, 0x00, 0, 0];
    pkt.extend_from_slice(&answer_count.to_be_bytes());
    pkt.extend_from_slice(&[0, 0, 0, 0]);

    // 1. PTR
    encode_dns_name(&mut pkt, MDNS_SERVICE);
    pkt.extend_from_slice(&12u16.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&ttl.to_be_bytes());
    let mut rdata = Vec::new();
    encode_dns_name(&mut rdata, &instance);
    pkt.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    pkt.extend_from_slice(&rdata);

    // 2. SRV
    encode_dns_name(&mut pkt, &instance);
    pkt.extend_from_slice(&33u16.to_be_bytes());
    pkt.extend_from_slice(&0x8001u16.to_be_bytes());
    pkt.extend_from_slice(&ttl.to_be_bytes());
    let mut srv = Vec::new();
    srv.extend_from_slice(&0u16.to_be_bytes());
    srv.extend_from_slice(&0u16.to_be_bytes());
    srv.extend_from_slice(&adv.tcp_port.to_be_bytes());
    encode_dns_name(&mut srv, &host_target);
    pkt.extend_from_slice(&(srv.len() as u16).to_be_bytes());
    pkt.extend_from_slice(&srv);

    // 3. TXT
    encode_dns_name(&mut pkt, &instance);
    pkt.extend_from_slice(&16u16.to_be_bytes());
    pkt.extend_from_slice(&0x8001u16.to_be_bytes());
    pkt.extend_from_slice(&ttl.to_be_bytes());
    let mut txt = Vec::new();
    for kv in [
        format!("id={}", adv.device_id),
        format!("name={}", adv.device_name),
        format!("os={}", adv.os.label().to_lowercase()),
        format!("form={}", adv.form.wire_str()),
        format!("port={}", adv.tcp_port),
        format!("v={PROTOCOL_VERSION}"),
    ] {
        let b = kv.as_bytes();
        let len = b.len().min(255);
        txt.push(len as u8);
        txt.extend_from_slice(&b[..len]);
    }
    pkt.extend_from_slice(&(txt.len() as u16).to_be_bytes());
    pkt.extend_from_slice(&txt);

    // 4. A records
    for ip in ips.into_iter().take(4) {
        encode_dns_name(&mut pkt, &host_target);
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&0x8001u16.to_be_bytes());
        pkt.extend_from_slice(&ttl.to_be_bytes());
        pkt.extend_from_slice(&4u16.to_be_bytes());
        pkt.extend_from_slice(&ip.octets());
    }
    pkt
}

fn read_dns_name(pkt: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut jumped = false;
    let mut end_pos = pos;
    let mut depth = 0usize;
    loop {
        if pos >= pkt.len() || depth > 32 {
            return None;
        }
        let len = pkt[pos];
        if len == 0 {
            if !jumped {
                end_pos = pos + 1;
            }
            break;
        }
        if len & 0xc0 == 0xc0 {
            if pos + 1 >= pkt.len() {
                return None;
            }
            let ptr = (((len & 0x3f) as usize) << 8) | (pkt[pos + 1] as usize);
            if !jumped {
                end_pos = pos + 2;
                jumped = true;
            }
            pos = ptr;
            depth += 1;
            continue;
        }
        let llen = len as usize;
        pos += 1;
        if pos + llen > pkt.len() {
            return None;
        }
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(&String::from_utf8_lossy(&pkt[pos..pos + llen]));
        pos += llen;
        if !jumped {
            end_pos = pos;
        }
    }
    Some((out, end_pos))
}

type ParsedMdnsRecord = (String, String, PeerOs, DeviceForm, u16, Vec<SocketAddr>);

#[derive(Debug, PartialEq, Eq)]
enum MdnsEvent {
    Announce(ParsedMdnsRecord),
    Goodbye {
        device_id: String,
        short_prefix: Option<String>,
    },
}

fn extract_sfs_instance_prefix(name: &str) -> Option<String> {
    let label = name.split('.').next()?;
    let prefix = label.strip_prefix("sfs-")?;
    (!prefix.is_empty()).then(|| prefix.to_owned())
}

fn parse_mdns_packet(pkt: &[u8], src_ip: IpAddr) -> Option<(bool, Option<MdnsEvent>)> {
    if pkt.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    let is_response = flags & 0x8000 != 0;
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let nscount = u16::from_be_bytes([pkt[8], pkt[9]]) as usize;
    let arcount = u16::from_be_bytes([pkt[10], pkt[11]]) as usize;

    let mut pos = 12;
    let mut wants_us = false;
    for _ in 0..qdcount {
        let (name, next) = read_dns_name(pkt, pos)?;
        pos = next;
        if pos + 4 > pkt.len() {
            return None;
        }
        pos += 4;
        if name.eq_ignore_ascii_case(MDNS_SERVICE) {
            wants_us = true;
        }
    }

    if !is_response {
        return Some((wants_us, None));
    }

    let mut dev_id = String::new();
    let mut dev_name = String::new();
    let mut os = PeerOs::Other;
    let mut form = DeviceForm::Desktop;
    let mut port = 0u16;
    let mut proto_v = 0u8;
    let mut ips: Vec<IpAddr> = vec![src_ip];
    let mut saw_service = false;
    let mut is_goodbye = false;
    let mut short_prefix: Option<String> = None;

    for _ in 0..(ancount + nscount + arcount).min(64) {
        let (name, next) = read_dns_name(pkt, pos)?;
        pos = next;
        if pos + 10 > pkt.len() {
            break;
        }
        let rtype = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let ttl = u32::from_be_bytes([pkt[pos + 4], pkt[pos + 5], pkt[pos + 6], pkt[pos + 7]]);
        let rdlen = u16::from_be_bytes([pkt[pos + 8], pkt[pos + 9]]) as usize;
        pos += 10;
        if pos + rdlen > pkt.len() {
            break;
        }
        let rdata_start = pos;
        let rdata = &pkt[pos..pos + rdlen];
        pos += rdlen;

        if name.to_ascii_lowercase().ends_with(MDNS_SERVICE) {
            saw_service = true;
            if ttl == 0 {
                is_goodbye = true;
                if short_prefix.is_none() {
                    short_prefix = extract_sfs_instance_prefix(&name);
                }
                if rtype == 12
                    && short_prefix.is_none()
                    && let Some((target, _)) = read_dns_name(pkt, rdata_start)
                {
                    short_prefix = extract_sfs_instance_prefix(&target);
                }
            }
            if rtype == 33 && rdata.len() >= 6 {
                port = u16::from_be_bytes([rdata[4], rdata[5]]);
            } else if rtype == 16 {
                let mut tpos = 0;
                while tpos < rdata.len() {
                    let l = rdata[tpos] as usize;
                    tpos += 1;
                    if tpos + l > rdata.len() {
                        break;
                    }
                    if let Ok(s) = std::str::from_utf8(&rdata[tpos..tpos + l])
                        && let Some((k, v)) = s.split_once('=')
                    {
                        match k {
                            "id" => dev_id = v.to_owned(),
                            "name" => dev_name = v.to_owned(),
                            "os" => os = PeerOs::from_wire_str(v),
                            "form" => form = DeviceForm::from_wire_str(v),
                            "v" => {
                                if let Ok(ver) = v.parse::<u8>() {
                                    proto_v = ver;
                                }
                            }
                            "port" => {
                                if let Ok(p) = v.parse::<u16>() {
                                    port = p;
                                }
                            }
                            _ => {}
                        }
                    }
                    tpos += l;
                }
            }
        } else if rtype == 1 && rdlen == 4 && name.starts_with("sfs-") && ttl > 0 {
            let ip = IpAddr::V4(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]));
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }

    if saw_service && is_goodbye {
        if !dev_id.is_empty() || short_prefix.is_some() {
            return Some((
                wants_us,
                Some(MdnsEvent::Goodbye {
                    device_id: dev_id,
                    short_prefix,
                }),
            ));
        }
        return Some((wants_us, None));
    }

    if saw_service && !dev_id.is_empty() && port != 0 && proto_v == PROTOCOL_VERSION {
        let addrs = ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect();
        Some((
            wants_us,
            Some(MdnsEvent::Announce((
                dev_id, dev_name, os, form, port, addrs,
            ))),
        ))
    } else {
        Some((wants_us, None))
    }
}

fn apply_mdns_event(peers: &Mutex<HashMap<String, DiscoveredPeer>>, my_id: &str, event: MdnsEvent) {
    match event {
        MdnsEvent::Announce((id, name, os, form, port, addrs)) => {
            if id != my_id {
                let mut map = peers.lock_ok();
                merge_peer(
                    &mut map,
                    id,
                    name,
                    os,
                    form,
                    port,
                    local_capabilities(),
                    addrs,
                );
            }
        }
        MdnsEvent::Goodbye {
            device_id,
            short_prefix,
        } => {
            if !device_id.is_empty() {
                if device_id != my_id {
                    peers.lock_ok().remove(&device_id);
                }
            } else if let Some(prefix) = short_prefix {
                peers
                    .lock_ok()
                    .retain(|id, _| id == my_id || !id.starts_with(&prefix));
            }
        }
    }
}

fn run_mdns_loop(
    stop: Arc<AtomicBool>,
    peers: Arc<Mutex<HashMap<String, DiscoveredPeer>>>,
    adv: Arc<Mutex<LocalAdvertisement>>,
) {
    let Ok(sock) = bind_reusable_udp(MDNS_PORT, Some(MDNS_MCAST_V4)) else {
        return;
    };
    let mcast = SocketAddrV4::new(MDNS_MCAST_V4, MDNS_PORT);
    let query = build_mdns_query();
    let mut next_tick = Instant::now();
    let mut last_gen = EXTERNAL_IFACES_GEN.load(Relaxed);
    let mut buf = [0u8; 4096];

    while !stop.load(Relaxed) {
        let cur_gen = EXTERNAL_IFACES_GEN.load(Relaxed);
        if cur_gen != last_gen {
            last_gen = cur_gen;
            for ip in local_ipv4_addrs() {
                let _ = sock.join_multicast_v4(&MDNS_MCAST_V4, &ip);
            }
            next_tick = Instant::now();
        }
        let now = Instant::now();
        if now >= next_tick {
            peers
                .lock_ok()
                .retain(|_, peer| now.duration_since(peer.last_seen) <= PEER_TTL);
            let _ = sock.send_to(&query, mcast);
            let snap = adv.lock_ok().clone();
            let resp = build_mdns_response(&snap, 10);
            let _ = sock.send_to(&resp, mcast);
            next_tick = now + Duration::from_secs(2);
        }

        if let Ok((n, src)) = sock.recv_from(&mut buf)
            && let Some((wants_us, parsed)) = parse_mdns_packet(&buf[..n], src.ip())
        {
            if wants_us {
                let snap = adv.lock_ok().clone();
                let resp = build_mdns_response(&snap, 10);
                let _ = sock.send_to(&resp, mcast);
            }
            if let Some(event) = parsed {
                let my_id = adv.lock_ok().device_id.clone();
                apply_mdns_event(&peers, &my_id, event);
            }
        }
    }

    let snap = adv.lock_ok().clone();
    let bye = build_mdns_response(&snap, 0);
    let _ = sock.send_to(&bye, mcast);
}

// --- Local Network Interface Enumeration ---

pub fn local_lan_ips() -> Vec<IpAddr> {
    let mut out = Vec::new();
    for ip in local_ipv4_addrs() {
        out.push(IpAddr::V4(ip));
    }
    if out.is_empty()
        && let Some(ip) = primary_udp_probe_ip()
    {
        out.push(ip);
    }
    out
}

pub fn primary_lan_ip() -> Option<IpAddr> {
    let mut ips = local_lan_ips();
    ips.sort_by_key(|ip| crate::transport::addr_priority(SocketAddr::new(*ip, DEFAULT_TCP_PORT)));
    ips.into_iter().next()
}

fn primary_udp_probe_ip() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

fn local_ipv4_addrs() -> Vec<Ipv4Addr> {
    let mut result = Vec::new();
    for &(ip, _) in EXTERNAL_IFACES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
    {
        if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() && !result.contains(&ip)
        {
            result.push(ip);
        }
    }
    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                let flags = ifa.ifa_flags as i32;
                let up = (flags & libc::IFF_UP) != 0 && (flags & libc::IFF_LOOPBACK) == 0;
                if up
                    && !ifa.ifa_addr.is_null()
                    && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET
                {
                    let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let ip = Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
                    if !ip.is_loopback()
                        && !ip.is_unspecified()
                        && !ip.is_link_local()
                        && !result.contains(&ip)
                    {
                        result.push(ip);
                    }
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    if result.is_empty()
        && let Some(IpAddr::V4(ip)) = primary_udp_probe_ip()
    {
        result.push(ip);
    }
    result
}

fn local_broadcast_v4() -> Vec<Ipv4Addr> {
    let mut result = Vec::new();
    for &(_, bcast) in EXTERNAL_IFACES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
    {
        if !bcast.is_unspecified() && !bcast.is_loopback() && !result.contains(&bcast) {
            result.push(bcast);
        }
    }
    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                let flags = ifa.ifa_flags as i32;
                let ok = (flags & libc::IFF_UP) != 0
                    && (flags & libc::IFF_BROADCAST) != 0
                    && (flags & libc::IFF_LOOPBACK) == 0;
                if ok
                    && !ifa.ifa_addr.is_null()
                    && !ifa.ifa_netmask.is_null()
                    && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET
                {
                    let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let nm = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
                    let ip = u32::from_be(sa.sin_addr.s_addr);
                    let mask = u32::from_be(nm.sin_addr.s_addr);
                    let bcast = Ipv4Addr::from(ip | !mask);
                    if !bcast.is_unspecified() && !bcast.is_loopback() && !result.contains(&bcast) {
                        result.push(bcast);
                    }
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    if result.is_empty() {
        for ip in local_ipv4_addrs() {
            let o = ip.octets();
            let b = Ipv4Addr::new(o[0], o[1], o[2], 255);
            if !result.contains(&b) {
                result.push(b);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mdns_response_roundtrip_parses_android_and_desktop() {
        let adv = LocalAdvertisement {
            device_id: "0123456789abcdef0123456789abcdef".into(),
            device_name: "Pixel-9-Pro".into(),
            os: PeerOs::Android,
            form: DeviceForm::Phone,
            tcp_port: 47621,
        };
        let pkt = build_mdns_response(&adv, 10);
        let (wants_us, parsed) =
            parse_mdns_packet(&pkt, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 25))).unwrap();
        assert!(!wants_us);
        let Some(MdnsEvent::Announce((id, name, os, form, port, addrs))) = parsed else {
            panic!("expected MdnsEvent::Announce");
        };
        assert_eq!(id, adv.device_id);
        assert_eq!(name, "Pixel-9-Pro");
        assert_eq!(os, PeerOs::Android);
        assert_eq!(form, DeviceForm::Phone);
        assert_eq!(port, 47621);
        assert!(addrs.contains(&SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 25)),
            47621
        )));
    }

    #[test]
    fn mdns_goodbye_ttl_zero_immediately_evicts_peer() {
        let adv = LocalAdvertisement {
            device_id: "abcdef0123456789abcdef0123456789".into(),
            device_name: "Pixel-9-Pro".into(),
            os: PeerOs::Android,
            form: DeviceForm::Phone,
            tcp_port: 47621,
        };
        let peers = Mutex::new(HashMap::new());
        let src = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42));

        let announce_pkt = build_mdns_response(&adv, 10);
        let (_, event) = parse_mdns_packet(&announce_pkt, src).unwrap();
        apply_mdns_event(&peers, "local-self-id", event.unwrap());
        assert!(peers.lock_ok().contains_key(&adv.device_id));

        let bye_pkt = build_mdns_response(&adv, 0);
        let (_, bye_event) = parse_mdns_packet(&bye_pkt, src).unwrap();
        assert!(matches!(
            bye_event,
            Some(MdnsEvent::Goodbye { ref device_id, .. }) if device_id == &adv.device_id
        ));
        apply_mdns_event(&peers, "local-self-id", bye_event.unwrap());
        assert!(!peers.lock_ok().contains_key(&adv.device_id));
    }
}
