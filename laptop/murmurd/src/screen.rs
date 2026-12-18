//! Screen mirroring seam: the daemon owns the encrypted wire and forwards
//! decoded-ready H.264 access units to one local viewer over a unix socket.
//! The viewer owns rendering and pointer mapping; commands flow back as
//! ScreenCommand messages to the phone that is streaming.
//!
//! Wire side: consumes `screen_state` / `screen_frame`.
//! Local side: length-prefixed frames on `$XDG_RUNTIME_DIR/murmur-screen.sock`
//! — `[len u32 LE][payload]`, where payload is either a canonical binary
//! media frame ([`murmur_proto::media`]) or a JSON control text. Demux is
//! by magic bytes: media never starts with '{', JSON never starts "MF".
//! Viewer input uses the same normalized 0..1 coordinates as the wire.
//!
//! Queue discipline, the hard-won invariant of the live-video pipeline:
//! encoded frames are NEVER dropped — a missing P-frame corrupts the
//! reference chain and costs a keyframe's worth of recovery. Backpressure
//! instead: a viewer too slow to drain the socket is disconnected, on
//! the correct theory that a stuck client is a bug to surface, not a
//! degradation to smear across the system in the form of broken video.

use crate::feature::{Feature, FeatureCtx};
use crate::state::Shared;
use murmur_proto::{DeviceId, Message, Route, ScreenOp};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Unix seconds of the latest frame — the ctl status hook is a plain
/// fn pointer and can't capture the bus; the daemon is a singleton,
/// so a static carries "is the mirror live" just fine.
static LAST_FRAME_TS: AtomicU64 = AtomicU64::new(0);
static LAST_FIR: AtomicU64 = AtomicU64::new(0);

static STATS_RECV: AtomicU64 = AtomicU64::new(0);
/// Bound UDP media port — written once at startup, read when
/// advertising the endpoint to streaming phones.
static UDP_PORT: AtomicU64 = AtomicU64::new(0);
static STATS_FORWARDED: AtomicU64 = AtomicU64::new(0);
static STATS_VIEWER_DROPPED: AtomicU64 = AtomicU64::new(0);

