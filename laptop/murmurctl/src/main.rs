//! murmurctl: thin CLI over the murmurd unix socket.
//! Sends one JSON line, prints human-readable output.

use anyhow::Context;
use clap::{CommandFactory, Parser, Subcommand};
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "murmurctl", about = "control murmurd", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show connection state, presence table, active node.
    Status,
    /// List family devices known to the server.
    Devices {
        /// Include revoked devices.
        #[arg(long)]
        all: bool,
    },
    /// Kick a device out of the family — by name or id. Works the same
    /// in serverless (key rotation) and serverful (relay revokes +
    /// members rotate) families: any member can kick any other.
    Kick { device: String },
    /// Leave the family: revoke this laptop on the wire (best effort),
    /// wipe its keys, stop the daemon. Binaries stay — re-join with a
    /// fresh invite anytime.
    Leave {
        /// Don't ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Join a family: paste the invite string or type the XXXX-XXXX
    /// code a member shows you in `murmurctl invite`. First device of
    /// a relay family uses the bootstrap code (`sudo murmurs bootstrap-code`
    /// on the relay host) with `--server`.
    Join {
        /// Invite string or XXXX-XXXX code.
        code: String,
        /// Relay wss:// URL (bootstrap) or the inviter's host[:port]
        /// when the LAN beacon can't pass.
        #[arg(long)]
        server: Option<String>,
        /// Display name for this laptop (default: hostname).
        #[arg(long)]
        name: Option<String>,
    },
    /// Found a new serverless family on this laptop — LAN-only, no
    /// relay. Other devices join with `murmurctl invite` codes.
    Found {
        /// Display name for this laptop (default: hostname).
        #[arg(long)]
        name: Option<String>,
        /// Name the family itself (shows in status).
        #[arg(long)]
        family: Option<String>,
    },
    /// Invite a new device: QR + code, then walk its request through
    /// accept → code check → confirm right here.
    Invite,
    /// Rename this device — the family sees the new name within seconds.
    Rename { name: String },
    /// Mint a fresh family key and hand it to every member (automatic
    /// after a revocation — this is the manual lever).
    Rotate,
    /// Diagnose the whole local setup: daemon, wayland plumbing, island.
    Doctor,
    /// The waybar island widget: install / uninstall / doctor. Without
    /// arguments, whether it's installed and alive.
    Island {
        #[command(subcommand)]
        op: Option<IslandOp>,
    },
    /// Dial a LAN peer directly by ip[:port] — for networks where
    /// broadcast discovery can't pass (guest Wi-Fi, client isolation).
    Dial { addr: String },
    /// Open the phone screen mirror window. Mirroring itself starts on
    /// the phone (screen card → start — the consent dialog lives there);
    /// this launches the local viewer once frames are flowing.
    Screen,
    /// Remove every murmur artifact from this machine: the daemon unit,
    /// island bits, pairing secrets, completions, PATH markers, binaries.
    /// Does not need a running daemon — that's when people uninstall.
    Uninstall {
        /// Don't ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Print shell completions (bash|zsh|fish) on stdout.
    Completions { shell: clap_complete::Shell },
}

#[derive(Subcommand)]
enum IslandOp {
    /// Register the widget with waybar and install its binary bits.
    Install,
    /// Remove the widget registration and its bits.
    Uninstall,
    /// Check the widget's waybar integration.
    Doctor,
}

fn sock_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("murmur.sock")
}

/// Exit-code contract for scripts:
///   0 ok · 1 cli usage/other · 2 murmurd unreachable · 3 daemon
///   reported failure · 4 the *target* is unreachable (kind=offline).
/// Kinds ride the daemon's `kind` field; absent kinds are `internal`.

/// murmurd answered `ok:false` — carries the machine-readable class.
#[derive(Debug)]
struct DaemonError {
    kind: String,
    msg: String,
}
impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.msg)
    }
}
impl std::error::Error for DaemonError {}

/// The control socket itself wouldn't connect — murmurd is down.
#[derive(Debug)]
struct DaemonDown(String);
impl std::fmt::Display for DaemonDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for DaemonDown {}

fn request(req: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let path = sock_path();
    let stream = UnixStream::connect(&path).map_err(|_| {
        DaemonDown(format!("connect {} — is murmurd running?", path.display()))
    })?;
    let mut w = stream.try_clone()?;
    w.write_all(serde_json::to_string(&req)?.as_bytes())?;
    w.write_all(b"\n")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(line.trim())?)
}

fn ask(req: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let res = request(req)?;
    if res["ok"].as_bool() == Some(true) {
        Ok(res["data"].clone())
    } else {
        Err(DaemonError {
            kind: res["kind"].as_str().unwrap_or("internal").to_string(),
            msg: res["error"].as_str().unwrap_or("daemon error").to_string(),
        }
        .into())
    }
}

/// Map a failure to its script-visible exit code.
fn exit_code(e: &anyhow::Error) -> i32 {
    if e.downcast_ref::<DaemonDown>().is_some() {
        return 2;
    }
    if let Some(de) = e.downcast_ref::<DaemonError>() {
        return if de.kind == "offline" { 4 } else { 3 };
    }
    1
}

// ---------- tiny ansi kit (colors only on a tty) ----------

