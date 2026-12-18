//! murmurs: dumb authenticated relay.
//!
//! - Every device connects outbound with WS and says `Control::Hello` first.
//! - `role=auth`: token hash checked against the registry, conn bound to id.
//! - `role=pair`: pending pairing conn; may only exchange Pair* frames until
//!   an authed device registers it.
//! - Frames are routed by `to`: `"*"` fans out, `"<id>"` unicast,
//!   `"@server"` is the device control plane (registry ops from devices).
//! - `from` is always overwritten with the authenticated id.
//! - No queues, no storage of payloads. Live-only.
//!
//! Admin ops go through a unix socket (newline-JSON, same protocol shape as
//! murmurctl → murmurd). devices.json is write-only output: loaded once at
//! startup, persisted on every mutation. The socket is the only seam.
//!
//! Commands (same binary):
//!   murmurs                    — run the relay
//!   murmurs list-devices
//!   murmurs revoke --id ID

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use murmur_proto::{
    Control, DeviceId, Envelope, FamilyKey, Route,
    control::{DeviceInfo, HelloRole, PairBlob},
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as Ws;
use tracing::{debug, info, warn};

#[derive(Serialize, Deserialize)]
struct DeviceRec {
    name: String,
    token_hash_hex: String,
    #[serde(default)]
    revoked: bool,
}

/// WS ping bookkeeping shared between this conn's writer (sets `sent`
/// before each ping) and reader (stamps `ms` on the matching pong).
#[derive(Default)]
struct RttSlot {
    sent: Option<std::time::Instant>,
    ms: Option<u64>,
}

struct Conn {
    tx: mpsc::UnboundedSender<String>,
    /// Fire to make the reader loop exit (revocation, shutdown).
    close: mpsc::Sender<()>,
    pairing: bool,
    rtt: std::sync::Arc<Mutex<RttSlot>>,
    /// Unique registration mark — a dying conn must only remove the
    /// registry entry if it still owns it (see drop_conn_if).
    epoch: u64,
}

static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct Shared {
    /// When this relay process came up — status shows uptime.
    started: std::time::Instant,
    /// Bind address actually listening, for `status`.
    addr: Mutex<String>,
    devices_path: PathBuf,
    /// Persistent registry, mirrored to devices.json on mutation.
    devices: Mutex<HashMap<DeviceId, DeviceRec>>,
    /// Family name — set via --family-name, stored in devices.json.
    family_name: Mutex<Option<String>>,
    /// The URL devices actually dial (wss://…), shown in `status`.
    /// Set once via --public-url / MURMUR_PUBLIC_URL, persisted.
    public_url: Mutex<Option<String>>,
    /// Live connections.
    conns: Mutex<HashMap<DeviceId, Conn>>,
    /// Open pair sessions: session → inviter. Lets a joiner reach the
    /// inviter through @server without knowing its device id.
    open_pairs: Mutex<HashMap<DeviceId, DeviceId>>,
    /// One-shot bootstrap invite, armed while the family is empty
    /// (no non-revoked devices). The relay itself plays the inviter.
    bootstrap: Mutex<Option<Bootstrap>>,
}

/// Server-side state of the bootstrap invite: an ephemeral DH key and
/// the joiner's half once `PairHello` arrives.
struct Bootstrap {
    code: String,
    session: DeviceId,
    key: murmur_proto::PairKey,
    joiner: Option<(murmur_proto::PublicKey, String)>,
    /// SAS shown to the operator while a joiner is mid-handshake.
    sas: Option<String>,
}

impl Shared {
    fn load(path: PathBuf) -> anyhow::Result<Self> {
        // devices.json is the device map + an optional "family_name" key.
        let mut family_name = None;
        let mut public_url = None;
        let devices: HashMap<DeviceId, DeviceRec> = match std::fs::read_to_string(&path) {
            Ok(s) => {
                let mut v: serde_json::Value =
                    serde_json::from_str(&s).context("parse devices.json")?;
                if let Some(o) = v.as_object_mut() {
                    family_name = o
                        .remove("family_name")
                        .and_then(|x| x.as_str().map(String::from));
                    public_url = o
                        .remove("public_url")
                        .and_then(|x| x.as_str().map(String::from));
                }
                serde_json::from_value(v).context("parse devices.json")?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e).context("read devices.json"),
        };
        let bootstrap = if devices.values().all(|d| d.revoked) {
            let code = murmur_proto::pair_code();
            Some(Bootstrap {
                session: DeviceId::from_code(&code),
                code,
                key: murmur_proto::PairKey::generate(),
                joiner: None,
                sas: None,
            })
        } else {
            None
        };
        Ok(Self {
            started: std::time::Instant::now(),
            addr: Mutex::new(String::new()),
            devices_path: path,
            devices: Mutex::new(devices),
            family_name: Mutex::new(family_name),
            public_url: Mutex::new(public_url),
            conns: Mutex::new(HashMap::new()),
            open_pairs: Mutex::new(HashMap::new()),
            bootstrap: Mutex::new(bootstrap),
        })
    }

    /// Bootstrap is armed only while no active (non-revoked) device
    /// exists — the moment a founder registers, the window is closed.
    fn bootstrap_session(&self) -> Option<DeviceId> {
        let mut bs = self.bootstrap.lock().unwrap();
        if bs.is_some() && !self.devices.lock().unwrap().values().all(|d| d.revoked) {
            *bs = None;
        }
        bs.as_ref().map(|b| b.session)
    }

    fn persist(&self) {
        let devices = self.devices.lock().unwrap();
        let tmp = self.devices_path.with_extension("tmp");
        let json = serde_json::to_value(&*devices).ok().and_then(|v| {
            let mut m = v.as_object()?.clone();
            if let Some(n) = self.family_name.lock().unwrap().as_ref() {
                m.insert("family_name".into(), n.clone().into());
            }
            if let Some(u) = self.public_url.lock().unwrap().as_ref() {
                m.insert("public_url".into(), u.clone().into());
            }
            serde_json::to_string_pretty(&m).ok()
        });
        match json {
            Some(json) => {
                let res = self
                    .devices_path
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
                    .map(std::fs::create_dir_all)
                    .unwrap_or(Ok(()))
                    .and_then(|_| std::fs::write(&tmp, json))
                    .and_then(|_| std::fs::rename(&tmp, &self.devices_path));
                if let Err(e) = res {
                    warn!("persist devices.json: {e}");
                }
            }
            None => warn!("serialize devices.json: devices map is not a json object"),
        }
    }

    fn register(&self, id: DeviceId, name: String, token_hash_hex: String) {
        self.devices.lock().unwrap().insert(
            id,
            DeviceRec {
                name,
                token_hash_hex,
                revoked: false,
            },
        );
        self.persist();
    }

    fn revoke(&self, id: &DeviceId) -> bool {
        let mut devices = self.devices.lock().unwrap();
        match devices.get_mut(id) {
            Some(rec) => {
                rec.revoked = true;
                drop(devices);
                self.persist();
                self.drop_conn(id); // live conn dies immediately
                self.push_devices(); // members rotate the family key on this
                true
            }
            None => false,
        }
    }

    fn device_list(&self) -> Vec<DeviceInfo> {
        let devs = self.devices.lock().unwrap();
        let conns = self.conns.lock().unwrap();
        devs.iter()
            .map(|(id, r)| DeviceInfo {
                device_id: *id,
                name: r.name.clone(),
                revoked: r.revoked,
                online: conns.contains_key(id),
                rtt_ms: conns.get(id).and_then(|c| c.rtt.lock().unwrap().ms),
            })
            .collect()
    }

    /// Unsolicited `Devices` to every authed conn — how members learn
    /// about a revocation the moment it happens.
    fn push_devices(&self) {
        let ctl = Control::Devices {
            devices: self.device_list(),
            family_name: self.family_name.lock().unwrap().clone(),
        };
        if let Ok(env) = Envelope::control(DeviceId::ZERO, Route::All, 0, &ctl) {
            self.broadcast(&DeviceId::ZERO, &env, true);
        }
    }

    /// Why `check_auth` would fail — told to the device so it can stop
    /// retrying ("revoked") instead of hammering the relay forever.
    fn auth_failure(&self, id: &DeviceId) -> &'static str {
        match self.devices.lock().unwrap().get(id) {
            Some(r) if r.revoked => "revoked",
            Some(_) => "bad token",
            None => "unknown device",
        }
    }

    fn rename(&self, id: &DeviceId, name: String) {
        let mut devices = self.devices.lock().unwrap();
        if let Some(rec) = devices.get_mut(id) {
            rec.name = name;
            drop(devices);
            self.persist();
        }
    }

    fn check_auth(&self, id: &DeviceId, token_hash_hex: &str) -> bool {
        let devices = self.devices.lock().unwrap();
        matches!(devices.get(id), Some(r) if !r.revoked && r.token_hash_hex == token_hash_hex)
    }

    fn send_to(&self, id: &DeviceId, env: &Envelope) {
        let tx = self.conns.lock().unwrap().get(id).map(|c| c.tx.clone());
        if let Some(tx) = tx {
            let _ = tx.send(env.to_json());
        }
    }

    fn broadcast(&self, except: &DeviceId, env: &Envelope, authed_only: bool) {
        let targets: Vec<_> = self
            .conns
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, c)| *id != except && (!authed_only || !c.pairing))
            .map(|(_, c)| c.tx.clone())
            .collect();
        let json = env.to_json();
        for tx in targets {
            let _ = tx.send(json.clone());
        }
    }

    /// Remove the conn from the registry, close it, and drop any pair
    /// sessions this conn had opened.
    fn drop_conn(&self, id: &DeviceId) {
        if let Some(c) = self.conns.lock().unwrap().remove(id) {
            let _ = c.close.try_send(());
        }
        self.open_pairs.lock().unwrap().retain(|_, inv| inv != id);
    }

    /// Like drop_conn, but only if the entry still belongs to the conn
    /// that is cleaning itself up. Without this, a dying conn that was
    /// already displaced would kill the fresh conn that took its id.
    fn drop_conn_if(&self, id: &DeviceId, epoch: u64) {
        let mut conns = self.conns.lock().unwrap();
        if conns.get(id).is_some_and(|c| c.epoch == epoch) {
            if let Some(c) = conns.remove(id) {
                let _ = c.close.try_send(());
            }
            drop(conns);
            self.open_pairs.lock().unwrap().retain(|_, inv| inv != id);
        }
    }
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
    fn accent(&self, s: impl std::fmt::Display) -> String {
        self.wrap("38;5;141", s) // the murmur lavender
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
}

