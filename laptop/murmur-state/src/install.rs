//! User-unit install: after join/found provisioning, murmurd registers
//! itself with the session's systemd — `graphical-session.target` so it
//! only lives inside a Wayland session (where its adapters can work).
//! Non-fatal: provisioning must succeed even on exotic setups.

use anyhow::Context;
use std::path::PathBuf;

/// Write `~/.config/systemd/user/murmurd.service` and enable it (not
/// `--now`: the caller may be provisioning outside a graphical session).
pub fn install_user_unit() -> anyhow::Result<()> {
    let exe = murmurd_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "murmurd".into());
    let unit = format!(
        "[Unit]\n\
         Description=murmur laptop daemon\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target\n\
         # installed but unpaired → skip quietly instead of crash-looping\n\
         # on 'no config' every RestartSec\n\
         ConditionPathExists=%h/.config/murmur/config.toml\n\n\
         [Service]\n\
         ExecStart={exe} run\n\
         Restart=on-failure\n\
         RestartSec=5\n\n\
         [Install]\n\
         WantedBy=graphical-session.target\n"
    );
    // systemd looks in $XDG_CONFIG_HOME/systemd/user first — honor it.
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("no XDG_CONFIG_HOME/HOME")?
        .join("systemd/user");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("murmurd.service");
    std::fs::write(&path, &unit)?;
    let _ = run("systemctl", &["--user", "daemon-reload"]);
    run("systemctl", &["--user", "enable", "murmurd.service"])
        .context("systemctl --user enable")?;
    Ok(())
}

/// Where the daemon binary lives: next to the current exe first
/// (installers drop all binaries into one dir), then the canonical
/// ~/.local/bin, then a bare name — systemd resolves it at start time,
/// and `doctor` flags a missing one.
fn murmurd_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if let Some(dir) = exe.parent() {
        let sib = dir.join("murmurd");
        if sib.exists() {
            return Some(sib);
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let canon = home.join(".local/bin/murmurd");
    canon.exists().then_some(canon)
}

/// Best-effort daemon start right after provisioning — the difference
/// between "joined, done" and "joined, now go read about systemd".
/// Returns true when the daemon is active afterwards.
pub fn start_user_unit() -> bool {
    let ok = run("systemctl", &["--user", "start", "murmurd.service"]).is_ok();
    ok && std::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "murmurd.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    let status = std::process::Command::new(cmd)
        .args(args)
        .status()
        .with_context(|| format!("spawn {cmd}"))?;
    anyhow::ensure!(status.success(), "`{cmd} {}` failed ({status})", args.join(" "));
    Ok(())
}
