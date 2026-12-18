//! murmur-screen: local viewer for the phone's mirrored display.
//!
//! The daemon owns transport and encryption and exposes H.264 access units
//! on `$XDG_RUNTIME_DIR/murmur-screen.sock`; this binary owns rendering,
//! pointer mapping and the optional text-entry lane. Clicks are taps,
//! drags are swipes, text below the image is whole-string input.

use anyhow::Context;
use base64::Engine;
use eframe::egui;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use serde_json::json;
use std::io::{BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

mod dash;

#[derive(Clone, Copy, Default)]
struct Geometry {
    display_w: u32,
    display_h: u32,
    capture_w: u32,
    capture_h: u32,
}

struct FrameImage {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
    /// Phone wallclock at the encoder output — the zero point of the
    /// pipeline. 0 for config/replay frames without telemetry.
    ts: u64,
}


// Gruvbox dark — the same palette the Android app uses (mobile/…/Theme.kt),
// so the viewer reads as the same product, not a stock egui demo.
mod gb {
    use eframe::egui::Color32;
    pub const BG0H: Color32 = Color32::from_rgb(0x1D, 0x20, 0x21);
    pub const BG0: Color32 = Color32::from_rgb(0x28, 0x28, 0x28);
    pub const BG1: Color32 = Color32::from_rgb(0x3C, 0x38, 0x36);
    pub const BG2: Color32 = Color32::from_rgb(0x50, 0x49, 0x45);
    pub const FG1: Color32 = Color32::from_rgb(0xEB, 0xDB, 0xB2);
    pub const FG4: Color32 = Color32::from_rgb(0xA8, 0x99, 0x84);
    pub const GRAY: Color32 = Color32::from_rgb(0x92, 0x83, 0x74);
    pub const YELLOW: Color32 = Color32::from_rgb(0xFA, 0xBD, 0x2F);
    pub const GREEN: Color32 = Color32::from_rgb(0xB8, 0xBB, 0x26);
}

fn unbounded(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name("unbounded".into()))
}

/// The window is the phone — its real physical size, not a convenient
/// round number. The panel reports true density over adb (409.4×409.9
/// dpi for 1080×2340), so the mirrored screen lands on the laptop panel
/// at the same millimetres it occupies in your hand.
const PHONE_W_MM: f32 = 1080.0 / 409.43 * 25.4;
const PHONE_H_MM: f32 = 2340.0 / 409.90 * 25.4;
const PHONE_ASPECT: f32 = 1080.0 / 2340.0;

/// px-per-mm of the panel this window opens on, asked from the running
/// compositor — hardcoding a laptop DPI would defeat the point. Fallback
/// is this machine's eDP-1 (1920×1080 over 340×190mm).
fn monitor_px_per_mm() -> (f32, f32) {
    let fallback = (1920.0 / 340.0, 1080.0 / 190.0);
    let out = std::process::Command::new("hyprctl")
        .args(["monitors", "-j"])
        .output();
    let Ok(out) = out else { return fallback };
    let Ok(monitors) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return fallback;
    };
    let Some(m) = monitors.as_array().and_then(|a| a.first()) else {
        return fallback;
    };
    let (w, h, mw, mh) = (
        m["width"].as_f64().unwrap_or(0.0) as f32,
        m["height"].as_f64().unwrap_or(0.0) as f32,
        m["physicalWidth"].as_f64().unwrap_or(0.0) as f32,
        m["physicalHeight"].as_f64().unwrap_or(0.0) as f32,
    );
    if mw <= 0.0 || mh <= 0.0 {
        return fallback;
    }
    (w / mw, h / mh)
}

/// Inner window size: the phone screen at true scale plus the chrome
/// around it — wordmark strip, uniform margins, the input bar.
fn window_size() -> (f32, f32) {
    let (px_x, px_y) = monitor_px_per_mm();
    let video_w = PHONE_W_MM * px_x;
    let video_h = PHONE_H_MM * px_y;
    // chrome: 64 wordmark + 18+29 margins + ~76 input bar, sides 18+18
    (video_w + 36.0 + 8.0, video_h + 64.0 + 29.0 + 76.0)
}

fn setup_style(ctx: &egui::Context) {
    // Fonts bundled with the Android app — Unbounded for display,
    // Onest for text; OFL-licensed, shipped in mobile/…/res/font.
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "onest".into(),
        egui::FontData::from_static(include_bytes!("../assets/onest.ttf")).into(),
    );
    fonts.font_data.insert(
        "unbounded".into(),
        egui::FontData::from_static(include_bytes!("../assets/unbounded.ttf")).into(),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "onest".into());
    fonts
        .families
        .insert(egui::FontFamily::Name("unbounded".into()), vec!["unbounded".into()]);
    ctx.set_fonts(fonts);

    let mut v = egui::Visuals::dark();
    v.panel_fill = gb::BG0H;
    v.window_fill = gb::BG0H;
    v.extreme_bg_color = gb::BG1;
    v.faint_bg_color = gb::BG0;
    v.widgets.noninteractive.bg_fill = gb::BG0;
    v.widgets.noninteractive.fg_stroke.color = gb::FG1;
    v.widgets.inactive.bg_fill = gb::BG1;
    v.widgets.inactive.fg_stroke.color = gb::FG1;
    v.widgets.hovered.bg_fill = gb::BG2;
    v.widgets.hovered.fg_stroke.color = gb::FG1;
    v.widgets.active.bg_fill = gb::BG2;
    v.widgets.active.fg_stroke.color = gb::FG1;
    v.selection.bg_fill = gb::BG2;
    ctx.set_visuals(v);
}

