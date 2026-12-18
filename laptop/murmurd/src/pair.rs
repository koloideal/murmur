//! Pairing feature — brings a new device into the family.
//!
//! Inviter side (this daemon):
//! - `murmurctl invite` → [`Shared::invite`]: session + ephemeral DH key,
//!   invite code printed for the new device.
//! - The joiner's `PairHello` arrives here via `ctl_events`; the session
//!   moves from `invites` to `pending`.
//! - `murmurctl pair` lists pending with SAS codes; `pair accept` sends
//!   `PairAccept` (joiner can now show the same SAS); `pair confirm`
//!   registers the device on the server and ships `PairData`.
//!
//! Joiner side (`murmurd join --code`): one-shot [`join`] — handshake,
//! print the SAS, wait for `PairData`, hand the secrets to provisioning.

use std::collections::HashMap;

/// Pairing state owned by the inviter side. Sessions are the joiner's
/// conn ids: a `PairHello`'s `env.from` is matched against `invites`.
/// Entries expire — an invite nobody finishes within TTL is swept.
#[derive(Default)]
pub struct Pairing {
    /// Outstanding invites: session → our ephemeral DH key.
    pub invites: HashMap<DeviceId, InviteEntry>,
    /// `PairHello` received for one of our invites.
    pub pending: HashMap<DeviceId, Pending>,
    /// Serverless pair sockets staged by session id: `serve_pair`
    /// registers the joiner's socket writer here *before* the
    /// PairHello reaches `pair::handle_ctl`, which moves it into the
    /// fresh `Pending`.
    pub pair_reply: HashMap<DeviceId, mpsc::UnboundedSender<Envelope>>,
    /// The joiner's socket source ip, staged alongside `pair_reply` —
    /// at confirm time it's the only proven LAN dial address for the
    /// brand-new member, so `pair_confirm` feeds it to the dialer.
    pub pair_addr: HashMap<DeviceId, std::net::IpAddr>,
}

/// How long an invite/pending stays around without progress.
pub const PAIR_TTL: std::time::Duration = std::time::Duration::from_secs(600);

pub struct InviteEntry {
    pub key: PairKey,
    pub created: std::time::Instant,
}

pub struct Pending {
    /// Our ephemeral key (kept for DH at confirm time).
    pub key: PairKey,
    /// Joiner's pubkey from its `PairHello`.
    pub peer_pub: PublicKey,
    /// Name the joiner asked to be registered under.
    pub name: String,
    /// When the invite was issued (TTL counts from then, not from hello).
    pub created: std::time::Instant,
    /// Serverless pairing: the joiner's direct socket writer — its
    /// PairAccept/PairData ride this instead of the (absent) relay.
    pub reply: Option<mpsc::UnboundedSender<Envelope>>,
    /// The joiner's source ip from its pair socket — becomes the new
    /// member's first remembered dial address at confirm.
    pub addr: Option<std::net::IpAddr>,
}

/// Shared daemon state: identity, key, presence table, outbound queue.

use crate::feature::{Feature, FeatureCtx};
use crate::state::Shared;
use anyhow::Context;
use murmur_proto::control::PairBlob;
use murmur_proto::{
    AuthToken, Control, DeviceId, Envelope, FamilyKey, FamilyKind, Invite, PairKey, PublicKey,
    Route, sas_code,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::sync::broadcast::error::RecvError;
use tracing::{info, warn};

/// Joiner gives up if the inviter doesn't confirm within this window.
const JOIN_TIMEOUT: Duration = Duration::from_secs(180);
/// How long a typed short code waits for its LAN pair beacon.

// ---------- inviter side ----------

pub fn feature() -> Feature {
    Feature::new("pair", &[], |ctx| Box::pin(run(ctx)))
}

/// Consume inbound pair frames: a `PairHello` whose `from` matches one of
/// our invites moves the session to `pending` (ctl takes it from there).
/// PairAccept/PairData are answers we never get — we're the inviter.
async fn run(ctx: FeatureCtx) -> anyhow::Result<()> {
    let shared = ctx.shared;
    let mut events = shared.ctl_events.subscribe();
    let mut sweep = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            ev = events.recv() => {
                match ev {
                    Ok((from, ctl)) => handle_ctl(&shared, from, ctl),
                    // Lagging drops frames, not the feature.
                    Err(RecvError::Lagged(n)) => warn!("pair: missed {n} control frames"),
                    Err(RecvError::Closed) => return Ok(()),
                }
            }
            _ = sweep.tick() => sweep_pairing(&shared),
        }
    }
}

