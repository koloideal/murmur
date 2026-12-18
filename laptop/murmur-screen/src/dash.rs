//! The dash — the little window the island's status widget opens.
//! Not a control panel: a mirror of the family's pulse with the two
//! things you actually reach for — the phone screen and inviting a
//! new device. Everything heavier stays in `murmurctl`, where a
//! terminal is the right tool.

use eframe::egui;
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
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
    online: bool,
    /// Right-aligned tail — "lan · 3ms", "mesh", "last seen 2h ago".
    detail: String,
}

#[derive(Clone)]
enum InvitePhase {
    Idle,
    /// Code on screen, beacon listening, nobody knocked yet.
    Waiting {
        short: String,
        server: String,
        session: String,
    },
    /// A device asked to join — accept/decline is the user's call.
    Knock { name: String, session: String, sas: String },
    /// Accepted — both sides now show the same six digits.
    Verify { name: String, session: String, sas: String },
    Done { name: String },
    Failed { msg: String },
}

#[derive(Default, Clone)]
struct Snap {
    daemon_up: bool,
    in_family: bool,
    family_name: String,
    family_kind: String,
    self_name: String,
    online: bool,
    rows: Vec<MemberRow>,
    invite: Option<InvitePhase>,
}

enum Cmd {
    StartInvite,
    KnockAnswer(String, bool),   // session, accept?
    SasAnswer(String, bool),     // session, match?
    CancelInvite,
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
        name: format!("{} — this device", d["name"].as_str().unwrap_or("you")),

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
                None => "offline".into(),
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

            online: on,
            detail,
        });
    }
    rows[1..].sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));
    rows
}

/// The worker owns every socket round-trip; the ui never blocks on the
/// daemon. Tick is fast while an invite is live, lazy otherwise.
fn worker(shared: Arc<Shared>, cmd_rx: mpsc::Receiver<Cmd>, wake: egui::Context) {
    let mut last_status = Instant::now() - Duration::from_secs(10);
    let mut phase = InvitePhase::Idle;
    let mut invite_since = Instant::now();
    let mut terminal_since: Option<Instant> = None;

    while !shared.quit.load(Ordering::Relaxed) {
        // ---- drain ui commands
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Cmd::StartInvite => {
                    match ctl_roundtrip(json!({"cmd": "invite"})) {
                        Ok(d) => {
                            phase = InvitePhase::Waiting {
                                short: d["short"].as_str().unwrap_or_default().to_string(),
                                server: d["server"].as_str().unwrap_or_default().to_string(),
                                session: d["session"].as_str().unwrap_or_default().to_string(),
                            };
                            invite_since = Instant::now();
                        }
                        Err(e) => phase = InvitePhase::Failed { msg: e },
                    }
                }
                Cmd::KnockAnswer(session, accept) => {
                    if accept {
                        if let InvitePhase::Knock { name, sas, .. } = &phase {
                            match ctl_roundtrip(json!({"cmd": "pair_accept", "session": session})) {
                                Ok(_) => {
                                    phase = InvitePhase::Verify {
                                        name: name.clone(),
                                        session,
                                        sas: sas.clone(),
                                    }
                                }
                                Err(e) => phase = InvitePhase::Failed { msg: e },
                            }
                        }
                    } else {
                        // Decline shares nothing and leaves no trace —
                        // same semantics as the cli walkthrough.
                        phase = InvitePhase::Idle;
                    }
                }
                Cmd::SasAnswer(session, matches) => {
                    if matches {
                        match ctl_roundtrip(json!({"cmd": "pair_confirm", "session": session})) {
                            Ok(_) => {
                                if let InvitePhase::Verify { name, .. } = &phase {
                                    phase = InvitePhase::Done { name: name.clone() };
                                } else {
                                    phase = InvitePhase::Idle;
                                }
                            }
                            Err(e) => phase = InvitePhase::Failed { msg: e },
                        }
                    } else {
                        phase = InvitePhase::Failed {
                            msg: "codes didn't match — nothing was shared".into(),
                        };
                    }
                }
                Cmd::CancelInvite => phase = InvitePhase::Idle,
            }
        }

        // Done/Failed are banners over the main view — they flash for
        // a few seconds, then the machine resets to idle by itself.
        if matches!(phase, InvitePhase::Done { .. } | InvitePhase::Failed { .. }) {
            let t = terminal_since.get_or_insert_with(Instant::now);
            if t.elapsed() > Duration::from_secs(8) {
                phase = InvitePhase::Idle;
                terminal_since = None;
            }
        } else {
            terminal_since = None;
        }

        // ---- progress the invite state machine
        if let InvitePhase::Waiting { session, .. } = &phase {
            if invite_since.elapsed() > Duration::from_secs(600) {
                phase = InvitePhase::Failed { msg: "the invite expired — start a fresh one".into() };
            } else if let Ok(d) = ctl_roundtrip(json!({"cmd": "pair"})) {
                let found = d["pending"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|x| x["session"].as_str() == Some(session.as_str()));
                if let Some(x) = found {
                    phase = InvitePhase::Knock {
                        name: x["name"].as_str().unwrap_or("a device").to_string(),
                        session: session.clone(),
                        sas: x["sas"].as_str().unwrap_or("??????").to_string(),
                    };
                }
            }
        }

        // ---- family snapshot
        let invite_live = !matches!(phase, InvitePhase::Idle);
        if last_status.elapsed() > Duration::from_secs(if invite_live { 1 } else { 2 }) {
            last_status = Instant::now();
            let mut snap = shared.snap.lock().expect("poison");
            match ctl_roundtrip(json!({"cmd": "status"})) {
                Ok(d) => {
                    snap.daemon_up = true;
                    snap.family_kind = d["family_kind"].as_str().unwrap_or_default().to_string();
                    // Serverless families have no server url by design —
                    // the kind itself is the membership signal.
                    snap.in_family = !snap.family_kind.is_empty();
                    snap.family_name = d["family_name"].as_str().unwrap_or_default().to_string();
                    snap.self_name = d["name"].as_str().unwrap_or_default().to_string();
                    snap.online = d["online"].as_bool() == Some(true);
                    snap.rows = rows_from_status(&d);
                }
                Err(_) => {
                    snap.daemon_up = false;
                    snap.in_family = false;
                    snap.rows.clear();
                }
            }
            snap.invite = Some(phase.clone());
            drop(snap);
        } else {
            shared.snap.lock().expect("poison").invite = Some(phase.clone());
        }
        wake.request_repaint();
        std::thread::sleep(Duration::from_millis(if invite_live { 250 } else { 800 }));
    }
}

