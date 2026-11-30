# waybar-island

> **The easy path is `murmurt`** — the self-contained installer binary:
> it embeds every asset in this directory (scripts, fonts, snippets),
> marker-merges your waybar/hyprland configs and removes it all cleanly:
>
> ```
> murmurt install     # scripts + fonts + config merges
> murmurt doctor      # dependency check with per-distro hints
> murmurt uninstall   # strip marker blocks, remove files
> murmurt geometry    # island position probe used by the popup (AT-SPI)
> ```
>
> This directory is the reference copy for manual/curious setups and
> the source the binary embeds.


A reference waybar "island" for murmurd: a status pill plus a media
widget that opens a floating MPRIS popup — like the swaync player, but
under the bar.

```
murmur online ●  <track title> ∿
```

- status: `murmur online`/`offline` — daemon reachable + a family peer
  online; the dot breathes while up, solid red when down. Click →
  `murmurctl status` in a terminal.
- clipboard: which way the family's clipboard last flowed — `← name`
  when a clip arrived from that device, `→ family` when a local copy
  was broadcast. Never shows content. Flashes accent for a few seconds
  on a fresh event — the "phone clip just landed" feedback — then
  settles. Needs the daemon's `last_clip` ctl field (murmurd ≥ 0.4.0).
  Right-click clears the clipboard.
- media: first 30 chars of the track title + a `∿` wave (the murmur
  logo) that shimmers while playing. Hidden when murmur is offline or
  the phone player is stopped/closed. Click → toggles the popup,
  right-click → play/pause.
- popup: artwork + blurred-cover background, transport buttons, seek
  bar — a plain `org.mpris.MediaPlayer2.murmur` client, so it stays in
  sync with swaync/playerctl.
- gestures: scrolling over the media widget — up/down seeks ±5s,
  left/right skips tracks. `murmur-player-swipe.sh` throttles waybar's
  scroll bursts to one action per gesture (~500ms lock, log at
  /tmp/murmur-swipe.log).

## Files

| file | goes to |
|---|---|
| `murmur-island.py` | `~/.local/bin/` — waybar custom-module streams (`status-live`, `media-live`) |
| `murmur-player.py` | `~/.local/bin/` — GTK4 popup, GApplication daemon |
| `murmur-player-toggle.sh` | `~/.local/bin/` — one `gdbus` Activate call |
| `murmur-island-hover.py` | `~/.local/bin/` — hover hotkeys: cursor over the track label → hyprland `murmur` submap |
| `murmur.player.service` | `~/.local/share/dbus-1/services/` — D-Bus activation; replace `@BIN@` with the absolute path of your `~/.local/bin` (D-Bus does not expand variables) |
| `waybar.modules.jsonc` | merge into waybar `config.jsonc` |
| `waybar.style.css` | merge into waybar `style.css` |
| `hyprland.conf` | `exec-once` line — keeps the daemon warm |
| `hyprland.lua` | window rule — float, no border/shadow |
| `murmur-player-swipe.sh` | `~/.local/bin/` — throttle dispatcher for waybar scroll gestures: up/down seek ±5s, left/right track skip (waybar ≥ 0.16) |
| `swaync.config.reference.json` | reference swaync config — the `notification-visibility` rules matter: `dev.murmur/*` mirrors ride at urgency low |

## Dependencies

`python3`, `gtk4` + `pygobject`, `playerctl`, `hyprctl`, `python-atspi` (hover hotkeys), a
`JetBrainsMono Nerd Font` for the `∿` glyph. For popup centering the
island prefers `grim` + `python-pillow` (it measures the real pill on
screen); without them it falls back to Pango text-metrics estimates.

The styling uses **Unbounded** (island text + player title) and
**Onest** (player body) — both variable OFL fonts from Google Fonts;
drop `Onest[wght].ttf` / `Unbounded[wght].ttf` into
`~/.local/share/fonts` and `fc-cache -f`.

## Notes

- `status-live`/`media-live` are streaming modules: the scripts keep
  running and waybar updates on every emitted line — that is what makes
  the dot/wave animation smooth.
- The media stream publishes the island's real on-screen geometry to
  `/tmp/murmur-island-cx` as `cx y` (measured from a screenshot: pill
  center-x, and popup-y = pill bottom + the gap to the left neighbor
  pill, so the popup hangs exactly one module-gap below the bar); the
  player reads it and positions the popup once per open. Set
  `MURMUR_ISLAND_LEFT` (px from screen edge to the island's left edge)
  to point the measurement at the right spot — the default fits the
  author's bar.
- Keys while the popup is focused: `Esc` close, `space` play/pause,
  `←`/`→` seek ±5s, `n`/`p` next/prev, `s` shuffle, `r` repeat —
  plus the standard media keys.
- The same keys work without opening the popup: `murmur-island-hover.py`
  watches the cursor and puts hyprland into a `murmur` submap (see
  `hyprland.lua`) while it hovers the island's track label, so `space`,
  arrows, `n`/`p`, `s`, `r` control playback right off the bar. The
  label geometry comes from waybar's AT-SPI tree (needs
  `python-atspi`/ATK); autostart the script alongside waybar.
- `murmur-player.py --daemon` holds a headless GApplication
  (`app.hold()`); each Activate rebuilds or destroys the window.
- Popup closes itself when murmur goes offline and refuses to fight
  the user: it positions once, afterwards you can drag it anywhere.
- Text/wave colors come from `~/.config/hypr/colors.css`
  (`@color_bg/fg/accent`, re-read on change) — the island follows
  wallpaper-driven theme switches automatically.