struct Paint(bool);
impl Paint {
    fn new() -> Self {
        Self(std::io::stdout().is_terminal())
    }
    fn wrap(&self, code: &str, s: impl std::fmt::Display) -> String {
        if self.0 {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn green(&self, s: impl std::fmt::Display) -> String {
        self.wrap("32", s)
    }
    fn red(&self, s: impl std::fmt::Display) -> String {
        self.wrap("31", s)
    }
    fn yellow(&self, s: impl std::fmt::Display) -> String {
        self.wrap("33", s)
    }
    fn dim(&self, s: impl std::fmt::Display) -> String {
        self.wrap("2", s)
    }
    fn bold(&self, s: impl std::fmt::Display) -> String {
        self.wrap("1", s)
    }
    fn accent(&self, s: impl std::fmt::Display) -> String {
        self.wrap("38;5;141", s)
    }
}

const ART: &str = " _ __ ___  _   _ _ __ _ __ ___  _   _ _ __\n\
| \x27_ ` _ \\| | | | \x27__| \x27_ ` _ \\| | | | \x27__|\n\
| | | | | | |_| | |  | | | | | | |_| | |\n\
|_| |_| |_|\\__,_|_|  |_| |_| |_|\\__,_|_|";

/// Binary tag appended to the logo in a contrasting color.
const TAG: &str = "       _   _\n   ___| |_| |\n  / __| __| |\n | (__| |_| |\n  \\___|\\__|_|";

/// Installer-style banner: the logo bold in accent, a dim subtitle.
fn banner(p: &Paint, sub: &str) {
    println!();
    let __aw = ART.lines().map(|l| l.len()).max().unwrap_or(0);
    let __art_off: Vec<&str> = std::iter::once("").chain(ART.lines()).collect();
    for (a, t) in __art_off.iter().zip(TAG.lines()) {
        println!("  {}{}", p.wrap("1;38;5;141", format!("{a:<width$}", width = __aw)), p.wrap("38;5;215", t));
    }
    if !sub.is_empty() {
        println!("  {}", p.dim(sub));
    }
    println!();
}

fn print_help(p: &Paint) {
    let d = |s: &str| p.dim(s);
    let c = |s: &str| p.accent(format!("murmurctl {s:<22}"));
    banner(p, "murmur control - your family's command center");
    let rows: Vec<String> = [
        vec![
            format!("  {} who is in the family, what is alive", c("status")),
            format!("  {} join a family with an invite code", c("join <code>")),
            format!("  {} found a new serverless family here", c("found")),
            format!("  {} invite a device: QR + walkthrough", c("invite")),
            String::new(),
            format!("  {} family members (--all for revoked)", c("devices")),
            format!("  {} kick a device out, by name or id", c("kick <name|id>")),
            format!("  {} rename this laptop", c("rename <name>")),
            format!("  {} rotate the family key", c("rotate")),
            String::new(),
            format!("  {} open the phone screen mirror", c("screen")),
            format!("  {} waybar widget: install / doctor", c("island …")),
            format!("  {} diagnose the whole setup", c("doctor")),
            format!("  {} dial a lan peer by ip[:port]", c("dial <addr>")),
            String::new(),
            format!("  {} leave the family, wipe keys", c("leave")),
            format!("  {} remove every murmur artifact", c("uninstall")),
        ],
        vec![
            String::new(),
            d("first device of a relay family:"),
            d("murmurctl join <bootstrap-code> --server wss://host:port/murmur"),
        ],
    ]
    .concat();
    for l in &rows {
        println!("{l}");
    }
    println!();
}

/// The daemon stores ordered dial candidates per peer (front = last
/// proven). Accept the legacy single-string shape too — old daemons
/// still answer it, and downgrade tolerance costs one branch.
fn primary_lan_addr(v: &serde_json::Value) -> Option<&str> {
    v.as_str().or_else(|| {
        v.as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
    })
}

fn ago(ts: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let d = now.saturating_sub(ts);
    match d {
        0..=15 => "now".into(),
        16..=59 => format!("{d}s ago"),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86400),
    }
}

fn print_qr(data: &str) {
    // EcLevel::L packs the same payload into the fewest modules —
    // the invite string is long, every module is screen space.
    match qrcode::QrCode::with_error_correction_level(data, qrcode::EcLevel::L) {
        Ok(code) => {
            let img = code
                .render::<qrcode::render::unicode::Dense1x2>()
                .quiet_zone(false)
                .build();
            println!("\n{img}\n");
        }
        Err(e) => eprintln!("(qr render failed: {e})"),
    }
}

// ---------- commands ----------

fn cmd_status() -> anyhow::Result<()> {
    let p = Paint::new();

    // Empty states first — they ARE the onboarding.
    if murmur_state::unpaired() {
        banner(&p, "");
        println!("  {} this laptop is not in a family yet", p.dim("○"));
        println!();
        println!("  {}  {}", p.accent("murmurctl join <code>"), p.dim("join with a member's invite"));
        println!("  {}  {}", p.accent("murmurctl found"), p.dim("start a new lan-only family here"));
        println!();
        return Ok(());
    }
    let d = match ask(serde_json::json!({"cmd": "status"})) {
        Ok(d) => d,
        Err(e) if e.downcast_ref::<DaemonDown>().is_some() => {
            banner(&p, "");
            println!("  {} paired, but the daemon is down", p.yellow("!"));
            println!(
                "  {}",
                p.dim("systemctl --user start murmurd — or `murmurctl doctor` for the full picture")
            );
            println!();
            std::process::exit(2);
        }
        Err(e) => return Err(e),
    };

    let selfid = d["self"].as_str().unwrap_or_default();
    let online = d["online"].as_bool() == Some(true);
    let revoked = d["revoked"].as_bool() == Some(true);
    let kind = d["family_kind"].as_str().unwrap_or("serverful");

    // ---------- header ----------
    banner(&p, "");
    let (dot, word) = if revoked {
        (p.red("✗"), p.red("revoked"))
    } else if online {
        (p.green("●"), p.green("online"))
    } else {
        (p.dim("○"), p.yellow("offline"))
    };
    println!(
        "  {} {} {}  {}",
        dot,
        p.bold(d["name"].as_str().unwrap_or("?")),
        word,
        p.dim(selfid),
    );
    let fam_name = d["family_name"].as_str().filter(|s| !s.is_empty());
    println!(
        "    family  {} {}",
        fam_name.map(|f| p.accent(f)).unwrap_or_else(|| p.dim("(unnamed)")),
        p.dim(format!("· {kind} · key epoch {}", d["key_epoch"].as_u64().unwrap_or(0))),
    );
    if let Some(server) = d["server"].as_str().filter(|s| !s.is_empty()) {
        println!("    relay   {}", p.dim(server));
    }

    // ---------- members ----------
    // One row per member: presence state for laptops, reachability for
    // everything, transport detail as the tail. Sorted: self, online
    // by name, then offline.
    let roster: Vec<&serde_json::Value> = d["roster"].as_array().into_iter().flatten().collect();
    if !roster.is_empty() {
        let lan_peers: Vec<&str> = d["lan_peers"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).collect();
        let lan_rtt = d["lan_rtt_ms"].as_object();
        let mesh_rtt = d["mesh_rtt_ms"].as_object();
        let heard = d["heard_ms"].as_object();
        let lan_addrs = d["lan_addrs"].as_object();
        let usb: Vec<&str> = d["lan_usb"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).collect();
        let presence: Vec<&serde_json::Value> = d["presence"].as_array().into_iter().flatten().collect();

        struct Row<'a> {
            id: &'a str,
            name: String,
            kind: &'a str,
            me: bool,
            online: bool,
            state: String,
            detail: String,
        }
        let mut rows: Vec<Row> = Vec::new();
        for m in &roster {
            let id = m["id"].as_str().unwrap_or("?");
            if id == selfid {
                continue; // self renders in the header
            }
            let name = m["name"].as_str().unwrap_or(id).to_string();
            let mkind = m["kind"].as_str().unwrap_or("?");
            let direct = lan_peers.contains(&id);
            let heard_ts = heard.and_then(|h| h.get(id)).and_then(|v| v.as_u64());
            let fresh = heard_ts.is_some_and(|ts| {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                now_ms.saturating_sub(ts) < 30_000
            });
            let on = direct || fresh;
            let pres = presence.iter().find(|x| x["device"].as_str() == Some(id));
            let rtt_ms = lan_rtt.and_then(|m| m.get(id)).and_then(|v| v.as_u64())
                .or_else(|| mesh_rtt.and_then(|m| m.get(id)).and_then(|v| v.as_u64()));

            let (state, detail) = if !on {
                match heard_ts {
                    Some(ts) => ("offline".to_string(), format!("last seen {}", ago(ts / 1000))),
                    None => ("offline".to_string(), "never heard".to_string()),
                }
            } else {
                let transport = if direct {
                    let t = if usb.contains(&id) { "usb" } else { "lan" };
                    match rtt_ms {
                        Some(ms) if ms > 0 => format!("{t} · {ms}ms"),
                        _ => t.to_string(),
                    }
                } else {
                    match rtt_ms {
                        Some(ms) if ms > 0 => format!("mesh · {ms}ms"),
                        _ => "mesh".to_string(),
                    }
                };
                match pres {
                    Some(pr) => {
                        let st = pr["state"].as_str().unwrap_or("?");
                        let ts = pr["ts"].as_u64().unwrap_or(0);
                        (format!("{st} {}", ago(ts)), transport)
                    }
                    None => ("online".to_string(), transport),
                }
            };
            rows.push(Row { id, name, kind: mkind, me: false, online: on, state, detail });
        }
        // self row — presence is local even offline
        let self_pres = presence.iter().find(|x| x["device"].as_str() == Some(selfid));
        let self_state = self_pres
            .map(|pr| format!("{} {}", pr["state"].as_str().unwrap_or("?"), ago(pr["ts"].as_u64().unwrap_or(0))))
            .unwrap_or_else(|| "online".into());
        rows.insert(0, Row {
            id: selfid,
            name: d["name"].as_str().unwrap_or(selfid).to_string(),
            kind: "laptop",
            me: true,
            online,
            state: self_state,
            detail: String::new(),
        });
        rows[1..].sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));

        // chars().count(), not len() — names carry multibyte (·, ').
        let nw = rows.iter().map(|r| r.name.chars().count()).max().unwrap_or(4).max(4);
        let kw = rows.iter().map(|r| r.kind.len()).max().unwrap_or(6).max(6);
        let sw = rows.iter().map(|r| r.state.len()).max().unwrap_or(6).max(6);
        println!("\n  {}", p.bold("members"));
        for r in &rows {
            let dot = if r.online { p.green("●") } else { p.dim("○") };
            // Pad plain first, color after — ANSI bytes must not eat the padding.
            let name_pad = format!("{:<nw$}", r.name);
            let nm = if r.me { p.bold(name_pad) } else { name_pad };
            let me = if r.me { p.dim(" (you)") } else { String::new() };
            let state_pad = format!("{:<width$}", r.state, width = sw);
            let detail_pad = r.detail.clone();
            let (state, detail) = if r.online {
                (state_pad, p.dim(detail_pad).to_string())
            } else {
                (p.dim(state_pad).to_string(), p.dim(detail_pad).to_string())
            };
            println!("  {dot} {nm}{me}  {}  {state}  {}", p.dim(format!("{:<kw$}", r.kind)), detail.trim_start());
        }

        // redial hints — remembered addresses without a live link
        if lan_peers.is_empty() {
            if let Some(addrs) = lan_addrs.filter(|a| !a.is_empty()) {
                let n = addrs.len();
                println!(
                    "  {}",
                    p.dim(format!("↻ redialing {n} remembered peer(s) — or murmurctl dial <ip>")),
                );
            } else if kind == "serverless" && rows.len() > 1 {
                println!(
                    "  {}",
                    p.dim("no live lan links — broadcast-filtered network? murmurctl dial <peer-ip>"),
                );
            }
        }
    }

    // ---------- activity ----------
    let feats = d["features"].as_object();
    let mut activity: Vec<String> = Vec::new();
    if let Some(f) = feats.and_then(|f| f.get("screen")) {
        if f["streaming"].as_bool() == Some(true) {
            activity.push(format!("screen      {}", p.green("streaming")));
        }
    }
    if let Some(f) = feats.and_then(|f| f.get("clipboard")) {
        if let Some(lc) = f["last_clip"].as_object() {
            let ts = lc["ts"].as_u64().unwrap_or(0);
            let dir = lc["dir"].as_str().unwrap_or("?");
            let origin = lc["origin"].as_str().unwrap_or("");
            let who = roster.iter()
                .find(|m| m["id"].as_str() == Some(origin))
                .and_then(|m| m["name"].as_str())
                .unwrap_or(origin);
            let line = match dir {
                "out" => format!("clipboard  {}", p.dim(format!("sent {}", ago(ts)))),
                _ if !origin.is_empty() => format!("clipboard  {}", p.dim(format!("from {who} {}", ago(ts)))),
                _ => format!("clipboard  {}", p.dim(ago(ts))),
            };
            activity.push(line);
        }
    }
    if !activity.is_empty() {
        println!("\n  {}", p.bold("activity"));
        for a in activity {
            println!("  {a}");
        }
    }

    // ---------- attention ----------
    let mut notes: Vec<String> = Vec::new();
    if revoked {
        notes.push(format!(
            "{} this machine was removed from the family — `murmurctl leave` to wipe, then re-join",
            p.red("✗"),
        ));
    }
    if let Some(mm) = d["proto_mismatch"].as_object().filter(|m| !m.is_empty()) {
        let list = mm.iter()
            .map(|(id, v)| format!("{id} speaks v{}", v.as_u64().unwrap_or(0)))
            .collect::<Vec<_>>()
            .join(", ");
        notes.push(format!("{} proto mismatch: {list} — upgrade the peer", p.yellow("!")));
    }
    if !notes.is_empty() {
        println!("\n  {}", p.bold("attention"));
        for n in notes {
            println!("  {n}");
        }
    }
    println!();
    Ok(())
}