fn streaming() -> bool {
    let ts = LAST_FRAME_TS.load(Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    ts != 0 && now.saturating_sub(ts) < 4
}

/// A cached frame is its canonical binary encoding — replay and
/// forwarding both use the bytes verbatim, no re-serialization ever.
struct Frame {
    key: bool,
    encoded: Vec<u8>,
}

#[derive(Clone)]
struct Geometry {
    display_w: u32,
    display_h: u32,
    capture_w: u32,
    capture_h: u32,
}

#[derive(Default)]
struct Inner {
    geometry: Option<Geometry>,
    /// Latest encoder config (SPS/PPS). Kept outside the GOP buffer:
    /// an IDR arriving after it must not wipe it — a late-joining
    /// viewer cannot initialize its decoder without these bytes.
    config: Option<Frame>,
    frames: VecDeque<Frame>,
    phone: Option<DeviceId>,
}

/// Generous on purpose: at 30fps this is two seconds of video. The
/// queue is not a latency-control mechanism — it exists to absorb
/// writer scheduling jitter. Latency control lives upstream, where
/// frames are produced at a rate the consumer provably sustains.
const VIEWER_QUEUE: usize = 64;

struct Bus {
    inner: Mutex<Inner>,
    viewer: Mutex<Option<(u64, mpsc::Sender<Vec<u8>>)>>,
    generation: AtomicU64,
}

impl Bus {
    fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            viewer: Mutex::new(None),
            generation: AtomicU64::new(0),
        }
    }

    /// Replace the active viewer. One viewer is deliberate: competing
    /// mouse pointers are a worse failure mode than a manual reconnect.
    fn attach(&self, tx: mpsc::Sender<Vec<u8>>) -> u64 {
        let gen_id = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        *self.viewer.lock().unwrap() = Some((gen_id, tx));
        gen_id
    }

    fn detach(&self, gen_id: u64) {
        let mut viewer = self.viewer.lock().unwrap();
        if matches!(&*viewer, Some((g, _)) if *g == gen_id) {
            *viewer = None;
        }
    }

    fn send_viewer(&self, payload: Vec<u8>) {
        let mut guard = self.viewer.lock().unwrap();
        if let Some((_gen, tx)) = &*guard {
            match tx.try_send(payload) {
                Ok(()) => {
                    STATS_FORWARDED.fetch_add(1, Ordering::Relaxed);
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    // Never drop the frame — drop the VIEWER. Two seconds
                    // of buffer means it is genuinely stuck, and a stuck
                    // viewer is a bug to surface loudly, not a condition
                    // to paper over with reference-chain corruption.
                    STATS_VIEWER_DROPPED.fetch_add(1, Ordering::Relaxed);
                    warn!("viewer backlogged beyond 64 frames — disconnecting it");
                    *guard = None;
                }
                Err(_) => {}
            }
        }
    }

    fn replay(&self) -> Vec<Vec<u8>> {
        let inner = self.inner.lock().unwrap();
        let mut out = Vec::new();
        if let Some(g) = &inner.geometry {
            out.push(json!({
                "type": "state",
                "display_w": g.display_w,
                "display_h": g.display_h,
                "capture_w": g.capture_w,
                "capture_h": g.capture_h,
            }).to_string().into_bytes());
        }
        // Config + the NEWEST keyframe only. Replaying the whole GOP
        // tail was the pre-FIR design: hundreds of stale P-frames the
        // viewer must grind through at decode speed, for a picture
        // already outdated when it lands — and the burst itself floods
        // the viewer's wire queue into its realtime-debt drain, which
        // then drops the chain the replay just delivered. The keyframe
        // alone paints the screen instantly (mostly-static screens are
        // usually pixel-identical to live); the viewer's cold-start FIR
        // pulls a fresh keyframe within one frame interval.
        if let Some(f) = inner.frames.iter().rev().find(|f| f.key) {
            out.push(f.encoded.clone());
        }
        out
    }
}

pub fn feature() -> Feature {
    Feature::new("screen", &["screen_state", "screen_frame", "screen_end"], |ctx| Box::pin(run(ctx)))
        .with_status(|_| json!({"socket": sock_path(), "streaming": streaming()}))
}

fn sock_path() -> std::path::PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join("murmur-screen.sock")
}