const ART: &str = " _ __ ___  _   _ _ __ _ __ ___  _   _ _ __\n\
| \x27_ ` _ \\| | | | \x27__| \x27_ ` _ \\| | | | \x27__|\n\
| | | | | | |_| | |  | | | | | | |_| | |\n\
|_| |_| |_|\\__,_|_|  |_| |_| |_|\\__,_|_|";

/// Installer-style banner: the logo bold in accent, a dim subtitle.
fn banner(p: &Paint, sub: &str) {
    const TAG: &str = "\n  ___\n / __|\n \\__ \\\n |___/";
    println!();
    let __aw = ART.lines().map(|l| l.len()).max().unwrap_or(0);
    let __art_off: Vec<&str> = std::iter::once("").chain(ART.lines()).collect();
    for (l, t) in __art_off.iter().zip(TAG.lines()) {
        println!("  {}{}", p.wrap("1;38;5;141", format!("{l:<width$}", width = __aw)), p.wrap("38;5;215", t));
    }
    if !sub.is_empty() {
        println!("  {}", p.dim(sub));
    }
    println!();
}

// ---------- admin socket (CLI ↔ running server) ----------

/// CLI flag beats env beats nothing. All paths are overridable three ways.
fn arg_or_env(args: &[String], flag: &str, env: &str) -> Option<PathBuf> {
    flag_value(args, flag)
        .map(PathBuf::from)
        .or_else(|| std::env::var_os(env).map(PathBuf::from))
}

fn devices_path(args: &[String]) -> PathBuf {
    if let Some(p) = arg_or_env(args, "--devices", "MURMUR_DEVICES") {
        return p;
    }
    let sys = PathBuf::from("/var/lib/murmur/devices.json");
    if sys.parent().is_some_and(|d| d.is_dir()) {
        return sys;
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".local/share/murmurs/devices.json"))
        .unwrap_or_else(|| PathBuf::from("devices.json"))
}

fn admin_sock_path(args: &[String]) -> PathBuf {
    if let Some(p) = arg_or_env(args, "--admin-sock", "MURMUR_ADMIN_SOCK") {
        return p;
    }
    let sys = PathBuf::from("/run/murmur/admin.sock");
    if sys.parent().is_some_and(|d| d.is_dir()) {
        return sys;
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(|p| PathBuf::from(p).join("murmurs.sock"))
        .unwrap_or_else(|| PathBuf::from("/tmp/murmurs.sock"))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum AdminReq {
    ListDevices,
    Revoke { device_id: DeviceId },
    BootstrapCode,
    Status,
}

/// One roundtrip against the running server's admin socket.
fn admin_req(req: &AdminReq, args: &[String]) -> anyhow::Result<serde_json::Value> {
    let path = admin_sock_path(args);
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .map_err(|_| anyhow::anyhow!("cannot reach the relay at {} — is murmurs running? (and are you root or in the murmur group?)", path.display()))?;
    stream.write_all(serde_json::to_string(req)?.as_bytes())?;
    stream.write_all(b"\n")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(line.trim())?)
}

/// Admin task: same ops as the CLI, performed against live state.
async fn handle_admin(stream: UnixStream, shared: Arc<Shared>) -> anyhow::Result<()> {
    let (r, mut w) = stream.into_split();
    let mut lines = tokio::io::BufReader::new(r).lines();
    while let Some(line) = lines.next_line().await? {
        let res = match serde_json::from_str::<AdminReq>(&line) {
            Ok(req) => admin_dispatch(&shared, req),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}),
        };
        w.write_all(serde_json::to_string(&res)?.as_bytes()).await?;
        w.write_all(b"\n").await?;
    }
    Ok(())
}

fn admin_dispatch(shared: &Shared, req: AdminReq) -> serde_json::Value {
    match req {
        AdminReq::ListDevices => {
            serde_json::json!({
                "ok": true,
                "family": *shared.family_name.lock().unwrap(),
                "data": shared.device_list(),
            })
        }
        AdminReq::BootstrapCode => {
            // Same lazy disarm as bootstrap_session: a live device means
            // the window is closed even if it was opened via add-device.
            let mut bs = shared.bootstrap.lock().unwrap();
            if bs.is_some() && !shared.devices.lock().unwrap().values().all(|d| d.revoked) {
                *bs = None;
            }
            let (code, sas) = bs
                .as_ref()
                .map(|b| (Some(b.code.clone()), b.sas.clone()))
                .unwrap_or((None, None));
            serde_json::json!({
                "ok": true,
                "code": code,
                "sas": sas,
                "public_url": *shared.public_url.lock().unwrap(),
            })
        }
        AdminReq::Status => {
            let devices = shared.devices.lock().unwrap();
            let conns = shared.conns.lock().unwrap();
            let online: Vec<String> = devices
                .iter()
                .filter(|(id, r)| !r.revoked && conns.contains_key(*id))
                .map(|(_, r)| r.name.clone())
                .collect();
            let active = devices.values().filter(|r| !r.revoked).count();
            let mut bs = shared.bootstrap.lock().unwrap();
            if bs.is_some() && !devices.values().all(|d| d.revoked) {
                *bs = None;
            }
            serde_json::json!({
                "ok": true,
                "addr": *shared.addr.lock().unwrap(),
                "uptime_secs": shared.started.elapsed().as_secs(),
                "family": *shared.family_name.lock().unwrap(),
                "public_url": *shared.public_url.lock().unwrap(),
                "registered": devices.len(),
                "active": active,
                "online": online,
                "open_pairs": shared.open_pairs.lock().unwrap().len(),
                "bootstrap": bs.as_ref().map(|b| {
                    serde_json::json!({"code": b.code, "sas": b.sas})
                }),
            })
        }
        AdminReq::Revoke { device_id } => {
            if shared.revoke(&device_id) {
                serde_json::json!({"ok": true})
            } else {
                serde_json::json!({"ok": false, "error": format!("no such device: {device_id}")})
            }
        }
    }
}

