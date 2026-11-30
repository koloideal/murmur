//! Dependency check for the waybar island — one command answers
//! "why doesn't it look like the screenshot".

use anyhow::Result;
use std::process::Command;

/// PATH lookup without shelling out — `which` itself is not in every
/// base install, and its absence would mark every dependency missing.
fn have(bin: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        std::fs::metadata(dir.join(bin)).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    })
}

fn runtime_dir() -> String {
    use std::os::unix::fs::MetadataExt;
    std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| {
        let uid = std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(1000);
        format!("/run/user/{uid}")
    })
}

/// The installed D-Bus service must launch the player this install
/// wrote — a stale or foreign `Exec=` silently breaks activation.
fn dbus_service_ok(path: &std::path::Path) -> bool {
    std::fs::read_to_string(path).map(|t| t == crate::install::dbus_service_text()).unwrap_or(false)
}

fn python_module(modname: &str) -> bool {
    Command::new("python3")
        .args(["-c", &format!("import {modname}")])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn gtk4() -> bool {
    Command::new("python3")
        .args(["-c", "import gi; gi.require_version('Gtk','4.0'); from gi.repository import Gtk"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn font_installed(name: &str) -> bool {
    Command::new("fc-list")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase().contains(&name.to_lowercase()))
        .unwrap_or(false)
}

fn distro() -> String {
    if let Ok(osr) = std::fs::read_to_string("/etc/os-release") {
        for line in osr.lines() {
            if let Some(id) = line.strip_prefix("ID=") {
                return id.trim_matches('"').to_string();
            }
        }
    }
    "unknown".into()
}

/// Distro family from os-release: ID, then ID_LIKE.
fn family(distro: &str) -> &'static str {
    let like = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|o| o.lines().find_map(|l| l.strip_prefix("ID_LIKE=").map(|v| v.trim_matches('"').to_owned())))
        .unwrap_or_default();
    let ids: Vec<&str> = std::iter::once(distro).chain(like.split_whitespace()).collect();
    for id in ids {
        match id {
            "arch" | "cachyos" | "manjaro" | "endeavouros" => return "arch",
            "debian" | "ubuntu" | "pop" | "linuxmint" => return "debian",
            "fedora" | "rhel" => return "fedora",
            _ => {}
        }
    }
    "other"
}

/// Package names for one missing item, per distro family.
fn packages(family: &str, item: &str) -> Option<&'static str> {
    let key = [
        "waybar", "hyprctl", "python3", "python-gi", "python-atspi", "python-PIL", "python-cairo", "playerctl",
        "wl-copy", "grim", "fc-cache", "font: JetBrainsMono",
    ]
    .into_iter()
    .find(|k| item.starts_with(k))?;
    Some(match (key, family) {
        ("waybar", _) => "waybar",
        ("hyprctl", _) => "hyprland",
        ("python3", "arch") => "python",
        ("python3", _) => "python3",
        ("python-gi", "arch") => "python-gobject gtk4",
        ("python-gi", "debian") => "python3-gi gir1.2-gtk-4.0",
        ("python-gi", "fedora") => "python3-gobject gtk4",
        ("python-atspi", "arch") => "python-atspi",
        ("python-atspi", "debian") => "gir1.2-atspi-2.0",
        ("python-atspi", "fedora") => "at-spi2-core",
        ("python-PIL", "arch") => "python-pillow",
        ("python-PIL", "debian") => "python3-pil",
        ("python-PIL", _) => "python3-pillow",
        ("python-cairo", "arch") => "python-cairo",
        ("python-cairo", "debian") => "python3-cairo",
        ("python-cairo", _) => "python3-cairo",
        ("playerctl", _) => "playerctl",
        ("wl-copy", _) => "wl-clipboard",
        ("grim", _) => "grim",
        ("fc-cache", _) => "fontconfig",
        ("font: JetBrainsMono", "arch") => "ttf-jetbrains-mono-nerd",
        ("font: JetBrainsMono", "debian") => "fonts-jetbrains-mono",
        ("font: JetBrainsMono", "fedora") => "jetbrains-mono-fonts",
        _ => return None,
    })
}

/// Package install hint for the missing items, per distro family.
fn install_hint(distro: &str, missing: &[String]) -> Option<String> {
    let fam = family(distro);
    let mut pkgs: Vec<&str> = Vec::new();
    for m in missing {
        for p in packages(fam, m).into_iter().flat_map(|p| p.split(' ')) {
            if !pkgs.contains(&p) {
                pkgs.push(p);
            }
        }
    }
    if pkgs.is_empty() {
        return None;
    }
    let joined = pkgs.join(" ");
    Some(match fam {
        "arch" => format!("sudo pacman -S --needed {joined}"),
        "debian" => format!("sudo apt install {joined}"),
        "fedora" => format!("sudo dnf install {joined}"),
        _ => format!("install with your package manager: {joined}"),
    })
}

#[derive(Default)]
struct Missing {
    all: Vec<String>,
    required: Vec<String>,
}

fn check(missing: &mut Missing, label: impl Into<String>, ok: bool, required: bool) {
    let label = label.into();
    let mark = if ok {
        "ok  "
    } else if required {
        "MISS"
    } else {
        "warn"
    };
    println!("  [{mark}] {label}");
    if !ok {
        if required {
            missing.required.push(label.clone());
        }
        missing.all.push(label);
    }
}