async fn run(ctx: FeatureCtx) -> anyhow::Result<()> {
    let shared = ctx.shared;
    let mut inbox = ctx.inbox.expect("screen consumes peer messages");
    let bus = Arc::new(Bus::new());

    let path = sock_path();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    info!("screen socket: {}", path.display());

    // UDP media plane: the lossy fast path. Live video wants newest-only
    // delivery, which TCP cannot express — one retransmit head-of-line
    // blocks every frame behind it. Here loss is per-fragment and
    // visible, incomplete frames simply never exist, and the viewer's
    // FIR loop heals the chain in one frame interval. The socket is
    // bound ephemeral and advertised to streaming phones via
    // ScreenUdpEndpoint; datagrams authenticate themselves with the
    // family key, so no access control beyond AEAD is needed.
    let udp = {
        // A keyframe arrives as dozens of fragments in microseconds;
        // the default kernel receive buffer drops the tail of exactly
        // those bursts. Loss is tolerable by design, self-inflicted
        // loss is not.
        let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
        s.set_recv_buffer_size(4 * 1024 * 1024)?;
        s.set_nonblocking(true)?;
        s.bind(&std::net::SocketAddr::from(([0, 0, 0, 0], 0)).into())?;
        tokio::net::UdpSocket::from_std(std::net::UdpSocket::from(s))?
    };
    let udp_port = udp.local_addr()?.port() as u32;
    UDP_PORT.store(udp_port as u64, Ordering::Relaxed);
    info!("screen udp media socket: :{udp_port}");
    {
        let bus = bus.clone();
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut reasm = murmur_proto::media::dgram::Reassembler::new();
            let mut buf = vec![0u8; 65535];
            loop {
                let Ok((n, _peer)) = udp.recv_from(&mut buf).await else { continue };
                // AEAD first: anything without the family key is noise
                // and dies here — the only access control a sealed
                // datagram needs.
                let plain = {
                    let keys = shared.keys.read().unwrap();
                    keys.current.open(&buf[..n]).ok()
                };
                let Some(plain) = plain else { continue };
                let Some(frag) = murmur_proto::media::dgram::decode(&plain) else { continue };
                if let Some(frame) = reasm.push(frag) {
                    // Same pipeline as wire frames — the reassembled
                    // frame is indistinguishable from a TCP one, and
                    // that is the point: one path, two transports.
                    let phone = bus.inner.lock().unwrap().phone;
                    if let Some(phone) = phone {
                        handle_wire(&bus, &shared, phone, &Message::ScreenFrame {
                            seq: frame.seq,
                            key: frame.key,
                            config: frame.config,
                            ts: frame.ts,
                            data_b64: frame.payload,
                        });
                    }
                }
            }
        });
    }

    // Pipeline telemetry: recv rate vs forward rate vs viewer drops.
    // recv < 30fps means the wire/phone is the bottleneck; drops mean
    // the viewer is.
    tokio::spawn(async {
        let mut last = (0u64, 0u64, 0u64);
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let r = STATS_RECV.load(Ordering::Relaxed);
            let f = STATS_FORWARDED.load(Ordering::Relaxed);
            let d = STATS_VIEWER_DROPPED.load(Ordering::Relaxed);
            if r != last.0 {
                info!(
                    "screen pipe: recv +{} fwd +{} viewer-dropped +{}",
                    r - last.0,
                    f - last.1,
                    d - last.2
                );
            }
            last = (r, f, d);
        }
    });

    loop {
        tokio::select! {
            msg = inbox.recv() => {
                let Some((from, msg)) = msg else { return Ok(()) };
                handle_wire(&bus, &shared, from, &msg);
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                spawn_client(stream, bus.clone(), shared.clone());
            }
        }
    }
}

