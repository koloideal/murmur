//! Joiner side of pairing — everything a device that is NOT yet in a
//! family needs: relay WS dance, direct-dial, LAN beacon discovery.
//! Lives in the shared state crate so `murmurctl join` and the daemon
//! share one implementation; the inviter side stays in the daemon (it
//! needs the running family state).

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use murmur_proto::control::{HelloRole, PairBlob};
use murmur_proto::{
    Control, DeviceId, Envelope, FamilyKey, FamilyKind, Invite, PairKey, Route,
    sas_code,
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket};
use tokio_tungstenite::tungstenite::Message as Ws;

/// The whole join may stall on a human comparing SAS codes — generous.
const JOIN_TIMEOUT: Duration = Duration::from_secs(180);
/// How long a bare short code listens for a LAN pair beacon.
const BEACON_WAIT: Duration = Duration::from_secs(120);

// ---------- joiner side ----------

/// What `join` hands to provisioning.
pub struct Paired {
    pub server_url: String,
    pub device_id: DeviceId,
    pub token_hex: String,
    pub family_key_hex: String,
    pub key_epoch: u64,
    pub kind: murmur_proto::FamilyKind,
    pub family_name: Option<String>,
    /// Inviter's `(device_id, ip)` on a direct join — the only peer the
    /// fresh device provably knows. Provisioning writes it to
    /// `lan_seeds` so the first daemon start links without broadcast.
    pub seed: Option<(DeviceId, std::net::IpAddr)>,
}

