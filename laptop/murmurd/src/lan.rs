//! LAN fast-path: peer discovery over UDP broadcast, envelopes over a
//! direct TCP link — the same sealed `Envelope` JSON as the relay
//! transport, but commands never leave the subnet.
//!
//! Roles:
//!   - Every device *broadcasts* a sealed `LanBeacon{tcp_port}` — the
//!     envelope IS the authentication (only a family member can seal a
//!     frame that opens), so neither side needs a handshake.
//!   - On a valid beacon a *dialer* opens TCP to `beacon_ip:tcp_port`;
//!     the *listener* accepts. Laptops dial only `Phone` beacons and
//!     vice versa, so at most one direction connects per pair.
//!   - A live link registers itself via [`Shared::lan_adopt`]: `send()`
//!     gives `Route::Device(peer)` envelopes an early LAN copy while
//!     the relay copy follows — LAN wins on latency, the relay copy is
//!     deduped on receipt, and a dead link can never eat a command.
//!
//! Link liveness is detected by the reader hitting EOF / writer errors —
//! no heartbeat; the relay remains the long-lived control plane.

use crate::feature::Hub;
use crate::state::Shared;
use murmur_proto::{DeviceKind, Envelope, Message, Route};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

pub(crate) const BEACON_PORT: u16 = 17893;
pub(crate) const LINK_PORT: u16 = 17894;
/// Serverless pairing listener — fixed like the link port so a host
/// firewall has something stable to allow.
pub(crate) const PAIR_PORT: u16 = 17895;
const BEACON_EVERY: std::time::Duration = std::time::Duration::from_secs(4);
const DIAL_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// A peer someone discovered for us — UDP beacon or a relay-delivered
/// `LanBeacon` both land here; `dial_loop` does the connecting.
/// `peer: None` is a manual dial (`murmurctl dial`) — the id is
/// learned from the first openable frame instead, and the guards that
/// keep *discovered* hints LAN-scoped don't apply: the user naming an
/// address is the scoping. `trusted` marks addresses proven reachable
/// before (a remembered link, a manual dial): they skip the
/// in-local-subnet guard that keeps relay gossip LAN-scoped.
/// How a direct link was established — metadata for cost ordering and
/// ctl display, not behaviour: all direct links are the same TCP+sealed
/// envelope today, but the day BT/WebRTC arrives they slot in here
/// instead of forking the link machinery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// wifi/ethernet LAN — broadcast-discovered or manually dialed
    Lan,
    /// usb tethering — the gateway-dial path usbwatch drives
    Usb,
}

/// Which end of the socket we are. Simultaneous dials are legitimate
/// (both sides redial remembered addresses — the DHCP-change recovery
/// path), so a pair can hold two connections for a moment. Both sides
/// then close the same loser independently — the rule is mirror-
/// symmetric: the socket dialed by the smaller device id wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkDir {
    /// We accepted this socket — the peer dialed us.
    Inbound,
    /// We dialed this socket.
    Outbound,
}