fn handle_wire(bus: &Arc<Bus>, shared: &Arc<Shared>, from: DeviceId, msg: &Message) {
    match msg {
        Message::ScreenState { display_w, display_h, capture_w, capture_h } => {
            // A phone (re)starting its stream gets the UDP endpoint
            // advertisement — cheap, rare, and exactly when it matters.
            if let Err(e) = shared.send(Route::Device(from), &Message::ScreenUdpEndpoint { udp_port: UDP_PORT.load(Ordering::Relaxed) as u32 }) {
                warn!("udp endpoint advertise: {e:#}");
            }
            {
                let mut inner = bus.inner.lock().unwrap();
                inner.phone = Some(from);
                inner.geometry = Some(Geometry {
                    display_w: *display_w,
                    display_h: *display_h,
                    capture_w: *capture_w,
                    capture_h: *capture_h,
                });
            }
            bus.send_viewer(json!({
                "type": "state",
                "display_w": display_w,
                "display_h": display_h,
                "capture_w": capture_w,
                "capture_h": capture_h,
            }).to_string().into_bytes());
        }
        Message::ScreenEnd => {
            // The capture died on the phone — viewers drop to their
            // pre-stream state instead of freezing on the last frame.
            // Clear the GOP cache too: replaying a dead stream's tail
            // to the next viewer would resurrect the zombie.
            {
                let mut inner = bus.inner.lock().unwrap();
                inner.frames.clear();
                inner.config = None;
                inner.phone = None;
            }
            LAST_FRAME_TS.store(0, Ordering::Relaxed);
            bus.send_viewer(br#"{"type":"end"}"#.to_vec());
        }
        Message::ScreenFrame { seq, key, config, ts, data_b64 } => {
            LAST_FRAME_TS.store(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
                Ordering::Relaxed,
            );
            // Encode once, use everywhere: the GOP cache, the replay
            // and the live forward all share these exact bytes.
            let encoded = murmur_proto::media::MediaFrame {
                seq: *seq,
                ts: *ts,
                key: *key,
                config: *config,
                payload: data_b64.clone(),
            }
            .encode();
            {
                let mut inner = bus.inner.lock().unwrap();
                inner.phone = Some(from);
                let frame = Frame { key: *key, encoded: encoded.clone() };
                if *config {
                    inner.config = Some(frame);
                } else {
                    // IDR starts a new GOP. Replay for a late viewer is
                    // config plus everything since that point — enough
                    // for the decoder without needing a stream restart.
                    if *key {
                        inner.frames.clear();
                    }
                    inner.frames.push_back(frame);
                }
                // 5s GOP at 60fps is 300 frames; the cap must hold a full
                // GOP or a late viewer's replay starts mid-chain — broken
                // by construction. Headroom above that is defensive.
                while inner.frames.len() > 360 {
                    inner.frames.pop_front();
                }
            }
            STATS_RECV.fetch_add(1, Ordering::Relaxed);
            bus.send_viewer(encoded);
        }
        _ => {}
    }
}

fn spawn_client(
    stream: tokio::net::UnixStream,
    bus: Arc<Bus>,
    shared: Arc<Shared>,
) {
    tokio::spawn(async move {
        // A small send buffer is a correctness feature, not a tuning
        // knob: the kernel buffer is a FIFO no conflation can reach, so
        // the smaller it is, the sooner backpressure hits the bounded
        // channel — where stale frames die instead of ageing silently.
        // 128 KiB still fits the largest keyframe line many times over.
        {
            use std::os::unix::io::AsRawFd;
            let fd = stream.as_raw_fd();
            let size: libc::c_int = 128 * 1024;
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    &size as *const _ as *const libc::c_void,
                    std::mem::size_of_val(&size) as libc::socklen_t,
                );
            }
        }
        let (mut r, mut w) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(VIEWER_QUEUE);
        let gen_id = bus.attach(tx);
        // Family shape first, before any replay: the viewer decides
        // whether its "start mirroring" button can even mean something
        // — with zero phones in the roster a request goes nowhere, and
        // a button that can't work is a lie in the ui.
        let phones = shared
            .roster
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, m)| m.kind == murmur_proto::DeviceKind::Phone)
            .count();
        let mut replay = vec![
            json!({"type": "family", "phones": phones}).to_string().into_bytes()
        ];
        replay.extend(bus.replay());
        let bus_w = bus.clone();
        let writer = tokio::spawn(async move {
            // Every frame on the socket is length-prefixed — replay and
            // live traffic share the exact same framing. Replay goes
            // down first: those frames are the viewer's only way to
            // initialize its decoder mid-stream.
            for payload in replay {
                let len = (payload.len() as u32).to_le_bytes();
                if w.write_all(&len).await.is_err() || w.write_all(&payload).await.is_err() {
                    return;
                }
            }
            while let Some(payload) = rx.recv().await {
                let len = (payload.len() as u32).to_le_bytes();
                if w.write_all(&len).await.is_err() || w.write_all(&payload).await.is_err() {
                    break;
                }
            }
        });

        // Viewer → daemon direction: same length-prefixed framing,
        // payloads always JSON control text — media never flows uphill.
        let mut lenbuf = [0u8; 4];
        loop {
            use tokio::io::AsyncReadExt;
            if r.read_exact(&mut lenbuf).await.is_err() {
                break;
            }
            let len = u32::from_le_bytes(lenbuf) as usize;
            if len > 1024 * 1024 {
                break;
            }
            let mut payload = vec![0u8; len];
            if r.read_exact(&mut payload).await.is_err() {
                break;
            }
            if let Ok(text) = std::str::from_utf8(&payload) {
                handle_viewer_line(&bus, &shared, text);
            }
        }
        writer.abort();
        bus_w.detach(gen_id);
    });
}

