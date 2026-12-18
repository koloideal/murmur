//! The dash — the little window the island's status widget opens.
//! Pure readout, no controls: the family's pulse at a glance. Anything
//! you DO lives in murmurctl; this window is for looking.

use eframe::egui;
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{gb, setup_style, unbounded};

// ---- ctl client — the same newline-JSON socket murmurctl talks to.

fn ctl_sock() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("murmur.sock")
}

fn ctl_roundtrip(req: serde_json::Value) -> Result<serde_json::Value, String> {
    let stream = UnixStream::connect(ctl_sock()).map_err(|e| e.to_string())?;
    let mut w = stream.try_clone().map_err(|e| e.to_string())?;
    w.write_all(serde_json::to_string(&req).map_err(|e| e.to_string())?.as_bytes())
        .and_then(|_| w.write_all(b"\n"))
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let res: serde_json::Value =
        serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
    if res["ok"].as_bool() == Some(true) {
        Ok(res["data"].clone())
    } else {
        Err(res["error"].as_str().unwrap_or("daemon error").to_string())
    }
}

// ---- shared state between the worker thread (all socket i/o) and the ui.

#[derive(Clone, Default)]
struct MemberRow {
    name: String,
    kind: String,
    online: bool,
    /// Right-aligned tail — "lan · 3ms", "mesh", "seen 2h ago".
    detail: String,
}

#[derive(Default, Clone)]
struct Snap {
    daemon_up: bool,
    in_family: bool,
    family_name: String,
    family_kind: String,
    server: String,
    online: bool,
    rows: Vec<MemberRow>,
    epoch: u64,
}

