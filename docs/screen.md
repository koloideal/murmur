# Screen mirroring and remote control

The phone mirrors its display to a laptop window, and the laptop drives
the phone back: clicks are taps, drags are swipes, typed text lands in
the focused field. Everything rides the same sealed family envelopes as
notifications and clipboard — the relay stays zero-knowledge.

```
phone:   MediaProjection → H.264 encoder ─┐
                                          ├─ sealed envelopes ─┐
laptop:  AccessibilityService ← input ────┘                    │
                                                               ▼
        murmurd (screen feature) ── unix socket ── murmur-screen
        owns the wire, replay buffer              decodes, renders,
        and one viewer at a time                  maps the pointer
```

The split is deliberate: the daemon owns transport and encryption and
never touches a GUI; the viewer is a plain local process talking
newline-JSON over `$XDG_RUNTIME_DIR/murmur-screen.sock`. You can write
your own viewer in an afternoon — the local protocol is documented
below.

## Using it

One-time setup, optional (mirroring works without it — this is the
remote-control half): Android settings → accessibility → *murmur screen
control*. This is a hard OS rule — no app can enable its own
accessibility service. Since murmur installs over adb, the service is
*not* hidden behind Android 13+ restricted settings.

Then the daily flow starts on the laptop:

1. **Open the viewer** — `murmurctl screen`, or the ▯ widget in the
   waybar island (visible whenever a phone is online).
2. **Press "start mirroring"** in the window. The phone posts a
   high-priority notification; tapping it lands directly in Android's
   capture-consent dialog. The OS requires that consent *per session*
   on the phone itself — murmur never works around it, the request
   only saves you finding the app. You can equally start from the
   phone's dashboard → screen card and skip the request entirely.
3. A persistent notification with a stop action stays on the phone
   while mirroring runs; the island widget breathes accent.

In the window:

| action | result |
|---|---|
| click | tap |
| drag | swipe (duration = your drag time) |
| text bar + Enter | whole string into the focused editable field |

Text input is best-effort by design: `ACTION_SET_TEXT` writes the whole
string at once — it is not key-by-key emulation. Password fields reject
it, some WebView/Flutter/custom fields ignore it; where an editable
field rejects SET_TEXT but accepts paste, the service falls back to
clipboard-paste (which briefly writes the phone clipboard — and since
murmur syncs clipboards, the family may see the pasted string as a
clipboard event). Nothing focused-and-editable on the phone means the
keystrokes go nowhere silently. There are no hardware buttons — power
and volume are unreachable for accessibility services, Back/Home/Recents
are not wired into the viewer yet.

## What you see is what you control

The capture is scaled to **1280 px on the long edge** at 30 fps,
~2.5 Mbit/s — enough for control, kind to battery and the mesh. When
the phone rotates, Android letterboxes the real display inside the
fixed-size capture; the phone publishes both geometries
(`ScreenState`), and the viewer maps pointer coordinates through the
content rect, so taps stay accurate in any orientation.

Hard limits, all OS-level:

- the phone must be **unlocked** — the lock screen neither captures nor
  accepts input;
- `FLAG_SECURE` windows (banking apps, DRM video, password dialogs)
  capture as black;
- consent is per-session: reboot or projection stop means tapping the
  dialog again;
- expect ~50–150 ms glass-to-glass on LAN, more through a relay —
  fine for UI control, not for games.

## Wire protocol

Three message variants in the family envelope (see
[../DESIGN.md](../DESIGN.md) for the envelope itself):

```
ScreenState   phone → laptops   display_w/h + capture_w/h geometry
ScreenFrame   phone → laptops   one H.264 access unit, base64; key=1 on IDR/config
ScreenCommand laptop → phone    {op: tap|swipe|text} in normalized 0..1 coords
ScreenRequest laptop → phone    please start mirroring — becomes a notification
```

Coordinates are normalized against the *physical* display, so every
laptop computes the same mapping regardless of capture scale. Config
frames (SPS/PPS) are emitted on encoder format change and marked `key`;
the daemon replays the current GOP to a freshly connected viewer, so
opening the window mid-stream doesn't require a stream restart.

Frames travel inside the same encrypted, ordered, deduplicated mesh as
everything else — no separate socket to secure, no second pairing. The
cost is base64 overhead; at this bitrate it is a fair trade.

## The local viewer socket

`murmurd`'s screen feature listens on
`$XDG_RUNTIME_DIR/murmur-screen.sock` (mode 0600), newline-delimited
JSON. One viewer at a time — a new connection replaces the old one
(competing mouse pointers are a worse failure mode than a manual
reconnect).

Daemon → viewer:

```json
{"type":"state","display_w":1080,"display_h":2400,"capture_w":540,"capture_h":1200}
{"type":"frame","seq":1024,"key":false,"data":"<base64 h264 access unit>"}
```

On connect the daemon replays the latest state plus the current GOP,
so decoding can start immediately.

Viewer → daemon:

```json
{"type":"tap","x":0.5,"y":0.25}
{"type":"swipe","x1":0.1,"y1":0.9,"x2":0.1,"y2":0.2,"duration_ms":250}
{"type":"text","text":"hello"}
{"type":"request"}
```

`request` asks every phone in the family to surface its capture consent
— it works before any stream exists, which is exactly when you need it.

Input is dropped with a warning until the first `ScreenFrame` has
arrived — before that the daemon doesn't know which phone to control.

`murmur-screen` (the stock viewer) is an egui window using openh264 —
pure Rust, no ffmpeg dependency. If the window shows "waiting for the
phone mirror…", start mirroring on the phone first.
