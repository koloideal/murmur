# murmurt — the island, as a relocatable binary

The waybar island ships inside `murmurt`, a single self-contained Rust
binary — scripts, OFL fonts (Unbounded, Onest), the
tag image and config snippets are embedded at compile time.

The user-facing entry point is `murmurctl island install|uninstall|doctor`
— it drives this binary. `murmurt` itself is the plumbing underneath:

```
murmurt install       scripts, fonts, dbus service, config merges
murmurt uninstall     strip marker blocks, remove files
murmurt doctor        dependency audit with per-distro hints
murmurt geometry      island position probe (AT-SPI, JSON)
murmurt completions   shell completions on stdout
```

## What install does

- writes the runtime into `~/.local/bin`: `murmur-island.py` (status /
  clipboard / media streams), `murmur-player.py` (the floating popup
  daemon), `murmur-island-hover.py` (hover hotkeys), helper shell scripts;
- installs the fonts into `~/.local/share/fonts` — writing is skipped
  byte-identical, so font mtimes stay honest (the installer restarts
  waybar only when fonts postdate the waybar process, since fontconfig
  caches per-process);
- marker-merges waybar `config.jsonc`/`style.css` and the hyprland
  config — idempotent, backup-once, never clobbers manual edits;
- merges murmur rules into the swaync config **that swaync actually
  uses** (including custom `-c`/`-s` invocations): visibility rules that
  route `dev.murmur/*` notifications to urgency-low island styling,
  inline replies, the stylesheet link;
- `uninstall` strips marker blocks, removes the files and restores the
  pre-install swaync config/style backups when untouched since.

`murmurt doctor` audits dependencies with per-distro install hints and
exits non-zero when a required one is missing.

## Compositor support

The island is **Hyprland-first**: waybar/swaync themselves run on any
wlroots compositor, but two pieces speak `hyprctl` — popup positioning
(`murmur-player.py`) and hover hotkeys (`murmur-island-hover.py`, which
uses hyprland key submaps). Porting surface is small: window moves,
cursor position, submaps.

Multi-monitor: the popup opens under the island you actually clicked —
the click's cursor position selects the output, and the window is
clamped inside it.

**Next:** the phone app's internals — [android.md](android.md).