/// The winner direction from my perspective: if the peer's id is the
/// smaller one, the surviving socket is the one *it* dialed — inbound
/// for me; otherwise the one I dialed.
pub fn winner_dir(me: murmur_proto::DeviceId, peer: murmur_proto::DeviceId) -> LinkDir {
    if peer < me {
        LinkDir::Inbound
    } else {
        LinkDir::Outbound
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DialHint {
    pub peer: Option<murmur_proto::DeviceId>,
    pub addr: std::net::IpAddr,
    pub port: u16,
    pub kind: DeviceKind,
    pub trusted: bool,
    pub transport: Transport,
}

pub async fn run(
    shared: Arc<Shared>,
    hub: Arc<Hub>,
    dial_rx: mpsc::UnboundedReceiver<DialHint>,
) -> anyhow::Result<()> {
    // A taken port must not kill the daemon — the relay stays the
    // control plane; LAN is a bonus fast-path only.
    let listener = match TcpListener::bind(("0.0.0.0", LINK_PORT)).await {
        Ok(l) => l,
        Err(e) => {
            warn!("lan: :{LINK_PORT} busy ({e}); fast-path disabled");
            std::future::pending::<()>().await;
            unreachable!();
        }
    };
    // SO_REUSEADDR: `murmurd join` listens for an inviter's pair beacon
    // on the same port — a second bind only works if this socket opted
    // in. Linux delivers broadcast datagrams to every bound socket, so
    // both readers see what they need.
    let beacon_bind = (|| -> std::io::Result<std::net::UdpSocket> {
        let s = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        s.set_reuse_address(true)?;
        s.bind(&SocketAddr::from(([0, 0, 0, 0], BEACON_PORT)).into())?;
        s.set_nonblocking(true)?;
        Ok(s.into())
    })()
    .and_then(UdpSocket::from_std);
    match beacon_bind {
        Ok(udp) => {
            udp.set_broadcast(true)?;
            info!("lan: beacon :{BEACON_PORT}, link :{LINK_PORT}");
            let udp = Arc::new(udp);
            tokio::spawn(beacon_send(shared.clone(), udp.clone()));
            tokio::spawn(beacon_recv(shared.clone(), udp));
        }
        Err(e) => warn!("lan: beacon off ({e}); inbound links still accepted"),
    }
    // Serverless families keep a permanent pair listener — a per-invite
    // bind made a second invite inside its TTL die with EADDRINUSE.
    if shared.cfg.family_kind == murmur_proto::FamilyKind::Serverless {
        match TcpListener::bind(("0.0.0.0", PAIR_PORT)).await {
            Ok(l) => {
                tokio::spawn(crate::pair::pair_listen(shared.clone(), l));
            }
            Err(e) => warn!("lan: pair :{PAIR_PORT} busy ({e}) — direct invites unreachable"),
        }
    }
    tokio::spawn(dial_loop(shared.clone(), hub.clone(), dial_rx));
    tokio::spawn(crate::usbwatch::run(shared.clone()));
    tokio::spawn(redial_loop(shared.clone()));
    seed_dialer(shared.clone());
    accept_loop(&shared, &hub, &listener).await
}

/// Dial `lan_seeds` — the inviter address(es) a join learned at pair
/// time. Discovery broadcast may never arrive on firewalled or
/// AP-isolated networks, yet the seed is a proven-reachable peer: keep
/// calling until the link lands or a boot window (~3min) expires.
/// The hint is marked `Phone` so the direction rule always lets us
/// initiate — the side holding the address is the side that must
/// call; a losing simultaneous dial is closed by the tie-break.
fn seed_dialer(shared: Arc<Shared>) {
    let seeds: Vec<(murmur_proto::DeviceId, std::net::IpAddr)> = shared
        .cfg
        .lan_seeds
        .iter()
        .filter_map(|s| {
            let (id, ip) = s.split_once('@')?;
            Some((id.parse().ok()?, ip.parse().ok()?))
        })
        .collect();
    if seeds.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for _ in 0..18 {
            let mut any_pending = false;
            for (id, ip) in &seeds {
                if shared.lan_peers().contains(id) {
                    continue;
                }
                any_pending = true;
                let _ = shared.lan_dial.send(DialHint {
                    peer: Some(*id),
                    addr: *ip,
                    port: LINK_PORT,
                    kind: DeviceKind::Phone,
                    trusted: true,
                    transport: Transport::Lan,
                });
            }
            if !any_pending {
                break;
            }
            tokio::time::sleep(DIAL_EVERY).await;
        }
    });
}

/// Periodic sealed-beacon broadcast — proves family membership to anyone
/// listening on the subnet.
///
/// Targets every interface's *directed* broadcast (192.168.31.255-style)
/// plus the limited one: under a full-tunnel VPN `255.255.255.255`
/// routes into the tunnel and never reaches the LAN, while directed
/// broadcasts follow each interface's own subnet route.
async fn beacon_send(shared: Arc<Shared>, udp: Arc<UdpSocket>) -> anyhow::Result<()> {
    let mut tick = tokio::time::interval(BEACON_EVERY);
    loop {
        tick.tick().await;
        let beacon = Message::LanBeacon {
            tcp_port: LINK_PORT,
            kind: DeviceKind::Laptop,
            lan_addr: lan_ipv4().map(|a| a.to_string()),
        };
        let env = Envelope::seal(
            shared.id,
            Route::All,
            shared.next_seq(),
            &shared.keys.read().unwrap().current,
            &beacon,
        )?;
        let bytes = env.to_json().into_bytes();
        let _ = udp.send_to(&bytes, ("255.255.255.255", BEACON_PORT)).await;
        for bcast in broadcast_addrs() {
            let _ = udp.send_to(&bytes, (bcast, BEACON_PORT)).await;
        }
        // The same beacon rides the relay — APs frequently suppress
        // client broadcast entirely, and a relay copy makes discovery
        // independent of L2 quirks.
        let _ = shared.send(Route::All, &beacon);
    }
}

