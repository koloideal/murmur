//! Self-contained installer: every asset is embedded in this binary,
//! so `murmurt install` is all a fresh machine needs. Config merges
//! are marker-delimited blocks — idempotent, replaceable, removable.

use anyhow::{Context, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const BIN_SCRIPTS: &[(&str, &[u8])] = &[
    ("murmur-island.py", include_bytes!("../assets/murmur-island.py")),
    ("murmur-player.py", include_bytes!("../assets/murmur-player.py")),
    ("murmur-player-toggle.sh", include_bytes!("../assets/murmur-player-toggle.sh")),
    ("murmur-island-hover.py", include_bytes!("../assets/murmur-island-hover.py")),
    ("murmur-player-swipe.sh", include_bytes!("../assets/murmur-player-swipe.sh")),
];
const DBUS_SERVICE: &[u8] = include_bytes!("../assets/murmur.player.service");
const WAYBAR_MODULES: &str = include_str!("../assets/waybar.modules.jsonc");
const WAYBAR_STYLE: &str = include_str!("../assets/waybar.style.css");
const HYPR_LUA: &str = include_str!("../assets/hyprland.lua");
const HYPR_CONF: &str = include_str!("../assets/hyprland.conf");
const SWAYNC_STYLE: &str = include_str!("../assets/swaync/style.css");
const SWAYNC_TAG: &[u8] = include_bytes!("../assets/swaync/murmur-tag.png");
const SWAYNC_CONFIG: &str = include_str!("../assets/swaync/config.reference.json");
const FONTS: &[(&str, &[u8])] = &[
    ("Unbounded.ttf", include_bytes!("../assets/fonts/Unbounded.ttf")),
    ("Onest.ttf", include_bytes!("../assets/fonts/Onest.ttf")),
    ("OFL-Unbounded.txt", include_bytes!("../assets/fonts/OFL-Unbounded.txt")),
    ("OFL-Onest.txt", include_bytes!("../assets/fonts/OFL-Onest.txt")),
];

/// Marker lines as they appear in each comment syntax.
fn markers(syntax: &str) -> (String, String) {
    match syntax {
        "css" => (
            "/* >>> murmur island */".into(),
            "/* <<< murmur island */".into(),
        ),
        "//" => ("// >>> murmur island".into(), "// <<< murmur island".into()),
        "--" => ("-- >>> murmur island".into(), "-- <<< murmur island".into()),
        _ => ("# >>> murmur island".into(), "# <<< murmur island".into()),
    }
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME unset"))
}

fn write_file(path: &Path, data: &[u8], exec: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Rewriting identical bytes would only bump mtime — and font mtimes
    // are a signal for "the running waybar predates this font", which
    // decides between SIGUSR2 and a full waybar restart.
    if fs::read(path).ok().as_deref() == Some(data) {
        if exec {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        println!("  unchanged {}", path.display());
        return Ok(());
    }
    fs::write(path, data).with_context(|| format!("writing {}", path.display()))?;
    if exec {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    println!("  wrote {}", path.display());
    Ok(())
}

/// Replace the marker block in `content` with `block`, or append it.
/// Idempotent: re-running upgrades the block in place.
fn merge_block(content: &str, block: &str, syntax: &str) -> String {
    let (open, close) = markers(syntax);
    let mut out = String::new();
    let mut inside = false;
    let mut found = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == open {
            inside = true;
            found = true;
            out.push_str(&format!("{open}\n{}\n{close}\n", block.trim_end()));
            continue;
        }
        if trimmed == close {
            inside = false;
            continue;
        }
        if !inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !found {
        out.push_str(&format!("\n{open}\n{}\n{close}\n", block.trim_end()));
    }
    out
}

/// Remove the marker block entirely.
fn strip_block(content: &str, syntax: &str) -> String {
    let (open, close) = markers(syntax);
    let mut out = String::new();
    let mut inside = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == open {
            inside = true;
            continue;
        }
        if trimmed == close {
            inside = false;
            continue;
        }
        if !inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn backup_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{}.murmurt-bak",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("config")
    ))
}

fn backup_once(path: &Path) -> Result<()> {
    let bak = backup_path(path);
    if !bak.exists() {
        fs::copy(path, &bak).with_context(|| format!("backing up to {}", bak.display()))?;
        println!("  backup {}", bak.display());
    }
    Ok(())
}

/// The waybar config in use: the running waybar's -c argument wins,
/// then the usual suspects. Canonicalized and deduped.
fn waybar_configs(over: &Option<String>) -> Vec<PathBuf> {
    if let Some(p) = over {
        return vec![PathBuf::from(p)];
    }
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(procs) = fs::read_dir("/proc") {
        for entry in procs.flatten() {
            let Ok(cmd) = fs::read_to_string(entry.path().join("cmdline")) else { continue };
            if !cmd.starts_with("waybar") && !cmd.contains("/waybar\0") {
                continue;
            }
            let args: Vec<&str> = cmd.split('\0').collect();
            for (i, a) in args.iter().enumerate() {
                if (*a == "-c" || *a == "--config") && i + 1 < args.len() {
                    let path = PathBuf::from(args[i + 1]);
                    // A live waybar often points into ~/.config, which may
                    // itself be a symlink into a dotfiles repo — canonicalize
                    // later and edit the real file. But a path outside this
                    // HOME is not this install's business: under a test or
                    // custom HOME it would make the installer write into the
                    // invoking user's real dotfiles.
                    if path.starts_with(home()) {
                        out.push(path);
                    }
                }
            }
        }
    }
    for c in [
        home().join(".config/waybar/config.jsonc"),
        home().join(".config/hypr/waybar/config.jsonc"),
        home().join(".config/waybar/config"),
    ] {
        if c.exists() {
            out.push(c);
        }
    }
    let mut dedup: Vec<PathBuf> = Vec::new();
    for p in out {
        let canon = fs::canonicalize(&p).unwrap_or(p);
        if canon.exists() && !dedup.contains(&canon) {
            dedup.push(canon);
        }
    }
    dedup
}

/// Strip the leading instruction comments from a contrib fragment —
/// everything up to the first blank line, if it's all comments.
fn fragment_body(src: &str, comment: &str) -> String {
    if let Some(idx) = src.find("\n\n") {
        if src[..idx]
            .lines()
            .all(|l| l.trim().is_empty() || l.trim_start().starts_with(comment))
        {
            return src[idx + 2..].trim_end().to_string();
        }
    }
    src.trim_end().to_string()
}

/// Insert `"group/murmur"` right after the opening bracket of the
/// top-level modules-left array — positional, so single-line arrays
/// and compact formatting survive. Skips if the group is already
/// referenced inside any modules array.
fn merge_modules_array(content: &str) -> String {
    let referenced = content.lines().any(|l| {
        l.contains("\"group/murmur\"") && !l.trim_start().starts_with("\"group/murmur\":")
    });
    if referenced {
        println!("  note: \"group/murmur\" already referenced — leaving module arrays untouched");
        return content.to_string();
    }
    let scan = crate::jsonc::scan(content);
    // Append at the end of the array: the island is a trailing status
    // group — right of power/clock/audio in a typical left module list.
    match scan.array_close("modules-left") {
        Some(close) => {
            let nonempty = scan.array_open("modules-left").map(|(_, ne)| ne).unwrap_or(false);
            // insert before the whitespace that precedes `]`, so the
            // closing bracket keeps its indentation
            let mut pos = close;
            let bytes = content.as_bytes();
            while pos > 0 && (bytes[pos - 1] == b' ' || bytes[pos - 1] == b'\t' || bytes[pos - 1] == b'\n') {
                pos -= 1;
            }
            // A re-merge after stripping the old reference inherits the
            // comma that used to separate it from the previous module.
            // Reuse it — emitting another one makes `prev,,` and the
            // validator correctly refuses to touch the user's config.
            let already_comma = content[..pos].trim_end().ends_with(',');
            let comma = if nonempty && !already_comma { "," } else { "" };
            let frag = format!(
                "{comma}\n        // >>> murmur island\n        \"group/murmur\"\n        // <<< murmur island\n    "
            );
            crate::jsonc::replace_range(content, pos, close, &frag)
        }
        None => {
            println!("  warn: no \"modules-left\" array found — add \"group/murmur\" to your modules manually");
            content.to_string()
        }
    }
}

/// Insert the module definitions right after the root object's opening
/// brace — positional, comma-correct for empty and non-empty objects.
fn merge_module_defs(content: &str) -> String {
    if content.contains("\"custom/murmur-status\"") && !content.contains(">>> murmur island") {
        println!("  note: murmur modules already defined manually — not touching definitions");
        return content.to_string();
    }
    let content = &strip_blocks_in_jsonc(content);
    let body = fragment_body(WAYBAR_MODULES, "//");
    let scan = crate::jsonc::scan(content);
    let Some(pos) = scan.root_open() else {
        println!("  warn: no root object found — is this a waybar config?");
        return content.to_string();
    };
    // the fragment ends with a trailing comma — correct only when the
    // object has keys of its own following our block
    let mut body = body.trim_end().to_string();
    if !scan.root_nonempty() {
        if let Some(stripped) = body.strip_suffix(',') {
            body = stripped.to_string();
        }
    }
    // insert at a line boundary: if the brace shares its line with
    // content, start the fragment with a newline — either way the
    // fragment is whole lines ending with a newline, so stripping the
    // marker lines later can never eat user content
    let mut frag = String::from("    // >>> murmur island\n");
    for l in body.lines() {
        frag.push_str("    ");
        frag.push_str(l);
        frag.push('\n');
    }
    frag.push_str("    // <<< murmur island\n");
    let mut pos = pos;
    let rest = &content[pos..];
    if rest.starts_with('\n') {
        pos += 1; // insert after the newline, at the next line's start
    } else if !rest.trim_start_matches([' ', '\t']).starts_with('\n') && !rest.trim().is_empty() {
        frag.insert(0, '\n'); // brace shares its line with content
    }
    crate::jsonc::insert_at(content, pos, &frag)
}

fn strip_blocks_in_jsonc(content: &str) -> String {
    strip_block(content, "//")
}

fn merge_waybar(over: &Option<String>) -> Result<()> {
    let cfgs = waybar_configs(over);
    if cfgs.is_empty() {
        println!("  warn: no waybar config found — skipping merge, see contrib/waybar-island/");
        return Ok(());
    }
    for cfg in &cfgs {
        backup_once(cfg)?;
        let content = fs::read_to_string(cfg).with_context(|| format!("reading {}", cfg.display()))?;
        let merged = merge_module_defs(&content);
        let merged = merge_modules_array(&merged);
        if merged != content {
            // hard gate: a merge we can't validate never touches the file
            if crate::jsonc::valid_jsonc(&merged) {
                fs::write(cfg, merged)?;
                println!("  merged module defs + group/murmur into {}", cfg.display());
            } else {
                println!("  ERROR: merged config would be invalid jsonc — left {} untouched", cfg.display());
                println!("         merge manually from contrib/waybar-island/waybar.modules.jsonc");
            }
        }

        let css = cfg.with_file_name("style.css");
        if css.exists() {
            backup_once(&css)?;
            let content = fs::read_to_string(&css)?;
            if content.contains("#custom-murmur-status") && !content.contains(">>> murmur island") {
                println!("  note: {} already styles murmur modules manually — not touching it", css.display());
            } else {
                let body = fragment_body(WAYBAR_STYLE, "/*");
                let merged = merge_block(&content, &body, "css");
                if merged != content {
                    fs::write(&css, merged)?;
                    println!("  merged island styles into {}", css.display());
                }
            }
        } else {
            println!("  note: {} not found — copy contrib/waybar-island/waybar.style.css manually", css.display());
        }
    }
    Ok(())
}

fn merge_hyprland() -> Result<()> {
    let lua = home().join(".config/hypr/hyprland.lua");
    let conf = home().join(".config/hypr/hyprland.conf");
    if lua.exists() {
        backup_once(&lua)?;
        let content = fs::read_to_string(&lua)?;
        if content.contains("define_submap") && content.contains("murmur") && !content.contains(">>> murmur island") {
            println!("  note: {} already has a murmur submap — not touching it", lua.display());
            return Ok(());
        }
        let merged = merge_block(&content, HYPR_LUA, "--");
        if merged != content {
            fs::write(&lua, merged)?;
            println!("  merged island block into {} — check the autostart note inside", lua.display());
        }
    }
    if conf.exists() {
        backup_once(&conf)?;
        let content = fs::read_to_string(&conf)?;
        if content.contains("submap = murmur") && !content.contains(">>> murmur island") {
            println!("  note: {} already has a murmur submap — not touching it", conf.display());
            return Ok(());
        }
        let merged = merge_block(&content, HYPR_CONF, "#");
        if merged != content {
            fs::write(&conf, merged)?;
            println!("  merged autostart+submap into {}", conf.display());
        }
    }
    if !lua.exists() && !conf.exists() {
        println!("  note: no hyprland config found — skipping (not on hyprland?)");
    }
    Ok(())
}

fn swaync_args_paths(args: &[&str]) -> (Option<PathBuf>, Option<PathBuf>) {
    let mut config = None;
    let mut style = None;
    let mut i = 1; // argv0
    while i < args.len() {
        match args[i] {
            "-c" | "--config" if i + 1 < args.len() => {
                config = Some(PathBuf::from(args[i + 1]));
                i += 1;
            }
            "-s" | "--style" if i + 1 < args.len() => {
                style = Some(PathBuf::from(args[i + 1]));
                i += 1;
            }
            a if a.starts_with("--config=") => {
                config = Some(PathBuf::from(&a["--config=".len()..]));
            }
            a if a.starts_with("--style=") => {
                style = Some(PathBuf::from(&a["--style=".len()..]));
            }
            _ => {}
        }
        i += 1;
    }
    (config, style)
}

/// The exact config/css paths of a running swaync. Users launch it from
/// compositor configs with custom `-c/-s` paths; installing to the XDG
/// default next to a running custom instance is perfectly valid and
/// perfectly invisible.
fn running_swaync_paths() -> (Option<PathBuf>, Option<PathBuf>) {
    let mut found = (None, None);
    if let Ok(procs) = fs::read_dir("/proc") {
        for entry in procs.flatten() {
            let Ok(cmd) = fs::read_to_string(entry.path().join("cmdline")) else { continue };
            let args: Vec<&str> = cmd.split('\0').filter(|a| !a.is_empty()).collect();
            let Some(argv0) = args.first() else { continue };
            if argv0.rsplit('/').next() != Some("swaync") {
                continue;
            }
            found = swaync_args_paths(&args);
            break;
        }
    }
    found
}

/// The murmur notification mirror needs three things in swaync: the
/// tag image, the stylesheet (murmur typography + low-urgency tag
/// layer), and visibility rules routing dev.murmur/* to urgency=low.
/// config.json is strict JSON with deeply personal geometry — a fresh
/// machine gets the reference config whole; an existing one gets only
/// the routing keys merged in, byte-preserving around them.
fn reference_visibility_entries() -> Vec<(String, String)> {
    let reference: serde_json::Value = serde_json::from_str(SWAYNC_CONFIG)
        .expect("embedded swaync reference config must be valid json");
    reference["notification-visibility"]
        .as_object()
        .expect("reference notification-visibility must be an object")
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::to_string_pretty(v).unwrap()))
        .collect()
}