fn sock_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("murmur-screen.sock")
}

fn main() -> anyhow::Result<()> {
    // Hand-rolled flags — this binary is a GUI viewer, not a CLI, but
    // install-client.sh sanity-checks every binary with `--help`.
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--dash" | "dash" => return dash::run(),
            "--help" | "-h" => {
                println!(
                    "murmur-screen {}\n\nviewer for the phone's mirrored screen. start mirroring\non the phone (screen card → start), then run this. clicks are taps,\ndrags are swipes, the text bar writes whole strings into focused fields.\n\nusage: murmur-screen [--dash]

  --dash   the island click window: family pulse, screen + invite actions",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            "--version" | "-V" => {
                println!("murmur-screen {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other} — try --help");
                std::process::exit(1);
            }
        }
    }
    let stream = UnixStream::connect(sock_path()).context(
        "connect murmur-screen.sock — is murmurd running? (start the phone mirror first)",
    )?;
    // One shared writer behind a mutex — input lines are tiny and the
    // socket is local, so direct writes never stall the GUI; and the
    // exit path can flush the final stop line synchronously, which a
    // detached writer thread could never guarantee.
    let writer = Arc::new(Mutex::new(stream.try_clone()?));

    let geometry = Arc::new(Mutex::new(Geometry::default()));
    // Phone said "capture ended" — the ui drops back to the start
    // screen instead of freezing on the last decoded frame.
    let stream_end = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Phones in the family as the daemon's roster knows it — the
    // connect-time family message carries it; a missing phone makes
    // the "start mirroring" button a lie, so the idle ui hides it.
    let family_phones = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
    // The decode thread needs to wake the ui the moment a frame lands —
    // otherwise a frame arriving right after a repaint waits out the
    // whole 16ms repaint tick of pure latency. egui::Context is created
    // inside run_native, so the first update() hands a clone back here.
    let ui_wake: Arc<std::sync::Mutex<Option<egui::Context>>> =
        Arc::new(std::sync::Mutex::new(None));
    let (frame_tx, frame_rx) = mpsc::channel::<FrameImage>();
    // Render-queue depth shared as a counter — std channels expose no
    // len(), and the decode loop needs it for pre-conversion drops.
    let render_depth = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // Reader and decoder are separate threads joined by an UNBOUNDED,
    // strictly-ordered channel — and nothing may ever evict an encoded
    // frame from it. H.264 P-frames form a reference chain: dropping
    // one pre-decode corrupts every frame until the next keyframe,
    // which is exactly what reduced the render rate to the 2s GOP
    // interval (measured: 2fps at 120fps input). Conflation is only
    // correct AFTER decode — the render side keeps the latest decoded
    // image and discards the rest. Ordering no longer needs a separate
    // config lane: config frames arrive in the same ordered stream.
    use murmur_proto::media::MediaFrame;
    let (wire_tx, wire_rx) = mpsc::channel::<MediaFrame>();
    // Wire-queue depth, shared as a counter (std channels hide len()).
    // This is the decoder's realtime-debt gauge: frames arrive at the
    // encoder's rate and leave at the decoder's rate — if the decoder
    // ever falls behind, depth grows monotonically and every queued
    // frame is a frame of ADDED latency. Queued staleness is loss in
    // every sense that matters, so the answer is the same one the
    // jitter buffer gives a broken chain: declare loss, FIR, restart
    // at the freshest keyframe.
    let wire_depth = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // RGBA buffer pool: the decoder fills a buffer and hands ownership
    // to the render side, which returns it here after use — 3MB of
    // alloc churn per frame becomes zero steady-state allocation.
    let (pool_tx, pool_rx) = mpsc::channel::<Vec<u8>>();
    {
        let geometry = geometry.clone();
        let stream_end = stream_end.clone();
        let family_phones = family_phones.clone();
        let wire_depth = wire_depth.clone();
        std::thread::spawn(move || {
            // Length-prefixed framing, demux by magic: binary media is
            // the hot path and never touches a JSON parser; control
            // payloads stay JSON — rare and tiny.
            let mut r = BufReader::new(stream);
            loop {
                let mut lenbuf = [0u8; 4];
                if r.read_exact(&mut lenbuf).is_err() {
                    break;
                }
                let len = u32::from_le_bytes(lenbuf) as usize;
                if len > 8 * 1024 * 1024 {
                    break;
                }
                let mut payload = vec![0u8; len];
                if r.read_exact(&mut payload).is_err() {
                    break;
                }
                if MediaFrame::is_media(&payload) {
                    if let Some((mf, _)) = MediaFrame::decode(&payload) {
                        if wire_tx.send(mf).is_ok() {
                            wire_depth.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    continue;
                }
                let Ok(v) = serde_json::from_slice::<serde_json::Value>(&payload) else { continue };
                match v["type"].as_str().unwrap_or("") {
                    "state" => {
                        *geometry.lock().unwrap() = Geometry {
                            display_w: v["display_w"].as_u64().unwrap_or(0) as u32,
                            display_h: v["display_h"].as_u64().unwrap_or(0) as u32,
                            capture_w: v["capture_w"].as_u64().unwrap_or(0) as u32,
                            capture_h: v["capture_h"].as_u64().unwrap_or(0) as u32,
                        };
                    }
                    "end" => {
                        stream_end.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    "family" => {
                        if let Some(n) = v["phones"].as_u64() {
                            family_phones.store(n, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    _ => {}
                }
            }
        });
    }
    {
        let render_depth = render_depth.clone();
        let fir_writer = writer.clone();
        let ui_wake = ui_wake.clone();
        std::thread::spawn(move || {
        let mut decoder = match Decoder::new() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("decoder init failed: {e}");
                return;
            }
        };
        // UDP made ordering the receiver's problem: datagrams overtake
        // each other, and treating a reorder as loss would fire FIR
        // storms on a healthy stream. So this is a jitter buffer, not a
        // gate: out-of-order frames wait briefly for their missing
        // predecessors; only a gap that outlives the grace is LOSS —
        // chain broken, FIR fired, skip to the next keyframe. Encoded
        // frames are still never dropped before decode otherwise: the
        // reference chain is sacred.
        let mut expect_seq: Option<u64> = None;
        let mut pending: std::collections::BTreeMap<u64, (MediaFrame, Instant)> =
            std::collections::BTreeMap::new();
        let mut decode_total = std::time::Duration::ZERO;
        let mut convert_total = std::time::Duration::ZERO;
        let mut decode_count = 0u32;
        let mut ok_out = 0u32;
        let mut ok_none = 0u32;
        let mut errs = 0u32;
        let mut skips = 0u32;

        // One frame into the decoder + render channel. Statistics live
        // here because this is the only place frames are consumed.
        macro_rules! emit {
            ($f:expr) => {{
                let f = &$f;
                let t0 = Instant::now();
                let out = decoder.decode(&f.payload);
                decode_total += t0.elapsed();
                decode_count += 1;
                match &out {
                    Ok(Some(_)) => ok_out += 1,
                    Ok(None) => ok_none += 1,
                    Err(_) => errs += 1,
                }
                if let Ok(Some(yuv)) = out {
                    if render_depth.load(std::sync::atomic::Ordering::Relaxed) < 2 {
                        let (w, h) = yuv.dimensions();
                        let need = yuv.rgba8_len();
                        let mut buf = pool_rx.try_recv().unwrap_or_default();
                        buf.clear();
                        buf.resize(need, 0u8);
                        let cv0 = Instant::now();
                        yuv.write_rgba8(&mut buf);
                        convert_total += cv0.elapsed();
                        let img = FrameImage { width: w, height: h, rgba: buf, ts: f.ts };
                        if frame_tx.send(img).is_ok() {
                            render_depth.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if let Some(ctx) = ui_wake.lock().unwrap().as_ref() {
                                ctx.request_repaint();
                            }
                        }
                    }
                }
                if decode_count >= 240 {
                    if let Ok(mut log) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open("/tmp/murmur-screen-decode.log")
                    {
                        use std::io::Write as _;
                        let _ = writeln!(
                            log,
                            "decoder: {:.1}ms+{:.1}ms conv/frame over {} — out {} buffered {} err {} skips {}",
                            decode_total.as_secs_f64() * 1000.0 / decode_count as f64,
                            convert_total.as_secs_f64() * 1000.0 / decode_count as f64,
                            decode_count, ok_out, ok_none, errs, skips
                        );
                    }
                    decode_total = std::time::Duration::ZERO;
                    convert_total = std::time::Duration::ZERO;
                    decode_count = 0;
                    ok_out = 0;
                    ok_none = 0;
                    errs = 0;
                    skips = 0;
                }
            }};
        }

        // Loss declaration: the chain is broken past repair — fire FIR
        // and either restart from a keyframe already waiting in the
        // jitter buffer or go dark until one arrives.
        macro_rules! declare_loss {
            () => {{
                write_frame(&fir_writer, br#"{"type":"keyframe"}"#);
                let restart = pending.iter().find(|(_, (f, _))| f.key).map(|(s, _)| *s);
                match restart {
                    Some(seq) => {
                        expect_seq = Some(seq);
                    }
                    None => {
                        pending.clear();
                        expect_seq = None;
                    }
                }
            }};
        }

        loop {
            // Realtime debt check: if the decoder is behind by more
            // than half a second of stream, everything queued is stale
            // latency the user will see as lag. Drain to the freshest
            // keyframe in the queue (or empty it entirely and wait),
            // declare loss — the FIR resyncs the chain in one frame.
            let depth = wire_depth.load(std::sync::atomic::Ordering::Relaxed);
            if depth > 30 {
                // Drain, but keep the chain intact: find the NEWEST
                // keyframe in the queue and hold onto every frame after
                // it — K, K+1, ..., N is a valid contiguous chain, and
                // decoding the burst at full speed catches us up to live
                // with zero wire traffic. Dropping the post-key P-frames
                // would break the very chain the jump was meant to save
                // and force a pointless FIR round-trip.
                let mut newest_key: Option<MediaFrame> = None;
                let mut tail: Vec<MediaFrame> = Vec::new();
                while let Ok(queued) = wire_rx.try_recv() {
                    wire_depth.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                    if queued.config {
                        // SPS/PPS is decoder STATE, not chain content —
                        // dropping it in the drain would leave a fresh
                        // decoder unable to decode even the keyframe we
                        // jump to. Feed it through, it costs microseconds.
                        let _ = decoder.decode(&queued.payload);
                    } else if queued.key {
                        tail.clear();
                        newest_key = Some(queued);
                    } else if newest_key.is_some() {
                        tail.push(queued);
                    }
                }
                pending.clear();
                match newest_key {
                    // Chain intact from this keyframe onward — decode
                    // the burst. No FIR: nothing was lost on the wire,
                    // the debt was local queueing.
                    Some(kf) => {
                        expect_seq = Some(kf.seq.wrapping_add(1));
                        emit!(kf);
                        // The tail is contiguous only if the wire lost
                        // nothing inside it — a seq gap mid-tail means
                        // the reference chain is broken past that point
                        // and everything after is undecodable garbage.
                        // Emit until the first gap, then the normal loop
                        // loss-detection takes over for the rest.
                        let mut expect = expect_seq.unwrap();
                        for nf in tail {
                            if nf.seq != expect {
                                expect_seq = Some(expect);
                                declare_loss!();
                                break;
                            }
                            expect = nf.seq.wrapping_add(1);
                            emit!(nf);
                        }
                        expect_seq = Some(expect);
                    }
                    // No keyframe queued at all — the chain ahead is
                    // unusable without one. Declare loss: FIR resyncs.
                    None => {
                        expect_seq = None;
                        declare_loss!();
                    }
                }
                skips += 1;
            }

            // Bounded wait: the jitter buffer's grace expiry needs a
            // timer even when no traffic arrives.
            let f = match wire_rx.recv_timeout(std::time::Duration::from_millis(30)) {
                Ok(f) => Some(f),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            if let Some(f) = f {
                wire_depth.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                if f.config {
                    let _ = decoder.decode(&f.payload);
                    continue;
                }
                match expect_seq {
                    // Chain dark — only a keyframe restarts it. But
                    // waiting for the 5s GOP is the OLD contract: FIR
                    // exists precisely so a mid-stream join heals in
                    // one frame interval. Ask, don't wait. The daemon
                    // rate-limits FIR upstream; the replay keyframe
                    // usually lands first anyway.
                    None => {
                        if f.key {
                            expect_seq = Some(f.seq.wrapping_add(1));
                            emit!(f);
                        } else {
                            write_frame(&fir_writer, br#"{"type":"keyframe"}"#);
                            skips += 1;
                        }
                    }
                    Some(exp) => {
                        if f.seq < exp {
                            // Late straggler of a reorder — already
                            // accounted for; dropping it is not loss.
                        } else if f.key && f.seq >= exp {
                            // A keyframe resynchronizes everything —
                            // always welcome, chain intact or not.
                            expect_seq = Some(f.seq.wrapping_add(1));
                            emit!(f);
                            // Anything held that the key obsoletes is junk now.
                            pending.retain(|s, _| *s >= expect_seq.unwrap());
                        } else if f.seq == exp {
                            expect_seq = Some(exp.wrapping_add(1));
                            emit!(f);
                        } else {
                            // Out of order — hold briefly. UDP reorders;
                            // reordered is not lost.
                            pending.insert(f.seq, (f, Instant::now()));
                        }
                        // Drain everything that became contiguous.
                        while let Some(exp) = expect_seq {
                            if let Some((nf, _)) = pending.remove(&exp) {
                                expect_seq = Some(exp.wrapping_add(1));
                                emit!(nf);
                            } else {
                                break;
                            }
                        }
                        // Loss detection: gap too deep to be reorder, or
                        // the oldest hold outlived its grace.
                        if let Some(exp) = expect_seq {
                            let too_deep = pending.keys().next().is_some_and(|s| *s >= exp + 3);
                            let too_old = pending
                                .values()
                                .next()
                                .is_some_and(|(_, at)| at.elapsed().as_millis() > 60);
                            if too_deep || too_old {
                                declare_loss!();
                                // The restart may already be contiguous.
                                while let Some(exp) = expect_seq {
                                    if let Some((nf, _)) = pending.remove(&exp) {
                                        expect_seq = Some(exp.wrapping_add(1));
                                        emit!(nf);
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                // Idle tick: grace expiry does not wait for traffic.
                if expect_seq.is_some()
                    && pending.values().next().is_some_and(|(_, at)| at.elapsed().as_millis() > 60)
                {
                    declare_loss!();
                }
            }
        }
        });
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("murmur screen")
            .with_inner_size({
                let (w, h) = window_size();
                [w, h]
            }),
        ..Default::default()
    };
    eframe::run_native(
        "murmur-screen",
        options,
        Box::new(move |cc| {
            setup_style(&cc.egui_ctx);
            Ok(Box::new(ScreenApp {
                frame_rx,
                pool_tx,
                render_depth,
                stream_end,
                family_phones,
                ui_wake: ui_wake.clone(),
                writer,
                geometry,
                texture: None,
                frame_size: (0, 0),
                touch_active: false,
                last_touch: None,
                pinch: None,
                scroll_acc: 0.0,
                scroll_acc_x: 0.0,
                stop_sent: false,
                sized: false,
                latency_ms: 0,
                fps: 0,
                frames_this_second: 0,
                fps_window_start: Instant::now(),
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe: {e}"))
}

/// One length-prefixed frame on the daemon socket, written atomically
/// under the mutex — control payloads are always JSON uphill.
fn write_frame(writer: &Arc<Mutex<UnixStream>>, payload: &[u8]) {
    if let Ok(mut w) = writer.lock() {
        let len = (payload.len() as u32).to_le_bytes();
        let _ = w.write_all(&len);
        let _ = w.write_all(payload);
    }
}

struct PinchState {
    cx: f32,
    cy: f32,
    radius: f32,
    last_zoom: std::time::Instant,
}

struct ScreenApp {
    frame_rx: mpsc::Receiver<FrameImage>,
    pool_tx: mpsc::Sender<Vec<u8>>,
    render_depth: Arc<std::sync::atomic::AtomicUsize>,
    stream_end: Arc<std::sync::atomic::AtomicBool>,
    family_phones: Arc<std::sync::atomic::AtomicU64>,
    ui_wake: Arc<std::sync::Mutex<Option<egui::Context>>>,
    writer: Arc<Mutex<UnixStream>>,
    geometry: Arc<Mutex<Geometry>>,
    texture: Option<egui::TextureHandle>,
    frame_size: (usize, usize),
    touch_active: bool,
    last_touch: Option<(f32, f32)>,
    /// Live two-finger pinch being synthesized for the phone: the
    /// center is frozen where the gesture began (normalized phone
    /// coordinates), the radius evolves with the touchpad's zoom
    /// factor. Ends after a quiet gap — touchpad pinch streams give
    /// no explicit lift event.
    pinch: Option<PinchState>,
    // Touchpad scroll accumulates in normalized phone-screen units until
    // it is worth one gesture — a swipe per pixel event would flood the
    // input channel, and the accessibility dispatcher coalesces worse.
    scroll_acc: f32,
    scroll_acc_x: f32,
    stop_sent: bool,
    /// Text field focus from the previous frame — Escape must not close
    /// the window out from under someone typing.
    /// Window resized to the phone's aspect already — don't fight
    /// manual resizes afterwards.
    sized: bool,
    /// End-to-end latency of the latest frame (phone-encode → here),
    /// rendered fps, decode cost — the pipeline X-ray, live.
    latency_ms: i64,
    fps: u32,
    frames_this_second: u32,
    fps_window_start: Instant,
}

impl ScreenApp {
    fn drain_frames(&mut self, ctx: &egui::Context) {
        if self.stream_end.swap(false, std::sync::atomic::Ordering::Relaxed) {
            // Stream died on the phone: drop the frozen picture and
            // fall back to the start screen — the user reads this as
            // "mirroring is off", which is exactly true.
            self.texture = None;
            self.frame_size = (0, 0);
        }
        let mut latest = None;
        while let Ok(frame) = self.frame_rx.try_recv() {
            self.render_depth.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            // Evicted frames return their buffer to the decoder's pool;
            // the latest one's buffer follows after the texture upload.
            if let Some(prev) = latest.replace(frame) {
                let _ = self.pool_tx.send(prev.rgba);
            }
        }
        if let Some(frame) = latest {
            if frame.ts > 0 {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                self.latency_ms = now_ms as i64 - frame.ts as i64;
            }
            self.frames_this_second += 1;
            if self.fps_window_start.elapsed().as_secs() >= 1 {
                self.fps = self.frames_this_second;
                self.frames_this_second = 0;
                self.fps_window_start = Instant::now();
            }
            self.frame_size = (frame.width, frame.height);
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [frame.width, frame.height],
                &frame.rgba,
            );
            // Reuse the texture handle: creating a fresh GPU texture per
            // frame costs driver allocation churn far beyond the upload
            // itself — measured as the difference between 19fps and
            // vsync-locked rendering.
            match &mut self.texture {
                Some(tex) if tex.size() == [frame.width, frame.height] => {
                    tex.set(img, egui::TextureOptions::LINEAR);
                }
                _ => {
                    self.texture = Some(ctx.load_texture(
                        "phone-screen",
                        img,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
            let _ = self.pool_tx.send(frame.rgba);
        }
    }

    fn content_transform(&self) -> (egui::Vec2, egui::Vec2) {
        let g = *self.geometry.lock().unwrap();
        if g.display_w == 0 || g.display_h == 0 || g.capture_w == 0 || g.capture_h == 0 {
            return (egui::vec2(0.0, 0.0), egui::vec2(1.0, 1.0));
        }
        let display_aspect = g.display_w as f32 / g.display_h as f32;
        let capture_aspect = g.capture_w as f32 / g.capture_h as f32;
        let (mut cw, mut ch) = (1.0f32, 1.0f32);
        if display_aspect > capture_aspect {
            ch = capture_aspect / display_aspect;
        } else {
            cw = display_aspect / capture_aspect;
        }
        (
            egui::vec2((1.0 - cw) / 2.0, (1.0 - ch) / 2.0),
            egui::vec2(cw, ch),
        )
    }

    fn to_phone_norm(&self, pos: egui::Pos2, rect: egui::Rect) -> (f32, f32) {
        let cap_x = ((pos.x - rect.min.x) / rect.width()).clamp(0.0, 1.0);
        let cap_y = ((pos.y - rect.min.y) / rect.height()).clamp(0.0, 1.0);
        let (offset, size) = self.content_transform();
        let x = ((cap_x - offset.x) / size.x).clamp(0.0, 1.0);
        let y = ((cap_y - offset.y) / size.y).clamp(0.0, 1.0);
        (x, y)
    }

    fn send(&self, cmd: serde_json::Value) {
        let payload = serde_json::to_string(&cmd).unwrap_or_default().into_bytes();
        write_frame(&self.writer, &payload);
    }

    /// Closing the window IS "stop watching" — an unwatched capture is
    /// pure battery and privacy cost. Written synchronously: after this
    /// frame the process may not exist anymore.
    fn send_stop(&mut self) {
        if self.stop_sent {
            return;
        }
        self.stop_sent = true;
        self.send(json!({"type": "stop"}));
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.flush();
        }
    }
}

impl eframe::App for ScreenApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        {
            let mut w = self.ui_wake.lock().unwrap();
            if w.is_none() {
                *w = Some(ctx.clone());
            }
        }
        // Ctrl+Q / Escape — the deliberate "I'm done": the mirror STOPS
        // and the process dies on the spot. Not a graceful viewport
        // close — a deliberate kill, so nothing can resurrect the
        // window or leave the stream half-running.
        let close_key = ctx.input(|i| {
            (i.key_pressed(egui::Key::Q) && i.modifiers.ctrl)
                || i.key_pressed(egui::Key::Escape)
        });
        if close_key {
            self.send_stop();
            std::process::exit(0);
        }
        // Native keyboard: no input bar, no focus widget — keystrokes
        // ARE phone input. Clicking a field in the mirror focuses it on
        // the phone; typing here appends at its cursor. egui hands text
        // as unicode scalar events, so layouts and dead keys are the
        // compositor's problem, not ours. Escape stays local (close),
        // everything else printable crosses the wire.
        for ev in ctx.input(|i| i.events.clone()) {
            match ev {
                egui::Event::Text(text) => {
                    if !text.chars().any(|c| c.is_control()) {
                        self.send(json!({"type": "key", "text": text}));
                    }
                }
                egui::Event::Key { key: egui::Key::Backspace, pressed: true, .. } => {
                    self.send(json!({"type": "backspace"}));
                }
                egui::Event::Key { key: egui::Key::Enter, pressed: true, modifiers, .. } => {
                    if !modifiers.ctrl {
                        self.send(json!({"type": "key", "text": "\n"}));
                    }
                }
                _ => {}
            }
        }
        // The compositor's close (super+q, the X button) is only "hide
        // the window" — the mirror keeps flowing, the daemon's GOP
        // cache stays warm, and the island widget brings a live window
        // back in one frame. The process exiting IS the hide: the
        // viewer is stateless, everything stream-shaped lives in murmurd.
        if ctx.input(|i| i.viewport().close_requested()) {
            std::process::exit(0);
        }
        // Size the window like the phone once geometry is known —
        // tall and narrow, not a random landscape rectangle — but never
        // taller than the monitor itself: a window clamped by the
        // compositor in ONE dimension loses the aspect the other was
        // computed from, and the mismatch shows up as dead air.
        let aspect_now = {
            let g = *self.geometry.lock().unwrap();
            if g.display_w > 0 && g.display_h > 0 {
                g.display_w as f32 / g.display_h as f32
            } else {
                PHONE_ASPECT
            }
        };
        if !self.sized {
            let (_px_x, px_y) = monitor_px_per_mm();
            let mon_h = ctx.input(|i| i.viewport().monitor_size)
                .map(|m| m.y)
                .unwrap_or(1080.0);
            let video_h = (PHONE_H_MM * px_y).min(mon_h * 0.86);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                video_h * aspect_now,
                video_h + 24.0,
            )));
            self.sized = true;
        } else {
            // Aspect discipline, continuously: the mirror concept is a
            // window that IS the device — dead air in it reads as a
            // layout bug, because it is one. Whenever the width changes
            // (user drag, compositor tile) the height follows, so the
            // video fills the window edge to edge at every size.
            // Aspect enforcement post-mapping is impossible on Wayland —
            // the xdg-shell protocol has no client-initiated resize, the
            // compositor owns window geometry (verified on Hyprland:
            // InnerSize commands fire every frame, never applied). Slack
            // is structural, so the layout absorbs it instead: the caption
            // zone stretches to fill whatever air exists above the video.
        }
        self.drain_frames(ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(gb::BG0H))
            .show(ctx, |ui| {
            // The wordmark gets its own strip above the device — centred
            // The window IS the device: no mat, no bezel, no air. The
            // only non-screen chrome is a thin strip on top that reads
            // as the phone's own display continuing upward — same dark
            // fill, one quiet caption — and everything below it is
            // mirror pixels edge to edge.
            // The wordmark strip is not a fixed-height header — it IS
            // whatever air the compositor leaves above the video. In a
            // tiling WM the window's height is dictated, aspect never
            // matches exactly, and the slack is structural; the caption
            // floats centred inside ALL of it, so the strip reads as a
            // deliberate continuation of the device instead of a bug.
            // When the aspect matches exactly the zone collapses to a
            // thin 24px strip. The bottom edge never carries a margin.
            const STRIP: f32 = 24.0;
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);

            let full = ui.available_size();
            let (fw, fh) = self.frame_size;
            let tex_ratio = if fw > 0 && fh > 0 {
                fw as f32 / fh as f32
            } else {
                PHONE_ASPECT
            };
            // Fit the video into the space below the minimal strip…
            let avail = egui::vec2(full.x, (full.y - STRIP).max(1.0));
            let avail_ratio = avail.x / avail.y.max(1.0);
            let size = if avail_ratio > tex_ratio {
                egui::vec2(avail.y * tex_ratio, avail.y)
            } else {
                egui::vec2(avail.x, avail.x / tex_ratio)
            };
            // …flush to the bottom, so every pixel of slack lands on
            // top and joins the caption zone.
            let slack = (avail.y - size.y).max(0.0);
            let zone_h = STRIP + slack;
            let top = ui.cursor().min;
            let zone_rect = egui::Rect::from_min_size(
                top,
                egui::vec2(full.x, zone_h),
            );
            ui.painter().rect_filled(zone_rect, egui::CornerRadius::ZERO, gb::BG0H);
            ui.painter().text(
                zone_rect.center(),
                egui::Align2::CENTER_CENTER,
                "murmur screen",
                unbounded(20.0),
                gb::FG4,
            );

            let origin = top + egui::vec2(
                ((full.x - size.x) / 2.0).max(0.0),
                zone_h,
            );
            let rect = egui::Rect::from_min_size(origin, size);
            // The interactive surface only exists while streaming —
            // without it the start button underneath never sees a click.
            let streaming = self.texture.is_some();
            let response = if streaming {
                Some(ui.allocate_rect(rect, egui::Sense::click_and_drag()))
            } else {
                None
            };

            if let Some(tex) = &self.texture {
                ui.painter().image(
                    tex.id(),
                    rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
                // The pipeline X-ray, live in the corner: latency is
                // phone-encode → this frame painted; skewed at most by
                // NTP drift between the devices (single-digit ms on LAN).
                let text = format!("{}ms · {}fps", self.latency_ms, self.fps);
                ui.painter().text(
                    rect.right_bottom() - egui::vec2(8.0, 20.0),
                    egui::Align2::RIGHT_BOTTOM,
                    text,
                    egui::FontId::proportional(12.0),
                    if self.latency_ms > 500 { gb::YELLOW } else { gb::FG4 },
                );
            } else {
                // No stream yet — the confirmation step lives right here:
                // one click asks the phone, the OS consent dialog answers
                // there, frames arrive in this same window.
                // A bezel-thin outline makes the window read as a device,
                // not a black rectangle — same trick the phone's own frame does.
                ui.painter().rect_stroke(
                    rect.shrink(1.0),
                    egui::Rounding::same(20),
                    egui::Stroke::new(1.5, gb::BG2),
                    egui::StrokeKind::Inside,
                );
                ui.allocate_ui_at_rect(rect, |ui| {
                    ui.with_layout(
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                        ui.add_space((rect.height() - 190.0).max(0.0) / 2.0);
                        ui.label(
                            egui::RichText::new("no mirror\nis streaming")
                                .font(unbounded(20.0))
                                .color(gb::FG1),
                        );
                        ui.add_space(22.0);
                        let phones = self
                            .family_phones
                            .load(std::sync::atomic::Ordering::Relaxed);
                        if phones == 0 {
                            // No phone in the family — a request would go
                            // nowhere, so the button doesn't exist. Two
                            // laptops mirror nothing at each other.
                            ui.label(
                                egui::RichText::new(
                                    "no phone in the family —\nmirroring starts on a phone",
                                )
                                .size(12.0)
                                .color(gb::GRAY),
                            );
                        } else {
                            ui.spacing_mut().button_padding = egui::vec2(22.0, 12.0);
                            let start = ui.add(
                                egui::Button::new(
                                    egui::RichText::new("start mirroring")
                                        .font(unbounded(13.0))
                                        .color(gb::BG0H),
                                )
                                .fill(gb::YELLOW)
                                .rounding(egui::Rounding::same(10)),
                            );
                            if start.clicked() {
                                self.send(json!({"type": "request"}));
                            }
                            ui.add_space(14.0);
                            ui.label(
                                egui::RichText::new(
                                    "the phone asks its per-session capture consent —\nconfirm it there, video appears here",
                                )
                                .size(12.0)
                                .color(gb::GRAY),
                            );
                        }
                        },
                    );
                });
            }

            let response = match response {
                Some(r) => r,
                None => return,
            };
            // Continuous touch, streamed live. The phone's input
            // pipeline is itself the tap/drag/long-press classifier —
            // deciding locally what the gesture "means" and replaying an
            // atomic impersonation of it is how the old model produced
            // a canned flick no matter what the hand did. Here the
            // pointer IS the finger: down where it lands, moves as it
            // moves, up where it lifts. A click is a quick down+up and
            // reads as a tap; a drag tracks live; a long press is just
            // the finger staying down. Zero gesture logic on this side.
            let pointer_down = ctx.input(|i| i.pointer.primary_down());
            let pointer_pressed = ctx.input(|i| i.pointer.primary_pressed());
            let pointer_released = ctx.input(|i| i.pointer.primary_released());
            let pointer_pos = ctx.input(|i| i.pointer.latest_pos());
            if pointer_pressed && !self.touch_active {
                if let Some(pos) = pointer_pos {
                    if rect.contains(pos) {
                        let (x, y) = self.to_phone_norm(pos, rect);
                        self.send(json!({"type": "touch_down", "x": x, "y": y}));
                        self.touch_active = true;
                        self.last_touch = Some((x, y));
                    }
                }
            }
            if self.touch_active {
                if pointer_down {
                    if let Some(pos) = pointer_pos {
                        let (x, y) = self.to_phone_norm(pos, rect);
                        // Position clamped inside the content — a drag
                        // leaving the window keeps sliding along the
                        // phone's edge instead of dying at the bezel.
                        if self.last_touch != Some((x, y)) {
                            self.send(json!({"type": "touch_move", "x": x, "y": y}));
                            self.last_touch = Some((x, y));
                        }
                    }
                }
                if pointer_released {
                    let (x, y) = pointer_pos
                        .map(|p| self.to_phone_norm(p, rect))
                        .or(self.last_touch)
                        .unwrap_or((0.5, 0.5));
                    self.send(json!({"type": "touch_up", "x": x, "y": y}));
                    self.touch_active = false;
                    self.last_touch = None;
                }
            }
            // Silence the unused-response warning path: egui's own
            // gesture recognition is deliberately unused now.
            let _ = response.clicked();
            // Two-finger touchpad scroll → phone scrolling. egui hands us
            // smooth pixel deltas; a phone only understands gestures, so
            // deltas accumulate until they are worth one honest swipe.
            // Both axes are anchored where the cursor actually is: a
            // scroll over a list scrolls THAT list, and horizontal
            // swipes start at the screen edge — Android's back gesture
            // only fires from the edge zone, which is exactly what makes
            // two-finger horizontal flicks leave apps.
            // Touchpad pinch-to-zoom, synthesized as a real two-finger
            // gesture. The phone's input model is a physical hand, so
            // the only honest way to pinch it is two fingers that go
            // down together, spread or gather live with the zoom
            // factor, and lift together. Centers on the cursor: the
            // photo zooms toward whatever the user is pointing at,
            // matching how a phone in the hand behaves. Slots 1 and 2
            // — slot 0 stays the plain one-finger pointer.
            let zoom: f32 = ctx.input(|i| {
                i.events.iter().filter_map(|e| match e {
                    egui::Event::Zoom(f) => Some(*f),
                    _ => None,
                }).product()
            });
            if zoom != 1.0 {
                self.scroll_acc = 0.0;
                self.scroll_acc_x = 0.0;
                let now = std::time::Instant::now();
                let moved = if let Some(p) = &mut self.pinch {
                    p.radius = (p.radius * zoom).clamp(0.015, 0.45);
                    p.last_zoom = now;
                    Some((p.cx - p.radius, p.cx + p.radius, p.cy))
                } else {
                    None
                };
                match moved {
                    Some((x1, x2, cy)) => {
                        self.send(json!({"type": "touch_move", "id": 1, "x": x1, "y": cy}));
                        self.send(json!({"type": "touch_move", "id": 2, "x": x2, "y": cy}));
                    }
                    None => {
                        if let Some(pos) = pointer_pos {
                            if rect.contains(pos) {
                                let (mut cx, cy) = self.to_phone_norm(pos, rect);
                                cx = cx.clamp(0.08, 0.92);
                                let radius = 0.04f32 * zoom;
                                self.send(json!({"type": "touch_down", "id": 1, "x": cx - radius, "y": cy}));
                                self.send(json!({"type": "touch_down", "id": 2, "x": cx + radius, "y": cy}));
                                self.pinch = Some(PinchState {
                                    cx, cy, radius, last_zoom: now,
                                });
                            }
                        }
                    }
                }
            }
            if let Some(p) = &self.pinch {
                if p.last_zoom.elapsed() > std::time::Duration::from_millis(160) {
                    let (x1, x2) = (p.cx - p.radius, p.cx + p.radius);
                    self.send(json!({"type": "touch_up", "id": 1, "x": x1, "y": p.cy}));
                    self.send(json!({"type": "touch_up", "id": 2, "x": x2, "y": p.cy}));
                    self.pinch = None;
                    ctx.request_repaint();
                } else {
                    // The idle-lift deadline must tick even when no
                    // input events arrive to wake the ui.
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
            }

            if response.hovered() {
                let d = ctx.input(|i| i.smooth_scroll_delta);
                if rect.height() > 0.0 && rect.width() > 0.0 {
                    self.scroll_acc += d.y / rect.height() * 1.5;
                    self.scroll_acc_x += d.x / rect.width() * 1.5;
                }
                let anchor = response.hover_pos()
                    .map(|p| self.to_phone_norm(p, rect));
                const CHUNK: f32 = 0.18;
                while self.scroll_acc.abs() >= CHUNK {
                    let dir = self.scroll_acc.signum();
                    self.scroll_acc -= dir * CHUNK;
                    let (ax, ay) = anchor.unwrap_or((0.5, 0.5));
                    // Positive scroll (up) is a finger moving up the
                    // screen: the swipe ends above where it began. The
                    // travel is centered on the cursor, clamped inside.
                    let len = 0.24f32;
                    let mid = ay.clamp(len / 2.0 + 0.02, 1.0 - len / 2.0 - 0.02);
                    let (y1, y2) = if dir > 0.0 {
                        (mid + len / 2.0, mid - len / 2.0)
                    } else {
                        (mid - len / 2.0, mid + len / 2.0)
                    };
                    self.send(json!({
                        "type": "swipe",
                        "x1": ax,
                        "y1": y1,
                        "x2": ax,
                        "y2": y2,
                        "duration_ms": 120,
                    }));
                }
                while self.scroll_acc_x.abs() >= CHUNK {
                    let dir = self.scroll_acc_x.signum();
                    self.scroll_acc_x -= dir * CHUNK;
                    let (_ax, ay) = anchor.unwrap_or((0.5, 0.5));
                    // Edge-anchored: a rightward scroll begins at the
                    // LEFT edge and travels inward — Android reads that
                    // as the back gesture, which is what leaving apps
                    // with a horizontal flick means.
                    let (x1, x2) = if dir > 0.0 { (0.01, 0.45) } else { (0.99, 0.55) };
                    self.send(json!({
                        "type": "swipe",
                        "x1": x1,
                        "y1": ay,
                        "x2": x2,
                        "y2": ay,
                        "duration_ms": 120,
                    }));
                }
            }
        });

        // The video channel has no egui wakeups of its own; repaint
        // continuously while the mirror is open, capped at ~60fps.
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }
}