/// Directed broadcast addresses of all non-loopback IPv4 interfaces —
/// empty on any error (the limited broadcast still goes out).
pub(crate) fn broadcast_addrs() -> Vec<std::net::Ipv4Addr> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    ifaces
        .iter()
        .filter(|i| physical(&i.name))
        .filter_map(|i| match &i.addr {
            if_addrs::IfAddr::V4(v4) if !v4.is_loopback() => v4.broadcast,
            _ => None,
        })
        .collect()
}

/// Tunnel/overlay/bridge interfaces are not "the LAN" — a peer's
/// advertised 10.x CGNAT address must not dial into tun0, and a dead
/// virbr0 is never what the LAN peer can reach us on.
fn physical(name: &str) -> bool {
    const VIRTUAL: &[&str] = &[
        "tun", "tap", "wg", "ppp", "ippp", "tailscale", "ts-", "zt", "nord", "proton",
        "virbr", "docker", "br-", "veth", "vmnet", "lxc", "podman", "cni", "flannel",
        "kube", "vboxnet",
    ];
    if VIRTUAL.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    // A bridge that exists but is down still owns an address — and would
    // win find_map ordering over the real interface.
    match std::fs::read_to_string(format!("/sys/class/net/{name}/operstate")) {
        Ok(s) => matches!(s.trim(), "up" | "unknown"),
        Err(_) => true,
    }
}

/// First non-loopback, non-link-local IPv4 on a physical interface —
/// the address we advertise in beacons for peers to dial back to.
pub(crate) fn lan_ipv4() -> Option<std::net::Ipv4Addr> {
    if_addrs::get_if_addrs()
        .ok()?
        .iter()
        .filter(|i| physical(&i.name))
        .find_map(|i| match &i.addr {
            if_addrs::IfAddr::V4(v4)
                if !v4.is_loopback() && !v4.ip.is_link_local() =>
            {
                Some(v4.ip)
            }
            _ => None,
        })
}

/// Is `ip` inside any *physical* interface's IPv4 subnet? Relay
/// beacons are global — this keeps the dial strictly LAN-scoped and
/// keeps tunnel subnets from matching an unreachable address.
fn in_local_subnet(ip: std::net::IpAddr) -> bool {
    let std::net::IpAddr::V4(ip) = ip else { return false };
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return false;
    };
    ifaces.iter().filter(|i| physical(&i.name)).any(|i| match &i.addr {
        if_addrs::IfAddr::V4(v4) if !v4.is_loopback() => {
            ipv4_in_subnet(ip, v4.ip, v4.netmask)
        }
        _ => false,
    })
}

/// UDP → decode → open (auth) → dial. A beacon that can't be opened is
/// dropped — a forged broadcast just doesn't go anywhere. A transient
/// socket error must not kill discovery — keep listening.
async fn beacon_recv(shared: Arc<Shared>, udp: Arc<UdpSocket>) -> anyhow::Result<()> {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let (n, src) = match udp.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                warn!("lan: beacon recv: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
        };
        let Ok(env) = Envelope::from_json(std::str::from_utf8(&buf[..n]).unwrap_or("")) else {
            continue;
        };
        if env.from == shared.id || env.proto_mismatch() {
            if env.proto_mismatch() {
                shared.note_proto(env.from, env.v);
            }
            continue;
        }
        let Ok(Message::LanBeacon { tcp_port, kind, .. }) =
            env.open(&shared.keys.read().unwrap().current)
        else {
            continue;
        };
        let _ = shared.lan_dial.send(DialHint {
            peer: Some(env.from),
            addr: src.ip(),
            port: tcp_port,
            kind,
            trusted: false,
                transport: crate::lan::Transport::Lan,
        });
    }
}

pub(crate) fn ipv4_in_subnet(
    candidate: std::net::Ipv4Addr,
    interface: std::net::Ipv4Addr,
    netmask: std::net::Ipv4Addr,
) -> bool {
    let mask = u32::from(netmask);
    (u32::from(interface) & mask) == (u32::from(candidate) & mask)
}