// ---- single instance: one dash per session, silently.

fn instance_guard() -> bool {
    let path = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("murmur-dash.pid");
    if let Ok(s) = std::fs::read_to_string(&path) {
        if let Ok(pid) = s.trim().parse::<u32>() {
            if std::path::Path::new(&format!("/proc/{pid}")).exists() {
                return false;
            }
        }
    }
    let _ = std::fs::write(&path, format!("{}", std::process::id()));
    true
}

/// A running dash is NOT a viewer — the scan behind `murmurctl screen`'s
/// toggle, and the dash's own screen button, must both tell them apart
/// by argv. `--dash` in cmdline = a dashboard, never kill it as a viewer.
fn viewer_pids() -> Vec<u32> {
    let mut out = vec![];
    if let Ok(proc) = std::fs::read_dir("/proc") {
        for ent in proc.flatten() {
            let pid_s = ent.file_name().to_string_lossy().to_string();
            if !pid_s.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(exe) = std::fs::read_link(ent.path().join("exe")) else { continue };
            if exe.file_name().is_none_or(|f| f != "murmur-screen") {
                continue;
            }
            // --dash in argv means a dashboard, never a viewer — and
            // own pid is never a target either way.
            let cmdline = std::fs::read_to_string(ent.path().join("cmdline")).unwrap_or_default();
            if cmdline.contains("--dash") {
                continue;
            }
            if let Ok(pid) = pid_s.parse::<u32>() {
                if pid != std::process::id() {
                    out.push(pid);
                }
            }
        }
    }
    out
}

pub fn run() -> anyhow::Result<()> {
    if !instance_guard() {
        return Ok(());
    }
    let shared = Arc::new(Shared {
        snap: Mutex::new(Snap::default()),
        quit: AtomicBool::new(false),
    });
    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("murmur")
            .with_app_id("murmur")
            .with_decorations(false)
            .with_resizable(false)
            .with_inner_size([400.0, 430.0]),
        ..Default::default()
    };
    let shared_c = shared.clone();
    eframe::run_native(
        "murmur",
        options,
        Box::new(move |cc| {
            setup_style(&cc.egui_ctx);
            // The worker thread starts with the first frame so it can
            // hold a Context clone for repaint wakeups.
            let ctx = cc.egui_ctx.clone();
            let sh = shared_c.clone();
            std::thread::spawn(move || worker(sh, cmd_rx, ctx));
            Ok(Box::new(DashApp {
                shared: shared_c,
                cmd_tx,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe: {e}"))?;
    Ok(())
}

struct DashApp {
    shared: Arc<Shared>,
    cmd_tx: mpsc::Sender<Cmd>,
}

impl DashApp {
    fn tx(&mut self) -> mpsc::Sender<Cmd> {
        self.cmd_tx.clone()
    }
}

fn dot(ui: &mut egui::Ui, online: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(
        rect.center(),
        4.0,
        if online { gb::GREEN } else { gb::GRAY },
    );
}

/// One accent-button style for both actions — yellow is the murmur
/// action color everywhere the product speaks.
fn action_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_string())
            .font(unbounded(12.0))
            .color(gb::BG0H),
    )
    .fill(gb::YELLOW)
    .corner_radius(egui::CornerRadius::same(10))
}

fn ghost_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_string())
            .font(unbounded(12.0))
            .color(gb::FG1),
    )
    .fill(gb::BG1)
    .corner_radius(egui::CornerRadius::same(10))
}

