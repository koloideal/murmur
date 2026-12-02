//! Self-contained installer: every asset is embedded in this binary,
//! so `murmurt install` is all a fresh machine needs. Config merges
//! are marker-delimited blocks — idempotent, replaceable, removable.

use anyhow::{Context, Result, bail};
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
        "css" => ("/* >>> murmur island */".into(), "/* <<< murmur island */".into()),
        "//" => ("// >>> murmur island".into(), "// <<< murmur island".into()),
        "--" => ("-- >>> murmur island".into(), "-- <<< murmur island".into()),
        _ => ("# >>> murmur island".into(), "# <<< murmur island".into()),
    }
}

static QUIET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Merge diagnostics, muted while uninstall replays a merge only to
/// compare its result against the live file.
macro_rules! say {
    ($($t:tt)*) => {
        if !QUIET.load(std::sync::atomic::Ordering::Relaxed) {
            println!($($t)*);
        }
    };
}

fn quietly<T>(f: impl FnOnce() -> T) -> T {
    QUIET.store(true, std::sync::atomic::Ordering::Relaxed);
    let out = f();
    QUIET.store(false, std::sync::atomic::Ordering::Relaxed);
    out
}

pub(crate) fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME unset"))
}

fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(fallback))
}

pub(crate) fn config_home() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config")
}

pub(crate) fn data_home() -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share")
}

pub(crate) fn dbus_service_path() -> PathBuf {
    data_home().join("dbus-1/services/murmur.player.service")
}

fn font_dir() -> PathBuf {
    data_home().join("fonts/murmur")
}

/// D-Bus `Exec=` lines get no shell or variable expansion — the
/// absolute script path is rendered in at install time.
pub(crate) fn dbus_service_text() -> String {
    let player = home().join(".local/bin/murmur-player.py");
    String::from_utf8_lossy(DBUS_SERVICE).replace("@BIN@/murmur-player.py", &dbus_exec_arg(&player.to_string_lossy()))
}

/// dbus-daemon splits `Exec=` with shell quoting rules: a path with
/// spaces (or other shell-special bytes) must be double-quoted.
fn dbus_exec_arg(arg: &str) -> String {
    if arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+,@%:".contains(&b)) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    for c in arg.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Write via a sibling temp file and rename. Truncating in place breaks
/// whoever has the file open right now: fonts are mmap'd by every
/// running GTK process (a shrinking mmap is SIGBUS), scripts may be
/// mid-read by a shell. Symlinks are resolved first so a dotfiles link
/// keeps pointing at the edited file instead of being replaced.
fn atomic_write(path: &Path, data: &[u8], mode: Option<u32>) -> Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = target.file_name().and_then(|n| n.to_str()).context("write target has no file name")?;
    let tmp = target.with_file_name(format!(".{name}.{}.murmurt-tmp", std::process::id()));
    let perms = match mode {
        Some(m) => fs::Permissions::from_mode(m),
        None => fs::metadata(&target).map(|m| m.permissions()).unwrap_or_else(|_| fs::Permissions::from_mode(0o644)),
    };
    let result =
        fs::write(&tmp, data).and_then(|_| fs::set_permissions(&tmp, perms)).and_then(|_| fs::rename(&tmp, &target));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", target.display()))
}

fn write_file(path: &Path, data: &[u8], exec: bool) -> Result<()> {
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
    atomic_write(path, data, Some(if exec { 0o755 } else { 0o644 }))?;
    println!("  wrote {}", path.display());
    Ok(())
}

fn write_config(path: &Path, data: &str) -> Result<()> {
    atomic_write(path, data.as_bytes(), None)
}

/// Marker blocks must pair up. A lone open marker would make the line
/// walkers below swallow everything to EOF — the user's own config.
fn check_markers(content: &str, syntax: &str) -> Result<()> {
    let (open, close) = markers(syntax);
    let mut open_line = None;
    for (n, line) in content.lines().enumerate() {
        let t = line.trim();
        if t == open {
            if let Some(prev) = open_line {
                bail!("line {}: `{open}` again before the block opened on line {prev} was closed", n + 1);
            }
            open_line = Some(n + 1);
        } else if t == close {
            if open_line.is_none() {
                bail!("line {}: `{close}` without a matching `{open}`", n + 1);
            }
            open_line = None;
        }
    }
    if let Some(n) = open_line {
        bail!("line {n}: `{open}` has no matching `{close}`");
    }
    Ok(())
}