/// Deterministic gate for one discovered peer candidate. Everything here
/// is deliberately side-effect-free except consuming the one-shot
/// instant-redial marker at exactly the same point the old inline logic
/// did — pinning this function pins the dial policy, not socket timing.
pub(crate) fn peer_dial_permitted(
    shared: &Shared,
    peer: murmur_proto::DeviceId,
    kind: DeviceKind,
    addr: SocketAddr,
    trusted: bool,
    last_dial: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    // A revoked device keeps beaconing until its owner notices — dialing
    // it is pure churn: the link can't ever validate.
    if shared.keys.read().unwrap().revoked.contains(&peer) {
        return false;
    }
    if kind != DeviceKind::Phone && shared.id > peer {
        return false; // the lower-id side initiates
    }
    // Skip only when the *winner-direction* link is already up: a loser-
    // direction registration is transient by design and must not starve
    // the surviving socket.
    let winner_up = {
        let lan = shared.lan.lock().unwrap();
        matches!(lan.get(&peer), Some((_, _, d, _)) if *d == winner_dir(shared.id, peer))
    };
    if winner_up || (!trusted && !in_local_subnet(addr.ip())) {
        return false;
    }
    // A link that just died gets one immediate redial — the fast path
    // should come back now, not a rate-limit window later.
    if !shared.lan_redial_pending(&peer)
        && last_dial.is_some_and(|t| now - t < DIAL_EVERY)
    {
        return false;
    }
    true
}

/// Per-candidate backoff: the base cadence doubles on each consecutive
/// unanswered dial, capped — a sleeping phone or a dead DHCP
/// reassignment must not be hammered at full rate for hours, but a
/// fresh link loss always starts at the fast cadence again (the fail
/// counter resets the moment the peer is linked).
pub(crate) fn dial_interval(fails: u32) -> std::time::Duration {
    let shift = fails.min(4);
    DIAL_EVERY * (1u32 << shift)
}

/// One dialer for both discovery paths — UDP beacons and relay-delivered
/// `LanBeacon`s end up here. A request is skipped when the peer is
/// already linked or its address isn't in any local subnet (a relay
/// beacon can legitimately arrive from another network — that's not
/// a LAN peer for us). Per-peer rate-limit covers beacon bursts.
///
/// Dial direction is deterministic so a pair never holds two
/// connections: phones only listen, so a laptop always calls a phone;
/// between two dialing-capable nodes the lower device id calls.
async fn dial_loop(
    shared: Arc<Shared>,
    hub: Arc<Hub>,
    mut rx: mpsc::UnboundedReceiver<DialHint>,
) {
    // Rate-limit per (peer, addr): a dead candidate must not pace its
    // siblings — transports race each other, not queue behind a corpse.
    let mut last_dial: std::collections::HashMap<
        (Option<murmur_proto::DeviceId>, SocketAddr),
        std::time::Instant,
    > = std::collections::HashMap::new();
    // Consecutive unanswered dials per candidate — backs the interval
    // off exponentially. Reset for the whole peer the moment any link
    // to it validates: recovery must be fast, only corpses are patient.
    let mut dial_fails: std::collections::HashMap<
        (Option<murmur_proto::DeviceId>, SocketAddr),
        u32,
    > = std::collections::HashMap::new();
    while let Some(hint) = rx.recv().await {
        if let Some(peer) = hint.peer {
            if shared.lan_peers().contains(&peer) {
                dial_fails.retain(|(p, _), _| *p != Some(peer));
            }
            let key = (hint.peer, SocketAddr::new(hint.addr, hint.port));
            let now = std::time::Instant::now();
            if !peer_dial_permitted(
                &shared,
                peer,
                hint.kind,
                key.1,
                hint.trusted,
                last_dial.get(&key).copied(),
                now,
            ) {
                continue;
            }
            // Exponential patience on top of the base rate limit: once
            // this candidate has gone unanswered a few times, it cools
            // toward minutes instead of staying on the 10s cadence.
            let fails = dial_fails.get(&key).copied().unwrap_or(0);
            if last_dial
                .get(&key)
                .is_some_and(|t| now - *t < dial_interval(fails))
            {
                continue;
            }
            last_dial.insert(key, now);
            *dial_fails.entry(key).or_insert(0) += 1;
        }
        let addr = SocketAddr::new(hint.addr, hint.port);
        // Each connect runs in its own task with a hard timeout: a dead
        // candidate (isolated-AP wifi, stale rendezvous, killed adb
        // forward) can stall nothing — candidates race in parallel and
        // the first validated socket adopts.
        let shared2 = shared.clone();
        let hub2 = hub.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(
                std::time::Duration::from_secs(4),
                TcpStream::connect(addr),
            )
            .await
            {
                Ok(Ok(s)) => {
                    let _ = s.set_nodelay(true);
                    match hint.peer {
                        Some(peer) => info!("lan: dialed {addr} ({peer})"),
                        None => info!("lan: dialed {addr} (manual)"),
                    }
                    spawn_link(&shared2, &hub2, s, hint.transport, LinkDir::Outbound);
                }
                Ok(Err(e)) => debug!("lan: dial {addr}: {e}"),
                Err(_) => debug!("lan: dial {addr}: connect timeout"),
            }
        });
    }
}