struct Shared {
    snap: Mutex<Snap>,
    quit: AtomicBool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn ago(ts_secs: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let d = now.saturating_sub(ts_secs);
    if d < 60 {
        "just now".into()
    } else if d < 3600 {
        format!("{}m ago", d / 60)
    } else if d < 86400 {
        format!("{}h ago", d / 3600)
    } else {
        format!("{}d ago", d / 86400)
    }
}

/// Mirror of `murmurctl status` presence rules — the two surfaces must
/// never disagree about who is online.
fn rows_from_status(d: &serde_json::Value) -> Vec<MemberRow> {
    let selfid = d["self"].as_str().unwrap_or_default();
    let lan_peers: Vec<&str> = d["lan_peers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .collect();
    let usb: Vec<&str> = d["lan_usb"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .collect();
    let lan_rtt = d["lan_rtt_ms"].as_object();
    let mesh_rtt = d["mesh_rtt_ms"].as_object();
    let heard = d["heard_ms"].as_object();

    let mut rows = vec![MemberRow {
        name: d["name"].as_str().unwrap_or("you").to_string(),
        kind: "this device".into(),
        online: true,
        detail: String::new(),
    }];
    for m in d["roster"].as_array().into_iter().flatten() {
        let id = m["id"].as_str().unwrap_or_default();
        if id == selfid {
            continue;
        }
        let direct = lan_peers.contains(&id);
        let heard_ts = heard.and_then(|h| h.get(id)).and_then(|v| v.as_u64());
        let fresh = heard_ts.is_some_and(|ts| now_ms().saturating_sub(ts) < 30_000);
        let on = direct || fresh;
        let rtt = lan_rtt
            .and_then(|m| m.get(id))
            .and_then(|v| v.as_u64())
            .or_else(|| mesh_rtt.and_then(|m| m.get(id)).and_then(|v| v.as_u64()));
        let detail = if !on {
            match heard_ts {
                Some(ts) => format!("seen {}", ago(ts / 1000)),
                None => "never heard".into(),
            }
        } else {
            let t = if direct {
                if usb.contains(&id) { "usb" } else { "lan" }
            } else {
                "mesh"
            };
            match rtt {
                Some(ms) if ms > 0 => format!("{t} · {ms}ms"),
                _ => t.to_string(),
            }
        };
        rows.push(MemberRow {
            name: m["name"].as_str().unwrap_or(id).to_string(),
            kind: m["kind"].as_str().unwrap_or("").to_string(),
            online: on,
            detail,
        });
    }
    rows[1..].sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));
    rows
}

/// The worker owns every socket round-trip; the ui never blocks on the
/// daemon. Two seconds is fresh enough for presence and cheap enough
/// to run forever.
fn worker(shared: Arc<Shared>, wake: egui::Context) {
    while !shared.quit.load(Ordering::Relaxed) {
        let mut snap = shared.snap.lock().expect("poison");
        match ctl_roundtrip(json!({"cmd": "status"})) {
            Ok(d) => {
                snap.daemon_up = true;
                snap.family_kind = d["family_kind"].as_str().unwrap_or_default().to_string();
                // Serverless families have no server url by design —
                // the kind itself is the membership signal.
                snap.in_family = !snap.family_kind.is_empty();
                snap.family_name = d["family_name"].as_str().unwrap_or_default().to_string();
                snap.server = d["server"].as_str().unwrap_or_default().to_string();
                snap.online = d["online"].as_bool() == Some(true);
                snap.epoch = d["key_epoch"].as_u64().unwrap_or(0);
                snap.rows = rows_from_status(&d);
            }
            Err(_) => {
                snap.daemon_up = false;
                snap.in_family = false;
                snap.rows.clear();
            }
        }
        drop(snap);
        wake.request_repaint();
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Toggle semantics, same as the island's screen widget: a second
/// click closes the open dash instead of stacking a twin or no-op'ing.
fn instance_guard() -> bool {
    let path = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("murmur-dash.pid");
    if let Ok(s) = std::fs::read_to_string(&path) {
        if let Ok(pid) = s.trim().parse::<u32>() {
            if std::path::Path::new(&format!("/proc/{pid}")).exists() {
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                return false;
            }
        }
    }
    let _ = std::fs::write(&path, format!("{}", std::process::id()));
    true
}

pub fn run() -> anyhow::Result<()> {
    if !instance_guard() {
        return Ok(());
    }
    let shared = Arc::new(Shared {
        snap: Mutex::new(Snap::default()),
        quit: AtomicBool::new(false),
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("murmur")
            .with_app_id("murmur")
            .with_decorations(false)
            .with_resizable(false)
            .with_inner_size([560.0, 302.0]),
        ..Default::default()
    };
    let shared_c = shared.clone();
    eframe::run_native(
        "murmur",
        options,
        Box::new(move |cc| {
            setup_style(&cc.egui_ctx);
            let ctx = cc.egui_ctx.clone();
            let sh = shared_c.clone();
            std::thread::spawn(move || worker(sh, ctx));
            Ok(Box::new(DashApp { shared: shared_c }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe: {e}"))?;
    Ok(())
}

struct DashApp {
    shared: Arc<Shared>,
}

impl eframe::App for DashApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        let snap = self.shared.snap.lock().expect("poison").clone();

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(gb::BG0H).inner_margin(egui::Margin::same(30)))
            .show(ctx, |ui| {
                // Drag anywhere — the window is undecorated, so the
                // background IS the titlebar.
                let drag = ui.interact(
                    ui.max_rect(),
                    ui.id().with("drag"),
                    egui::Sense::drag(),
                );
                if drag.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }

                // close × — top right, quiet until hovered
                let close = ui.allocate_rect(
                    egui::Rect::from_min_size(
                        ui.max_rect().right_top() - egui::vec2(4.0, -2.0),
                        egui::vec2(20.0, 20.0),
                    ),
                    egui::Sense::click(),
                );
                ui.painter().text(
                    close.rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "×",
                    egui::FontId::proportional(17.0),
                    if close.hovered() { gb::FG1 } else { gb::GRAY },
                );
                if close.clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }

                // header row: wordmark left, subline right beside it —
                // the wide format reads as a banner, not a form.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.label(
                        egui::RichText::new("murmur")
                            .font(unbounded(30.0))
                            .color(gb::FG1),
                    );
                    ui.label(
                        egui::RichText::new(".")
                            .font(unbounded(30.0))
                            .color(gb::YELLOW),
                    );
                    ui.add_space(18.0);
                    // baseline-aligned beside the wordmark
                    ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                        ui.add_space(9.0);
                        let subline = if !snap.daemon_up {
                            ("daemon is offline".to_string(), gb::YELLOW)
                        } else if !snap.in_family {
                            ("no family yet".to_string(), gb::YELLOW)
                        } else {
                            let fam = if snap.family_name.is_empty() {
                                "your family".to_string()
                            } else {
                                snap.family_name.clone()
                            };
                            let kind = match snap.family_kind.as_str() {
                                "serverless" => "lan only",
                                _ => "relay",
                            };
                            if snap.online {
                                (format!("{fam} · {kind}"), gb::GRAY)
                            } else {
                                (format!("{fam} · {kind} · offline"), gb::YELLOW)
                            }
                        };
                        ui.label(egui::RichText::new(subline.0).size(14.0).color(subline.1));
                    });
                });
                ui.add_space(22.0);

                if !snap.daemon_up {
                    ui.add_space(26.0);
                    ui.label(
                        egui::RichText::new("the daemon isn't answering")
                            .font(unbounded(16.0))
                            .color(gb::FG1),
                    );
                    ui.add_space(14.0);
                    ui.label(
                        egui::RichText::new("systemctl --user start murmurd — this window follows on its own")
                            .size(13.5)
                            .color(gb::GRAY),
                    );
                } else if !snap.in_family {
                    ui.add_space(26.0);
                    ui.label(
                        egui::RichText::new("this laptop is in no family")
                            .font(unbounded(16.0))
                            .color(gb::FG1),
                    );
                    ui.add_space(14.0);
                    ui.label(
                        egui::RichText::new("murmurctl join <code> — join with an invite   ·   murmurctl found — start a new lan family")
                            .size(13.5)
                            .color(gb::GRAY),
                    );
                } else {
                    // members — wide rows: dot, name, kind, then the
                    // live detail flush right. Nothing clips, nothing
                    // wraps; over-long names truncate with an ellipsis.
                    egui::Frame::new()
                        .fill(gb::BG0)
                        .corner_radius(egui::CornerRadius::same(12))
                        .inner_margin(egui::Margin::symmetric(20, 14))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            for (i, row) in snap.rows.iter().enumerate() {
                                if i > 0 {
                                    ui.add_space(12.0);
                                }
                                ui.horizontal(|ui| {
                                    let (drect, _) = ui.allocate_exact_size(
                                        egui::vec2(12.0, 12.0),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().circle_filled(
                                        drect.center(),
                                        4.5,
                                        if row.online { gb::GREEN } else { gb::BG2 },
                                    );
                                    ui.add_space(4.0);
                                    let color = if row.online { gb::FG1 } else { gb::GRAY };
                                    ui.label(
                                        egui::RichText::new(&row.name).size(15.0).color(color),
                                    );
                                    if !row.kind.is_empty() {
                                        ui.label(
                                            egui::RichText::new(&row.kind)
                                                .size(11.5)
                                                .color(gb::GRAY),
                                        );
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(&row.detail)
                                                    .size(13.0)
                                                    .color(gb::GRAY),
                                            );
                                        },
                                    );
                                });
                            }
                            if snap.rows.len() <= 1 {
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new("nobody else yet — murmurctl invite in a terminal adds a device")
                                        .size(12.5)
                                        .color(gb::GRAY),
                                );
                            }
                        });
                }

                // footer — pinned low, quiet but readable
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                .size(11.0)
                                .color(gb::GRAY),
                        );
                        if snap.daemon_up && snap.in_family && snap.epoch > 0 {
                            ui.label(
                                egui::RichText::new(format!("· key epoch {}", snap.epoch))
                                    .size(11.0)
                                    .color(gb::GRAY),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new("esc closes")
                                    .size(11.0)
                                    .color(gb::GRAY),
                            );
                        });
                    });
                });
            });
    }
}