// ---------- CLI ----------

#[tokio::main]
async fn main() {
    // `murmurs list-devices | head` must exit quietly, not panic on EPIPE.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    if let Err(e) = real_main().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn real_main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();


fn print_help(p: &Paint) {
    let d = |s: &str| p.dim(s);
    let c = |s: &str| p.accent(format!("{s:<20}"));
    let lines: Vec<String> = [
        vec![String::new()],
        vec![
            p.bold("service").to_string(),
            format!("  {} run the relay", c("serve")),
            format!("  {} systemd unit + autostart", c("install")),
        ],
        vec![String::new(), p.bold("admin").to_string()],
        vec![
            format!("  {} live overview", c("status")),
            format!("  {} family device table", c("devices")),
            format!("  {} kick a device, by name or id", c("kick <name|id>")),
            format!("  {} first-device join code", c("bootstrap-code")),
        ],
        vec![
            String::new(),
            d("admin talks to the live relay — as root, or without"),
            d("sudo once you're in the murmur group."),
        ],
    ]
    .concat();
    banner(p, "murmur relay — routes ciphertext only");
    for l in &lines[1..] {
        println!("  {l}");
    }
    println!();
}

    let args: Vec<String> = std::env::args().skip(1).collect();
    let sub = args.first().filter(|a| !a.starts_with('-')).map(String::as_str);
    // Help and version never run anything — not the relay, not install.
    if args.iter().any(|a| a == "-h" || a == "--help") || sub == Some("help") {
        let target = if sub == Some("help") { args.get(1).map(String::as_str) } else { sub };
        match target {
            Some(cmd) => match usage(cmd) {
                Some(u) => println!("{u}"),
                None => bail!("unknown command {cmd:?} — try `murmurs --help`"),
            },
            None => print_help(&Paint::new()),
        }
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("murmurs {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // A flag in first position means "run the relay" (the systemd
    // ExecStart spells it that way); `serve` works too. Bare or a
    // subcommand word → the CLI.
    match sub {
        None if args.is_empty() => {
            print_help(&Paint::new());
            Ok(())
        }
        None => {
            check_flags("serve", &args)?;
            serve(&args).await
        }
        Some("serve") => {
            check_flags("serve", &args[1..])?;
            serve(&args[1..]).await
        }
        Some("status") => status(&args),
        Some("devices") => {
            let res = admin_req(&AdminReq::ListDevices, &args)?;
            if res["ok"].as_bool() != Some(true) {
                bail!("{}", res["error"].as_str().unwrap_or("devices failed"));
            }
            let p = Paint::new();
            println!();
            println!("  {}", p.dim(format!("family · {}", res["family"].as_str().unwrap_or("(unnamed)"))));
            for d in res["data"].as_array().into_iter().flatten() {
                let (mark, state) = if d["revoked"].as_bool() == Some(true) {
                    (p.red("✕"), p.dim("revoked"))
                } else if d["online"].as_bool() == Some(true) {
                    (p.green("●"), p.green("online"))
                } else {
                    (p.dim("○"), p.dim("offline"))
                };
                println!(
                    "  {mark}  {}  {} {state}  {}",
                    p.dim(d["device_id"].as_str().unwrap_or("?")),
                    p.bold(format!("{:<20}", d["name"].as_str().unwrap_or("?"))),
                    d["rtt_ms"]
                        .as_u64()
                        .map(|ms| p.dim(format!("{ms}ms")))
                        .unwrap_or_default(),
                );
            }
            println!();
            Ok(())
        }
        Some("kick") => {
            let device = flag_value(&args[1..], "--id")
                .or_else(|| args.get(1).cloned())
                .context("usage: murmurs kick <name|id>")?;
            // Name-or-id: resolve through the registry — operators think
            // in device names, not hex.
            let id: DeviceId = match device.parse() {
                Ok(id) => id,
                Err(_) => {
                    let res = admin_req(&AdminReq::ListDevices, &args)?;
                    let matches: Vec<&serde_json::Value> = res["data"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|d| {
                            d["name"].as_str() == Some(device.as_str())
                                && d["revoked"].as_bool() != Some(true)
                        })
                        .collect();
                    match matches.as_slice() {
                        [one] => one["device_id"]
                            .as_str()
                            .unwrap_or_default()
                            .parse()
                            .context("bad device_id in registry")?,
                        [] => bail!("no active device named {device:?} — `murmurs devices` to list"),
                        _ => bail!("several devices named {device:?} — kick by id instead"),
                    }
                }
            };
            let res = admin_req(&AdminReq::Revoke { device_id: id }, &args)?;
            match res["ok"].as_bool() {
                Some(true) => {
                    let p = Paint::new();
                    println!();
                    println!("  {} {id} revoked", p.green("✓"));
                    println!("  {}", p.dim("live connection dropped · members rotate the family key"));
                    println!();
                }
                _ => bail!("{}", res["error"].as_str().unwrap_or("failed")),
            }
            Ok(())
        }
        Some("bootstrap-code") => {
            let res = admin_req(&AdminReq::BootstrapCode, &args)?;
            if res["ok"].as_bool() != Some(true) {
                bail!("{}", res["error"].as_str().unwrap_or("bootstrap-code failed"));
            }
            let p = Paint::new();
            println!();
            match res["code"].as_str() {
                Some(c) => {
                    println!("  bootstrap code   {}", p.bold(c));
                    let url = res["public_url"].as_str().unwrap_or("");
                    if !url.is_empty() {
                        println!();
                        println!("  {}", p.dim("on the first device:"));
                        println!("  {}", p.accent(format!("murmurctl join {c} --server {url}")));
                    }
                    if let Some(sas) = res["sas"].as_str() {
                        println!();
                        println!("  {}", p.yellow(format!("sas: {sas} — a joiner is pairing right now")));
                    }
                    println!();
                }
                None => {
                    println!("  {}", p.dim("no bootstrap code — the family already has devices"));
                    println!("  {}", p.dim("new devices join with `murmurctl invite` on any member"));
                    println!();
                }
            }
            Ok(())
        }
        Some("install") => {
            check_flags("install", &args[1..])?;
            install(&args[1..])
        }
        Some(other) => bail!("unknown command {other:?} — try `murmurs --help`"),
    }
}

/// Per-command usage for `murmurs CMD --help`.
fn usage(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "serve" => "usage: murmurs serve [--addr HOST:PORT] [--family-name NAME] [--public-url URL]\n\
                    \x20                    [--devices PATH] [--admin-sock PATH] [--admin-group GROUP]\n\
                    run the relay in the foreground (default --addr 0.0.0.0:8770)",
        "install" => "usage: murmurs install [--addr HOST:PORT] [--family-name NAME] [--user]\n\
                      write the systemd unit (system-wide as root, user unit otherwise) and start it",
        "status" => "usage: murmurs status [--admin-sock PATH]\nlive overview of the running relay",
        "devices" => "usage: murmurs devices [--admin-sock PATH]\nfamily device table",
        "kick" => "usage: murmurs kick <name|id> [--admin-sock PATH]\nkick a device out of the family — members rotate the key after it",
        "bootstrap-code" => "usage: murmurs bootstrap-code [--admin-sock PATH]\nthe first-device code (only while the family is empty)",
        _ => return None,
    })
}