fn cmd_devices(all: bool) -> anyhow::Result<()> {
    let p = Paint::new();
    let d = ask(serde_json::json!({"cmd": "devices"}))?;
    let selfid = d["self"].as_str().unwrap_or_default();
    let mut devs: Vec<serde_json::Value> = d["devices"].as_array().cloned().unwrap_or_default();
    if !all {
        devs.retain(|x| x["revoked"].as_bool() != Some(true));
    }
    // Online first, then by name.
    devs.sort_by(|a, b| {
        let on = |x: &serde_json::Value| x["online"].as_bool() == Some(true);
        on(b).cmp(&on(a)).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .cmp(b["name"].as_str().unwrap_or(""))
        })
    });
    if devs.is_empty() {
        println!("{}", p.dim("no devices in the registry"));
        return Ok(());
    }
    if let Some(fam) = d["family"].as_str() {
        println!("{}", p.dim(format!("family · {fam}")));
    }
    let w = devs
        .iter()
        .map(|x| x["name"].as_str().unwrap_or("?").len())
        .max()
        .unwrap_or(4)
        .max(4);
    for x in &devs {
        let id = x["device_id"].as_str().unwrap_or("?");
        let name = x["name"].as_str().unwrap_or("?");
        let (dot, tail) = if x["revoked"].as_bool() == Some(true) {
            (p.red("✕"), p.dim("revoked"))
        } else if x["online"].as_bool() == Some(true) {
            let rtt = x["rtt_ms"]
                .as_u64()
                .map(|ms| format!("{ms} ms"))
                .unwrap_or_else(|| "online".into());
            (p.green("●"), p.green(rtt))
        } else {
            (p.dim("○"), p.dim("offline"))
        };
        let me = if id == selfid {
            p.dim(" (me)")
        } else {
            String::new()
        };
        println!("  {dot} {name:<w$}  {id}{me}  {tail}");
    }
    Ok(())
}

