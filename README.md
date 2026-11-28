# murmur

![Rust](https://img.shields.io/badge/rust-1.85%2B-orange)
![Kotlin](https://img.shields.io/badge/kotlin-2.1-blue)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)

Device continuity between your Android phone and Linux laptops.

📚 [Documentation](docs/) · [Design doc (RU)](DESIGN.md) · 🌍 [README RU](README.ru.md)

### Purpose

murmur makes your phone and your laptops one **encrypted family**. Notifications
you can answer from the desk, one shared clipboard, the phone as a native system
media player — end-to-end encrypted through a zero-knowledge relay you host
yourself, or over a pure LAN family with no server at all.

If you're exhausted from KDE Connect that dies the moment devices leave the
same LAN, from Apple Continuity that demands Apple hardware end to end — you're
not alone, and murmur is a solution. The relay you point it at cannot read a
single byte of what passes through it; for a LAN family, you don't even need
that. Not every project needs a device-continuity layer, but take a look at
what murmur offers.

#### Key features:

* **Notifications, bidirectionally**. Phone popups appear on the laptop as native
  freedesktop notifications with inline replies; closing one anywhere — including
  the phone — closes it everywhere.
* **The phone is a real media player**. `org.mpris.MediaPlayer2` on the system
  bus: media keys, `playerctl`, waybar/swaync widgets work unmodified.
* **One clipboard**. Real selection events, not polling; text, URIs, images.
  Password-manager clips tagged by KeePassXC never leave the machine.
* **Waybar island**. Sync status, clipboard direction and a floating player
  popup that positions itself from the bar's accessibility tree.
* **Zero-knowledge transport**. XChaCha20-Poly1305 with a family key the relay
  never sees; pairing verified by a 6-digit SAS against MITM.
* **Serverless option**. A pure LAN family: UDP beacons, direct TCP, nothing
  ever leaves your subnet.
* **Failover by design**. Direct LAN links race the relay copy of every frame;
  multi-hop mesh re-dials across flapping Wi-Fi, DHCP churn and dead transit nodes.

See the correctness machinery behind this in [docs/architecture.md](docs/architecture.md).

### Quickstart

Everything installs from release binaries — no toolchains needed.

1. **Relay** — any Linux box you own (or skip entirely for a serverless LAN family):

```shell
curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-server.sh | sudo sh
# ==> bootstrap code: T45K-TP6D   — one-shot, armed while the family is empty
```

Point a TLS reverse proxy at `127.0.0.1:8770`.

2. **Laptop** — your user, no root:

```shell
curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-client.sh | sh
```

The installer walks the pairing interactively. Then:

```shell
systemctl --user start murmurd && murmurd doctor
```

3. **Phone** — grab `murmur-android.apk` from
[Releases](https://github.com/koloideal/murmur/releases) (Obtainium-friendly),
run `murmurctl invite` on a laptop, scan the QR —
visual walkthrough: [docs/pairing.md](docs/pairing.md).

Updating is re-running the same installer.

> **Firewalls:** the laptop needs UDP `17893` (beacons) and TCP `17894`/`17895`
> (links, pairing) open for the LAN fast path — a `policy drop` nftables/ufw
> setup silently eats them. See [docs/murmurd.md](docs/murmurd.md#firewall).

### Where it runs

* **Any wlroots compositor or KDE Plasma** — full clipboard + presence support.
  GNOME ships neither protocol: clipboard and idle detection idle out, everything
  else works. `murmurd doctor` says exactly what your session exposes.
* **The island is Hyprland-first** — waybar/swaync themselves are portable, but
  popup positioning and hover-hotkeys speak `hyprctl`.
* **VPNs on the phone break LAN reachability** — exclude murmur in your VPN
  app's per-app settings, or pairing and the fast path fall back to the relay.
* **LAN discovery is IPv4 broadcast** — cross-VLAN peers need `murmurctl dial <ip>`
  or the relay.
* **Live-only, bounded** — no offline queues or history: a frame is delivered
  now or not at all. Payloads cap at 4 MiB.

---

MIT 2025-2026 | made by [kolo](https://t.me/kolo_id)