fn handle_viewer_line(bus: &Arc<Bus>, shared: &Arc<Shared>, line: &str) {
    let v: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return,
    };
    let ty = v["type"].as_str().unwrap_or("");
    let op = match ty {
        "tap" => Some(ScreenOp::Tap {
            x: (v["x"].as_f64().unwrap_or(0.5) as f32).clamp(0.0, 1.0),
            y: (v["y"].as_f64().unwrap_or(0.5) as f32).clamp(0.0, 1.0),
        }),
        "swipe" => Some(ScreenOp::Swipe {
            x1: (v["x1"].as_f64().unwrap_or(0.0) as f32).clamp(0.0, 1.0),
            y1: (v["y1"].as_f64().unwrap_or(0.0) as f32).clamp(0.0, 1.0),
            x2: (v["x2"].as_f64().unwrap_or(0.0) as f32).clamp(0.0, 1.0),
            y2: (v["y2"].as_f64().unwrap_or(0.0) as f32).clamp(0.0, 1.0),
            duration_ms: v["duration_ms"].as_u64().unwrap_or(250).min(5000) as u32,
        }),
        "text" => v["text"].as_str().map(|text| ScreenOp::Text {
            text: text.chars().take(4096).collect(),
        }),
        "touch_down" => Some(ScreenOp::TouchDown {
            x: (v["x"].as_f64().unwrap_or(0.5) as f32).clamp(0.0, 1.0),
            y: (v["y"].as_f64().unwrap_or(0.5) as f32).clamp(0.0, 1.0),
            id: v["id"].as_u64().unwrap_or(0) as u32,
        }),
        "touch_move" => Some(ScreenOp::TouchMove {
            x: (v["x"].as_f64().unwrap_or(0.5) as f32).clamp(0.0, 1.0),
            y: (v["y"].as_f64().unwrap_or(0.5) as f32).clamp(0.0, 1.0),
            id: v["id"].as_u64().unwrap_or(0) as u32,
        }),
        "touch_up" => Some(ScreenOp::TouchUp {
            x: (v["x"].as_f64().unwrap_or(0.5) as f32).clamp(0.0, 1.0),
            y: (v["y"].as_f64().unwrap_or(0.5) as f32).clamp(0.0, 1.0),
            id: v["id"].as_u64().unwrap_or(0) as u32,
        }),
        "key" => v["text"].as_str().map(|text| ScreenOp::Key {
            text: text.chars().take(64).collect(),
        }),
        "backspace" => Some(ScreenOp::Backspace),
        "keyframe" => {
            // FIR relay, rate-limited: a flapping viewer must not turn
            // into a keyframe flood — every IDR is a bandwidth spike.
            // One per half-second is enough: recovery takes one frame
            // interval, further requests within it are redundant.
            let phone = bus.inner.lock().unwrap().phone;
            if let Some(phone) = phone {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let due = now.saturating_sub(LAST_FIR.load(Ordering::Relaxed)) >= 500;
                if due {
                    LAST_FIR.store(now, Ordering::Relaxed);
                    if let Err(e) = shared.send(Route::Device(phone), &Message::ScreenKeyframeRequest) {
                        warn!("keyframe request send: {e:#}");
                    }
                }
            }
            return;
        }
        "request" | "stop" => {
            // Both lifecycle verbs go to every phone in the roster
            // (usually exactly one): a request works before any stream
            // exists, and a stop must land even if this daemon somehow
            // never saw the first frame. A phone not mirroring ignores
            // stop trivially.
            let phones: Vec<DeviceId> = shared
                .roster
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, m)| m.kind == murmur_proto::DeviceKind::Phone)
                .map(|(id, _)| *id)
                .collect();
            if phones.is_empty() {
                warn!("screen {ty} ignored — no phones in the family");
            }
            let msg = if ty == "request" { Message::ScreenRequest } else { Message::ScreenStop };
            for phone in phones {
                match shared.send(Route::Device(phone), &msg) {
                    Ok(()) => info!("screen {ty} sent to {phone}"),
                    Err(e) => warn!("screen {ty} send: {e:#}"),
                }
            }
            return;
        }
        _ => None,
    };
    let Some(op) = op else { return };
    let phone = bus.inner.lock().unwrap().phone;
    let Some(phone) = phone else {
        warn!("screen input ignored — no phone stream yet");
        return;
    };
    if let Err(e) = shared.send(Route::Device(phone), &Message::ScreenCommand { op }) {
        warn!("screen command send: {e:#}");
    }
}