/// Resolve a user-typed device reference — a full or unambiguous
/// prefix of the device id, or its display name (case-insensitive) —
/// to the full device id. People remember names, not 16-hex ids.
fn resolve_device(arg: &str, devs: &[serde_json::Value]) -> Option<(String, String)> {
    let lower = arg.to_lowercase();
    let by_name = devs
        .iter()
        .filter(|x| x["name"].as_str().map(|n| n.to_lowercase()) == Some(lower.clone()))
        .collect::<Vec<_>>();
    if by_name.len() == 1 {
        let x = by_name[0];
        return Some((
            x["device_id"].as_str()?.to_owned(),
            x["name"].as_str().unwrap_or("?").to_owned(),
        ));
    }
    let pref = devs
        .iter()
        .filter(|x| x["device_id"].as_str().map_or(false, |id| id.starts_with(&lower)))
        .collect::<Vec<_>>();
    if pref.len() == 1 {
        let x = pref[0];
        return Some((
            x["device_id"].as_str()?.to_owned(),
            x["name"].as_str().unwrap_or("?").to_owned(),
        ));
    }
    None // no match, or ambiguous — refuse to guess
}

fn cmd_kick(device: String) -> anyhow::Result<()> {
    let p = Paint::new();
    let d = ask(serde_json::json!({"cmd": "devices"}))?;
    let selfid = d["self"].as_str().unwrap_or_default().to_owned();
    let devs = d["devices"].as_array().cloned().unwrap_or_default();
    let Some((id, name)) = resolve_device(&device, &devs) else {
        let names: Vec<String> = devs
            .iter()
            .filter_map(|x| x["name"].as_str().map(str::to_owned))
            .collect();
        anyhow::bail!(
            "no device matches {device:?} — known: {}",
            names.join(", ")
        );
    };
    if id == selfid {
        anyhow::bail!("that's this device — to leave the family: `murmurctl leave`");
    }
    ask(serde_json::json!({"cmd": "revoke", "device_id": id}))?;
    println!(
        "  {} {} kicked — connection dropped, remaining members rotate the key",
        p.green("✓"),
        name
    );
    Ok(())
}

fn cmd_leave(yes: bool) -> anyhow::Result<()> {
    let p = Paint::new();
    if murmur_state::unpaired() {
        println!(
            "  {}",
            p.dim("this laptop is not in a family — nothing to leave")
        );
        return Ok(());
    }
    if !yes {
        use std::io::Write;
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("not a tty — re-run with --yes to confirm leaving");
        }
        print!(
            "  {} ",
            p.accent(
                "leave the family? wipes this laptop's keys, revokes it on the relay — re-join with a fresh invite [y/N]"
            )
        );
        std::io::stdout().flush()?;
        let mut a = String::new();
        std::io::stdin().read_line(&mut a)?;
        if !matches!(a.trim().to_lowercase().as_str(), "y" | "yes") {
            anyhow::bail!("aborted — still in the family");
        }
    }
    // The daemon path: self-revoke over the wire, then it wipes and
    // exits itself. DaemonDown falls back to a local-only wipe — the
    // family keeps the entry, which the hint below says how to clear.
    match ask(serde_json::json!({"cmd": "leave"})) {
        Ok(d) => {
            let on_wire = d["revoked_on_wire"].as_bool() == Some(true);
            println!("  {} left the family — keys wiped, binaries kept", p.green("✓"));
            if on_wire {
                println!(
                    "  {}",
                    p.dim("revoked on the relay; remaining members rotate the family key")
                );
            } else {
                let id = d["device_id"].as_str().unwrap_or("?");
                println!(
                    "  {}",
                    p.yellow("the family didn't hear this (offline?) — the entry stays until a member runs:")
                );
                println!(
                    "  {}",
                    p.dim(format!(
                        "murmurctl kick {id}  (or on the relay host: sudo murmurs revoke --id {id})"
                    ))
                );
            }
            println!(
                "  {}",
                p.dim("re-join anytime: `murmurctl invite` on a member device, then `murmurctl join`")
            );
            Ok(())
        }
        Err(e) if e.downcast_ref::<DaemonDown>().is_some() => {
            let id = murmur_state::device_id().unwrap_or_default();
            let wiped = murmur_state::wipe_family_state();
            if wiped.is_empty() {
                anyhow::bail!("nothing to wipe — family state already gone");
            }
            println!(
                "  {} left the family (local wipe — murmurd was not running)",
                p.green("✓")
            );
            println!(
                "  {}",
                p.yellow("the family keeps this entry until a member kicks it:")
            );
            println!(
                "  {}",
                p.dim(format!(
                    "murmurctl kick {id}  (or on the relay host: sudo murmurs revoke --id {id})"
                ))
            );
            Ok(())
        }
        Err(e) => Err(e),
    }
}

// ---------- join / found: family provisioning ----------

/// Provisioning runs in a fresh process state — refuse early when this
/// laptop is already in a family, before any network traffic happens.
fn ensure_unpaired() -> anyhow::Result<()> {
    if !murmur_state::unpaired() {
        anyhow::bail!(
            "this laptop is already in a family — `murmurctl leave` first \
             (or `murmurctl status` to see it)"
        );
    }
    Ok(())
}

fn cmd_join(code: &str, server: Option<String>, name: Option<String>) -> anyhow::Result<()> {
    ensure_unpaired()?;
    let p = Paint::new();
    banner(&p, "join a family");
    let name = name
        .or_else(murmur_state::config::hostname)
        .unwrap_or_else(|| "murmur-laptop".into());

    let code = code.to_owned();
    let server2 = server.clone();
    let name2 = name.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("tokio runtime")?;
    let paired = rt.block_on(murmur_state::join::join(&code, &name2, server2.as_deref()))?;

    finish_provisioning(&p, &paired, &name)
}

fn finish_provisioning(
    p: &Paint,
    paired: &murmur_state::join::Paired,
    name: &str,
) -> anyhow::Result<()> {
    use murmur_state::config::{Config, Secrets};
    let cfg = Config {
        family_kind: paired.kind,
        server_url: paired.server_url.clone(),
        name: name.to_owned(),
        lan_seeds: paired
            .seed
            .as_ref()
            .map(|(id, ip)| vec![format!("{id}@{ip}")])
            .unwrap_or_default(),
        ..Config::default()
    };
    let secrets = Secrets {
        device_id: paired.device_id.to_string(),
        auth_token_hex: paired.token_hex.clone(),
        family_key_hex: paired.family_key_hex.clone(),
        key_epoch: paired.key_epoch,
        family_name: paired.family_name.clone(),
        ..Secrets::default()
    };
    println!("  │");
    murmur_state::config::provision(&cfg, &secrets)?;
    println!("  │");
    println!(
        "  {} joined the family as {}  {}",
        p.green("✓"),
        p.bold(name),
        p.dim(paired.device_id.to_string()),
    );
    if let Some(fam) = paired.family_name.as_deref().filter(|f| !f.is_empty()) {
        println!("  {} family  {}", p.dim("·"), p.accent(fam));
    }
    daemon_setup(p);
    Ok(())
}