/// `murmurd join --code <invite|XXXX-XXXX> [--server URL]`: claim the
/// session, exchange pubkeys, show the SAS, wait for `PairData`.
/// A full invite carries the endpoint; a short code derives the
/// session and resolves it via `--server` or a LAN pair beacon.
pub async fn join(code: &str, name: &str, server: Option<&str>) -> anyhow::Result<Paired> {
    // rustls needs an explicit crypto provider — harmless when the
    // process already installed one.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (session, server_url, kind) = match Invite::decode(code) {
        Ok(inv) => (inv.session, inv.server_url, inv.kind),
        Err(_) => {
            // Not a bundle — the typeable XXXX-XXXX form. With --server
            // it's a relay-family join; bare, it means "find the inviter
            // on the LAN" — the serverless short-code path.
            let norm: String = code.trim().chars().filter(|c| *c != '-').collect();
            if norm.len() != 8 || !norm.chars().all(|c| c.is_ascii_alphanumeric()) {
                bail!(
                    "{code:?} is neither an invite string nor a XXXX-XXXX code — \
                     copy it again from `murmurctl invite` on a family member"
                );
            }
            let session = DeviceId::from_code(code.trim());
            let Some(server_url) = server.map(str::to_owned) else {
                return join_lan_code(session, name).await;
            };
            if !server_url.starts_with("ws://") && !server_url.starts_with("wss://") {
                // Not a relay URL — the inviter's direct `host[:port]`,
                // for LANs where the pair beacon can't pass (AP client
                // isolation, filtered subnets). `murmurctl invite` shows
                // it as `direct`. Default port is the fixed pair port.
                let addr = server_url.strip_prefix("tcp://").unwrap_or(&server_url);
                let addr = if addr.contains(':') {
                    addr.to_owned()
                } else {
                    format!("{addr}:{}", crate::consts::PAIR_PORT)
                };
                return join_direct(&addr, session, name).await;
            }
            (session, server_url, FamilyKind::Serverful)
        }
    };
    if kind == FamilyKind::Serverless {
        return join_direct(&server_url, session, name).await;
    }
    let key = PairKey::generate();

    let (ws, _) = tokio_tungstenite::connect_async(&server_url).await?;
    let (mut sink, mut source) = ws.split();

    sink.send(Ws::Text(
        serde_json::to_string(&Control::Hello {
            device_id: session,
            name: name.into(),
            role: HelloRole::Pair,
            token_hex: None,
            proto_v: Some(murmur_proto::PROTO_VERSION),
        })?
        .into(),
    ))
    .await?;
    match source.next().await {
        Some(Ok(Ws::Text(t))) => match serde_json::from_str::<Control>(&t) {
            Ok(Control::HelloOk) => {}
            Ok(Control::HelloErr { reason }) => bail!("pair conn rejected: {reason}"),
            other => bail!("unexpected hello reply: {other:?}"),
        },
        _ => bail!("no hello reply"),
    }
    eprintln!("  ✓ connected to {server_url}");
    eprintln!("  › pair session {session} — waiting for the other side");

    // PairHello goes to @server — it forwards to whoever PairOpen'd
    // this session, so the joiner never needs the inviter's id.
    let hello = Envelope::control(
        session,
        Route::Server,
        1,
        &Control::PairHello {
            pubkey_b64: key.public_b64(),
            name: name.into(),
        },
    )?;
    sink.send(Ws::Text(hello.to_json().into())).await?;

    tokio::time::timeout(JOIN_TIMEOUT, async {
        let mut dh_key: Option<FamilyKey> = None;
        while let Some(msg) = source.next().await {
            let Ws::Text(t) = msg? else { continue };
            let env = Envelope::from_json(&t)?;
            match env.control_payload()? {
                Control::PairAccept { pubkey_b64 } => {
                    let peer = PairKey::public_from_b64(&pubkey_b64)?;
                    dh_key = Some(FamilyKey::from_raw(key.dh(&peer)));
                    // env.from is the inviter's device id (stamped by
                    // the server) — the SAS needs it, and on the
                    // short-code path it's the only way to learn it.
                    // DeviceId::ZERO means the relay itself answered:
                    // bootstrap pairing, SAS lives in the relay log and
                    // the joiner confirms right here.
                    let sas = sas_code(&key.public, &peer, &session, &env.from);
                    if env.from == DeviceId::ZERO {
                        eprintln!("  │");
                        eprintln!("  │  verification code   {sas}");
                        eprintln!("  │");
                        eprintln!("  │  get it on the relay:");
                        eprintln!("  │    sudo murmurs bootstrap-code");
                        eprintln!("  │");
                        eprint!("  ? codes match? [y/N] ");
                        use std::io::Write;
                        std::io::stderr().flush()?;
                        // SAS is a human check — read the real terminal, not
                        // stdin: under `curl | sh` stdin is the dead pipe.
                        let mut line = String::new();
                        match std::fs::File::open("/dev/tty") {
                            Ok(f) => {
                                use std::io::BufRead;
                                std::io::BufReader::new(f).read_line(&mut line)?;
                            }
                            Err(_) => {
                                std::io::stdin().read_line(&mut line)?;
                            }
                        }
                        if line.is_empty() {
                            eprintln!();
                        }
                        if !line.trim().eq_ignore_ascii_case("y") {
                            bail!("pairing aborted — SAS not confirmed");
                        }
                        let confirm =
                            Envelope::control(session, Route::Server, 2, &Control::PairConfirm)?;
                        sink.send(Ws::Text(confirm.to_json().into())).await?;
                        eprintln!("  ✓ confirmed — receiving credentials");
                    } else {
                        eprintln!("  │");
                        eprintln!("  │  verification code   {sas}");
                        eprintln!("  │");
                        eprintln!("  │  confirm it on the inviter — `murmurctl pair` there");
                    }
                }
                Control::PairReject { reason } => {
                    bail!("pairing rejected: {reason}")
                }
                Control::PairData { blob_b64 } => {
                    use base64::Engine;
                    let dk = dh_key.context("PairData before PairAccept")?;
                    let ct = base64::engine::general_purpose::STANDARD.decode(blob_b64)?;
                    let blob: PairBlob = serde_json::from_slice(&dk.open(&ct)?)?;
                    return anyhow::Ok(Paired {
                        // Bootstrap blobs leave these empty: the joiner
                        // keeps the URL it dialed and mints the family
                        // key itself — the relay never sees it.
                        server_url: blob.server_url.unwrap_or(server_url.clone()),
                        device_id: blob.device_id,
                        token_hex: blob.token_hex,
                        family_key_hex: match &blob.family_key_b64 {
                            Some(b64) => {
                                let raw = base64::engine::general_purpose::STANDARD.decode(b64)?;
                                hex::encode(raw)
                            }
                            None => hex::encode(FamilyKey::random().0),
                        },
                        key_epoch: blob.key_epoch,
                        kind: blob.kind,
                        family_name: blob.family_name,
                        seed: None,
                    });
                }
                _ => {}
            }
        }
        bail!("connection closed before PairData")
    })
    .await
    .context("pairing timed out — the inviter didn't confirm in time")?
}

/// `murmurd join --code XXXX-XXXX` with no server: the inviter's LAN
/// pair beacon tells us where to dial — the serverless stand-in for
/// the relay's session lookup.
async fn join_lan_code(session: DeviceId, name: &str) -> anyhow::Result<Paired> {
    eprintln!("  › listening for a `{session}` invite on the lan…");
    let addr = pair_beacon_wait(session).await?;
    eprintln!("  ✓ invite answered at {addr}");
    join_direct(&addr, session, name).await
}

