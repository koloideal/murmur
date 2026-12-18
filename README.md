![murmur](docs/assets/murmur-banner.png)

![Rust](https://img.shields.io/badge/rust-1.85%2B-orange)
![Kotlin](https://img.shields.io/badge/kotlin-2.4-blue)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)

**Device continuity for Android and Linux — encrypted, self-hosted, and blazingly fast, written in Rust 🦀.**

murmur links your phone and laptops into one encrypted family: a shared clipboard,
two-way notifications you can reply to, Android as an MPRIS2 player on the
Linux system bus, and live screen mirroring with remote control — clicks on the
laptop become taps on the phone. Traffic goes through your own zero-knowledge
relay or directly over LAN — with no server at all.

XChaCha20-Poly1305, pairing through ephemeral X25519 with SAS verification,
freedesktop notifications, MPRIS2, systemd user units, and protocol-level
failover — all put together to survive flaky networks. The project is actively
evolving, with new features landing all the time. The Android app is not a grim
service agent either: it is beautiful, polished, and pleasant to use every day.

## Quickstart

Everything installs from release binaries — no toolchains needed.

> **Serverless?** If all your devices live on the same LAN, the first step is
> unnecessary — start with the laptop instead.

1. **Relay — optional.** You only need it when devices should connect outside the same LAN:

   ```shell
   curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-server.sh | sudo sh
   ```

   Point a TLS reverse proxy at `127.0.0.1:8770`.

2. **Laptop** — as your regular user, no root:

   ```shell
   curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-client.sh | sh
   ```

   The installer walks through pairing interactively. Then:

   ```shell
   murmurctl doctor   # pairing already installed and started the daemon
   ```

3. **Phone** — download `murmur-android.apk` from
   [Releases](https://github.com/koloideal/murmur/releases) onto the laptop,
   connect the phone with USB debugging on, and install over adb (see the
   warning below — tapping the APK is not enough). Then run `murmurctl invite`
   on the laptop and scan the QR code. Visual pairing walkthrough:
   [docs/pairing.md](docs/pairing.md).

> [!WARNING]
> **The phone app installs only through `adb install` — not by tapping the
> APK.** murmur asks for heavyweight grants, and notification access is one of
> Android's restricted permissions: since the APK is signed with our own key
> rather than a store signature, Android treats a tapped install as an
> untrusted sideload and hides the grant behind "restricted settings". Apps
> installed over adb are exempt:
>
> ```sh
> adb install murmur-android.apk    # update an existing install: adb install -r murmur-android.apk
> ```

Updating means re-running the same installer.

> **Firewalls:** the laptop needs UDP `17893` for discovery and TCP
> `17894`/`17895` for links and pairing — a `policy drop` nftables/ufw setup
> silently eats them. See [docs/murmurd.md](docs/murmurd.md#firewall).

murmur does not emulate desktop interfaces; it uses them directly: freedesktop
notifications for notification delivery, MPRIS2 for media, selection events for
the clipboard, and systemd user units for the daemon. As a result, media keys,
`playerctl`, waybar, and swaync cannot tell the phone apart from a local player.
On top of that, there is waybar island — a live connectivity indicator and a
floating player next to the bar.

The network model is not built around a single path either. Direct LAN links
and the relay run at the same time, duplicates and echo are filtered by the
protocol, and Wi-Fi drops or address changes do not require manually reconnecting
devices.

## Documentation

| I want to… | Go to |
|---|---|
| Install everything and pair the phone | [Phone pairing — visual guide](docs/pairing.md) |
| Understand how it works inside | [Architecture](docs/architecture.md) |
| Read the full design document | [Design doc](DESIGN.md) |
| Run and administer the relay | [murmurs — relay](docs/murmurs.md) |
| Configure the laptop, firewall, or non-interactive install | [murmurd — laptop daemon](docs/murmurd.md) |
| Control the daemon, devices, and pairing | [murmurctl — CLI](docs/murmurctl.md) |
| Install the waybar island | [murmurt — island](docs/murmurt.md) |
| Understand the phone app, its grants and the adb install | [The Android app](docs/android.md) |
| Mirror the phone screen and control it from the laptop | [Screen mirroring](docs/screen.md) |
| Read the Russian README | [README.ru.md](README.ru.md) |

## Where it runs

* **wlroots compositors and KDE Plasma** — full clipboard and presence support.
  GNOME does not expose the needed protocols: clipboard and idle detection are
  unavailable, everything else works. `murmurctl doctor` shows exactly what your
  session supports.
* **Waybar island is Hyprland-first.** waybar/swaync themselves are portable,
  but popup positioning and hover hotkeys speak through `hyprctl`.
* **A VPN on the phone can break LAN reachability.** Exclude murmur in the VPN
  app's per-app settings, or pairing and the LAN fast path will fall back to
  the relay.
* **LAN discovery uses IPv4 broadcast.** For peers in another VLAN, use
  `murmurctl dial <ip>` or the relay.
* **Live-only.** No offline queues or history: a frame is delivered now or never.
  Payloads are capped at 4 MiB.

## Comparison with alternatives

| If you need… | Best fit |
|---|---|
| The widest feature set on one LAN: SMS, files, remote input, commands | KDE Connect / GSConnect |
| Android + Linux outside one LAN, without someone else's cloud | murmur |
| A zero-knowledge relay under your own control | murmur |
| A pure serverless LAN family | murmur or KDE Connect |
| Apple-only continuity | Apple Continuity |
| Android + Windows | Microsoft Phone Link |

murmur does not try to beat KDE Connect on feature count. It is a narrower
tool: shared clipboard, two-way notifications, native media, and a live encrypted
transport between Android and Linux. Within that scope, it does what LAN-only
solutions do not: it keeps working after devices leave the same subnet and does
not require trusting an intermediary.

---

MIT 2025-2026 | made by [kolo](https://t.me/kolo_id)