/// Redial remembered peers without waiting for a beacon — the only
/// way a link comes back on networks where broadcast can't pass
/// (guest Wi-Fi, isolated VLANs). One gentle retry per peer per
/// interval; `dial_loop`'s per-peer rate limit absorbs duplicates
/// when beacons do arrive.
async fn redial_loop(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(DIAL_EVERY);
    loop {
        tick.tick().await;
        let linked: std::collections::HashSet<_> = {
            let lan = shared.lan.lock().unwrap();
            lan.iter()
                .filter(|(p, (_, _, d, _))| *d == winner_dir(shared.id, **p))
                .map(|(p, _)| *p)
                .collect()
        };
        let roster = shared.roster.lock().unwrap().clone();
        for (peer, addrs) in shared.lan_addrs() {
            if linked.contains(&peer) {
                continue;
            }
            // A device dropped from the roster must not be redialed
            // from the stale address cache — failed pairings register
            // members whose joiner never came back, and every redial
            // to such a phantom is a socket the real peer has to
            // tie-break away.
            let kind = match roster.get(&peer) {
                Some(m) => m.kind,
                None => continue,
            };
            // Every remembered candidate gets a slot — transports are
            // raced in parallel, first validated socket wins.
            for addr in addrs {
                let _ = shared.lan_dial.send(DialHint {
                    peer: Some(peer),
                    addr: addr.ip(),
                    port: addr.port(),
                    kind,
                    trusted: true,
                    transport: Transport::Lan,
                });
            }
        }
    }
}