/// Joiner side of a serverless invite: `addr` is the inviter's
/// ephemeral `host:port`. Newline-JSON envelopes — the same `Control`
/// frames as the relay path, no `Hello` handshake (there is no
/// server to introduce us; the session id in `from` is the
/// introduction).
async fn join_direct(addr: &str, session: DeviceId, name: &str) -> anyhow::Result<Paired> {
    let key = PairKey::generate();
    let s = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr))
        .await
        .with_context(|| format!("{addr} unreachable — host firewall or invite expired?"))?
        .with_context(|| format!("can't connect to {addr}"))?;
    let _ = s.set_nodelay(true);
    let (r, mut w) = s.into_split();
    eprintln!("  ✓ connected to {addr} — direct");
    eprintln!("  › pair session {session} — waiting for the other side");

    let hello = Envelope::control(
        session,
        Route::Server,
        1,
        &Control::PairHello {
            pubkey_b64: key.public_b64(),
            name: name.into(),
        },
    )?;
    w.write_all(format!("{}\n", hello.to_json()).as_bytes())
        .await?;

    tokio::time::timeout(JOIN_TIMEOUT, async {
        let mut dh_key: Option<FamilyKey> = None;
        let mut br = BufReader::new(r);
        let mut line = String::new();
        loop {
            line.clear();
            if br.read_line(&mut line).await? == 0 {
                bail!("connection closed before PairData");
            }
            let Ok(env) = Envelope::from_json(line.trim_end()) else {
                continue;
            };
            match env.control_payload()? {
                Control::PairAccept { pubkey_b64 } => {
                    let peer = PairKey::public_from_b64(&pubkey_b64)?;
                    dh_key = Some(FamilyKey::from_raw(key.dh(&peer)));
                    let sas = sas_code(&key.public, &peer, &session, &env.from);
                    eprintln!("  │");
                    eprintln!("  │  verification code   {sas}");
                    eprintln!("  │");
                    eprintln!("  │  confirm it on the inviter — `murmurctl pair` there");
                }
                Control::PairReject { reason } => {
                    bail!("pairing rejected: {reason}")
                }
                Control::PairData { blob_b64 } => {
                    use base64::Engine;
                    let dk = dh_key.context("PairData before PairAccept")?;
                    let ct = base64::engine::general_purpose::STANDARD.decode(blob_b64)?;
                    let blob: PairBlob = serde_json::from_slice(&dk.open(&ct)?)?;
                    return anyhow::Ok(Paired {
                        // No relay exists to fall back to — the invite's
                        // `host:port` was a one-shot rendezvous, not a
                        // server.
                        server_url: blob.server_url.unwrap_or_default(),
                        device_id: blob.device_id,
                        token_hex: blob.token_hex,
                        family_key_hex: match &blob.family_key_b64 {
                            Some(b64) => {
                                let raw =
                                    base64::engine::general_purpose::STANDARD.decode(b64)?;
                                hex::encode(raw)
                            }
                            None => hex::encode(FamilyKey::random().0),
                        },
                        key_epoch: blob.key_epoch,
                        kind: blob.kind,
                        family_name: blob.family_name,
                        // env.from is the inviter — it also owns the
                        // socket we dialed, so its ip is a proven LAN
                        // dial target for the daemon's first start.
                        seed: addr
                            .parse::<std::net::SocketAddr>()
                            .ok()
                            .map(|a| (env.from, a.ip())),
                    });
                }
                _ => {}
            }
        }
    })
    .await
    .context("pairing timed out — the inviter didn't confirm in time")?
}

async fn pair_beacon_wait(session: DeviceId) -> anyhow::Result<String> {
    // SO_REUSEADDR: a running daemon already holds the beacon port.
    let s2 = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    s2.set_reuse_address(true)?;
    s2.set_broadcast(true)?;
    s2.bind(&format!("0.0.0.0:{}", crate::consts::BEACON_PORT)
        .parse::<std::net::SocketAddr>()?
        .into())?;
    s2.set_nonblocking(true)?;
    let udp = UdpSocket::from_std(s2.into())?;
    let want = session.to_string();
    let mut buf = [0u8; 2048];
    tokio::time::timeout(BEACON_WAIT, async {
        loop {
            // A quiet 120s wait reads as a hang — heartbeat every 15s.
            let (n, _) = match tokio::time::timeout(
                Duration::from_secs(15),
                udp.recv_from(&mut buf),
            )
            .await
            {
                Ok(r) => r?,
                Err(_) => {
                    eprintln!(
                        "  › still listening — beacon must reach us; if the wi-fi \
                         isolates clients use `--server <inviter-ip>` or the full \
                         invite string instead"
                    );
                    continue;
                }
            };
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&buf[..n]) else {
                continue;
            };
            if v["t"] == "murmur-pair" && v["s"] == want {
                if let Some(a) = v["a"].as_str() {
                    return anyhow::Ok(a.to_owned());
                }
            }
        }
    })
    .await
    .context(
        "no invite answering on this lan — re-run `murmurctl invite` if it expired; \
         client-isolating wi-fi needs `murmurctl join --code CODE --server <inviter-ip>`",
    )?
}