impl eframe::App for DashApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        let snap = self.shared.snap.lock().expect("poison").clone();

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(gb::BG0H).inner_margin(egui::Margin::same(26)))
            .show(ctx, |ui| {
                // Drag anywhere that isn't a widget — the window is
                // undecorated, so the background IS the titlebar.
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
                        ui.max_rect().right_top() - egui::vec2(6.0, -2.0),
                        egui::vec2(18.0, 18.0),
                    ),
                    egui::Sense::click(),
                );
                ui.painter().text(
                    close.rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "×",
                    egui::FontId::proportional(16.0),
                    if close.hovered() { gb::FG1 } else { gb::GRAY },
                );
                if close.clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }

                ui.label(
                    egui::RichText::new("murmur")
                        .font(unbounded(30.0))
                        .color(gb::FG1),
                );

                let subline = if !snap.daemon_up {
                    "daemon is offline".to_string()
                } else if !snap.in_family {
                    "no family yet".to_string()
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
                    format!("{fam} · {kind}")
                };
                ui.label(egui::RichText::new(subline).size(12.0).color(
                    if snap.daemon_up { gb::GRAY } else { gb::YELLOW },
                ));
                ui.add_space(18.0);

                if !snap.daemon_up {
                    offline_body(ui);
                } else if !snap.in_family {
                    no_family_body(ui);
                } else {
                    match snap.invite.clone().unwrap_or(InvitePhase::Idle) {
                        InvitePhase::Idle | InvitePhase::Done { .. } | InvitePhase::Failed { .. } => {
                            // Done/Failed flash as a transient banner on
                            // top of the main view — simplest read.
                            main_body(ui, &snap, self);
                            if let Some(phase) = &snap.invite {
                                match phase {
                                    InvitePhase::Done { name } => {
                                        ui.add_space(6.0);
                                        ui.label(
                                            egui::RichText::new(format!("{name} joined the family"))
                                                .size(12.0)
                                                .color(gb::GREEN),
                                        );
                                    }
                                    InvitePhase::Failed { msg } => {
                                        ui.add_space(6.0);
                                        ui.label(
                                            egui::RichText::new(msg).size(12.0).color(gb::YELLOW),
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                        phase => invite_body(ui, &phase, self),
                    }
                }

                // footer — pinned low, quiet
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                .size(10.0)
                                .color(gb::BG2),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new("esc closes")
                                    .size(10.0)
                                    .color(gb::BG2),
                            );
                        });
                    });
                });
            });
    }
}

fn offline_body(ui: &mut egui::Ui) {
    ui.add_space(30.0);
    ui.label(
        egui::RichText::new("the daemon isn't answering")
            .font(unbounded(15.0))
            .color(gb::FG1),
    );
    ui.add_space(14.0);
    ui.label(
        egui::RichText::new("start it in a terminal:\nsystemctl --user start murmurd\n\nthis window follows on its own")
            .size(12.0)
            .color(gb::GRAY),
    );
}

fn no_family_body(ui: &mut egui::Ui) {
    ui.add_space(30.0);
    ui.label(
        egui::RichText::new("this laptop is in no family")
            .font(unbounded(15.0))
            .color(gb::FG1),
    );
    ui.add_space(14.0);
    ui.label(
        egui::RichText::new(
            "in a terminal:\n  murmurctl join <code>   join with an invite\n  murmurctl found         start a new lan family",
        )
        .size(12.0)
        .color(gb::GRAY),
    );
}

