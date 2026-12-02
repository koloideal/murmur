//! Screen mirroring seam: the daemon owns the encrypted wire and forwards
//! decoded-ready H.264 access units to one local viewer over a unix socket.
//! The viewer owns rendering and pointer mapping; commands flow back as
//! ScreenCommand messages to the phone that is streaming.
//!
//! Wire side: consumes `screen_state` / `screen_frame`.
//! Local side: newline-delimited JSON on `$XDG_RUNTIME_DIR/murmur-screen.sock`.
//! Viewer input uses the same normalized 0..1 coordinates as the wire.

use crate::feature::{Feature, FeatureCtx};
use crate::state::Shared;
use murmur_proto::{DeviceId, Message, Route, ScreenOp};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Unix seconds of the latest frame — the ctl status hook is a plain
/// fn pointer and can't capture the bus; the daemon is a singleton,
/// so a static carries "is the mirror live" just fine.
static LAST_FRAME_TS: AtomicU64 = AtomicU64::new(0);

fn streaming() -> bool {
    let ts = LAST_FRAME_TS.load(Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    ts != 0 && now.saturating_sub(ts) < 4
}

#[derive(Clone)]
struct Frame {
    seq: u64,
    key: bool,
    config: bool,
    data_b64: String,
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

struct Bus {
    inner: Mutex<Inner>,
    viewer: Mutex<Option<(u64, mpsc::UnboundedSender<String>)>>,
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
    fn attach(&self, tx: mpsc::UnboundedSender<String>) -> u64 {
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

    fn send_viewer(&self, line: String) {
        if let Some((_, tx)) = &*self.viewer.lock().unwrap() {
            let _ = tx.send(line);
        }
    }

    fn replay(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        let mut out = Vec::new();
        if let Some(g) = &inner.geometry {
            out.push(json!({
                "type": "state",
                "display_w": g.display_w,
                "display_h": g.display_h,
                "capture_w": g.capture_w,
                "capture_h": g.capture_h,
            }).to_string());
        }
        for f in inner.config.iter().chain(inner.frames.iter()) {
            out.push(json!({
                "type": "frame",
                "seq": f.seq,
                "key": f.key,
                "data": f.data_b64,
            }).to_string());
        }
        out
    }
}

pub fn feature() -> Feature {
    Feature::new("screen", &["screen_state", "screen_frame"], |ctx| Box::pin(run(ctx)))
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

    loop {
        tokio::select! {
            msg = inbox.recv() => {
                let Some((from, msg)) = msg else { return Ok(()) };
                handle_wire(&bus, from, &msg);
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                spawn_client(stream, bus.clone(), shared.clone());
            }
        }
    }
}

fn handle_wire(bus: &Arc<Bus>, from: DeviceId, msg: &Message) {
    match msg {
        Message::ScreenState { display_w, display_h, capture_w, capture_h } => {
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
            }).to_string());
        }
        Message::ScreenFrame { seq, key, config, data_b64 } => {
            LAST_FRAME_TS.store(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
                Ordering::Relaxed,
            );
            {
                let mut inner = bus.inner.lock().unwrap();
                inner.phone = Some(from);
                let frame = Frame {
                    seq: *seq,
                    key: *key,
                    config: *config,
                    data_b64: data_b64.clone(),
                };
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
                // Encoder keyframe interval is 2s at 30fps; cap the replay
                // buffer defensively in case an OEM ignores it.
                while inner.frames.len() > 180 {
                    inner.frames.pop_front();
                }
            }
            bus.send_viewer(json!({
                "type": "frame",
                "seq": seq,
                "key": key,
                "data": data_b64,
            }).to_string());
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
        let (r, mut w) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let replay_tx = tx.clone();
        let gen_id = bus.attach(tx);
        for line in bus.replay() {
            let _ = replay_tx.send(line);
        }
        let bus_w = bus.clone();
        let writer = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if w.write_all(line.as_bytes()).await.is_err()
                    || w.write_all(b"\n").await.is_err()
                {
                    break;
                }
            }
        });

        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            handle_viewer_line(&bus, &shared, &line);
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
        "request" => {
            // No op to execute — ask every phone in the roster (usually
            // exactly one) to surface the capture consent. Works before
            // any stream exists: that's the whole point.
            let phones: Vec<DeviceId> = shared
                .roster
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, m)| m.kind == murmur_proto::DeviceKind::Phone)
                .map(|(id, _)| *id)
                .collect();
            if phones.is_empty() {
                warn!("screen request ignored — no phones in the family");
            }
            for phone in phones {
                if let Err(e) = shared.send(Route::Device(phone), &Message::ScreenRequest) {
                    warn!("screen request send: {e:#}");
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