pub(crate) fn handle_ctl(shared: &Shared, from: DeviceId, ctl: Control) {
    let Control::PairHello { pubkey_b64, name } = ctl else {
        return;
    };
    let peer_pub = match PairKey::public_from_b64(&pubkey_b64) {
        Ok(p) => p,
        Err(e) => {
            warn!("{from}: bad pair pubkey: {e}");
            return;
        }
    };
    let mut pair = shared.pair.lock().unwrap();
    match pair.invites.remove(&from) {
        Some(entry) => {
            // A serverless PairHello arrived over a direct socket —
            // its reply channel was staged by `serve_pair`.
            let reply = pair.pair_reply.remove(&from);
            let addr = pair.pair_addr.remove(&from);
            pair.pending.insert(
                from,
                Pending {
                    key: entry.key,
                    peer_pub,
                    name: name.clone(),
                    created: entry.created,
                    reply,
                    addr,
                },
            );
            info!("pairing pending: {from} ({name}) — `murmurctl pair` to confirm");
        }
        None => tracing::debug!("{from}: PairHello for an unknown session, ignored"),
    }
}

/// Drop invites and pendings that never completed — pairing is a
/// here-and-now ritual, stale entries only confuse `murmurctl pair`.
fn sweep_pairing(shared: &Shared) {
    let mut pair = shared.pair.lock().unwrap();
    let fresh = |t: &Instant| t.elapsed() < PAIR_TTL;
    pair.invites.retain(|_, e| fresh(&e.created));
    pair.pending.retain(|_, p| fresh(&p.created));
    // Staged sockets die with their session — but a PairHello can be
    // sitting in ctl_events *between* the two maps, so keep a staged
    // channel while the session is still a live invite too.
    let live: Vec<DeviceId> = pair
        .invites
        .keys()
        .chain(pair.pending.keys())
        .copied()
        .collect();
    pair.pair_reply.retain(|s, _| live.contains(s));
    pair.pair_addr.retain(|s, _| live.contains(s));
}

// ---------- serverless invite listener ----------