fn swaync_rules_ok(config: &std::path::Path) -> (bool, bool) {
    let Ok(text) = std::fs::read_to_string(config) else {
        return (false, false);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (false, false);
    };
    let mirror = &v["notification-visibility"]["murmur-mirror"];
    let rules = mirror["state"] == "enabled"
        && mirror["desktop-entry"] == "^dev\\.murmur/"
        && mirror["override-urgency"] == "low";
    let inline = v["notification-inline-replies"] == true;
    (rules, inline)
}

pub fn doctor() -> Result<()> {
    let distro = distro();
    println!("murmurt doctor — distro: {distro}\n");

    let mut missing = Missing::default();
    check(&mut missing, "waybar", have("waybar"), true);
    check(&mut missing, "hyprctl (hyprland)", have("hyprctl"), true);
    check(&mut missing, "python3", have("python3"), true);
    check(&mut missing, "python-gi/gtk4", gtk4(), true);
    check(
        &mut missing,
        "python-atspi (hover hotkeys, geometry)",
        python_module("gi") && python_module("gi.repository.Atspi") || python_module("atspi"),
        false,
    );
    check(&mut missing, "python-PIL", python_module("PIL"), false);
    check(&mut missing, "python-cairo", python_module("cairo"), false);
    check(&mut missing, "playerctl", have("playerctl"), true);
    check(&mut missing, "wl-copy/wl-paste", have("wl-copy") && have("wl-paste"), true);
    check(&mut missing, "grim", have("grim"), false);
    check(&mut missing, "fc-cache", have("fc-cache"), true);
    check(&mut missing, "font: JetBrainsMono Nerd Font", font_installed("JetBrainsMono"), true);
    check(&mut missing, "font: Unbounded", font_installed("Unbounded"), false);
    check(&mut missing, "font: Onest", font_installed("Onest"), false);

    let bin = crate::install::home().join(".local/bin");
    for name in [
        "murmur-island.py",
        "murmur-player.py",
        "murmur-player-toggle.sh",
        "murmur-island-hover.py",
        "murmur-player-swipe.sh",
    ] {
        let f = bin.join(name);
        check(&mut missing, format!("file: {}", f.display()), f.exists(), true);
    }
    let svc = crate::install::dbus_service_path();
    check(&mut missing, format!("file: {} (current Exec=)", svc.display()), dbus_service_ok(&svc), true);

    let sock = format!("{}/murmur.sock", runtime_dir());
    check(&mut missing, "murmurd socket", std::path::Path::new(&sock).exists(), true);
    check(
        &mut missing,
        "hover daemon running",
        have("pgrep")
            && Command::new("pgrep")
                .args(["-f", "murmur-island-hover"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false),
        false,
    );

    // Notification popups are half the visual product. A green island
    // beside a swaync that never got the murmur rules is exactly the
    // failure doctor exists to catch.
    check(&mut missing, "swaync binary", have("swaync"), false);
    let (swaync_config, swaync_style) = crate::install::swaync_target_paths();
    let style_text = std::fs::read_to_string(&swaync_style).unwrap_or_default();
    let style_ok =
        style_text.contains(".notification.low") && style_text.contains("Unbounded") && style_text.contains("Onest");
    check(&mut missing, format!("swaync popup stylesheet ({})", swaync_style.display()), style_ok, true);
    let tag_ok = swaync_style.parent().map(|d| d.join("murmur-tag.png").exists()).unwrap_or(false);
    check(&mut missing, "swaync murmur tag image", tag_ok, true);
    let (rules_ok, inline_ok) = swaync_rules_ok(&swaync_config);
    check(&mut missing, format!("swaync murmur visibility rules ({})", swaync_config.display()), rules_ok, true);
    check(&mut missing, "swaync inline replies", inline_ok, false);

    println!();
    if missing.all.is_empty() {
        println!("everything essential is present.");
    } else {
        let package_missing: Vec<String> = missing
            .all
            .iter()
            .filter(|m| {
                !m.starts_with("file:")
                    && !m.starts_with("murmurd")
                    && !m.starts_with("hover")
                    && !m.starts_with("font: Unbounded")
                    && !m.starts_with("font: Onest")
                    && !m.starts_with("swaync")
            })
            .cloned()
            .collect();
        if !package_missing.is_empty() {
            if let Some(hint) = install_hint(&distro, &package_missing) {
                println!("missing packages, try:\n  {hint}");
            }
        }
        if missing.all.iter().any(|m| m.starts_with("file:") || m.starts_with("swaync")) {
            println!("island/popup files or rules missing — repair with:\n  murmurt install");
        }
        if missing.all.iter().any(|m| m.starts_with("font: Unbounded") || m.starts_with("font: Onest")) {
            println!("island fonts missing — they are embedded, reinstall:\n  murmurt install");
        }
        if missing.all.iter().any(|m| m.starts_with("font: JetBrainsMono")) {
            println!(
                "JetBrainsMono Nerd Font missing — install it with your package manager (e.g. ttf-jetbrains-mono-nerd)"
            );
        }
        if missing.all.iter().any(|m| m.starts_with("murmurd")) {
            println!("murmurd not running — start it:\n  systemctl --user start murmurd   # or: murmurd run");
        }
        if missing.all.iter().any(|m| m.starts_with("hover")) {
            println!(
                "hover daemon not running — it autostarts via hyprland exec-once; re-login or run murmur-island-hover.py manually"
            );
        }
    }
    if !missing.required.is_empty() {
        println!("{} required problem(s) found", missing.required.len());
        std::process::exit(1);
    }
    Ok(())
}