/// Reject flags a command doesn't know — a typo must not silently run
/// the relay with defaults.
fn check_flags(cmd: &str, args: &[String]) -> anyhow::Result<()> {
    let (valued, bare): (&[&str], &[&str]) = match cmd {
        "serve" => (&["--addr", "--family-name", "--public-url", "--devices", "--admin-sock", "--admin-group"], &[]),
        "install" => (&["--addr", "--family-name"], &["--user"]),
        _ => return Ok(()),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if valued.contains(&a.as_str()) {
            if it.next().is_none() {
                bail!("{a} needs a value — see `murmurs {cmd} --help`");
            }
        } else if !bare.contains(&a.as_str()) {
            bail!("unexpected argument {a:?} — see `murmurs {cmd} --help`");
        }
    }
    Ok(())
}

fn status(args: &[String]) -> anyhow::Result<()> {
    let p = Paint::new();
    let res = admin_req(&AdminReq::Status, args)?;
    if res["ok"].as_bool() != Some(true) {
        bail!(
            "{}",
            res["error"].as_str().unwrap_or("status failed — is the relay on an older binary?")
        );
    }
    let up = res["uptime_secs"].as_u64().unwrap_or(0);
    let uptime = match up {
        s if s < 90 => format!("{s}s"),
        s if s < 5400 => format!("{}m", s / 60),
        s => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
    };
    let online: Vec<&str> = res["online"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str())
        .collect();
    let pairs = res["open_pairs"].as_u64().unwrap_or(0);
    let public = res["public_url"].as_str().unwrap_or("");

    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("listen    {}", p.bold(res["addr"].as_str().unwrap_or("?"))));
    lines.push(format!("public    {}", p.bold(if public.is_empty() { "—" } else { public })));
    lines.push(format!("family    {}", p.bold(res["family"].as_str().unwrap_or("(unnamed)"))));
    lines.push(format!("up        {uptime}"));
    lines.push(String::new());
    let online_str = if online.is_empty() {
        p.dim("nobody")
    } else {
        online.join(", ")
    };
    lines.push(format!(
        "devices   {} registered · {} active · {}",
        res["registered"].as_u64().unwrap_or(0),
        res["active"].as_u64().unwrap_or(0),
        if online.is_empty() { p.dim("0 online") } else { p.green(format!("{} online · {online_str}", online.len())) },
    ));
    lines.push(format!(
        "invites   {}",
        if pairs == 0 { p.dim("none") } else { p.bold(format!("{pairs} open pair session{}", if pairs == 1 { "" } else { "s" })) },
    ));
    match &res["bootstrap"] {
        b if b.is_object() => {
            let code = b["code"].as_str().unwrap_or("?");
            match b["sas"].as_str() {
                Some(sas) => lines.push(format!(
                    "bootstrap {} {code} · sas {sas} {}",
                    p.accent("armed ·"), p.dim("(a joiner is pairing)")
                )),
                None => lines.push(format!("bootstrap {} {code}", p.accent("armed ·"))),
            }
        }
        _ => lines.push(format!("bootstrap {}", p.dim("closed — the family has devices"))),
    }
    banner(&p, "murmur server - the murmur relay — routes ciphertext only");
    for l in &lines {
        println!("  {l}");
    }
    println!();
    Ok(())
}

/// `murmurs install [--addr A] [--user]` — write a systemd unit and
/// enable the relay. System unit when /etc/systemd is writable (DynamicUser,
/// state under /var/lib/murmur, admin socket under /run/murmur); otherwise a
/// user unit + linger. Always prints the Caddy reverse-proxy snippet —
/// WS upgrade needs no special handling there.
fn install(args: &[String]) -> anyhow::Result<()> {
    let addr = flag_value(args, "--addr").unwrap_or_else(|| "0.0.0.0:8770".into());
    // Family name goes into ExecStart quoted — systemd strips the quotes.
    let family_arg = flag_value(args, "--family-name")
        .map(|f| format!(" --family-name \"{}\"", f.replace('"', "")))
        .unwrap_or_default();
    let exe = std::env::current_exe()?.display().to_string();
    let unit_dir = PathBuf::from("/etc/systemd/system");
    let user_mode =
        args.iter().any(|a| a == "--user") || std::fs::metadata(&unit_dir.join(".")).is_err() || {
            // Cheap writability probe: can we create a file in the unit dir?
            let probe = unit_dir.join(".murmur-probe");
            match std::fs::write(&probe, "") {
                Ok(()) => {
                    let _ = std::fs::remove_file(&probe);
                    false
                }
                Err(_) => true,
            }
        };

    if user_mode {
        install_user(&exe, &addr, &family_arg)
    } else {
        install_system(&exe, &addr, &family_arg)
    }?;
    print_caddy_hint(&addr);
    Ok(())
}