/// Indent every line of a pretty JSON value after its first — the first
/// line already sits after `"key": `.
fn indent_value_lines(value: &str, pad: &str) -> String {
    value
        .lines()
        .enumerate()
        .map(|(i, l)| if i == 0 { l.to_string() } else { format!("{pad}{l}") })
        .collect::<Vec<_>>()
        .join("\n")
}

fn visibility_entry_text(key: &str, value_pretty: &str) -> String {
    let pad = "    ";
    format!("{pad}\"{key}\": {}", indent_value_lines(value_pretty, pad))
}

fn visibility_object_text() -> String {
    let entries = reference_visibility_entries();
    let mut out = String::from("  \"notification-visibility\": {");
    for (i, (key, value)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('\n');
        out.push_str(&visibility_entry_text(key, value));
    }
    out.push_str("\n  }");
    out
}

/// Whitespace before `pos` if it is alone on its line; otherwise the
/// conventional indent for a nested close brace.
fn close_indent(content: &str, pos: usize, default: &str) -> String {
    let line_start = content[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let before = &content[line_start..pos];
    if before.trim().is_empty() && !before.is_empty() {
        before.to_string()
    } else {
        default.to_string()
    }
}

/// Insert one top-level property before the root close, preserving the
/// rest of the file byte-for-byte. Comma placement mirrors the waybar
/// merger, including re-merge after a trailing comma.
fn insert_root_property(content: &str, property: &str) -> Result<String> {
    let scan = crate::jsonc::scan(content);
    let close = scan
        .root_close()
        .context("swaync config has no root object")?;
    let mut pos = close;
    let bytes = content.as_bytes();
    while pos > 0 && matches!(bytes[pos - 1], b' ' | b'\t' | b'\n' | b'\r') {
        pos -= 1;
    }
    let nonempty = scan.root_nonempty();
    let already_comma = content[..pos].trim_end().ends_with(',');
    let mut frag = String::new();
    if nonempty && !already_comma {
        frag.push(',');
    }
    frag.push('\n');
    frag.push_str(property);
    frag.push('\n');
    let merged = crate::jsonc::replace_range(content, pos, close, &frag);
    serde_json::from_str::<serde_json::Value>(&merged)
        .context("merged swaync config would not be valid json")?;
    Ok(merged)
}

/// Merge only murmur's routing keys into an existing strict-JSON swaync
/// config. Geometry, widgets, timeouts and the user's own visibility
/// entries stay byte-for-byte untouched; murmur-owned entries are added
/// when missing and never duplicated. Existing entries win even when
/// they differ — that's a deliberate user override, and doctor reports
/// it instead of the installer fighting them.
fn merge_swaync_config(content: &str) -> Result<(String, bool)> {
    serde_json::from_str::<serde_json::Value>(content)
        .context("swaync config is not valid strict json — leaving it untouched")?;
    let mut out = content.to_string();

    let scan = crate::jsonc::scan(&out);
    if let (Some((open, nonempty)), Some(close)) = (
        scan.object_open("notification-visibility"),
        scan.object_close("notification-visibility"),
    ) {
        let section = &out[open..close];
        let missing: Vec<_> = reference_visibility_entries()
            .into_iter()
            .filter(|(key, _)| !section.contains(&format!("\"{key}\"")))
            .collect();
        if !missing.is_empty() {
            let mut pos = close;
            let bytes = out.as_bytes();
            while pos > 0 && matches!(bytes[pos - 1], b' ' | b'\t' | b'\n' | b'\r') {
                pos -= 1;
            }
            let already_comma = out[..pos].trim_end().ends_with(',');
            let mut frag = String::new();
            if nonempty && !already_comma {
                frag.push(',');
            }
            for (i, (key, value)) in missing.iter().enumerate() {
                if i > 0 {
                    frag.push(',');
                }
                frag.push('\n');
                frag.push_str(&visibility_entry_text(key, value));
            }
            frag.push('\n');
            frag.push_str(&close_indent(&out, close, "  "));
            out = crate::jsonc::replace_range(&out, pos, close, &frag);
            serde_json::from_str::<serde_json::Value>(&out)
                .context("merged swaync visibility rules would not be valid json")?;
        }
    } else if !out.contains("\"notification-visibility\"") {
        out = insert_root_property(&out, &visibility_object_text())?;
    } else {
        println!("  note: notification-visibility exists but is not an object — leaving it untouched");
    }

    if !out.contains("\"notification-inline-replies\"") {
        out = insert_root_property(&out, "  \"notification-inline-replies\": true")?;
    }
    let changed = out != content;
    Ok((out, changed))
}

/// Remove murmur-owned routing entries from a swaync config. This is
/// the fallback for a config the user edited after install: entries a
/// user deliberately changed are left alone, and the surrounding file is
/// necessarily re-serialized rather than byte-preserved.
fn strip_swaync_config(content: &str) -> Result<(String, bool)> {
    let mut root: serde_json::Value = serde_json::from_str(content)
        .context("swaync config is not valid strict json — leaving it untouched")?;
    let reference: serde_json::Value = serde_json::from_str(SWAYNC_CONFIG)?;
    let mut changed = false;
    if let Some(visibility) = root
        .get_mut("notification-visibility")
        .and_then(serde_json::Value::as_object_mut)
    {
        if let Some(reference_visibility) = reference["notification-visibility"].as_object() {
            for (key, value) in reference_visibility {
                if visibility.get(key) == Some(value) {
                    visibility.remove(key);
                    changed = true;
                }
            }
        }
        if visibility.is_empty() {
            root.as_object_mut()
                .expect("swaync root must be an object")
                .remove("notification-visibility");
            changed = true;
        }
    }
    // `notification-inline-replies` may have predated murmur in a
    // user-edited config, so the conservative uninstall leaves it. The
    // exact-backup path below restores the true pre-install state.
    let mut out = serde_json::to_string_pretty(&root)?;
    out.push('\n');
    Ok((out, changed))
}

/// The swaync config/style pair `install` should edit and `doctor`
/// should audit. The exact running instance wins — swaync is often
/// launched with `-c/-s` from a compositor config. Without a live
/// process, existing config/style files win independently; fresh
/// machines get the standard XDG location.
pub(crate) fn swaync_target_paths() -> (PathBuf, PathBuf) {
    let candidates = [
        home().join(".config/swaync"),
        home().join(".config/hypr/swaync"),
    ];
    let (run_config, run_style) = running_swaync_paths();
    // A running instance only informs paths inside this HOME. Anything
    // else is either another user's process or a test/custom HOME — the
    // installer must never write outside the home it was pointed at.
    let scoped = |p: Option<PathBuf>| {
        p.filter(|path| path.is_absolute() && path.starts_with(home()))
    };
    let (run_config, run_style) = (scoped(run_config), scoped(run_style));
    let config = run_config
        .or_else(|| {
            candidates
                .iter()
                .map(|d| d.join("config.json"))
                .find(|p| p.exists())
        })
        .unwrap_or_else(|| candidates[0].join("config.json"));
    let style = run_style
        .or_else(|| {
            candidates
                .iter()
                .map(|d| d.join("style.css"))
                .find(|p| p.exists())
        })
        .unwrap_or_else(|| config.with_file_name("style.css"));
    (config, style)
}

fn merge_swaync() -> Result<()> {
    let (config, style) = swaync_target_paths();
    if let Some(parent) = config.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Some(parent) = style.parent() {
        fs::create_dir_all(parent)?;
    }

    // GTK resolves relative image URLs beside the stylesheet — not beside
    // config.json — so the tag always lands next to the css in use.
    if let Some(style_dir) = style.parent() {
        write_file(&style_dir.join("murmur-tag.png"), SWAYNC_TAG, false)?;
    }

    if style.exists() {
        let content = fs::read_to_string(&style)?;
        if content.trim() == SWAYNC_STYLE.trim() {
            println!("  {} is already the murmur stylesheet", style.display());
        } else if content.contains(".notification.low") && !content.contains(">>> murmur island") {
            println!("  note: {} already styles murmur manually — not touching it", style.display());
        } else {
            backup_once(&style)?;
            let merged = merge_block(&content, SWAYNC_STYLE, "css");
            if merged != content {
                fs::write(&style, merged)?;
                println!("  merged murmur block into {}", style.display());
            }
        }
    } else {
        write_file(&style, SWAYNC_STYLE.as_bytes(), false)?;
    }

    if !config.exists() {
        write_file(&config, SWAYNC_CONFIG.as_bytes(), false)?;
    } else {
        backup_once(&config)?;
        let content = fs::read_to_string(&config)?;
        match merge_swaync_config(&content) {
            Ok((merged, changed)) if changed => {
                fs::write(&config, merged)?;
                println!("  merged murmur visibility rules into {}", config.display());
            }
            Ok(_) => println!("  {} already has the murmur visibility rules", config.display()),
            Err(e) => println!("  note: {e:#} — add the rules manually from assets/swaync/config.reference.json"),
        }
    }
    Ok(())
}

pub fn install(no_merge: bool, waybar_config: Option<String>) -> Result<()> {
    println!("installing murmur island:");
    let bin = home().join(".local/bin");
    for (name, data) in BIN_SCRIPTS {
        write_file(&bin.join(name), data, true)?;
    }
    write_file(
        &home().join(".local/share/dbus-1/services/murmur.player.service"),
        DBUS_SERVICE,
        false,
    )?;

    // murmurt itself — relocatable means the installer installs itself
    let self_target = bin.join("murmurt");
    let self_exe = std::env::current_exe()?;
    let same = fs::canonicalize(&self_exe).ok() == fs::canonicalize(&self_target).ok();
    if !same {
        // Write-then-rename, never copy-in-place: the island shells out
        // to `murmurt geometry` every few seconds, and truncating a
        // running binary fails with ETXTBSY. Rename is atomic and the
        // old inode keeps serving the running process.
        let tmp = bin.join(".murmurt.tmp");
        fs::copy(&self_exe, &tmp).context("installing murmurt itself")?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        fs::rename(&tmp, &self_target).context("installing murmurt itself")?;
        println!("  wrote {}", self_target.display());
    }

    let fontdir = home().join(".local/share/fonts/murmur");
    for (name, data) in FONTS {
        write_file(&fontdir.join(name), data, false)?;
    }
    let _ = std::process::Command::new("fc-cache").arg("-f").arg(&fontdir).status();

    if no_merge {
        println!("--no-merge: leaving configs untouched");
    } else {
        merge_waybar(&waybar_config)?;
        merge_hyprland()?;
        merge_swaync()?;
    }
    println!("\ndone. restart waybar / reload hyprland to pick everything up.");
    println!("run `murmurt doctor` to check runtime dependencies.");
    Ok(())
}

fn uninstall_swaync() -> Result<()> {
    let (config, style) = swaync_target_paths();

    if let Some(dir) = style.parent() {
        let tag = dir.join("murmur-tag.png");
        if tag.exists() && fs::read(&tag).ok().as_deref() == Some(SWAYNC_TAG) {
            fs::remove_file(&tag)?;
            println!("  removed {}", tag.display());
        }
    }

    if style.exists() {
        let current = fs::read_to_string(&style)?;
        let backup = backup_path(&style);
        let mut restored = false;
        if backup.exists() {
            let base = fs::read_to_string(&backup)?;
            let expected = if base.contains(".notification.low") && !base.contains(">>> murmur island") {
                base.clone()
            } else {
                merge_block(&base, SWAYNC_STYLE, "css")
            };
            if current == expected {
                fs::copy(&backup, &style)?;
                fs::remove_file(&backup)?;
                println!("  restored {}", style.display());
                restored = true;
            }
        }
        if !restored {
            if current.trim() == SWAYNC_STYLE.trim() {
                fs::remove_file(&style)?;
                println!("  removed {}", style.display());
            } else if current.contains(">>> murmur island") {
                let stripped = strip_block(&current, "css");
                if stripped.trim().is_empty() {
                    fs::remove_file(&style)?;
                    println!("  removed {}", style.display());
                } else {
                    fs::write(&style, stripped)?;
                    println!("  stripped murmur block from {}", style.display());
                }
            } else {
                println!("  note: {} looks hand-maintained — leaving it untouched", style.display());
            }
        }
    }

    if config.exists() {
        let current = fs::read_to_string(&config)?;
        let backup = backup_path(&config);
        let mut restored = false;
        if backup.exists() {
            if let Ok(base) = fs::read_to_string(&backup) {
                if let Ok((expected, _)) = merge_swaync_config(&base) {
                    if current == expected {
                        fs::copy(&backup, &config)?;
                        fs::remove_file(&backup)?;
                        println!("  restored {}", config.display());
                        restored = true;
                    }
                }
            }
        }
        if !restored {
            if current.trim() == SWAYNC_CONFIG.trim() {
                fs::remove_file(&config)?;
                println!("  removed {}", config.display());
            } else {
                match strip_swaync_config(&current) {
                    Ok((stripped, true)) => {
                        fs::write(&config, stripped)?;
                        println!("  removed murmur visibility rules from {}", config.display());
                        println!("  note: notification-inline-replies was left as-is (it may predate murmur)");
                    }
                    Ok(_) => println!("  {} has no murmur-owned rules", config.display()),
                    Err(e) => println!("  note: {e:#}"),
                }
            }
        }
    }
    Ok(())
}

pub fn uninstall(waybar_config: Option<String>) -> Result<()> {
    println!("removing murmur island:");
    for (name, _) in BIN_SCRIPTS {
        let p = home().join(".local/bin").join(name);
        if p.exists() {
            fs::remove_file(&p)?;
            println!("  removed {}", p.display());
        }
    }
    let svc = home().join(".local/share/dbus-1/services/murmur.player.service");
    if svc.exists() {
        fs::remove_file(&svc)?;
        println!("  removed {}", svc.display());
    }
    let fontdir = home().join(".local/share/fonts/murmur");
    if fontdir.exists() {
        fs::remove_dir_all(&fontdir)?;
        println!("  removed {}", fontdir.display());
    }

    for cfg in waybar_configs(&waybar_config) {
        let content = fs::read_to_string(&cfg)?;
        let stripped = strip_blocks_in_jsonc(&content);
        if stripped != content {
            fs::write(&cfg, stripped)?;
            println!("  stripped marker blocks from {}", cfg.display());
        }
        let css = cfg.with_file_name("style.css");
        if css.exists() {
            let content = fs::read_to_string(&css)?;
            let stripped = strip_block(&content, "css");
            if stripped != content {
                fs::write(&css, stripped)?;
                println!("  stripped marker blocks from {}", css.display());
            }
        }
    }
    for f in [
        home().join(".config/hypr/hyprland.lua"),
        home().join(".config/hypr/hyprland.conf"),
    ] {
        if !f.exists() {
            continue;
        }
        let content = fs::read_to_string(&f)?;
        for syntax in ["--", "#"] {
            let stripped = strip_block(&content, syntax);
            if stripped != content {
                fs::write(&f, stripped)?;
                println!("  stripped marker blocks from {}", f.display());
                break;
            }
        }
    }
    // The running waybar caches the config in memory — SIGUSR2 is its
    // documented "re-read config+css" signal, same thing a systemd
    // ExecReload would send. Island drops on the spot, no restart.
    if std::process::Command::new("pkill")
        .args(["-USR2", "-x", "waybar"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        println!("  asked waybar to reload — the island is gone");
    }
    // Same for hyprland's own config (submap/windowrule markers).
    let _ = std::process::Command::new("hyprctl")
        .arg("reload")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    uninstall_swaync()?;
    println!("\ndone. restart swaync if it is running. murmurt itself is still in ~/.local/bin — delete it manually if you want it gone.");
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::{merge_module_defs, merge_modules_array, merge_swaync_config, strip_swaync_config, swaync_args_paths};
    use std::path::PathBuf;

    #[test]
    fn appends_island_at_end_of_modules_left() {
        let cfg = r#"{
    "modules-left": [
        "custom/power",
        "clock"
    ],
    "modules-right": ["network"]
}
"#;
        let out = merge_modules_array(cfg);
        let power = out.find("\"custom/power\"").unwrap();
        let island = out.find("\"group/murmur\",").or_else(|| out.find("\"group/murmur\"")).unwrap();
        assert!(island > power, "island must come after power");
        // comma follows the last pre-existing element, closing bracket intact
        assert!(out.contains("\"clock\","));
        assert!(out.trim_end().ends_with('}'));
        // well-formed: one group/murmur reference, markers paired
        assert_eq!(out.matches(">>> murmur island").count(), 1);
        assert_eq!(out.matches("<<< murmur island").count(), 1);
    }

    #[test]
    fn skips_when_already_referenced() {
        let cfg = r#"{ "modules-left": ["group/murmur", "clock"] }"#;
        assert_eq!(merge_modules_array(cfg), cfg);
    }

    #[test]
    fn handles_empty_array_without_comma() {
        let cfg = "{
    \"modules-left\": [
    ]
}
";
        let out = merge_modules_array(cfg);
        assert!(out.contains("\"group/murmur\""));
        assert!(!out.contains("[,"), "no leading comma in empty array: {out}");
    }

    #[test]
    fn swaync_empty_visibility_gets_rules_and_preserves_geometry() {
        let input = r#"{
  "positionX": "right",
  "control-center-width": 500,
  "notification-visibility": {},
  "timeout": 12
}
"#;
        let (out, changed) = merge_swaync_config(input).unwrap();
        assert!(changed);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["control-center-width"], 500);
        assert_eq!(v["timeout"], 12);
        assert_eq!(
            v["notification-visibility"]["murmur-mirror"]["override-urgency"],
            "low"
        );
        assert_eq!(
            v["notification-visibility"]["murmur-mirror"]["desktop-entry"],
            r"^dev\.murmur/"
        );
        assert_eq!(v["notification-inline-replies"], true);
        assert!(out.contains("\"positionX\": \"right\""), "formatting outside the insertion survived: {out}");
    }

    #[test]
    fn swaync_missing_visibility_is_inserted_without_reformatting() {
        let input = r#"{
  "positionX": "right"
}
"#;
        let (out, changed) = merge_swaync_config(input).unwrap();
        assert!(changed);
        serde_json::from_str::<serde_json::Value>(&out).unwrap();
        assert!(out.starts_with("{
  \"positionX\": \"right\","));
        assert_eq!(out.matches("\"murmur-mirror\"").count(), 1);
    }

    #[test]
    fn swaync_existing_entries_win_and_are_never_duplicated() {
        let input = r#"{
  "notification-visibility": {
    "murmur-mirror": { "state": "enabled", "desktop-entry": "custom", "override-urgency": "normal" },
    "mine": { "state": "ignored", "app-name": "x" }
  },
  "notification-inline-replies": false
}
"#;
        let (out, _) = merge_swaync_config(input).unwrap();
        assert_eq!(out.matches("\"murmur-mirror\"").count(), 1);
        assert!(out.contains("\"desktop-entry\": \"custom\""));
        assert!(out.contains("\"mine\""));
        assert!(out.contains("\"phone-media-player\""), "missing reference entries are added");
        assert!(out.contains("\"notification-inline-replies\": false"), "user's explicit false wins");
        serde_json::from_str::<serde_json::Value>(&out).unwrap();
    }

    #[test]
    fn swaync_invalid_json_is_rejected_untouched() {
        assert!(merge_swaync_config("{ nope").is_err());
    }

    #[test]
    fn jsonc_key_scan_survives_multibyte_user_content() {
        // Nerd-font icons are ordinary swaync config content — the scanner
        // walks byte offsets and must never slice inside one.
        let text = r#"{ "label": "󰆴", "notification-visibility": {} }"#;
        let scan = crate::jsonc::scan(text);
        assert!(scan.object_open("notification-visibility").is_some());
    }

    #[test]
    fn swaync_args_parse_short_long_and_equals_forms() {
        let (c, s) = swaync_args_paths(&["swaync", "-c", "/tmp/a.json", "-s", "/tmp/a.css"]);
        assert_eq!(c, Some(PathBuf::from("/tmp/a.json")));
        assert_eq!(s, Some(PathBuf::from("/tmp/a.css")));
        let (c, s) = swaync_args_paths(&["/usr/bin/swaync", "--config=/b.json", "--style=/b.css"]);
        assert_eq!(c, Some(PathBuf::from("/b.json")));
        assert_eq!(s, Some(PathBuf::from("/b.css")));
    }

    #[test]
    fn waybar_merge_is_byte_stable_on_reinstall() {
        let cfg = r#"{
    "modules-left": [
        "custom/power",
        "clock"
    ],
    "modules-right": ["network"]
}
"#;
        let merge = |c: &str| merge_modules_array(&merge_module_defs(c));
        let once = merge(cfg);
        let twice = merge(&once);
        assert_eq!(once, twice, "install must be idempotent, not rewrite/churn configs");
    }

    #[test]
    fn remerge_after_stripped_reference_keeps_valid_jsonc() {
        // The upgrade path strips the old island reference but leaves the
        // comma that separated it from the previous module. Re-inserting
        // must reuse that comma — `clock,,` is what made a real reinstall
        // fail validation and leave the config untouched.
        let cfg = "{
    \"modules-left\": [
        \"clock\",
    ]
}
";
        let out = merge_modules_array(cfg);
        assert!(crate::jsonc::valid_jsonc(&out), "merged output invalid: {out}");
        assert!(!out.contains("\"clock\",,"), "doubled comma: {out}");
    }
    #[test]
    fn swaync_uninstall_removes_only_reference_entries() {
        let cfg = r#"{
  "notification-visibility": {
    "murmur-mirror": {
      "state": "enabled",
      "desktop-entry": "^dev\\.murmur/",
      "override-urgency": "low"
    },
    "custom": { "state": "ignored", "app-name": "mine" }
  },
  "notification-inline-replies": true
}"#;
        let (out, changed) = strip_swaync_config(cfg).unwrap();
        assert!(changed);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["notification-visibility"].get("murmur-mirror").is_none());
        assert_eq!(v["notification-visibility"]["custom"]["app-name"], "mine");
        assert_eq!(v["notification-inline-replies"], true);
    }

}