/// After provision: unit install + start — the difference between
/// "you're in" and "you're in, now go read systemd docs".
fn daemon_setup(p: &Paint) {
    match murmur_state::install::install_user_unit() {
        Ok(()) => println!("  {} daemon registered with your session", p.green("✓")),
        Err(e) => {
            println!("  {} daemon unit not installed: {e:#}", p.yellow("!"));
            println!("  {}", p.dim("run `murmurd run` manually or install the unit later"));
            return;
        }
    }
    if murmur_state::install::start_user_unit() {
        println!("  {} murmurd is up — `murmurctl status` to see the family", p.green("✓"));
    } else {
        println!(
            "  {}",
            p.dim("unit starts with your next graphical session — or now: systemctl --user start murmurd")
        );
    }
    println!();
}

fn cmd_found(name: Option<String>, family: Option<String>) -> anyhow::Result<()> {
    ensure_unpaired()?;
    let p = Paint::new();
    banner(&p, "found a serverless family");
    let id = murmur_state::found::found(name.clone(), family)?;
    let name = name
        .or_else(murmur_state::config::hostname)
        .unwrap_or_else(|| "murmur-laptop".into());
    println!(
        "  {} family founded — this laptop is {}  {}",
        p.green("✓"),
        p.bold(name),
        p.dim(id.to_string()),
    );
    println!(
        "  {}",
        p.dim("lan-only: no relay, devices find each other on the network")
    );
    println!(
        "  {}",
        p.dim("grow it: `murmurctl invite` here, `murmurctl join <code>` on the new device")
    );
    daemon_setup(&p);
    Ok(())
}

fn cmd_rename(name: &str) -> anyhow::Result<()> {
    let p = Paint::new();
    let d = ask(serde_json::json!({"cmd": "rename", "name": name}))?;
    println!(
        "  {} renamed to {}",
        p.green("✓"),
        p.bold(d["name"].as_str().unwrap_or(name)),
    );
    Ok(())
}

// ---------- doctor / island: orchestration over sibling binaries ----------

/// Resolve a sibling binary next to murmurctl or in ~/.local/bin —
/// the same layout installers produce.
fn sibling(name: &str) -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sib = dir.join(name);
            if sib.exists() {
                return Some(sib);
            }
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(format!(".local/bin/{name}")))
        .filter(|p| p.exists())
}

/// Run a sibling binary inheriting stdio — doctor/island output is
/// already shaped by its owner; murmurctl just sequences the sections.
fn run_sibling(bin: &PathBuf, args: &[&str]) -> bool {
    match std::process::Command::new(bin).args(args).status() {
        Ok(s) => s.success(),
        Err(_) => false,
    }
}