/// Accept inbound links (a phone dialing us). Transient accept errors
/// (fd pressure, …) must not take the daemon down — retry briefly.
async fn accept_loop(shared: &Arc<Shared>, hub: &Arc<Hub>, listener: &TcpListener) -> anyhow::Result<()> {
    loop {
        match listener.accept().await {
            Ok((s, addr)) => {
                let _ = s.set_nodelay(true);
                info!("lan: accepted {addr}");
                spawn_link(shared, hub, s, Transport::Lan, LinkDir::Inbound); // acceptor: usb inference happens dial-side, laptops dial phones
            }
            Err(e) => {
                warn!("lan: accept: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

/// How long a fresh link may stay unvalidated — producing no frame
/// that opens with the family key — before it is dropped. A genuine
/// peer answers within seconds; a dead end (stale DHCP address, a
/// subnet collision into a VPN) never does.
const VERIFY_AFTER: std::time::Duration = std::time::Duration::from_secs(25);

/// Split the socket: writer drains the per-link envelope queue; reader
/// opens + dispatches. Either ending tears the link down.
///
/// Dialed or accepted, a link is adopted only once a frame from the far
/// end opens with the family key. A TCP handshake proves nothing — a
/// VPN TUN (sing-box & co.) completes it locally for any address and
/// resets a moment later — and adopting early flashed the peer
/// "online" with its stale cached state.
///
/// Every link starts by sending a sealed beacon — the peer gets proof
/// of family instantly instead of waiting for the next broadcast, and
/// answers it (plus the immediate first ping), so nobody deadlocks —
/// and gets a verify timer: no openable frame within [VERIFY_AFTER]
/// means the far end is not family, and the socket is a dead end.
pub(crate) fn spawn_link(
    shared: &Arc<Shared>,
    hub: &Arc<Hub>,
    s: TcpStream,
    transport: Transport,
    dir: LinkDir,
) {
    let (tx, rx) = mpsc::unbounded_channel::<Envelope>();
    // tokio::TcpStream has no try_clone — bounce through std to grab a
    // shutdown handle for the verify timer.
    let (probe, s) = match (|| -> std::io::Result<(std::net::TcpStream, TcpStream)> {
        let std = s.into_std()?;
        let probe = std.try_clone()?;
        Ok((probe, TcpStream::from_std(std)?))
    })() {
        Ok(v) => v,
        Err(_) => return,
    };
    // A second dup of the shutdown handle — the verify timer owns the
    // first; this one goes into the link map as the adopt-time kill
    // switch that reaps replaced links instead of leaking them.
    let killer = match probe.try_clone() {
        Ok(k) => std::sync::Arc::new(k),
        Err(_) => return,
    };
    let remote_addr = s.peer_addr().ok();
    let transport = transport; // move-capture into the reader task
    let (r, w) = s.into_split();
    if let Ok(env) = Envelope::seal(
        shared.id,
        Route::All,
        shared.next_seq(),
        &shared.keys.read().unwrap().current,
        &Message::LanBeacon {
            tcp_port: LINK_PORT,
            kind: DeviceKind::Laptop,
            lan_addr: lan_ipv4().map(|a| a.to_string()),
        },
    ) {
        let _ = tx.send(env);
    }
    let validated = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let probe = probe;
        let shared = shared.clone();
        let tx2 = tx.clone();
        let validated = validated.clone();
        tokio::spawn(async move {
            tokio::time::sleep(VERIFY_AFTER).await;
            if !validated.load(std::sync::atomic::Ordering::Relaxed) {
                info!("lan: link down ({dir:?} unvalidated)");
                let _ = probe.shutdown(std::net::Shutdown::Both);
                shared.lan_clear(&tx2);
            }
        });
    }
    // Keepalives jump the data queue — a pong that waits behind a
    // media burst measures queue depth, not link latency.
    let (tx_hi, rx_hi) = mpsc::unbounded_channel::<Envelope>();
    tokio::spawn(link_writer(
        shared.clone(),
        w,
        rx,
        rx_hi,
        tx.clone(),
        dir,
        killer.clone(),
    ));
    tokio::spawn(link_reader(
        shared.clone(),
        hub.clone(),
        r,
        tx.clone(),
        tx_hi.clone(),
        validated,
        remote_addr,
        transport,
        dir,
        killer,
    ));
    tokio::spawn(ping_loop(shared.clone(), tx_hi));
}

/// Local epoch milliseconds — timestamps for `LanPing` echoes; RTT is
/// computed on the pinger's clock only.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Every link gets its own RTT probe — the pong replies land back in
/// `link_reader` and refresh `Shared::lan_rtt`. Dies with the channel.
const PING_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

async fn ping_loop(shared: Arc<Shared>, tx: mpsc::UnboundedSender<Envelope>) {
    let mut tick = tokio::time::interval(PING_EVERY);
    loop {
        tick.tick().await;
        let Ok(env) = Envelope::seal(
            shared.id,
            Route::All,
            shared.next_seq(),
            &shared.keys.read().unwrap().current,
            &Message::LanPing { ts: now_ms() },
        ) else {
            continue;
        };
        if tx.send(env).is_err() {
            return; // writer is gone — the reader/writer tears the link down
        }
    }
}

async fn link_writer(
    shared: Arc<Shared>,
    mut w: tokio::net::tcp::OwnedWriteHalf,
    mut rx: mpsc::UnboundedReceiver<Envelope>,
    mut rx_hi: mpsc::UnboundedReceiver<Envelope>,
    tx: mpsc::UnboundedSender<Envelope>,
    dir: LinkDir,
    killer: std::sync::Arc<std::net::TcpStream>,
) {
    loop {
        // biased: keepalives are always drained before queued data.
        let env = tokio::select! {
            biased;
            e = rx_hi.recv() => e,
            e = rx.recv() => e,
        };
        let Some(env) = env else { break };
        let mut line = env.to_json();
        line.push('\n');
        if let Err(e) = w.write_all(line.as_bytes()).await {
            info!("lan: link down ({dir:?} writer: {e})");
            break;
        }
    }
    // A dead writer must take the socket with it — the OwnedWriteHalf
    // alone keeps the connection half-open forever: the reader would
    // sit in CLOSE_WAIT chewing an idle timeout that never comes, and
    // the ping loop would keep pacing a corpse.
    let _ = killer.shutdown(std::net::Shutdown::Both);
    shared.lan_clear(&tx);
}

/// Max inbound silence before the link is presumed dead. The peer's
/// own broadcasts (beacon cadence) reach the link every few seconds,
/// so a longer gap means the transport died without RST — Wi-Fi off,
/// subnet change — and TCP alone would sit quiet for minutes.
const LINK_IDLE: std::time::Duration = std::time::Duration::from_secs(20);

pub(crate) async fn link_reader(
    shared: Arc<Shared>,
    hub: Arc<Hub>,
    r: tokio::net::tcp::OwnedReadHalf,
    tx: mpsc::UnboundedSender<Envelope>,
    tx_hi: mpsc::UnboundedSender<Envelope>,
    validated: std::sync::Arc<std::sync::atomic::AtomicBool>,
    remote_addr: Option<SocketAddr>,
    transport: Transport,
    dir: LinkDir,
    killer: std::sync::Arc<std::net::TcpStream>,
) {
    // Links have no handshake — an unauthenticated LAN peer could feed
    // newline-free garbage forever. `Take` bounds each line at the wire
    // cap; a sender that exceeds it is broken or hostile → drop the link.
    const LINE_CAP: u64 = murmur_proto::MAX_ENVELOPE_JSON as u64 + 1;
    let mut br = BufReader::new(tokio::io::AsyncReadExt::take(r, LINE_CAP));
    let mut line = String::new();
    // Tie-break hygiene kills loser sockets all the time — a death log
    // that can't tell a loser reap from the winner dying reads as link
    // flapping and once cost a full misdiagnosis. Every death names its
    // direction and, once adopted, the peer.
    let mut peer_tag = String::new();
    // The wire peer's id, claimed by the first openable frame —
    // forwarded mesh frames carry other senders but must not adopt.
    let mut owner: Option<murmur_proto::DeviceId> = None;
    loop {
        line.clear();
        br.get_mut().set_limit(LINE_CAP);
        match tokio::time::timeout(LINK_IDLE, br.read_line(&mut line)).await {
            // The limit fired mid-line: a frame this big is broken or hostile.
            Ok(Ok(n)) if n as u64 == LINE_CAP && !line.ends_with('\n') => {
                info!("lan: link down ({dir:?}{peer_tag} frame over wire cap)");
                break;
            }
            Ok(Ok(n)) if n > 0 => {}
            Ok(Ok(_)) => {
                info!("lan: link down ({dir:?}{peer_tag} peer closed)");
                break;
            }
            Ok(Err(e)) => {
                info!("lan: link down ({dir:?}{peer_tag} reader: {e})");
                break;
            }
            Err(_) => {
                info!("lan: link down ({dir:?}{peer_tag} idle timeout)");
                break;
            }
        }
        let Ok(env) = Envelope::from_json(line.trim_end()) else {
            continue;
        };
        if env.proto_mismatch() {
            shared.note_proto(env.from, env.v);
            warn!("lan: {} speaks proto v{} — we speak v{}; upgrade the peer",
                env.from, env.v, murmur_proto::PROTO_VERSION);
            continue;
        }
        match env.open(&shared.keys.read().unwrap().current) {
            Ok(msg) => {
                if env.from == shared.id {
                    // A frame we sealed came back over a link: we
                    // dialed our own listener (loopback seed, `dial
                    // 127.0.0.1`, a tunnel's source addr). A peer can
                    // never be us — drop, don't register a ghost.
                    info!("lan: link down ({dir:?} self-echo)");
                    break;
                }
                validated.store(true, std::sync::atomic::Ordering::Relaxed);
                // Link-local keepalives are transport chatter — pong
                // replies and RTT records never reach dedupe/features.
                match &msg {
                    // ICMP semantics: the ping floods like any
                    // Route::All frame (liveness for transit members),
                    // the pong answers it ADDRESSED to the pinger, so
                    // the mesh routes it back — direct or transit, no
                    // difference. RTT is only ever measured on the
                    // pinger's own clock from its own echoed ts:
                    // cross-clock subtraction is not a measurement.
                    Message::LanPing { ts } => {
                        if let Ok(pong) = Envelope::seal(
                            shared.id,
                            Route::Device(env.from),
                            shared.next_seq(),
                            &shared.keys.read().unwrap().current,
                            &Message::LanPong { ts: *ts },
                        ) {
                            let _ = tx_hi.send(pong);
                        }
                        // no continue — the ping rides on to
                        // ingest+forward below
                    }
                    Message::LanPong { ts } => {
                        // Trust the echo only when it's addressed to
                        // us: a pong in transit answers someone else's
                        // ping, stamped on a clock we don't share.
                        if env.to == Route::Device(shared.id) {
                            let ms = now_ms().saturating_sub(*ts);
                            if owner == Some(env.from) {
                                shared.lan_rtt_set(env.from, ms);
                            }
                            shared.heard_rtt_set(env.from, ms);
                        }
                        // no continue — a pong addressed onward must
                        // flood to its pinger through us
                    }
                    _ => {}
                }
                // The socket's owner is whoever sent its FIRST
                // openable frame — and that's guaranteed to be the
                // wire peer: only adopted sockets ever receive flooded
                // traffic, so no forwarded frame can arrive first.
                // Frames claiming any other sender afterwards are
                // forwarded mesh traffic — ingest them, but never
                // re-adopt the socket under a transit origin's id.
                if owner.is_none() {
                    owner = Some(env.from);
                    peer_tag = format!(" {} ", env.from);
                    info!("lan: link up with {} ({dir:?})", env.from);
                    // Proven reachable → worth remembering for the
                    // beacon-free redial path. Outbound dials record
                    // the port that answered (an adb forward's local
                    // port IS the rendezvous); inbound sockets carry an
                    // ephemeral source port, so only their ip survives.
                    if dir == LinkDir::Outbound {
                        if let Some(a) = remote_addr {
                            if !(a.ip().is_loopback() && a.port() == LINK_PORT) {
                                shared.lan_addr_set(env.from, a);
                            }
                        }
                    } else if let Some(ip) = remote_addr
                        .map(|a| a.ip())
                        .filter(|ip| !ip.is_loopback())
                    {
                        shared.lan_addr_set(env.from, SocketAddr::new(ip, LINK_PORT));
                    }
                    if shared.lan_adopt(env.from, tx.clone(), transport, dir,
                        killer.clone())
                        == crate::links::AdoptOutcome::Rejected
                    {
                        info!("lan: {} link down (tie-break loser)", env.from);
                        break;
                    }
                }
                // The sender's advertised lan_addr:tcp_port names where
                // IT accepts dials — a hint, not proof: the live
                // socket's remote addr wins while the link is up. This
                // applies to forwarded beacons too: on broadcast-filtered
                // serverless meshes they are the only way a member two
                // hops away learns a dial candidate before its transit
                // node disappears.
                if let Message::LanBeacon {
                    lan_addr: Some(ip),
                    tcp_port,
                    ..
                } = &msg
                {
                    if let Ok(ip) = ip.parse::<std::net::IpAddr>() {
                        shared.lan_addr_hint(env.from, SocketAddr::new(ip, *tcp_port));
                    }
                }
                if owner != Some(env.from) {
                    // Forwarded frame — no link bookkeeping, just
                    // dedupe + dispatch + onward flood.
                    if shared.ingest(&hub, env.from, env.seq, &msg) {
                        shared.lan_forward(&env, &tx);
                    }
                    continue;
                }
                // First-seen frames also flood onward to our other
                // links — the serverless mesh is multi-hop (phone ⇄
                // usb-laptop ⇄ wifi-laptop), so a frame's only route
                // to some members may pass through us.
                if shared.ingest(&hub, env.from, env.seq, &msg) {
                    shared.lan_forward(&env, &tx);
                }
            }
            Err(e) => {
                // Same stale-member recovery as the relay path: an old
                // key opening the frame means the sender missed a
                // rotation. In a serverless family this link is the
                // only way the re-key can ever reach it.
                let old = shared
                    .keys
                    .read()
                    .unwrap()
                    .old()
                    .iter()
                    .find(|k| env.open(k).is_ok())
                    .cloned();
                match old {
                    Some(k) => shared.on_stale(env.from, &k, Some(&tx_hi)),
                    None => debug!("lan: undecryptable from {}: {e}", env.from),
                }
            }
        }
    }
    // Whatever killed this reader — EOF, idle, a hostile frame — the
    // link is over as a whole: the writer must not keep pumping into
    // a half-closed socket and the ping loop must not pace a corpse.
    // Harmless when the socket is already down (tie-break loser reap,
    // replacement kill) — shutdown is idempotent for our purposes.
    let _ = killer.shutdown(std::net::Shutdown::Both);
    shared.lan_clear(&tx);
}
