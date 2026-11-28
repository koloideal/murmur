# murmur

**Device continuity between your Android phone and Linux laptops:**
notifications you can answer from the desk, one shared clipboard, the phone
as a native system media player — end-to-end encrypted through a zero-knowledge
relay you host yourself, or over a pure LAN family with no server at all.

📖 [Design doc (RU)](DESIGN.md) · [Docs](docs/) · 🌍 [README RU](README.ru.md)

![the murmur player popup — the phone is a native system media player](docs/assets/player-popup.png)

![Rust](https://img.shields.io/badge/rust-1.85%2B-orange)
![Kotlin](https://img.shields.io/badge/kotlin-2.1-blue)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)

## Features

- **Notifications, bidirectionally** — phone popups appear on the laptop as
  native freedesktop notifications with inline replies; closing one anywhere
  (including the phone) closes it everywhere.
- **The phone is a real media player** — `org.mpris.MediaPlayer2` on the
  system bus: media keys, `playerctl`, waybar/swaync widgets work unmodified.
- **One clipboard** — real selection events, not polling; text, URIs, images.
  Password-manager clips tagged by KeePassXC never leave the machine.
- **Waybar island** — sync status, clipboard direction and a floating player
  popup that positions itself from the bar's accessibility tree.
- **Zero-knowledge transport** — XChaCha20-Poly1305 family key the relay
  never sees; pairing verified by a 6-digit SAS against MITM.
- **Serverless option** — a pure LAN family: UDP beacons, direct TCP,
  nothing ever leaves your subnet.
- **Failover by design** — direct LAN links race the relay copy of every
  frame; multi-hop mesh re-dials across flapping Wi-Fi, DHCP churn and
  dead transit nodes.

## Quick start

Everything installs from release binaries — no toolchains needed.

**1. Relay** (any Linux box you own):

```console
$ curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-server.sh | sudo sh
==> bootstrap code: T45K-TP6D      # one-shot, armed while the family is empty
```

Point a TLS reverse proxy at `127.0.0.1:8770` — or skip the relay
entirely for a serverless LAN family.

**2. Laptop** (your user, no root):

```console
$ curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-client.sh | sh
```

The installer walks the pairing interactively. Then:

```console
$ systemctl --user start murmurd && murmurd doctor
```

**3. Phone:** grab `murmur-android.apk` from
[Releases](https://github.com/koloideal/murmur/releases)
(Obtainium-friendly), run `murmurctl invite` on a laptop, scan the QR.

Updating is re-running the same installer. Details, non-interactive
flags and per-binary docs: [docs/](docs/).

> **Firewalls:** the laptop needs UDP `17893` (beacons) and TCP
> `17894`/`17895` (links, pairing) open for the LAN fast path — a
> `policy drop` nftables/ufw setup silently eats them. See
> [docs/murmurd.md](docs/murmurd.md#firewall).

## Where it runs

- **Any wlroots compositor or KDE Plasma** — full clipboard + presence
  support (`ext-data-control-v1`, `ext-idle-notify-v1`). GNOME ships
  neither: clipboard and idle detection idle out, everything else works.
  `murmurd doctor` says exactly what your session exposes.
- **The island is Hyprland-first** — waybar/swaync themselves are
  portable, but popup positioning and hover-hotkeys speak `hyprctl`.
- **VPNs on the phone break LAN reachability** — exclude murmur in your
  VPN app's per-app settings, or pairing and the fast path fall back to
  the relay.
- **LAN discovery is IPv4 broadcast** — cross-VLAN peers need
  `murmurctl dial <ip>` or the relay.
- **Live-only, bounded** — no offline queues or history: a frame is
  delivered now or not at all. Payloads cap at 4 MiB.

## Why not KDE Connect / Apple Continuity / Tailscale

KDE Connect needs a shared LAN. Continuity needs Apple hardware end to
end. Tailscale needs their coordinator. murmur needs none of that — a
server you already own, which cannot read a single byte of what passes
through it; or, for a LAN family, not even that.

## Documentation

| | |
|---|---|
| [docs/architecture.md](docs/architecture.md) | threat model, election, dedup, anti-echo — the correctness machinery |
| [docs/murmurd.md](docs/murmurd.md) | daemon: commands, config, firewall, session protocols |
| [docs/murmurctl.md](docs/murmurctl.md) | CLI reference + exit codes |
| [docs/murmurt.md](docs/murmurt.md) | island installer, compositor matrix |
| [docs/murmurs.md](docs/murmurs.md) | relay operation, admin socket, bootstrap |
| [DESIGN.md](DESIGN.md) | full protocol spec (RU) |

## Engineering layout

| Package | Stack | Role |
|---|---|---|
| `server/` | Rust | `murmurs` — dumb live-only relay, static musl binary |
| `laptop/` | Rust workspace | `murmurd` + `murmurctl` + `murmurt` |
| `mobile/` | Kotlin | Android agent |
| `shared/` | Rust | `murmur-proto` — envelope, crypto, wire types |

---

MIT 2025-2026 | made by [kolo](https://t.me/kolo_id)