fn cmd_doctor() -> anyhow::Result<()> {
    let p = Paint::new();
    banner(&p, "doctor");
    let mut trouble = false;

    // 1. pairing state — cheap, local, and the most common confusion
    println!("  {}", p.bold("pairing"));
    if murmur_state::unpaired() {
        println!(
            "  {} not in a family — `murmurctl join` or `murmurctl found`",
            p.yellow("!")
        );
        trouble = true;
    } else {
        println!("  {} config + secrets present", p.green("✓"));
    }

    // 2. daemon: socket answer is the honest aliveness check
    println!("
  {}", p.bold("daemon"));
    match request(serde_json::json!({"cmd": "status"})) {
        Ok(d) if d["ok"].as_bool() == Some(true) => {
            let online = d["online"].as_bool() == Some(true);
            println!("  {} murmurd answers the ctl socket", p.green("✓"));
            if online {
                println!("  {} mesh online", p.green("✓"));
            } else {
                println!("  {} mesh offline — see `murmurctl status`", p.yellow("!"));
                trouble = true;
            }
        }
        _ => {
            println!("  {} murmurd doesn't answer — is it running?", p.red("✗"));
            println!(
                "  {}",
                p.dim("systemctl --user status murmurd · journalctl --user -u murmurd -e")
            );
            trouble = true;
        }
    }

    // 3. deep environment checks live in the daemon binary
    if let Some(murmurd) = sibling("murmurd") {
        println!("
  {}", p.bold("environment"));
        if !run_sibling(&murmurd, &["doctor"]) {
            trouble = true;
        }
    }

    // 4. island — only when installed, its absence is not a problem
    if let Some(murmurt) = sibling("murmurt") {
        println!("
  {}", p.bold("island"));
        run_sibling(&murmurt, &["doctor"]);
    }

    println!();
    if trouble {
        println!("  {}", p.yellow("some checks need attention ↑"));
    } else {
        println!("  {}", p.green("all good"));
    }
    println!();
    Ok(())
}

fn cmd_island(op: Option<IslandOp>) -> anyhow::Result<()> {
    let p = Paint::new();
    let Some(murmurt) = sibling("murmurt") else {
        anyhow::bail!(
            "murmurt binary not found next to murmurctl or in ~/.local/bin — \
             reinstall murmur or run `murmurctl uninstall` to clean up"
        );
    };
    match op {
        None => {
            banner(&p, "island");
            println!(
                "  {} the waybar widget — `murmurctl island install` to enable it",
                p.dim("·")
            );
            println!(
                "  {} {}",
                p.dim("·"),
                p.dim("`murmurctl island doctor` checks a live waybar setup")
            );
            println!();
            Ok(())
        }
        Some(IslandOp::Install) => {
            if run_sibling(&murmurt, &["install"]) {
                Ok(())
            } else {
                anyhow::bail!("island install failed")
            }
        }
        Some(IslandOp::Uninstall) => {
            if run_sibling(&murmurt, &["uninstall"]) {
                Ok(())
            } else {
                anyhow::bail!("island uninstall failed")
            }
        }
        Some(IslandOp::Doctor) => {
            if run_sibling(&murmurt, &["doctor"]) {
                Ok(())
            } else {
                anyhow::bail!("island doctor found problems")
            }
        }
    }
}

fn cmd_invite() -> anyhow::Result<()> {
    let p = Paint::new();
    let d = ask(serde_json::json!({"cmd": "invite"}))?;
    let code = d["code"].as_str().unwrap_or_default();
    let short = d["short"].as_str().unwrap_or_default();
    let server = d["server"].as_str().unwrap_or_default();

    print_qr(code);
    if !short.is_empty() {
        if server.starts_with("ws") {
            println!("  code      {}", p.bold(short));
            println!("  server    {}", server);
            println!("  {}", p.dim("expires in 10 minutes"));
            println!(
                "\n  {}",
                p.dim("phone:  open murmur → enter the code · or scan the QR")
            );
            println!(
                "  {}",
                p.dim(format!(
                    "laptop: murmurctl join {short} --server {server}"
                ))
            );
        } else {
            // Serverless: `server` carries `host:port` of the one-shot
            // listener, and a LAN pair beacon makes the short code
            // resolvable without a relay — it's what a laptop feeds
            // to `murmurd join --code`.
            println!("  code      {}", p.bold(short));
            println!("  direct    {}", server);
            println!("  {}", p.dim("lan only — expires in 10 minutes"));
            println!(
                "\n  {}",
                p.dim("phone:  open murmur → scan the QR · or enter the code")
            );
            println!(
                "  {}",
                p.dim(format!("laptop: murmurctl join {short}"))
            );
            // Beacon-free fallback for wi-fi that isolates clients or
            // subnets where broadcast can't pass.
            println!(
                "  {}",
                p.dim(format!("        or direct: murmurctl join {short} --server {server}"))
            );
        }
    }
    if std::io::stdout().is_terminal() {
        let session = d["session"].as_str().unwrap_or_default().to_owned();
        println!();
        wait_and_walk(&p, Some(&session))?;
    }
    Ok(())
}

/// Read one answer from the terminal itself — works under pipes too.
fn tty_yes(p: &Paint, q: &str, default_yes: bool) -> anyhow::Result<bool> {
    use std::io::Write;
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    print!("  {} {q} {}  ", p.yellow("?"), p.dim(hint));
    std::io::stdout().flush()?;
    let mut line = String::new();
    let tty = std::fs::File::open("/dev/tty")?;
    BufReader::new(tty).read_line(&mut line)?;
    Ok(match line.trim().to_ascii_lowercase().as_str() {
        "" => default_yes,
        a => a == "y" || a == "yes",
    })
}

/// Block until a pairing request shows up (for `only` session, or any),
/// then walk it: accept → show the code → confirm.
fn wait_and_walk(p: &Paint, only: Option<&str>) -> anyhow::Result<()> {
    use std::io::Write;
    let started = std::time::Instant::now();
    let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let animate = std::io::stdout().is_terminal();
    let mut i = 0;
    println!("  {}", p.dim("ctrl-c abandons this invite — `murmurctl invite` starts a fresh one"));
    if !animate {
        println!("  {}", p.dim("waiting for the device to scan or type the code…"));
    }
    let req = loop {
        // Spinner ticks every 120ms; the daemon is asked every 6th tick.
        if i % 6 == 0 {
            let d = ask(serde_json::json!({"cmd": "pair"}))?;
            let found = d["pending"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|x| only.is_none_or(|s| x["session"].as_str() == Some(s)));
            if let Some(x) = found {
                if animate {
                    print!("\r\x1b[2K");
                }
                break x.clone();
            }
        }
        if started.elapsed() > std::time::Duration::from_secs(600) {
            if animate {
                print!("\r\x1b[2K");
            }
            println!(
                "  {}",
                p.dim("no request within 10 minutes — the invite expired")
            );
            return Ok(());
        }
        if animate {
            print!(
                "\r  {} {}",
                p.yellow(frames[i % frames.len()]),
                p.dim("waiting for the device to scan or type the code…"),
            );
            std::io::stdout().flush()?;
        }
        i += 1;
        std::thread::sleep(std::time::Duration::from_millis(120));
    };
    let session = req["session"].as_str().unwrap_or_default();
    let name = req["name"].as_str().unwrap_or("a device");
    let sas = req["sas"].as_str().unwrap_or("??????");

    println!("  {} {} wants to join", p.green("›"), p.bold(name));
    println!();
    if !tty_yes(p, "accept it?", false)? {
        println!("  {}", p.dim("left pending — nothing was shared"));
        return Ok(());
    }
    ask(serde_json::json!({"cmd": "pair_accept", "session": session}))?;
    let pretty = format!("{} {}", &sas[..3.min(sas.len())], &sas[3.min(sas.len())..]);
    println!();
    println!("  │");
    println!("  │  verification code   {}", p.bold(p.yellow(pretty)));
    println!("  │");
    println!(
        "  │  {}",
        p.dim(format!(
            "{name} shows six digits now — they must be the same"
        ))
    );
    println!("  │");
    if !tty_yes(p, "codes match?", false)? {
        println!(
            "  {} {}",
            p.red("✗"),
            p.dim("not confirmed — tap “don't match” on the device, then start over"),
        );
        return Ok(());
    }
    let d = ask(serde_json::json!({"cmd": "pair_confirm", "session": session}))?;
    println!();
    println!(
        "  {} {} joined the family  {}",
        p.green("✓"),
        p.bold(name),
        p.dim(d["device_id"].as_str().unwrap_or("?")),
    );
    Ok(())
}

fn main() -> anyhow::Result<()> {
    // `murmurctl devices | head` must exit quietly, not panic on EPIPE.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    // clap's own help has no banner — intercept it for visual consistency
    let raw: Vec<String> = std::env::args().collect();
    if raw.len() == 2 && (raw[1] == "--help" || raw[1] == "-h") {
        print_help(&Paint::new());
        return Ok(());
    }
    let cli = Cli::parse();
    let Some(cmd) = cli.cmd else {
        // Bare murmurctl IS status — the most-run command costs zero
        // keystrokes. Discovery lives behind --help.
        let r = cmd_status();
        if let Err(e) = r {
            let code = exit_code(&e);
            eprintln!("error: {e:#}");
            std::process::exit(code);
        }
        return Ok(());
    };
    let r = dispatch(cmd);
    if let Err(e) = r {
        let code = exit_code(&e);
        eprintln!("error: {e:#}");
        std::process::exit(code);
    }
    Ok(())
}

fn dispatch(cmd: Cmd) -> anyhow::Result<()> {
    match cmd {
        Cmd::Status => cmd_status(),
        Cmd::Devices { all } => cmd_devices(all),
        Cmd::Kick { device } => cmd_kick(device),
        Cmd::Leave { yes } => cmd_leave(yes),
        Cmd::Invite => cmd_invite(),
        Cmd::Rotate => {
            let d = ask(serde_json::json!({"cmd": "rotate"}))?;
            let p = Paint::new();
            println!(
                "  {} family key rotated → epoch {}",
                p.green("✓"),
                d["epoch"].as_u64().unwrap_or(0),
            );
            Ok(())
        }
        Cmd::Join { code, server, name } => cmd_join(&code, server, name),
        Cmd::Found { name, family } => cmd_found(name, family),
        Cmd::Rename { name } => cmd_rename(&name),
        Cmd::Doctor => cmd_doctor(),
        Cmd::Island { op } => cmd_island(op),
        Cmd::Screen => {
            // Toggle semantics for the island widget: if a viewer window
            // is already open, this click closes it — and ONLY the window.
            // No stop line: the capture keeps running on the phone, the
            // daemon keeps the GOP replay warm, and reopening is instant.
            // Stopping the mirror itself is the viewer's own ctrl+q.
            let mut viewers = vec![];
            if let Ok(proc) = std::fs::read_dir("/proc") {
                for ent in proc.flatten() {
                    let pid = ent.file_name().to_string_lossy().to_string();
                    if !pid.bytes().all(|b| b.is_ascii_digit()) {
                        continue;
                    }
                    if let Ok(exe) = std::fs::read_link(ent.path().join("exe")) {
                        if exe.file_name().is_some_and(|f| f == "murmur-screen") {
                            // A dashboard is not a viewer: killing it on a
                            // screen toggle would close the wrong window.
                            let cmdline = std::fs::read_to_string(ent.path().join("cmdline"))
                                .unwrap_or_default();
                            if cmdline.contains("--dash") {
                                continue;
                            }
                            if let Ok(pid) = pid.parse::<u32>() {
                                viewers.push(pid);
                            }
                        }
                    }
                }
            }
            if !viewers.is_empty() {
                for pid in viewers {
                    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                }
                return Ok(());
            }
            // exec, not spawn: the viewer IS the rest of this process —
            // no zombie ctl hanging around while the window is open.
            // Resolve the sibling of this very binary first: waybar and
            // other session-spawned launchers run with a bare PATH that
            // has no ~/.local/bin, while the installer always drops the
            // two binaries into the same directory.
            use std::os::unix::process::CommandExt;
            let sibling = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("murmur-screen")))
                .filter(|p| p.is_file());
            let target = sibling
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "murmur-screen".to_string());
            let err = std::process::Command::new(target).exec();
            Err(err).context("exec murmur-screen — is the binary installed?")
        }
        Cmd::Dial { addr } => {
            let p = Paint::new();
            let probe_target = if addr.contains(':') {
                addr.clone()
            } else {
                format!("{addr}:17894")
            };

            // Interactive probe: spin while TCP connects, verify the link
            // comes up through the daemon afterwards. A dial that cannot
            // connect is rejected before the daemon ever hears about it.
            use std::net::{TcpStream, ToSocketAddrs};
            let target = probe_target.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let resolved = target
                    .to_socket_addrs()
                    .ok()
                    .and_then(|mut it| it.next());
                let ok = resolved
                    .map(|sa| {
                        TcpStream::connect_timeout(&sa, std::time::Duration::from_millis(1500))
                            .is_ok()
                    })
                    .unwrap_or(false);
                let _ = tx.send(ok);
            });

            let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let animate = std::io::stdout().is_terminal();
            let mut i = 0usize;
            let probe = loop {
                if let Ok(ok) = rx.try_recv() {
                    break Some(ok);
                }
                if i * 90 > 2500 {
                    break None;
                }
                if animate {
                    print!(
                        "\r  {} {}",
                        p.wrap("38;5;141", frames[i % frames.len()]),
                        p.dim(format!("connecting to {probe_target}…"))
                    );
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                }
                std::thread::sleep(std::time::Duration::from_millis(90));
                i += 1;
            };
            if animate {
                print!("\r\x1b[2K");
            }

            match probe {
                Some(true) => {}
                _ => {
                    println!(
                        "  {} {} {}",
                        p.red("✗"),
                        p.bold("cannot reach"),
                        format!("{probe_target} — dial rejected, nothing was added")
                    );
                    println!(
                        "  {}",
                        p.dim("host unreachable or murmur is not listening there")
                    );
                    std::process::exit(4); // target offline — the contract's kind=offline
                }
            }
            println!(
                "  {} {} {}",
                p.green("✓"),
                p.dim("peer answers on"),
                p.bold(&probe_target)
            );

            ask(serde_json::json!({"cmd": "dial", "addr": addr}))?;

            // Now confirm the handshake actually completes: poll the daemon
            // for the peer showing up in the lan table.
            let ip = addr.split(':').next().unwrap_or(&addr).to_string();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut linked: Option<String> = None;
            while std::time::Instant::now() < deadline {
                if let Ok(d) = ask(serde_json::json!({"cmd": "status"})) {
                    if let (Some(peers), Some(addrs)) =
                        (d["lan_peers"].as_array(), d["lan_addrs"].as_object())
                    {
                        for peer in peers.iter().filter_map(|v| v.as_str()) {
                            if let Some(a) = addrs.get(peer).and_then(primary_lan_addr) {
                                if a.starts_with(&ip) {
                                    linked = Some(peer.to_string());
                                    break;
                                }
                            }
                        }
                    }
                }
                if linked.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            match linked {
                Some(name) => println!(
                    "  {} linked — {} joined the family table",
                    p.green("✓"),
                    p.bold(name)
                ),
                None => {
                    println!(
                        "  {} {}",
                        p.red("✗"),
                        "handshake never completed — wrong key family, firewall, or ghost host; the daemon will keep redialing in background"
                    );
                    // The honest verdict: no link exists. TCP-connect
                    // proves nothing on middleboxed networks (hotspots
                    // answer SYNs for dead addresses) — the handshake
                    // is the only real signal, and it failed.
                    std::process::exit(4);
                }
            }
            Ok(())
        }
        Cmd::Uninstall { yes } => cmd_uninstall(yes),
        Cmd::Completions { shell } => {
            let mut cli = Cli::command();
            let name = cli.get_name().to_string();
            clap_complete::generate(shell, &mut cli, name, &mut std::io::stdout());
            Ok(())
        }
    }
}