fn main_body(ui: &mut egui::Ui, snap: &Snap, app: &mut DashApp) {
    // members panel — a quiet card, rows aligned like the cli table
    ui.label(
        egui::RichText::new(if snap.online { "family" } else { "family — you're offline" })
            .size(11.0)
            .color(gb::GRAY),
    );
    ui.add_space(6.0);
    egui::Frame::new()
        .fill(gb::BG0)
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (i, row) in snap.rows.iter().enumerate() {
                if i > 0 {
                    ui.add_space(7.0);
                }
                ui.horizontal(|ui| {
                    dot(ui, row.online);
                    ui.add_space(2.0);
                    let color = if row.online { gb::FG1 } else { gb::GRAY };
                    ui.label(egui::RichText::new(&row.name).size(13.0).color(color));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(&row.detail).size(11.0).color(gb::GRAY));
                    });
                });
            }
            if snap.rows.len() <= 1 {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("nobody else yet — invite a device below")
                        .size(11.0)
                        .color(gb::GRAY),
                );
            }
        });
    ui.add_space(18.0);

    // quick actions — the two things this window exists for
    ui.spacing_mut().button_padding = egui::vec2(0.0, 11.0);
    ui.horizontal(|ui| {
        let w = (ui.available_width() - 10.0) / 2.0;
        let screen = ui.add_sized([w, 42.0], action_button("screen"));
        ui.add_space(10.0);
        let invite = ui.add_sized([w, 42.0], action_button("invite"));
        if screen.clicked() {
            // Same toggle as the island widget: an open viewer closes,
            // a closed one opens. Dash processes are excluded by argv.
            let pids = viewer_pids();
            if pids.is_empty() {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe).spawn();
                }
            } else {
                for pid in pids {
                    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                }
            }
        }
        if invite.clicked() {
            let _ = app.tx().send(Cmd::StartInvite);
        }
    });
}

fn invite_body(ui: &mut egui::Ui, phase: &InvitePhase, app: &mut DashApp) {
    ui.add_space(8.0);
    match phase {
        InvitePhase::Waiting { short, server, .. } => {
            ui.label(
                egui::RichText::new("invite a device")
                    .font(unbounded(15.0))
                    .color(gb::FG1),
            );
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(short)
                        .font(unbounded(26.0))
                        .color(gb::YELLOW),
                );
                ui.add_space(6.0);
                let copy = ui.add(ghost_button("copy"));
                if copy.clicked() {
                    // The family clipboard is synced — copying here
                    // already types it on the phone. Still copy the full
                    // string: a laptop join wants more than the short.
                    let text = if server.starts_with("ws") {
                        format!("{short} --server {server}")
                    } else {
                        short.clone()
                    };
                    ui.ctx().copy_text(text);
                }
            });
            ui.add_space(10.0);
            let hint = if server.starts_with("ws") {
                format!("phone: open murmur, enter the code\nlaptop: murmurctl join {short} --server {server}")
            } else {
                format!("lan only — expires in 10 minutes\nphone: open murmur, scan or type the code\nlaptop: murmurctl join {short}")
            };
            ui.label(egui::RichText::new(hint).size(11.5).color(gb::GRAY));
            ui.add_space(18.0);
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(16.0).color(gb::GRAY));
                ui.label(
                    egui::RichText::new("waiting for the device…")
                        .size(12.0)
                        .color(gb::GRAY),
                );
            });
            ui.add_space(14.0);
            if ui.add(ghost_button("cancel")).clicked() {
                let _ = app.tx().send(Cmd::CancelInvite);
            }
        }
        InvitePhase::Knock { name, session, .. } => {
            ui.label(
                egui::RichText::new("someone's at the door")
                    .font(unbounded(15.0))
                    .color(gb::FG1),
            );
            ui.add_space(16.0);
            ui.label(
                egui::RichText::new(format!("{name} wants to join the family"))
                    .size(13.0)
                    .color(gb::FG1),
            );
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new("only accept knocks you started — a stray\nrequest is a stranger typing a lucky code")
                    .size(11.5)
                    .color(gb::GRAY),
            );
            ui.add_space(18.0);
            ui.horizontal(|ui| {
                if ui.add(action_button("accept")).clicked() {
                    let _ = app.tx().send(Cmd::KnockAnswer(session.clone(), true));
                }
                ui.add_space(10.0);
                if ui.add(ghost_button("decline")).clicked() {
                    let _ = app.tx().send(Cmd::KnockAnswer(session.clone(), false));
                }
            });
        }
        InvitePhase::Verify { name, session, sas } => {
            ui.label(
                egui::RichText::new("check the digits")
                    .font(unbounded(15.0))
                    .color(gb::FG1),
            );
            ui.add_space(16.0);
            let pretty = if sas.len() >= 6 {
                format!("{} {}", &sas[..3], &sas[3..6])
            } else {
                sas.clone()
            };
            ui.label(
                egui::RichText::new(pretty)
                    .font(unbounded(30.0))
                    .color(gb::YELLOW),
            );
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(format!("{name} shows six digits now —\nthey must be the same"))
                    .size(12.0)
                    .color(gb::GRAY),
            );
            ui.add_space(18.0);
            ui.horizontal(|ui| {
                if ui.add(action_button("they match")).clicked() {
                    let _ = app.tx().send(Cmd::SasAnswer(session.clone(), true));
                }
                ui.add_space(10.0);
                if ui.add(ghost_button("don't match")).clicked() {
                    let _ = app.tx().send(Cmd::SasAnswer(session.clone(), false));
                }
            });
        }
        InvitePhase::Done { .. } | InvitePhase::Failed { .. } | InvitePhase::Idle => unreachable!(),
    }
}