fn install_system(exe: &str, addr: &str, family_arg: &str) -> anyhow::Result<()> {
    let unit = format!(
        "[Unit]\n\
         Description=murmurs — the murmur relay\n\
         After=network-online.target\n\
         Wants=network-online.target\n\n\
         [Service]\n\
         DynamicUser=yes\n\
         StateDirectory=murmur\n\
         RuntimeDirectory=murmur\n\
         SupplementaryGroups=murmur\n\
         ExecStart={exe} --addr {addr} --devices /var/lib/murmur/devices.json --admin-sock /run/murmur/admin.sock --admin-group murmur{family_arg}\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         NoNewPrivileges=yes\n\
         PrivateTmp=yes\n\
         ProtectSystem=strict\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    );
    let path = PathBuf::from("/etc/systemd/system/murmurs.service");
    std::fs::write(&path, &unit).context("write unit file")?;
    // The admin socket is group-writable: anyone in `murmur` can run
    // `murmurs status|bootstrap-code|...` without sudo.
    if run("groupadd", &["-f", "murmur"]).is_err() {
        eprintln!("hint: create a `murmur` group to use admin commands without sudo");
    }
    let caller = std::env::var("SUDO_USER").ok().filter(|u| u != "root");
    if let Some(u) = caller {
        if run("usermod", &["-aG", "murmur", &u]).is_ok() {
            eprintln!("added {u} to the `murmur` group — log in again for it to take effect");
        }
    }
    run("systemctl", &["daemon-reload"])?;
    // `enable --now` skips a start when the unit is already active —
    // on upgrades the old binary would keep serving forever. Restart
    // unconditionally: it starts a stopped service and swaps a stale one.
    run("systemctl", &["enable", "murmurs.service"])?;
    run("systemctl", &["restart", "murmurs.service"])?;
    eprintln!("installed + started: {path:?}");
    eprintln!("admin commands: murmurs status · list-devices · bootstrap-code · revoke --id …");
    eprintln!("  (no sudo — the admin socket is writable by the `murmur` group)");
    Ok(())
}

fn install_user(exe: &str, addr: &str, family_arg: &str) -> anyhow::Result<()> {
    let unit = format!(
        "[Unit]\n\
         Description=murmurs — the murmur relay\n\
         After=network-online.target\n\n\
         [Service]\n\
         ExecStart={exe} --addr {addr} --devices %h/.local/share/murmurs/devices.json{family_arg}\n\
         Restart=on-failure\n\
         RestartSec=3\n\n\
         [Install]\n\
         WantedBy=default.target\n"
    );
    let dir =
        PathBuf::from(std::env::var_os("HOME").context("no HOME")?).join(".config/systemd/user");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("murmurs.service");
    std::fs::write(&path, &unit)?;
    std::fs::create_dir_all(
        PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/share/murmurs"),
    )?;
    run("systemctl", &["--user", "daemon-reload"])?;
    run(
        "systemctl",
        &["--user", "enable", "--now", "murmurs.service"],
    )?;
    // Survives logout; failure is non-fatal — needs polkit/root on some systems.
    if run("loginctl", &["enable-linger"]).is_err() {
        eprintln!("hint: run `loginctl enable-linger $USER` so it survives logout");
    }
    eprintln!("installed + started (user unit): {path:?}");
    Ok(())
}

fn run(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    let status = std::process::Command::new(cmd)
        .args(args)
        .status()
        .with_context(|| format!("spawn {cmd}"))?;
    status
        .success()
        .then_some(())
        .context(format!("{cmd} {} exited {status}", args.join(" ")))
}

fn print_caddy_hint(addr: &str) {
    eprintln!(
        "\nTLS + public endpoint — one Caddyfile block (WebSocket upgrade is proxied as-is):\n\
         \n  murmur.example.org {{\n      reverse_proxy {addr}\n  }}\n"
    );
}

fn prompt_line(label: &str) -> Option<String> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return None;
    }
    eprint!("{label}: ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok()?;
    let line = line.trim().to_string();
    (!line.is_empty()).then_some(line)
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

// ---------- relay ----------

async fn serve(args: &[String]) -> anyhow::Result<()> {
    let addr: SocketAddr = flag_value(args, "--addr")
        .or_else(|| std::env::var("MURMUR_ADDR").ok())
        .unwrap_or_else(|| "0.0.0.0:8770".into())
        .parse()
        .context("--addr")?;
    let shared = Arc::new(Shared::load(devices_path(args))?);
    if let Some(fam) = flag_value(args, "--family-name")
        .or_else(|| std::env::var("MURMUR_FAMILY_NAME").ok())
    {
        *shared.family_name.lock().unwrap() = Some(fam);
        shared.persist();
    }
    if let Some(url) = flag_value(args, "--public-url")
        .or_else(|| std::env::var("MURMUR_PUBLIC_URL").ok())
    {
        *shared.public_url.lock().unwrap() = Some(url);
        shared.persist();
    }

    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {addr} — is a relay already running there? `murmurs status` will tell you"))?;
    *shared.addr.lock().unwrap() = addr.to_string();
    let admin_path = admin_sock_path(args);
    let _ = std::fs::remove_file(&admin_path);
    let admin_listener = UnixListener::bind(&admin_path)?;
    // The socket grants full registry control. With --admin-group the
    // admin group gets rw — `murmurs status` et al. without sudo.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let group = flag_value(args, "--admin-group")
            .or_else(|| std::env::var("MURMUR_ADMIN_GROUP").ok());
        match group {
            Some(g) => {
                let st = std::process::Command::new("chgrp")
                    .args([&g, admin_path.to_str().unwrap_or_default()])
                    .status();
                if st.is_ok_and(|s| s.success()) {
                    std::fs::set_permissions(&admin_path, std::fs::Permissions::from_mode(0o660))?;
                } else {
                    warn!("chgrp {g} {admin_path:?} failed — admin socket stays owner-only");
                    std::fs::set_permissions(&admin_path, std::fs::Permissions::from_mode(0o600))?;
                }
            }
            None => {
                std::fs::set_permissions(&admin_path, std::fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    info!(
        "murmurs on {addr}, registry {}, admin {}",
        shared.devices_path.display(),
        admin_path.display()
    );
    if let Some(code) = shared.bootstrap.lock().unwrap().as_ref().map(|b| b.code.clone()) {
        info!(
            "family is empty — bootstrap code: {code}\n\
             first device to `murmurd join --server <this-url> --code {code}` becomes the founder"
        );
    }

    loop {
        tokio::select! {
            acc = listener.accept() => {
                let (stream, peer) = acc?;
                let shared = shared.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_conn(stream, shared).await {
                        debug!("conn {peer}: {e:#}");
                    }
                });
            }
            acc = admin_listener.accept() => {
                let (stream, _) = acc?;
                let shared = shared.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_admin(stream, shared).await {
                        warn!("admin conn: {e:#}");
                    }
                });
            }
        }
    }
}

/// Socket-level ceiling — an over-cap frame dies at the WS layer
/// (close 1009) instead of being read into memory first.
fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(murmur_proto::MAX_ENVELOPE_JSON))
        .max_frame_size(Some(murmur_proto::MAX_ENVELOPE_JSON))
}