// ---------- uninstall: every murmur artifact, nothing left behind ----------

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// $XDG_<var>/murmur with the standard ~/.<fallback> default.
fn murmur_xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(fallback))
        .join("murmur")
}

struct Rm<'a> {
    p: &'a Paint,
}
impl Rm<'_> {
    /// rm a file, printing what happened; absent files are quiet.
    fn file(&self, path: &PathBuf) {
        if path.exists() || path.is_symlink() {
            match std::fs::remove_file(path) {
                Ok(()) => println!("  {} {}", self.p.green("✓"), self.p.dim(path.display())),
                Err(e) => println!("  {} {} ({e})", self.p.red("✗"), path.display()),
            }
        }
    }
    /// rm -rf a dir, same semantics.
    fn dir(&self, path: &PathBuf) {
        if path.is_dir() {
            match std::fs::remove_dir_all(path) {
                Ok(()) => println!("  {} {}", self.p.green("✓"), self.p.dim(path.display())),
                Err(e) => println!("  {} {} ({e})", self.p.red("✗"), path.display()),
            }
        }
    }
}

/// Lines the installer writes into shell rc files all carry `# murmur`;
/// the zsh completions block hides two payload lines under its marker.
/// Rewrites each rc file minus our lines; returns true if it changed.
fn strip_rc_markers(path: &PathBuf) -> bool {
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut out = String::with_capacity(content.len());
    let mut skip_payload = 0u8;
    for line in content.split_inclusive('\n') {
        let bare = line.trim_end_matches('\n');
        if bare.contains("# murmur completions") {
            skip_payload = 2; // fpath+= + compinit ride under this marker
            continue;
        }
        if skip_payload > 0 {
            skip_payload -= 1;
            continue;
        }
        if bare.contains("# murmur") {
            continue;
        }
        out.push_str(line);
    }
    if out == content {
        return false;
    }
    std::fs::write(path, out).is_ok()
}

