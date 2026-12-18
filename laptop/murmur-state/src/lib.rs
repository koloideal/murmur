//! Shared laptop-side state: where murmur's files live, how to wipe
//! them, how provisioning writes them, and the pair joiner — one
//! implementation shared by `murmurd` and `murmurctl`, so the two can
//! never drift.

pub mod config;
pub mod consts;
pub mod found;
pub mod install;
pub mod join;

use std::path::PathBuf;

/// ~/.config/murmur — config.toml lives here.
pub fn config_dir() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("murmur")
}

/// ~/.local/share/murmur — secrets.toml, roster.json, lan_addrs.json.
pub fn data_dir() -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share").join("murmur")
}

fn xdg_dir(env: &str, default: &str) -> PathBuf {
    std::env::var_os(env)
        .map(PathBuf::from)
        .unwrap_or_else(|| home().unwrap_or_else(|| PathBuf::from(".")).join(default))
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Every file that ties this laptop to a family. `murmurd`'s unit has
/// `ConditionPathExists=config.toml` — wiping it here keeps the unit
/// from ever starting unpaired, which is exactly the state a fresh
/// install ships in.
pub fn family_files() -> Vec<PathBuf> {
    vec![
        config_dir().join("config.toml"),
        data_dir().join("secrets.toml"),
        data_dir().join("roster.json"),
        data_dir().join("lan_addrs.json"),
    ]
}

/// Remove the family state. Idempotent — a file that isn't there is
/// already gone. The directories stay (they may hold unrelated state
/// like the theme's files), the binaries stay, the systemd unit stays
/// (harmless without config.toml): leaving a family is not
/// uninstalling.
pub fn wipe_family_state() -> Vec<std::path::PathBuf> {
    let mut wiped = Vec::new();
    for f in family_files() {
        if std::fs::remove_file(&f).is_ok() {
            wiped.push(f);
        }
    }
    wiped
}

/// True when this laptop is not in a family — nothing to leave.
pub fn unpaired() -> bool {
    !family_files().iter().any(|f| f.exists())
}

/// This device's family id, from secrets.toml — for hints that must
/// name the device even when the daemon is down. None when unpaired.
pub fn device_id() -> Option<String> {
    let s = std::fs::read_to_string(data_dir().join("secrets.toml")).ok()?;
    s.lines()
        .find_map(|l| l.trim().strip_prefix("device_id"))
        ?.trim()
        .strip_prefix('=')
        ?.trim()
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .map(str::to_owned)
}