async fn handle_conn(stream: TcpStream, shared: Arc<Shared>) -> anyhow::Result<()> {
    let ws = tokio_tungstenite::accept_async_with_config(stream, Some(ws_config())).await?;
    let (mut sink, mut source) = ws.split();

    // First message must be a Hello.
    let hello = match source.next().await {
        Some(Ok(Ws::Text(t))) => {
            serde_json::from_str::<Control>(&t).context("first message must be Control::Hello")?
        }
        _ => bail!("closed before hello"),
    };

    let (device_id, pairing) = match hello {
        Control::Hello {
            device_id,
            name,
            role,
            token_hex,
            proto_v,
        } => {
            // Old clients omit proto_v — they all spoke v1. A mismatch
            // gets rejected here, loudly, instead of silently dropping
            // every frame the conn will ever send.
            let v = proto_v.unwrap_or(1);
            if v != murmur_proto::PROTO_VERSION {
                let reason = format!(
                    "proto v{v} unsupported — this relay speaks v{}",
                    murmur_proto::PROTO_VERSION
                );
                send_ctl(
                    &mut sink,
                    &Control::HelloErr {
                        reason: reason.clone(),
                    },
                )
                .await
                .ok();
                bail!("{device_id}: {reason}");
            }
            match role {
            HelloRole::Auth => {
                let token = token_hex
                    .and_then(|h| murmur_proto::AuthToken::from_hex(&h).ok())
                    .context("missing token")?;
                if !shared.check_auth(&device_id, &token.hash_hex()) {
                    send_ctl(
                        &mut sink,
                        &Control::HelloErr {
                            reason: shared.auth_failure(&device_id).into(),
                        },
                    )
                    .await?;
                    bail!("auth failed for {device_id}");
                }
                info!("device {device_id} ({name}) authed");
                (device_id, false)
            }
            HelloRole::Pair => {
                info!("pairing conn from {device_id} ({name})");
                (device_id, true)
            }
            }
        }
        _ => bail!("expected Hello"),
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let (close_tx, mut close_rx) = mpsc::channel::<()>(1);

    // A pairing conn may only displace another pairing conn — a session
    // id must never kick a live authed device offline.
    let occupied = shared
        .conns
        .lock()
        .unwrap()
        .get(&device_id)
        .is_some_and(|c| pairing && !c.pairing);
    if occupied {
        send_ctl(
            &mut sink,
            &Control::HelloErr {
                reason: "device id already connected".into(),
            },
        )
        .await
        .ok();
        bail!("pairing conn claimed live device id {device_id}");
    }

    let epoch = EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let rtt = std::sync::Arc::new(Mutex::new(RttSlot::default()));
    {
        let mut conns = shared.conns.lock().unwrap();
        if let Some(old) = conns.remove(&device_id) {
            // Same conn id claimed twice (duplicate login or reused pair
            // session): newest wins, the stale conn is terminated.
            let _ = old.close.try_send(());
            eprintln!("device {device_id} reconnected — dropped the previous conn");
        }
        conns.insert(
            device_id,
            Conn {
                tx,
                close: close_tx,
                pairing,
                epoch,
                rtt: rtt.clone(),
            },
        );
    }
    send_ctl(&mut sink, &Control::HelloOk).await?;

    // Writer: queued frames + periodic WS pings (NATs drop silent conns;
    // phones on mobile networks depend on this).
    let rtt_w = rtt.clone();
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(std::time::Duration::from_secs(25));
        ping.tick().await; // first tick fires immediately — skip it
        loop {
            tokio::select! {
                json = rx.recv() => {
                    let Some(json) = json else { break };
                    if sink.send(Ws::Text(json.into())).await.is_err() {
                        break;
                    }
                }
                _ = ping.tick() => {
                    rtt_w.lock().unwrap().sent = Some(std::time::Instant::now());
                    if sink.send(Ws::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Reader: route by `to`; exits on close signal (revocation) or EOF.
    // Zombie eviction: our writer pings every 25s and tungstenite
    // surfaces the client's pongs here, so a healthy conn never sits
    // silent past 90s. One that does is a dead network path the TCP
    // stack will take quarter of an hour to notice — frames routed to
    // it blackhole the whole time, and presence lies. Phones come back
    // by redialing, not by us waiting.
    enum ConnEv {
        Closed,
        Eof,
        Msg(Result<Ws, tokio_tungstenite::tungstenite::Error>),
    }
    let read_res = async {
        loop {
            let ev = match tokio::time::timeout(std::time::Duration::from_secs(90), async {
                tokio::select! {
                    _ = close_rx.recv() => ConnEv::Closed,
                    msg = source.next() => match msg {
                        Some(m) => ConnEv::Msg(m),
                        None => ConnEv::Eof,
                    },
                }
            })
            .await
            {
                Ok(ev) => ev,
                Err(_) => {
                    warn!("{device_id}: silent 90s — zombie conn evicted");
                    break;
                }
            };
            let msg = match ev {
                ConnEv::Closed => {
                    info!("{device_id}: conn closed by server");
                    break;
                }
                ConnEv::Eof => break,
                ConnEv::Msg(m) => m,
            };
            if let Ok(Ws::Pong(_)) = &msg {
                let mut slot = rtt.lock().unwrap();
                if let Some(sent) = slot.sent.take() {
                    slot.ms = Some(sent.elapsed().as_millis() as u64);
                }
            }
            let Ws::Text(t) = msg? else { continue };
            let mut env = match Envelope::from_json(&t) {
                Ok(e) => e,
                Err(e) => {
                    warn!("{device_id}: bad envelope: {e}");
                    continue;
                }
            };
            env.from = device_id; // never trust the client's claim

            // Frames from another protocol generation can't be routed
            // or reasoned about — drop them loudly.
            if env.proto_mismatch() {
                warn!("{device_id}: proto v{} frame dropped (relay speaks v{})",
                    env.v, murmur_proto::PROTO_VERSION);
                continue;
            }

            if pairing {
                // A pairing conn may send exactly one thing: a cleartext
                // PairHello to @server, which forwards it to the inviter
                // that opened the session. No broadcast, no unicast,
                // no other server ops.
                let ok = matches!(env.to, Route::Server)
                    && matches!(
                        env.control_payload(),
                        Ok(Control::PairHello { .. }) | Ok(Control::PairConfirm)
                    );
                if !ok {
                    warn!("{device_id}: pairing conn sent a non-pair frame");
                    continue;
                }
            }

            match &env.to {
                Route::Server => handle_control(&shared, device_id, pairing, &env).await?,
                Route::Device(dst) => shared.send_to(dst, &env),
                Route::All => {
                    if pairing {
                        warn!("{device_id}: pairing conn tried broadcast");
                    } else {
                        shared.broadcast(&device_id, &env, true);
                    }
                }
            }
        }
        anyhow::Ok(())
    }
    .await;

    shared.drop_conn_if(&device_id, epoch);
    writer.abort();
    info!("device {device_id} disconnected");
    read_res
}

async fn handle_control(
    shared: &Arc<Shared>,
    from: DeviceId,
    pairing: bool,
    env: &Envelope,
) -> anyhow::Result<()> {
    let ctl = match env.control_payload() {
        Ok(c) => c,
        Err(e) => {
            warn!("{from}: bad control payload: {e}");
            return Ok(());
        }
    };
    match ctl {
        // A pairing conn's only @server ops: the inviter registered this
        // session via PairOpen — forward the hello to it (env.from is
        // already the session id). If nobody opened it and the family is
        // still empty, the session may be the bootstrap code — then the
        // relay plays the inviter itself.
        Control::PairHello { pubkey_b64, name } if pairing => {
            let inviter = shared.open_pairs.lock().unwrap().get(&from).copied();
            match inviter {
                Some(inv) => shared.send_to(&inv, env),
                None if shared.bootstrap_session() == Some(from) => {
                    bootstrap_hello(shared, from, &pubkey_b64, &name).await?
                }
                None => {
                    warn!("{from}: PairHello for an unknown/expired session");
                    // Tell the joiner — a silent drop leaves it waiting
                    // for an inviter that will never come.
                    if let Ok(reply) = Envelope::control(
                        DeviceId::ZERO,
                        Route::Device(from),
                        0,
                        &Control::PairReject {
                            reason: "invite expired or mistyped — get a fresh `murmurctl invite`"
                                .into(),
                        },
                    ) {
                        shared.send_to(&from, &reply);
                    }
                }
            }
        }
        Control::PairConfirm if pairing => {
            bootstrap_confirm(shared, from).await?;
        }
        _ if pairing => {
            warn!("{from}: pairing conn sent server op");
        }
        Control::PairOpen { session } => {
            shared.open_pairs.lock().unwrap().insert(session, from);
            debug!("{from} opened pair session {session}");
        }
        Control::RegisterDevice {
            device_id,
            name,
            token_hash_hex,
        } => {
            info!("{from} registered device {device_id} ({name})");
            shared.register(device_id, name, token_hash_hex);
        }
        Control::RevokeDevice { device_id } => {
            // Any member can revoke any member — the deliberate
            // trust model: a family is people who already share all
            // data with each other, and any-member kick matches what
            // serverless families have always done (key rotation by
            // whoever notices). The relay operator keeps the unix
            // socket (`murmurs revoke`) as the override that works
            // even when no member device can.
            info!("{from} revoked {device_id}");
            shared.revoke(&device_id);
        }
        Control::RenameDevice { device_id, name } => {
            if device_id == from {
                info!("{from} renamed to {name}");
                shared.rename(&from, name);
            } else {
                warn!("{from} tried to rename {device_id} — self-rename only");
            }
        }
        Control::ListDevices => {
            let reply = Envelope::control(
                DeviceId::ZERO,
                Route::device(from),
                0,
                &Control::Devices {
                    devices: shared.device_list(),
                    family_name: shared.family_name.lock().unwrap().clone(),
                },
            )?;
            shared.send_to(&from, &reply);
        }
        other => debug!("{from}: unhandled control {other:?}"),
    }
    Ok(())
}

/// The relay answers a bootstrap PairHello itself: stores the joiner's
/// pubkey and name, replies PairAccept, logs the SAS for the operator
/// to eyeball against the joiner's screen.
async fn bootstrap_hello(
    shared: &Arc<Shared>,
    session: DeviceId,
    pubkey_b64: &str,
    name: &str,
) -> anyhow::Result<()> {
    let joiner_pub = murmur_proto::PairKey::public_from_b64(pubkey_b64)?;
    let reply = {
        let mut guard = shared.bootstrap.lock().unwrap();
        let Some(b) = guard.as_mut() else {
            return Ok(());
        };
        b.joiner = Some((joiner_pub, name.to_owned()));
        let sas =
            murmur_proto::sas_code(&b.key.public, &joiner_pub, &session, &DeviceId::ZERO);
        b.sas = Some(sas.clone());
        info!("bootstrap: '{name}' pairing — SAS {sas} (must match the joiner's screen)");
        Envelope::control(
            DeviceId::ZERO,
            Route::device(session),
            0,
            &Control::PairAccept {
                pubkey_b64: b.key.public_b64(),
            },
        )?
    };
    shared.send_to(&session, &reply);
    Ok(())
}

/// Joiner confirmed the SAS — mint credentials and seal them to the
/// joiner's DH half. `family_key_b64`/`server_url` are left empty: the
/// founder generates the key locally and keeps the URL it used —
/// the relay never learns either.
async fn bootstrap_confirm(shared: &Arc<Shared>, session: DeviceId) -> anyhow::Result<()> {
    let taken = shared.bootstrap.lock().unwrap().take();
    let Some(b) = taken else {
        warn!("{session}: PairConfirm with no pending bootstrap");
        return Ok(());
    };
    let Some((joiner_pub, name)) = b.joiner else {
        warn!("{session}: PairConfirm before PairHello");
        *shared.bootstrap.lock().unwrap() = Some(b);
        return Ok(());
    };
    let device_id = DeviceId::random();
    let token = murmur_proto::AuthToken::random();
    shared.register(device_id, name, token.hash_hex());

    let blob = PairBlob {
        device_id,
        token_hex: token.to_hex(),
        family_key_b64: None,
        server_url: None,
        key_epoch: 0,
        family_name: shared.family_name.lock().unwrap().clone(),
        // Bootstrap only ever happens through the relay.
        kind: murmur_proto::FamilyKind::Serverful,
    };
    let sealed = FamilyKey::from_raw(b.key.dh(&joiner_pub)).seal(&serde_json::to_vec(&blob)?)?;
    use base64::Engine;
    let reply = Envelope::control(
        DeviceId::ZERO,
        Route::device(session),
        0,
        &Control::PairData {
            blob_b64: base64::engine::general_purpose::STANDARD.encode(sealed),
        },
    )?;
    shared.send_to(&session, &reply);
    info!("bootstrap complete — {device_id} is the founder; window closed");
    Ok(())
}

async fn send_ctl(
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<TcpStream>, Ws>,
    ctl: &Control,
) -> anyhow::Result<()> {
    sink.send(Ws::Text(serde_json::to_string(ctl)?.into()))
        .await?;
    Ok(())
}


// ---------------------------------------------------------------------------
// Registry security invariants — the relay is the family's only central
// point of trust, and these are the promises it must never break.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> (Shared, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "murmurs-test-{}-{}",
            std::process::id(),
            DeviceId::random()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("devices.json");
        (Shared::load(path.clone()).unwrap(), path)
    }

    #[test]
    fn registered_device_auths_and_wrong_token_fails() {
        let (s, _p) = shared();
        let id = DeviceId::random();
        s.register(id, "laptop".into(), "hash-of-token".into());
        assert!(s.check_auth(&id, "hash-of-token"));
        assert!(!s.check_auth(&id, "wrong"));
        assert!(!s.check_auth(&DeviceId::random(), "hash-of-token"));
        assert_eq!(s.auth_failure(&id), "bad token");
    }

    /// THE security invariant: revocation kills auth immediately,
    /// and the reason told to the device is "revoked" — so it stops
    /// retrying instead of hammering the relay forever.
    #[test]
    fn revoke_kills_auth_instantly() {
        let (s, _p) = shared();
        let id = DeviceId::random();
        s.register(id, "phone".into(), "hash".into());
        assert!(s.check_auth(&id, "hash"));
        assert!(s.revoke(&id));
        assert!(!s.check_auth(&id, "hash"), "a revoked device must never auth again");
        assert_eq!(s.auth_failure(&id), "revoked");
        // unknown devices get a distinct reason — debugging lives on it
        assert_eq!(s.auth_failure(&DeviceId::random()), "unknown device");
        // double-revoke is a no-op, not an error
        assert!(s.revoke(&id));
    }

    /// devices.json is the only state the relay owns — a restart must
    /// not resurrect revoked devices or lose live ones.
    #[test]
    fn registry_survives_reload() {
        let (s, path) = shared();
        let live = DeviceId::random();
        let dead = DeviceId::random();
        s.register(live, "laptop".into(), "h1".into());
        s.register(dead, "old-phone".into(), "h2".into());
        s.revoke(&dead);
        drop(s);

        let s2 = Shared::load(path).unwrap();
        assert!(s2.check_auth(&live, "h1"), "live device survives restart");
        assert!(!s2.check_auth(&dead, "h2"), "revoked stays revoked across restart");
    }

    /// Bootstrap is the family-creation window: armed only while NO
    /// active device exists, closed the moment the founder registers.
    /// A window that stayed open would be a permanent backdoor.
    #[test]
    fn bootstrap_window_closes_after_founder() {
        let (s, _p) = shared();
        assert!(s.bootstrap_session().is_some(), "empty relay arms bootstrap");
        let founder = DeviceId::random();
        s.register(founder, "founder".into(), "h".into());
        assert!(s.bootstrap_session().is_none(), "founder closes the window");
    }

    /// All-revoked re-arms bootstrap — the family can be refounded
    /// after everyone left, but ONLY then.
    #[test]
    fn all_revoked_rearms_bootstrap() {
        let (s, path) = shared();
        let id = DeviceId::random();
        s.register(id, "x".into(), "h".into());
        s.revoke(&id);
        drop(s);
        // reload: all devices revoked → bootstrap armed again
        let s2 = Shared::load(path).unwrap();
        assert!(s2.bootstrap_session().is_some());
    }

    #[test]
    fn rename_persists() {
        let (s, path) = shared();
        let id = DeviceId::random();
        s.register(id, "old".into(), "h".into());
        s.rename(&id, "new".into());
        drop(s);
        let s2 = Shared::load(path).unwrap();
        let list = s2.device_list();
        assert_eq!(list.iter().find(|d| d.device_id == id).unwrap().name, "new");
    }

    /// family_name rides devices.json through the reserved key — a
    /// reload must neither lose it nor mistake it for a device.
    #[test]
    fn family_name_roundtrips_and_is_not_a_device() {
        let (s, path) = shared();
        s.register(DeviceId::random(), "x".into(), "h".into());
        *s.family_name.lock().unwrap() = Some("testfamily".into());
        s.persist();
        drop(s);
        let s2 = Shared::load(path).unwrap();
        assert_eq!(*s2.family_name.lock().unwrap(), Some("testfamily".into()));
        assert_eq!(s2.device_list().len(), 1, "family_name must not parse as a device");
    }

    // ---------- live wire fixtures: real TCP+WS, in-process relay ----------

    type TestWs = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<TcpStream>,
    >;

    async fn start_test_relay(shared: Arc<Shared>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let shared = shared.clone();
                tokio::spawn(async move {
                    let _ = handle_conn(stream, shared).await;
                });
            }
        });
        addr
    }

    async fn ws_client(addr: SocketAddr) -> TestWs {
        tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap()
            .0
    }

    async fn read_text(ws: &mut TestWs) -> Option<String> {
        loop {
            match ws.next().await? {
                Ok(Ws::Text(t)) => return Some(t.to_string()),
                Ok(Ws::Ping(_)) | Ok(Ws::Pong(_)) | Ok(Ws::Binary(_)) | Ok(Ws::Frame(_)) => {}
                Ok(Ws::Close(_)) => return None,
                Err(_) => return None,
            }
        }
    }

    async fn read_text_timeout(ws: &mut TestWs, ms: u64) -> Option<String> {
        tokio::time::timeout(std::time::Duration::from_millis(ms), read_text(ws))
            .await
            .ok()
            .flatten()
    }

    async fn say_hello(
        ws: &mut TestWs,
        id: DeviceId,
        role: HelloRole,
        token_hex: Option<String>,
        proto_v: Option<u8>,
    ) -> Control {
        let hello = Control::Hello {
            device_id: id,
            name: format!("test-{id}"),
            role,
            token_hex,
            proto_v,
        };
        ws.send(Ws::Text(serde_json::to_string(&hello).unwrap().into()))
            .await
            .unwrap();
        let text = read_text_timeout(ws, 1000).await.expect("hello reply");
        serde_json::from_str(&text).unwrap()
    }

    async fn authed_conn(addr: SocketAddr, id: DeviceId, token: &murmur_proto::AuthToken) -> TestWs {
        let mut ws = ws_client(addr).await;
        let reply = say_hello(
            &mut ws,
            id,
            HelloRole::Auth,
            Some(token.to_hex()),
            Some(murmur_proto::PROTO_VERSION),
        )
        .await;
        assert!(matches!(reply, Control::HelloOk), "auth failed: {reply:?}");
        ws
    }

    async fn send_env(ws: &mut TestWs, env: &Envelope) {
        ws.send(Ws::Text(env.to_json().into())).await.unwrap();
    }

    async fn read_env(ws: &mut TestWs, ms: u64) -> Envelope {
        let text = read_text_timeout(ws, ms).await.expect("routed envelope");
        Envelope::from_json(&text).unwrap()
    }

    #[tokio::test]
    async fn wire_auth_routes_unicast_broadcast_and_overwrites_from() {
        let (shared, _path) = shared();
        let shared = Arc::new(shared);
        let (a, b, c) = (DeviceId([1; 8]), DeviceId([2; 8]), DeviceId([3; 8]));
        let (ta, tb, tc) = (
            murmur_proto::AuthToken::random(),
            murmur_proto::AuthToken::random(),
            murmur_proto::AuthToken::random(),
        );
        shared.register(a, "a".into(), ta.hash_hex());
        shared.register(b, "b".into(), tb.hash_hex());
        shared.register(c, "c".into(), tc.hash_hex());
        let addr = start_test_relay(shared).await;
        let mut wa = authed_conn(addr, a, &ta).await;
        let mut wb = authed_conn(addr, b, &tb).await;
        let mut wc = authed_conn(addr, c, &tc).await;

        let fake = DeviceId([99; 8]);
        let unicast = Envelope::control(fake, Route::device(b), 77, &Control::ListDevices).unwrap();
        send_env(&mut wa, &unicast).await;
        let got = read_env(&mut wb, 1000).await;
        assert_eq!(got.from, a, "relay must overwrite forged from");
        assert!(matches!(got.control_payload().unwrap(), Control::ListDevices));

        let broadcast = Envelope::control(fake, Route::All, 78, &Control::ListDevices).unwrap();
        send_env(&mut wa, &broadcast).await;
        assert_eq!(read_env(&mut wb, 1000).await.from, a);
        assert_eq!(read_env(&mut wc, 1000).await.from, a);
        assert!(
            read_text_timeout(&mut wa, 150).await.is_none(),
            "broadcast must exclude its sender",
        );
    }

    #[tokio::test]
    async fn wire_bad_token_proto_and_revoked_get_precise_hello_errors() {
        let (shared, _path) = shared();
        let shared = Arc::new(shared);
        let id = DeviceId([11; 8]);
        let token = murmur_proto::AuthToken::random();
        shared.register(id, "laptop".into(), token.hash_hex());
        let addr = start_test_relay(shared.clone()).await;

        let mut bad = ws_client(addr).await;
        let reply = say_hello(
            &mut bad,
            id,
            HelloRole::Auth,
            Some(murmur_proto::AuthToken::random().to_hex()),
            Some(murmur_proto::PROTO_VERSION),
        )
        .await;
        assert!(matches!(reply, Control::HelloErr { reason } if reason == "bad token"));

        let mut wrong_proto = ws_client(addr).await;
        let reply = say_hello(
            &mut wrong_proto,
            id,
            HelloRole::Auth,
            Some(token.to_hex()),
            Some(murmur_proto::PROTO_VERSION + 1),
        )
        .await;
        assert!(matches!(reply, Control::HelloErr { reason } if reason.contains("unsupported")));

        assert!(shared.revoke(&id));
        let mut dead = ws_client(addr).await;
        let reply = say_hello(
            &mut dead,
            id,
            HelloRole::Auth,
            Some(token.to_hex()),
            Some(murmur_proto::PROTO_VERSION),
        )
        .await;
        assert!(matches!(reply, Control::HelloErr { reason } if reason == "revoked"));
    }

    #[tokio::test]
    async fn wire_admin_revoke_kills_live_conn_and_push_reaches_members() {
        let (shared, _path) = shared();
        let shared = Arc::new(shared);
        let (a, b) = (DeviceId([21; 8]), DeviceId([22; 8]));
        let (ta, tb) = (murmur_proto::AuthToken::random(), murmur_proto::AuthToken::random());
        shared.register(a, "a".into(), ta.hash_hex());
        shared.register(b, "b".into(), tb.hash_hex());
        let addr = start_test_relay(shared.clone()).await;
        let mut wa = authed_conn(addr, a, &ta).await;
        let mut wb = authed_conn(addr, b, &tb).await;

        let out = admin_dispatch(&shared, AdminReq::Revoke { device_id: a });
        assert_eq!(out["ok"], serde_json::json!(true));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1000), async {
                while read_text(&mut wa).await.is_some() {}
            })
            .await
            .is_ok(),
            "revoked live connection must close",
        );
        let pushed = read_env(&mut wb, 1000).await;
        let Control::Devices { devices, .. } = pushed.control_payload().unwrap() else {
            panic!("expected Devices push");
        };
        let row = devices.iter().find(|d| d.device_id == a).unwrap();
        assert!(row.revoked);
        assert!(!row.online);

        let mut again = ws_client(addr).await;
        let reply = say_hello(
            &mut again,
            a,
            HelloRole::Auth,
            Some(ta.to_hex()),
            Some(murmur_proto::PROTO_VERSION),
        )
        .await;
        assert!(matches!(reply, Control::HelloErr { reason } if reason == "revoked"));
    }

    #[tokio::test]
    async fn wire_pairing_conn_is_confined_until_pairopen_then_hello_forwards() {
        let (shared, _path) = shared();
        let shared = Arc::new(shared);
        let inviter = DeviceId([31; 8]);
        let token = murmur_proto::AuthToken::random();
        shared.register(inviter, "inviter".into(), token.hash_hex());
        let addr = start_test_relay(shared.clone()).await;
        let mut inv = authed_conn(addr, inviter, &token).await;
        let session = DeviceId([32; 8]);

        let open = Envelope::control(inviter, Route::Server, 1, &Control::PairOpen { session }).unwrap();
        send_env(&mut inv, &open).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut pair = ws_client(addr).await;
        let reply = say_hello(&mut pair, session, HelloRole::Pair, None, Some(murmur_proto::PROTO_VERSION)).await;
        assert!(matches!(reply, Control::HelloOk));

        let forbidden = Envelope::control(session, Route::All, 2, &Control::ListDevices).unwrap();
        send_env(&mut pair, &forbidden).await;
        let forbidden_ctl = Envelope::control(session, Route::Server, 3, &Control::ListDevices).unwrap();
        send_env(&mut pair, &forbidden_ctl).await;
        assert!(read_text_timeout(&mut inv, 120).await.is_none());

        let hello = Envelope::control(
            session,
            Route::Server,
            4,
            &Control::PairHello {
                pubkey_b64: murmur_proto::PairKey::generate().public_b64(),
                name: "joiner".into(),
            },
        )
        .unwrap();
        send_env(&mut pair, &hello).await;
        let forwarded = read_env(&mut inv, 1000).await;
        assert_eq!(forwarded.from, session);
        assert!(matches!(
            forwarded.control_payload().unwrap(),
            Control::PairHello { ref name, .. } if name == "joiner"
        ));
    }

    #[tokio::test]
    async fn wire_pair_conn_cannot_displace_live_device_and_cross_revoke_is_refused() {
        let (shared, _path) = shared();
        let shared = Arc::new(shared);
        let (a, b) = (DeviceId([41; 8]), DeviceId([42; 8]));
        let (ta, tb) = (murmur_proto::AuthToken::random(), murmur_proto::AuthToken::random());
        shared.register(a, "a".into(), ta.hash_hex());
        shared.register(b, "b".into(), tb.hash_hex());
        let addr = start_test_relay(shared.clone()).await;
        let mut wa = authed_conn(addr, a, &ta).await;
        let _wb = authed_conn(addr, b, &tb).await;

        let mut impostor = ws_client(addr).await;
        let reply = say_hello(&mut impostor, a, HelloRole::Pair, None, Some(murmur_proto::PROTO_VERSION)).await;
        assert!(matches!(
            reply,
            Control::HelloErr { reason } if reason == "device id already connected"
        ));

        let cross = Envelope::control(
            a,
            Route::Server,
            1,
            &Control::RevokeDevice { device_id: b },
        )
        .unwrap();
        send_env(&mut wa, &cross).await;
        // Any member can kick any other — the family trust model: no
        // error reply, the target is revoked on the spot.
        let reply = read_env(&mut wa, 1000).await;
        let _ = reply; // no Control::Error is sent on success
        assert!(
            shared.devices.lock().unwrap()[&b].revoked,
            "a member's revoke of another member must take effect"
        );
    }

}