/// Every path murmur can leave behind on a laptop-class install.
/// murmurt's own `uninstall` handles waybar/hyprland marker blocks —
/// we shell out to it when it's around, then sweep the files ourselves.
fn cmd_uninstall(yes: bool) -> anyhow::Result<()> {
    let p = Paint::new();
    let home = home_dir();
    let bin = home.join(".local/bin");
    let xdg_cfg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let xdg_data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));

    let unit_dir = xdg_cfg.join("systemd/user");
    let unit = unit_dir.join("murmurd.service");
    let wants = unit_dir.join("graphical-session.target.wants/murmurd.service");

    let bins = ["murmurd", "murmurctl", "murmurt", "murmur-screen"]
        .map(|b| bin.join(b));
    let island = [
        "murmur-island.py",
        "murmur-island-hover.py",
        "murmur-player.py",
        "murmur-player-toggle.sh",
        "murmur-player-swipe.sh",
    ]
    .map(|b| bin.join(b));
    let dbus = xdg_data.join("dbus-1/services/murmur.player.service");
    let fonts = xdg_data.join("fonts/murmur");
    let dirs = [
        murmur_xdg("XDG_CONFIG_HOME", ".config"),
        murmur_xdg("XDG_DATA_HOME", ".local/share"),
        murmur_xdg("XDG_CACHE_HOME", ".cache"),
    ];
    let comps: Vec<PathBuf> = ["murmurd", "murmurctl", "murmurt"]
        .iter()
        .flat_map(|t| {
            [
                home.join(format!(".zfunc/_{t}")),
                xdg_data.join(format!("bash-completion/completions/{t}")),
                xdg_cfg.join(format!("fish/completions/{t}.fish")),
            ]
        })
        .collect();
    let rcs = [
        home.join(".bash_profile"),
        home.join(".profile"),
        home.join(".bashrc"),
        home.join(".zshrc"),
        xdg_cfg.join("fish/config.fish"),
    ];

    if !yes {
        println!("  {}", p.bold("this removes every murmur artifact:"));
        let mut any = false;
        let mut listing: Vec<PathBuf> = vec![
            unit.clone(), wants.clone(), dbus.clone(), fonts.clone(), sock_path(),
        ];
        listing.extend(dirs.iter().cloned());
        listing.extend(bins.iter().cloned());
        listing.extend(island.iter().cloned());
        listing.extend(comps.iter().cloned());
        for c in &listing {
            if c.exists() || c.is_symlink() {
                println!("    {}", p.dim(c.display()));
                any = true;
            }
        }
        for f in &rcs {
            if std::fs::read_to_string(f)
                .map(|s| s.contains("# murmur"))
                .unwrap_or(false)
            {
                println!("    {} {}", p.dim(f.display()), p.dim("(murmur lines)"));
                any = true;
            }
        }
        if !any {
            println!("    {}", p.dim("nothing found — already clean"));
            return Ok(());
        }
        if island.iter().any(|c| c.exists()) {
            println!("    {}", p.dim("+ `murmurt uninstall`: waybar/hyprland/swaync configs restored from backup"));
        }
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("not a tty — re-run with --yes to confirm removal");
        }
        print!("  {} ", p.accent("remove all of the above? (secrets included — re-pair required) [y/N]"));
        std::io::stdout().flush()?;
        let mut a = String::new();
        std::io::stdin().read_line(&mut a)?;
        if !matches!(a.trim().to_lowercase().as_str(), "y" | "yes") {
            anyhow::bail!("aborted — nothing removed");
        }
    }

    let rm = Rm { p: &p };
    println!("\n  {}", p.bold("stopping + removing the daemon unit"));
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "disable", "--now", "murmurd.service"])
        .status();
    // systemctl can quietly no-op — no user bus in this shell, or the
    // daemon was spawned bare rather than by the unit. Sweep survivors
    // by exact process name; a living daemon is the artifact people
    // actually mean by "uninstall didn't remove murmurd".
    let uid = std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned());
    let mut pkill = std::process::Command::new("pkill");
    pkill.arg("-x");
    if let Some(u) = &uid {
        pkill.args(["-U", u]);
    }
    let _ = pkill.arg("murmurd").status();
    // Verify: a survivor means an odd runtime (no procps, foreign pid
    // ns) — say so instead of leaving a ghost behind the deleted unit.
    let alive = std::process::Command::new("pgrep")
        .args(["-x", "murmurd"])
        .output()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    if alive {
        println!(
            "  {} a murmurd process is still alive — kill it by hand: pkill -x murmurd",
            p.yellow("!")
        );
    }
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    rm.file(&wants);
    rm.file(&unit);
    rm.file(&sock_path());

    println!("  {}", p.bold("island (waybar/hyprland)"));
    // murmurt uninstall restores .murmurt-bak configs — run it when present;
    // spawn failure == absent: ~/.local/bin first, then a bare PATH lookup
    let murt_ok = [bin.join("murmurt"), PathBuf::from("murmurt")].iter().any(|m| {
        std::process::Command::new(m)
            .arg("uninstall")
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    });
    if !murt_ok {
        println!(
            "  {} no murmurt (or it failed) — sweeping its files; strip any murmur marker blocks in waybar/hyprland configs by hand",
            p.yellow("!")
        );
    }
    for f in &island {
        rm.file(f);
    }
    rm.file(&dbus);
    rm.dir(&fonts);

    println!("  {}", p.bold("state, config, cache"));
    for d in &dirs {
        rm.dir(d);
    }

    println!("  {}", p.bold("shell completions + PATH markers"));
    for f in &comps {
        rm.file(f);
    }
    for f in &rcs {
        if strip_rc_markers(f) {
            println!("  {} {} {}", p.green("✓"), p.dim(f.display()), p.dim("(murmur lines removed)"));
        }
    }

    println!("  {}", p.bold("binaries"));
    for f in &bins {
        rm.file(&PathBuf::from(format!("{}.etag", f.display())));
        rm.file(f);
    }

    println!(
        "\n  {} murmur is gone — open a new shell (PATH/completions drop)",
        p.green("✓")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::primary_lan_addr;

    #[test]
    fn primary_lan_addr_reads_candidate_array_and_legacy_string() {
        // The wire shape that regressed `dial`: candidates are arrays,
        // front is the freshly proven rendezvous.
        let arr = serde_json::json!(["192.168.31.46:17894", "10.0.0.8:17894"]);
        assert_eq!(primary_lan_addr(&arr), Some("192.168.31.46:17894"));
        let legacy = serde_json::json!("192.168.31.46:17894");
        assert_eq!(primary_lan_addr(&legacy), Some("192.168.31.46:17894"));
        let empty = serde_json::json!([]);
        assert_eq!(primary_lan_addr(&empty), None);
    }
}