static MARKER_ERRORS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn report_markers(path: &Path, e: &anyhow::Error) {
    MARKER_ERRORS.store(true, std::sync::atomic::Ordering::Relaxed);
    println!("  error: {}: {e:#}", path.display());
    println!("         left untouched — fix the murmur island markers by hand and re-run");
}

/// Replace the marker block in `content` with `block`, or append it.
/// Idempotent: re-running upgrades the block in place.
fn merge_block(content: &str, block: &str, syntax: &str) -> Result<String> {
    check_markers(content, syntax)?;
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
    Ok(out)
}

/// Remove the marker block entirely.
fn strip_block(content: &str, syntax: &str) -> Result<String> {
    check_markers(content, syntax)?;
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
    Ok(out)
}

fn backup_path(path: &Path) -> PathBuf {
    path.with_file_name(format!("{}.murmurt-bak", path.file_name().and_then(|n| n.to_str()).unwrap_or("config")))
}

fn backup_once(path: &Path) -> Result<()> {
    let bak = backup_path(path);
    if !bak.exists() {
        fs::copy(path, &bak).with_context(|| format!("backing up to {}", bak.display()))?;
        println!("  backup {}", bak.display());
    }
    Ok(())
}

/// argv and cwd of every process whose argv0 basename is `name`.
fn procs_named(name: &str) -> Vec<(Vec<String>, Option<PathBuf>)> {
    let mut out = Vec::new();
    let Ok(procs) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in procs.flatten() {
        let Ok(cmd) = fs::read_to_string(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<String> = cmd.split('\0').filter(|a| !a.is_empty()).map(String::from).collect();
        if args.first().and_then(|a| a.rsplit('/').next()) != Some(name) {
            continue;
        }
        out.push((args, fs::read_link(entry.path().join("cwd")).ok()));
    }
    out
}

/// A path argument of a foreign process, relative to that process' cwd.
fn resolve_proc_path(p: PathBuf, cwd: &Option<PathBuf>) -> Option<PathBuf> {
    if p.is_absolute() { Some(p) } else { cwd.as_ref().map(|c| c.join(p)) }
}

fn waybar_args_config(args: &[&str]) -> Option<PathBuf> {
    let mut i = 1; // argv0
    while i < args.len() {
        match args[i] {
            "-c" | "--config" if i + 1 < args.len() => return Some(PathBuf::from(args[i + 1])),
            a if a.starts_with("--config=") => return Some(PathBuf::from(&a["--config=".len()..])),
            _ => {}
        }
        i += 1;
    }
    None
}

/// The waybar config in use: the running waybar's -c argument wins,
/// then the usual suspects. Canonicalized and deduped.
fn waybar_configs(over: &Option<String>) -> Vec<PathBuf> {
    if let Some(p) = over {
        return vec![PathBuf::from(p)];
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for (args, cwd) in procs_named("waybar") {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let Some(path) = waybar_args_config(&args).and_then(|p| resolve_proc_path(p, &cwd)) else {
            continue;
        };
        // A live waybar often points into ~/.config, which may itself be
        // a symlink into a dotfiles repo — canonicalize later and edit the
        // real file. But a path outside this HOME is not this install's
        // business: under a test or custom HOME it would make the
        // installer write into the invoking user's real dotfiles.
        if path.starts_with(home()) {
            out.push(path);
        }
    }
    let cfg = config_home();
    for c in [cfg.join("waybar/config.jsonc"), cfg.join("hypr/waybar/config.jsonc"), cfg.join("waybar/config")] {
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
        if src[..idx].lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with(comment)) {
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
    let referenced =
        content.lines().any(|l| l.contains("\"group/murmur\"") && !l.trim_start().starts_with("\"group/murmur\":"));
    if referenced {
        say!("  note: \"group/murmur\" already referenced — leaving module arrays untouched");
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
            // the comma goes right after the last element — never into a
            // `// comment` that may trail it on the same line
            let code_end = crate::jsonc::code_end(content, pos);
            let already_comma = content[..code_end].ends_with(',');
            let frag = "\n        // >>> murmur island\n        \"group/murmur\"\n        // <<< murmur island\n    ";
            let out = crate::jsonc::replace_range(content, pos, close, frag);
            if nonempty && !already_comma { crate::jsonc::insert_at(&out, code_end, ",") } else { out }
        }
        None => {
            say!("  warn: no \"modules-left\" array found — add \"group/murmur\" to your modules manually");
            content.to_string()
        }
    }
}

/// Insert the module definitions right after the root object's opening
/// brace — positional, comma-correct for empty and non-empty objects.
fn merge_module_defs(content: &str) -> String {
    if content.contains("\"custom/murmur-status\"") && !content.contains(">>> murmur island") {
        say!("  note: murmur modules already defined manually — not touching definitions");
        return content.to_string();
    }
    let body = fragment_body(WAYBAR_MODULES, "//");
    let scan = crate::jsonc::scan(content);
    let Some(pos) = scan.root_open() else {
        say!("  warn: no root object found — is this a waybar config?");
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
    let trailing_ws = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    if rest[trailing_ws..].starts_with('\n') {
        pos += trailing_ws + 1; // insert after the newline, at the next line's start
    } else if !rest.trim().is_empty() {
        frag.insert(0, '\n'); // brace shares its line with content
    }
    crate::jsonc::insert_at(content, pos, &frag)
}

fn merge_bar(bar: &str) -> String {
    merge_modules_array(&merge_module_defs(bar))
}

/// Merge the island into a waybar config: one root object, or the
/// multi-bar form — a root array with one object per bar, each of
/// which needs its own module definitions and reference.
fn merge_waybar_config(content: &str) -> Result<String> {
    let stripped = strip_block(content, "//")?;
    let scan = crate::jsonc::scan(&stripped);
    if scan.root_open().is_some() {
        return Ok(merge_bar(&stripped));
    }
    let bars = scan.root_array_objects();
    if bars.is_empty() {
        say!("  warn: no root object or array of bars found — is this a waybar config?");
        return Ok(content.to_string());
    }
    let mut out = stripped.clone();
    for &(open, close) in bars.iter().rev() {
        let merged = merge_bar(&stripped[open..=close]);
        out = crate::jsonc::replace_range(&out, open, close + 1, &merged);
    }
    Ok(out)
}

const CSS_SEED_MARK: &str = "/* created by murmurt install; murmurt uninstall removes it */";
const CSS_SYSTEM_IMPORT: &str = "@import url(\"/etc/xdg/waybar/style.css\");";

/// Starting content for a waybar style.css that install creates itself.
fn waybar_css_seed() -> String {
    let mut seed = format!("{CSS_SEED_MARK}\n");
    if Path::new("/etc/xdg/waybar/style.css").exists() {
        seed += CSS_SYSTEM_IMPORT;
        seed.push('\n');
    }
    seed
}

/// True only for a stylesheet install created that holds nothing else.
fn is_css_seed(content: &str) -> bool {
    content.trim().strip_prefix(CSS_SEED_MARK).is_some_and(|rest| matches!(rest.trim(), "" | CSS_SYSTEM_IMPORT))
}

fn merge_waybar(over: &Option<String>) -> Result<()> {
    let cfgs = waybar_configs(over);
    if cfgs.is_empty() {
        println!("  warn: no waybar config found — skipping merge (point at one with --waybar-config PATH)");
        return Ok(());
    }
    for cfg in &cfgs {
        let content = fs::read_to_string(cfg).with_context(|| format!("reading {}", cfg.display()))?;
        match merge_waybar_config(&content) {
            Err(e) => report_markers(cfg, &e),
            Ok(merged) if merged != content => {
                // hard gate: a merge we can't validate never touches the file
                if crate::jsonc::valid_jsonc(&merged) {
                    backup_once(cfg)?;
                    write_config(cfg, &merged)?;
                    println!("  merged module defs + group/murmur into {}", cfg.display());
                } else {
                    println!("  error: merged config would be invalid jsonc — left {} untouched", cfg.display());
                    println!("         merge manually from https://github.com/koloideal/murmur/tree/main/contrib/waybar-island/waybar.modules.jsonc");
                }
            }
            Ok(_) => {}
        }

        let css = cfg.with_file_name("style.css");
        if css.exists() {
            let content = fs::read_to_string(&css)?;
            if content.contains("#custom-murmur-status") && !content.contains(">>> murmur island") {
                println!("  note: {} already styles murmur modules manually — not touching it", css.display());
            } else {
                match merge_block(&content, &waybar_style_body(), "css") {
                    Err(e) => report_markers(&css, &e),
                    Ok(merged) if merged != content => {
                        backup_once(&css)?;
                        write_config(&css, &merged)?;
                        println!("  merged island styles into {}", css.display());
                    }
                    Ok(_) => {}
                }
            }
        } else {
            // No user stylesheet: waybar falls back to the system one, so
            // import it to keep the rest of the bar looking the same.
            let created = merge_block(&waybar_css_seed(), &waybar_style_body(), "css")?;
            write_config(&css, &created)?;
            println!("  wrote {} (island styles on top of the system stylesheet)", css.display());
        }
    }
    Ok(())
}

fn waybar_style_body() -> String {
    fragment_body(WAYBAR_STYLE, "/*")
}

/// `(path, block, comment syntax, manual-setup needle, merged message)`
/// for each hyprland config flavour.
fn hyprland_targets() -> [(PathBuf, &'static str, &'static str, &'static str, &'static str); 2] {
    let dir = config_home().join("hypr");
    [
        (
            dir.join("hyprland.lua"),
            HYPR_LUA,
            "--",
            "define_submap",
            "merged island block into {} — check the autostart note inside",
        ),
        (dir.join("hyprland.conf"), HYPR_CONF, "#", "submap = murmur", "merged autostart+submap into {}"),
    ]
}

fn merge_hyprland() -> Result<()> {
    let mut any = false;
    for (path, block, syntax, manual, msg) in hyprland_targets() {
        if !path.exists() {
            continue;
        }
        any = true;
        let content = fs::read_to_string(&path)?;
        if content.contains(manual) && content.contains("murmur") && !content.contains(">>> murmur island") {
            println!("  note: {} already has a murmur submap — not touching it", path.display());
            continue;
        }
        match merge_block(&content, block, syntax) {
            Err(e) => report_markers(&path, &e),
            Ok(merged) if merged != content => {
                backup_once(&path)?;
                write_config(&path, &merged)?;
                println!("  {}", msg.replace("{}", &path.display().to_string()));
            }
            Ok(_) => {}
        }
    }
    if !any {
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
    let Some((args, cwd)) = procs_named("swaync").into_iter().next() else {
        return (None, None);
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (config, style) = swaync_args_paths(&args);
    (config.and_then(|p| resolve_proc_path(p, &cwd)), style.and_then(|p| resolve_proc_path(p, &cwd)))
}

/// The murmur notification mirror needs three things in swaync: the
/// tag image, the stylesheet (murmur typography + low-urgency tag
/// layer), and visibility rules routing dev.murmur/* to urgency=low.
/// config.json is strict JSON with deeply personal geometry — a fresh
/// machine gets the reference config whole; an existing one gets only
/// the routing keys merged in, byte-preserving around them.
fn reference_visibility_entries() -> Vec<(String, String)> {
    let reference: serde_json::Value =
        serde_json::from_str(SWAYNC_CONFIG).expect("embedded swaync reference config must be valid json");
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
    if before.trim().is_empty() && !before.is_empty() { before.to_string() } else { default.to_string() }
}

/// Insert one top-level property before the root close, preserving the
/// rest of the file byte-for-byte. Comma placement mirrors the waybar
/// merger, including re-merge after a trailing comma.
fn insert_root_property(content: &str, property: &str) -> Result<String> {
    let scan = crate::jsonc::scan(content);
    let close = scan.root_close().context("swaync config has no root object")?;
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
    serde_json::from_str::<serde_json::Value>(&merged).context("merged swaync config would not be valid json")?;
    Ok(merged)
}

/// Merge only murmur's routing keys into an existing strict-JSON swaync
/// config. Geometry, widgets, timeouts and the user's own visibility
/// entries stay byte-for-byte untouched; murmur-owned entries are added
/// when missing and never duplicated. Existing entries win even when
/// they differ — that's a deliberate user override, and doctor reports
/// it instead of the installer fighting them.
fn merge_swaync_config(content: &str) -> Result<(String, bool)> {
    let root: serde_json::Value =
        serde_json::from_str(content).context("swaync config is not valid strict json — leaving it untouched")?;
    let existing: Vec<String> =
        root["notification-visibility"].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let mut out = content.to_string();

    let scan = crate::jsonc::scan(&out);
    if let (Some((_, nonempty)), Some(close)) =
        (scan.object_open("notification-visibility"), scan.object_close("notification-visibility"))
    {
        let missing: Vec<_> =
            reference_visibility_entries().into_iter().filter(|(key, _)| !existing.contains(key)).collect();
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
    } else if root.get("notification-visibility").is_none() {
        out = insert_root_property(&out, &visibility_object_text())?;
    } else {
        println!("  note: notification-visibility exists but is not an object — leaving it untouched");
    }

    if root.get("notification-inline-replies").is_none() {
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
    let mut root: serde_json::Value =
        serde_json::from_str(content).context("swaync config is not valid strict json — leaving it untouched")?;
    let reference: serde_json::Value = serde_json::from_str(SWAYNC_CONFIG)?;
    let mut changed = false;
    if let Some(visibility) = root.get_mut("notification-visibility").and_then(serde_json::Value::as_object_mut) {
        if let Some(reference_visibility) = reference["notification-visibility"].as_object() {
            for (key, value) in reference_visibility {
                if visibility.get(key) == Some(value) {
                    visibility.remove(key);
                    changed = true;
                }
            }
        }
        if visibility.is_empty() {
            root.as_object_mut().expect("swaync root must be an object").remove("notification-visibility");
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
    let candidates = [config_home().join("swaync"), config_home().join("hypr/swaync")];
    let (run_config, run_style) = running_swaync_paths();
    // A running instance only informs paths inside this HOME. Anything
    // else is either another user's process or a test/custom HOME — the
    // installer must never write outside the home it was pointed at.
    let scoped = |p: Option<PathBuf>| p.filter(|path| path.is_absolute() && path.starts_with(home()));
    let (run_config, run_style) = (scoped(run_config), scoped(run_style));
    let config = run_config
        .or_else(|| candidates.iter().map(|d| d.join("config.json")).find(|p| p.exists()))
        .unwrap_or_else(|| candidates[0].join("config.json"));
    let style = run_style
        .or_else(|| candidates.iter().map(|d| d.join("style.css")).find(|p| p.exists()))
        .unwrap_or_else(|| config.with_file_name("style.css"));
    (config, style)
}

fn merge_swaync() -> Result<()> {
    let (config, style) = swaync_target_paths();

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
            match merge_block(&content, SWAYNC_STYLE, "css") {
                Err(e) => report_markers(&style, &e),
                Ok(merged) if merged != content => {
                    backup_once(&style)?;
                    write_config(&style, &merged)?;
                    println!("  merged murmur block into {}", style.display());
                }
                Ok(_) => {}
            }
        }
    } else {
        write_file(&style, SWAYNC_STYLE.as_bytes(), false)?;
    }

    if !config.exists() {
        write_file(&config, SWAYNC_CONFIG.as_bytes(), false)?;
    } else {
        let content = fs::read_to_string(&config)?;
        // back up even when nothing changes: uninstall only deletes or
        // strips a config it can't prove predates the install. The
        // verbatim reference is murmur's own file (a previous install
        // wrote it) — backing it up would make uninstall restore it.
        if content.trim() != SWAYNC_CONFIG.trim() {
            backup_once(&config)?;
        }
        match merge_swaync_config(&content) {
            Ok((merged, changed)) if changed => {
                write_config(&config, &merged)?;
                println!("  merged murmur visibility rules into {}", config.display());
            }
            Ok(_) => println!("  {} already has the murmur visibility rules", config.display()),
            Err(e) => println!("  note: {e:#} — add the rules manually from https://github.com/koloideal/murmur/tree/main/contrib/waybar-island/swaync.config.reference.json"),
        }
    }
    Ok(())
}

fn install_self(bin: &Path) -> Result<()> {
    let self_target = bin.join("murmurt");
    let self_exe = std::env::current_exe()?;
    let same = match (fs::canonicalize(&self_exe), fs::canonicalize(&self_target)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same {
        return Ok(());
    }
    // An upgraded-in-place binary shows up as "... (deleted)" — the
    // kernel still serves the running image through /proc/self/exe.
    let source = if self_exe.exists() { self_exe } else { PathBuf::from("/proc/self/exe") };
    let data = fs::read(&source).context("reading murmurt itself")?;
    // Write-then-rename, never copy-in-place: the island shells out
    // to `murmurt geometry` every few seconds, and truncating a
    // running binary fails with ETXTBSY. Rename is atomic and the
    // old inode keeps serving the running process.
    atomic_write(&self_target, &data, Some(0o755)).context("installing murmurt itself")?;
    println!("  wrote {}", self_target.display());
    Ok(())
}

pub fn install(no_merge: bool, waybar_config: Option<String>) -> Result<()> {
    println!("installing murmur island:");
    let bin = home().join(".local/bin");
    for (name, data) in BIN_SCRIPTS {
        write_file(&bin.join(name), data, true)?;
    }
    write_file(&dbus_service_path(), dbus_service_text().as_bytes(), false)?;
    install_self(&bin)?;

    let fontdir = font_dir();
    for (name, data) in FONTS {
        write_file(&fontdir.join(name), data, false)?;
    }
    let _ = std::process::Command::new("fc-cache").arg("-f").arg(&fontdir).status();

    if no_merge {
        println!("--no-merge: leaving configs untouched");
    } else {
        // One unwritable config (a read-only home-manager symlink, say)
        // must not leave the other integrations half-done.
        let mut failed = Vec::new();
        for (what, res) in
            [("waybar", merge_waybar(&waybar_config)), ("hyprland", merge_hyprland()), ("swaync", merge_swaync())]
        {
            if let Err(e) = res {
                println!("  error: {what}: {e:#}");
                failed.push(what);
            }
        }
        if !failed.is_empty() {
            bail!("config merge failed for: {}", failed.join(", "));
        }
        if MARKER_ERRORS.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("some configs were left untouched because of broken murmur island markers (see above)");
        }
    }
    println!("\ndone. restart waybar / reload hyprland to pick everything up.");
    println!("run `murmurt doctor` to check runtime dependencies.");
    Ok(())
}

/// Uninstall one marker-merged file: the exact pre-install backup when
/// nothing changed since install, otherwise strip our blocks in place.
fn unmerge_file(
    path: &Path,
    expected_from_backup: impl Fn(&str) -> Option<String>,
    strip: impl Fn(&str) -> Result<String>,
) -> Result<()> {
    let current = fs::read_to_string(path)?;
    let backup = backup_path(path);
    if let Ok(base) = fs::read_to_string(&backup) {
        if expected_from_backup(&base).as_deref() == Some(current.as_str()) {
            write_config(path, &base)?;
            fs::remove_file(&backup)?;
            println!("  restored {}", path.display());
            return Ok(());
        }
    }
    if current.contains("murmur island") {
        match strip(&current) {
            Ok(stripped) if stripped != current => {
                write_config(path, &stripped)?;
                println!("  stripped marker blocks from {}", path.display());
            }
            Ok(_) => {}
            Err(e) => report_markers(path, &e),
        }
    }
    if backup.exists() {
        println!("  note: edited since install — pre-install backup kept at {}", backup.display());
    }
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
                Some(base.clone())
            } else {
                merge_block(&base, SWAYNC_STYLE, "css").ok()
            };
            if expected.as_deref() == Some(current.as_str()) {
                write_config(&style, &base)?;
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
                match strip_block(&current, "css") {
                    Err(e) => report_markers(&style, &e),
                    Ok(stripped) if stripped.trim().is_empty() => {
                        fs::remove_file(&style)?;
                        println!("  removed {}", style.display());
                    }
                    Ok(stripped) => {
                        write_config(&style, &stripped)?;
                        println!("  stripped murmur block from {}", style.display());
                    }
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
        if let Ok(base) = fs::read_to_string(&backup) {
            if let Ok((expected, _)) = merge_swaync_config(&base) {
                if current == expected {
                    write_config(&config, &base)?;
                    fs::remove_file(&backup)?;
                    println!("  restored {}", config.display());
                    restored = true;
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
                        write_config(&config, &stripped)?;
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
    let svc = dbus_service_path();
    if svc.exists() {
        fs::remove_file(&svc)?;
        println!("  removed {}", svc.display());
    }
    let fontdir = font_dir();
    if fontdir.exists() {
        fs::remove_dir_all(&fontdir)?;
        println!("  removed {}", fontdir.display());
        if let Some(fonts) = fontdir.parent() {
            let _ = std::process::Command::new("fc-cache").arg("-f").arg(fonts).status();
        }
    }

    for cfg in waybar_configs(&waybar_config) {
        unmerge_file(&cfg, |base| quietly(|| merge_waybar_config(base).ok()), |c| strip_block(c, "//"))?;
        let css = cfg.with_file_name("style.css");
        if css.exists() {
            unmerge_file(&css, |base| merge_block(base, &waybar_style_body(), "css").ok(), |c| strip_block(c, "css"))?;
            // install created it from scratch — nothing of the user's left
            if fs::read_to_string(&css).is_ok_and(|c| is_css_seed(&c)) {
                fs::remove_file(&css)?;
                println!("  removed {}", css.display());
            }
        }
    }
    for (path, block, syntax, _, _) in hyprland_targets() {
        if path.exists() {
            unmerge_file(&path, |base| merge_block(base, block, syntax).ok(), |c| strip_block(c, syntax))?;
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
    if MARKER_ERRORS.load(std::sync::atomic::Ordering::Relaxed) {
        bail!("some configs still carry murmur blocks because of broken markers (see above)");
    }
    println!(
        "\ndone. restart swaync if it is running. murmurt itself is still in ~/.local/bin — delete it manually if you want it gone."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        merge_block, merge_modules_array, merge_swaync_config, merge_waybar_config, strip_block, strip_swaync_config,
        swaync_args_paths, waybar_args_config,
    };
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
        assert_eq!(v["notification-visibility"]["murmur-mirror"]["override-urgency"], "low");
        assert_eq!(v["notification-visibility"]["murmur-mirror"]["desktop-entry"], r"^dev\.murmur/");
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
        assert!(out.starts_with(
            "{
  \"positionX\": \"right\","
        ));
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
        let merge = |c: &str| merge_waybar_config(c).unwrap();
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

    #[test]
    fn unpaired_open_marker_never_eats_the_rest_of_the_file() {
        let conf = "monitor=,preferred,auto,1\n# >>> murmur island\nold\nbind = SUPER, Q, killactive\n";
        assert!(merge_block(conf, "new", "#").is_err());
        assert!(strip_block(conf, "#").is_err());
    }

    #[test]
    fn stray_or_nested_markers_are_rejected() {
        assert!(strip_block("a\n/* <<< murmur island */\nb\n", "css").is_err());
        let nested = "# >>> murmur island\n# >>> murmur island\nx\n# <<< murmur island\n";
        assert!(merge_block(nested, "new", "#").is_err());
    }

    #[test]
    fn paired_markers_still_merge_and_strip() {
        let conf = "a\n# >>> murmur island\nold\n# <<< murmur island\nb\n";
        assert_eq!(merge_block(conf, "new", "#").unwrap(), "a\n# >>> murmur island\nnew\n# <<< murmur island\nb\n");
        assert_eq!(strip_block(conf, "#").unwrap(), "a\nb\n");
    }

    #[test]
    fn multi_bar_config_gets_defs_and_reference_in_every_bar() {
        let cfg = r#"[
  { "output": "DP-1", "modules-left": ["clock"] },
  { "output": "HDMI-A-1", "modules-left": ["clock"] }
]
"#;
        let out = merge_waybar_config(cfg).unwrap();
        assert!(crate::jsonc::valid_jsonc(&out), "invalid: {out}");
        assert_eq!(out.matches("\"custom/murmur-status\": {").count(), 2, "{out}");
        assert_eq!(out.matches("\"group/murmur\"\n").count(), 2, "{out}");
        assert_eq!(merge_waybar_config(&out).unwrap(), out, "re-merge must be byte-stable");
        assert_eq!(strip_block(&out, "//").unwrap().matches("murmur").count(), 0);
    }

    #[test]
    fn waybar_config_arg_forms() {
        assert_eq!(waybar_args_config(&["waybar", "-c", "/a.jsonc"]), Some(PathBuf::from("/a.jsonc")));
        assert_eq!(waybar_args_config(&["waybar", "--config=/b.jsonc", "-s", "x"]), Some(PathBuf::from("/b.jsonc")));
        assert_eq!(waybar_args_config(&["waybar", "-l", "debug"]), None);
    }

    #[test]
    fn dbus_service_has_no_placeholder_or_foreign_home() {
        let svc = super::dbus_service_text();
        // foreign-home protection: the Exec path must be built from THIS
        // machine's home — hardcoding any one developer's home fails here
        let home = super::home().to_string_lossy().to_string();
        assert!(!svc.contains("@BIN@") && svc.contains(&home), "{svc}");
        assert!(svc.contains("/.local/bin/murmur-player.py --daemon"));
    }

    #[test]
    fn swaync_key_present_only_as_a_value_is_still_added() {
        let input = r#"{
  "notification-visibility": {
    "mine": { "state": "ignored", "app-name": "murmur-mirror" }
  }
}"#;
        let (out, _) = merge_swaync_config(input).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["notification-visibility"]["murmur-mirror"].is_object(), "{out}");
    }

    #[test]
    fn trailing_comment_in_a_later_bar_keeps_the_comma_outside_it() {
        let cfg = "[\n  { \"modules-left\": [\"clock\"] },\n  { \"modules-left\": [\n    \"clock\" // time\n  ] }\n]\n";
        let out = merge_waybar_config(cfg).unwrap();
        assert!(crate::jsonc::valid_jsonc(&out), "invalid: {out}");
        assert!(out.contains("\"clock\", // time"), "{out}");
        assert_eq!(out.matches("\"group/murmur\"\n").count(), 2, "{out}");
    }

    #[test]
    fn spaces_after_root_brace_keep_markers_on_their_own_lines() {
        let cfg = "{   \n  \"modules-left\": [\"clock\"]\n}\n";
        let out = merge_waybar_config(cfg).unwrap();
        assert!(crate::jsonc::valid_jsonc(&out), "invalid: {out}");
        assert!(super::check_markers(&out, "//").is_ok(), "{out}");
        assert_eq!(merge_waybar_config(&out).unwrap(), out);
        assert_eq!(strip_block(&out, "//").unwrap().matches("murmur").count(), 0, "{out}");
    }

    #[test]
    fn dbus_exec_quotes_paths_with_spaces() {
        assert_eq!(super::dbus_exec_arg("/home/a/.local/bin/p.py"), "/home/a/.local/bin/p.py");
        assert_eq!(super::dbus_exec_arg("/home/a b/$x.py"), "\"/home/a b/\\$x.py\"");
    }
}