/// The serverless pair rendezvous: a permanent listener bound at
/// daemon start (per-invite binds made a second invite inside TTL die
/// with EADDRINUSE). Accepted sockets run `serve_pair`; frames for a
/// session nobody invited get dropped in `handle_ctl`, not here.
pub(crate) async fn pair_listen(shared: Arc<Shared>, listener: TcpListener) {
    loop {
        match listener.accept().await {
            Ok((s, _)) => {
                let _ = s.set_nodelay(true);
                tokio::spawn(serve_pair(shared.clone(), s));
            }
            Err(e) => {
                warn!("pair-listen accept: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

/// One inbound joiner socket: newline-JSON envelopes carrying cleartext
/// `Control` frames — the same shape the relay forwards in a serverful
/// family. A `PairHello` registers this socket as the session's reply
/// channel *before* the frame hits `ctl_events`, so `pair_accept`/
/// `pair_confirm` answers land back on the wire that asked.
async fn serve_pair(shared: Arc<Shared>, s: TcpStream) {
    let joiner_ip = s.peer_addr().ok().map(|a| a.ip());
    let (r, mut w) = s.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Envelope>();
    tokio::spawn(async move {
        while let Some(env) = rx.recv().await {
            let mut line = env.to_json();
            line.push('\n');
            if w.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let mut br = BufReader::new(r);
    let mut line = String::new();
    loop {
        line.clear();
        match tokio::time::timeout(JOIN_TIMEOUT, br.read_line(&mut line)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(_)) => {}
        }
        let Ok(env) = Envelope::from_json(line.trim_end()) else {
            continue;
        };
        let Ok(ctl) = env.control_payload() else {
            continue;
        };
        if let Control::PairHello { .. } = ctl {
            let mut pair = shared.pair.lock().unwrap();
            pair.pair_reply.insert(env.from, tx.clone());
            if let Some(ip) = joiner_ip {
                pair.pair_addr.insert(env.from, ip);
            }
        }
        let _ = shared.ctl_events.send((env.from, ctl));
    }
}

/// While a serverless invite lives it advertises itself on the LAN —
/// the only way a *typed* short code can find an inviter with no relay
/// to resolve the session. Cleartext JSON datagrams on the beacon port;
/// they carry no secrets, worst case a stranger pairs in and gets
/// SAS-rejected — same threat model as the invite QR itself.
async fn pair_beacon(session: DeviceId, addr: String) {
    let Ok(udp) = UdpSocket::bind("0.0.0.0:0").await else {
        return;
    };
    let _ = udp.set_broadcast(true);
    let payload = serde_json::json!({
        "t": "murmur-pair",
        "s": session.to_string(),
        "a": addr,
    })
    .to_string();
    let deadline = Instant::now() + PAIR_TTL;
    while Instant::now() < deadline {
        let _ = udp
            .send_to(payload.as_bytes(), ("255.255.255.255", crate::lan::BEACON_PORT))
            .await;
        for b in crate::lan::broadcast_addrs() {
            let _ = udp
                .send_to(payload.as_bytes(), (b, crate::lan::BEACON_PORT))
                .await;
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
}

impl Shared {
    /// `murmurctl invite`: mint a session, keep our DH key, hand back the
    /// code the new device feeds to `murmurd join --code` (or scans as
    /// a QR on the phone). In a serverless family the invite carries a
    /// direct `host:port` the joiner dials — the listener is permanent,
    /// bound at daemon start.
    pub fn invite(self: &Arc<Self>) -> anyhow::Result<Invite> {
        let url = match self.cfg.family_kind {
            FamilyKind::Serverful => self.cfg.server_url.clone(),
            FamilyKind::Serverless => {
                // The pair listener is permanent — bound once at daemon
                // start in lan::run, so a second invite can't hit
                // EADDRINUSE while the first is still in TTL.
                let ip = crate::lan::lan_ipv4()
                    .context("serverless invite needs a LAN address to listen on")?;
                format!("{ip}:{}", crate::lan::PAIR_PORT)
            }
        };
        let invite = Invite::new(url, self.id, self.cfg.family_kind);
        self.pair.lock().unwrap().invites.insert(
            invite.session,
            InviteEntry {
                key: PairKey::generate(),
                created: Instant::now(),
            },
        );
        // Register the session with the server so joiners can reach us
        // without knowing our device id (short-code path). Queued if we
        // happen to be offline — flushed on reconnect. Serverless has
        // no server — the direct listener is the rendezvous, and the
        // pair beacon makes a typed short code resolvable on the LAN.
        if self.cfg.family_kind == FamilyKind::Serverful {
            let _ = self.send_control(&Control::PairOpen {
                session: invite.session,
            });
        } else {
            tokio::spawn(pair_beacon(invite.session, invite.server_url.clone()));
        }
        Ok(invite)
    }

    /// Pending joiners with their SAS codes (computable once both pubkeys
    /// are known — no need to wait for `accept`).
    pub fn pair_pending(&self) -> Vec<serde_json::Value> {
        self.pair
            .lock()
            .unwrap()
            .pending
            .iter()
            .map(|(session, p)| {
                serde_json::json!({
                    "session": session.to_string(),
                    "name": p.name,
                    "sas": sas_code(&p.key.public, &p.peer_pub, &self.id, session),
                })
            })
            .collect()
    }

    /// `murmurctl pair accept <session>`: send our pubkey so the joiner
    /// can show the same SAS. Human verification happens after this.
    pub fn pair_accept(&self, session: DeviceId) -> anyhow::Result<()> {
        let pubkey_b64 = {
            let pair = self.pair.lock().unwrap();
            pair.pending
                .get(&session)
                .map(|p| p.key.public_b64())
                .with_context(|| format!("no pending pairing {session}"))?
        };
        self.send_pair_frame(session, &Control::PairAccept { pubkey_b64 })
    }

    /// Pair frames take the joiner's own transport: a direct socket
    /// for a serverless session, the relay otherwise.
    fn send_pair_frame(&self, session: DeviceId, ctl: &Control) -> anyhow::Result<()> {
        let reply = self
            .pair
            .lock()
            .unwrap()
            .pending
            .get(&session)
            .and_then(|p| p.reply.clone());
        match reply {
            Some(tx) => {
                let env = Envelope::control(
                    self.id,
                    Route::Device(session),
                    self.next_seq(),
                    ctl,
                )?;
                tx.send(env).map_err(|_| anyhow::anyhow!("pair socket closed"))?;
            }
            None => self.send_control_to(Route::Device(session), ctl)?,
        }
        Ok(())
    }

    /// `murmurctl pair confirm <session>`: register the joiner on the
    /// server and ship its credentials over the DH-sealed channel.
    pub fn pair_confirm(&self, session: DeviceId) -> anyhow::Result<DeviceId> {
        let pending = self
            .pair
            .lock()
            .unwrap()
            .pending
            .remove(&session)
            .with_context(|| format!("no pending pairing {session}"))?;

        let device_id = DeviceId::random();
        let token = AuthToken::random();
        // Serverful families register the member on the relay;
        // serverless ones mint the id locally — roster gossip
        // distributes it (there is no server to ask).
        if self.cfg.family_kind == FamilyKind::Serverful {
            self.send_control(&Control::RegisterDevice {
                device_id,
                name: pending.name.clone(),
                token_hash_hex: token.hash_hex(),
            })?;
        }

        let blob = PairBlob {
            device_id,
            token_hex: token.to_hex(),
            family_key_b64: Some({
                use base64::Engine;
                base64::engine::general_purpose::STANDARD.encode(self.keys.read().unwrap().current.0)
            }),
            server_url: Some(self.cfg.server_url.clone()),
            key_epoch: self.keys.read().unwrap().epoch,
            family_name: self.family_name.lock().unwrap().clone(),
            kind: self.cfg.family_kind,
        };
        let dh = pending.key.dh(&pending.peer_pub);
        let blob_b64 = {
            use base64::Engine;
            let sealed = FamilyKey::from_raw(dh).seal(&serde_json::to_vec(&blob)?)?;
            base64::engine::general_purpose::STANDARD.encode(sealed)
        };
        // `pending` is already out of the map — send its reply channel
        // along instead of re-entering `send_pair_frame`'s lookup.
        let env = Envelope::control(
            self.id,
            Route::Device(session),
            self.next_seq(),
            &Control::PairData { blob_b64 },
        )?;
        match pending.reply {
            Some(tx) => {
                info!("pair: sending PairData to {session} over its direct socket");
                tx.send(env.clone())
                    .map_err(|_| anyhow::anyhow!("pair socket closed"))?;
                // One frame over sleepy-wifi TCP can stall for minutes —
                // resend a few times; the joiner finishes on the first
                // PairData it reads and drops the socket, ending the loop.
                let env = env.clone();
                tokio::spawn(async move {
                    for _ in 0..10 {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        if tx.send(env.clone()).is_err() {
                            break;
                        }
                    }
                });
            }
            None => {
                let _ = self.out.send(env);
            }
        }
        // The joiner binds its link listener moments after PairData —
        // remember its address and nudge the dialer through that boot
        // window. Phones never dial out, and on broadcast-filtered
        // LANs nobody else will teach us this route. Loopback means the
        // join tunneled in (adb reverse, NAT) — dialing that would be
        // our own listener, a self-link is worse than no seed.
        if let Some(ip) = pending.addr.filter(|ip| !ip.is_loopback() && !ip.is_unspecified()) {
            let addr = std::net::SocketAddr::new(ip, crate::lan::LINK_PORT);
            self.lan_addr_hint(device_id, addr);
            let dial = self.lan_dial.clone();
            tokio::spawn(async move {
                for _ in 0..6 {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let _ = dial.send(crate::lan::DialHint {
                        peer: Some(device_id),
                        addr: ip,
                        port: crate::lan::LINK_PORT,
                        kind: murmur_proto::DeviceKind::Phone,
                        trusted: true,
                        transport: crate::lan::Transport::Lan,
                    });
                }
            });
        }
        Ok(device_id)
    }
}
