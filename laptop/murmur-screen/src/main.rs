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
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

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
            "--help" | "-h" => {
                println!(
                    "murmur-screen {}\n\nviewer for the phone's mirrored screen. start mirroring\non the phone (screen card → start), then run this. clicks are taps,\ndrags are swipes, the text bar writes whole strings into focused fields.\n\nusage: murmur-screen",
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
    let writer_stream = stream.try_clone()?;

    let geometry = Arc::new(Mutex::new(Geometry::default()));
    let (frame_tx, frame_rx) = mpsc::channel::<FrameImage>();
    let (cmd_tx, cmd_rx) = mpsc::channel::<serde_json::Value>();

    // Reader/decoder: the phone emits one H.264 access unit per line. The
    // daemon replays the current GOP on connect, so decoding can start
    // without touching the phone again.
    {
        let geometry = geometry.clone();
        std::thread::spawn(move || {
            let mut decoder = match Decoder::new() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("decoder init failed: {e}");
                    return;
                }
            };
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                match v["type"].as_str().unwrap_or("") {
                    "state" => {
                        *geometry.lock().unwrap() = Geometry {
                            display_w: v["display_w"].as_u64().unwrap_or(0) as u32,
                            display_h: v["display_h"].as_u64().unwrap_or(0) as u32,
                            capture_w: v["capture_w"].as_u64().unwrap_or(0) as u32,
                            capture_h: v["capture_h"].as_u64().unwrap_or(0) as u32,
                        };
                    }
                    "frame" => {
                        let Some(b64) = v["data"].as_str() else { continue };
                        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                            continue;
                        };
                        if let Ok(Some(yuv)) = decoder.decode(&bytes) {
                            let (w, h) = yuv.dimensions();
                            let mut rgba = vec![0u8; yuv.rgba8_len()];
                            yuv.write_rgba8(&mut rgba);
                            let _ = frame_tx.send(FrameImage { width: w, height: h, rgba });
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    // Writer: GUI events become tiny JSON lines; the daemon maps them onto
    // ScreenCommand envelopes for the phone.
    std::thread::spawn(move || {
        let mut w = writer_stream;
        for cmd in cmd_rx {
            let mut line = serde_json::to_string(&cmd).unwrap_or_default();
            line.push('\n');
            if w.write_all(line.as_bytes()).is_err() {
                break;
            }
        }
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("murmur screen")
            .with_inner_size([540.0, 960.0]),
        ..Default::default()
    };
    eframe::run_native(
        "murmur-screen",
        options,
        Box::new(move |_cc| {
            Ok(Box::new(ScreenApp {
                frame_rx,
                cmd_tx,
                geometry,
                texture: None,
                frame_size: (0, 0),
                text: String::new(),
                drag_start: None,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe: {e}"))
}

struct ScreenApp {
    frame_rx: mpsc::Receiver<FrameImage>,
    cmd_tx: mpsc::Sender<serde_json::Value>,
    geometry: Arc<Mutex<Geometry>>,
    texture: Option<egui::TextureHandle>,
    frame_size: (usize, usize),
    text: String,
    drag_start: Option<(egui::Pos2, Instant)>,
}

impl ScreenApp {
    fn drain_frames(&mut self, ctx: &egui::Context) {
        let mut latest = None;
        while let Ok(frame) = self.frame_rx.try_recv() {
            latest = Some(frame);
        }
        if let Some(frame) = latest {
            self.frame_size = (frame.width, frame.height);
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [frame.width, frame.height],
                &frame.rgba,
            );
            let tex = ctx.load_texture("phone-screen", img, egui::TextureOptions::LINEAR);
            self.texture = Some(tex);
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
        let _ = self.cmd_tx.send(cmd);
    }
}

impl eframe::App for ScreenApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_frames(ctx);

        egui::TopBottomPanel::bottom("screen-controls").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("text");
                let edit = egui::TextEdit::singleline(&mut self.text)
                    .hint_text("type here — enter writes it into the focused field")
                    .desired_width(f32::INFINITY);
                let resp = ui.add(edit);
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (enter || ui.button("send").clicked()) && !self.text.trim().is_empty() {
                    self.send(json!({"type": "text", "text": self.text}));
                    self.text.clear();
                }
            });
            ui.small("click = tap · drag = swipe · text is best-effort accessibility input");
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            let avail = ui.available_size();
            let (fw, fh) = self.frame_size;
            let tex_ratio = if fw > 0 && fh > 0 {
                fw as f32 / fh as f32
            } else {
                9.0 / 20.0
            };
            let avail_ratio = avail.x / avail.y.max(1.0);
            let size = if avail_ratio > tex_ratio {
                egui::vec2(avail.y * tex_ratio, avail.y)
            } else {
                egui::vec2(avail.x, avail.x / tex_ratio)
            };
            let origin = ui.cursor().min + egui::vec2(
                ((avail.x - size.x) / 2.0).max(0.0),
                ((avail.y - size.y) / 2.0).max(0.0),
            );
            let rect = egui::Rect::from_min_size(origin, size);
            let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());

            if let Some(tex) = &self.texture {
                ui.painter().image(
                    tex.id(),
                    rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            } else {
                // No stream yet — the confirmation step lives right here:
                // one click asks the phone, the OS consent dialog answers
                // there, frames arrive in this same window.
                ui.allocate_ui_at_rect(rect, |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            egui::RichText::new("no mirror is streaming")
                                .size(17.0)
                                .color(egui::Color32::GRAY),
                        );
                        ui.add_space(12.0);
                        if ui
                            .add(egui::Button::new(
                                egui::RichText::new("start mirroring").size(16.0),
                            ))
                            .clicked()
                        {
                            self.send(json!({"type": "request"}));
                        }
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new(
                                "the phone asks its per-session capture consent —\nconfirm it there, video appears here",
                            )
                            .size(12.0)
                            .color(egui::Color32::DARK_GRAY),
                        );
                    });
                });
            }

            // Input only makes sense with a stream — without geometry
            // and a phone there is nothing to control, and the start
            // button must not leak a phantom tap into the fresh stream.
            let streaming = self.texture.is_some();

            if streaming && response.clicked() {
                if let Some(pos) = response.interact_pointer_pos() {
                    let (x, y) = self.to_phone_norm(pos, rect);
                    self.send(json!({"type": "tap", "x": x, "y": y}));
                }
            }
            if streaming && response.drag_started() {
                if let Some(pos) = response.interact_pointer_pos() {
                    self.drag_start = Some((pos, Instant::now()));
                }
            }
            if streaming && response.drag_stopped() {
                if let (Some((start, t0)), Some(end)) = (self.drag_start, response.interact_pointer_pos()) {
                    let (x1, y1) = self.to_phone_norm(start, rect);
                    let (x2, y2) = self.to_phone_norm(end, rect);
                    let duration = t0.elapsed().as_millis().clamp(50, 5000) as u32;
                    self.drag_start = None;
                    self.send(json!({
                        "type": "swipe",
                        "x1": x1,
                        "y1": y1,
                        "x2": x2,
                        "y2": y2,
                        "duration_ms": duration,
                    }));
                }
            }
        });

        // The video channel has no egui wakeups of its own; repaint
        // continuously while the mirror is open, capped at ~60fps.
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }
}
