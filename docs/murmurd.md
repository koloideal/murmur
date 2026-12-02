# murmurd — the laptop daemon

One per machine, runs as a systemd user service. Owns the family key,
speaks the wire protocol, hosts the MPRIS player, clipboard watchers and
notification bridge. Controlled at runtime exclusively through
`murmurctl` — the config file is persistence, not an interface; the
daemon is its single writer.

## Commands

```
murmurd run          run the daemon (what the systemd unit starts)
murmurd init         name, server, credentials — first device of a family
murmurd join         join via invite code from `murmurctl invite`
murmurd install      install the systemd user unit
murmurd doctor       check config + relay reachability
murmurd completions  shell completions on stdout
```

Typical first run on a serverful family — the interactive installer
(`install-client.sh`) walks this for you:

```console
$ murmurd init --name my-laptop --server wss://murmur.example.org --code T45K-TP6D
$ murmurd install && systemctl --user start murmurd
$ murmurd doctor
```

Serverless instead:

```console
$ murmurd init --kind serverless --name my-laptop
```

`murmurd doctor` audits the session: which Wayland protocols your
compositor exposes (`ext-data-control-v1`, `ext-idle-notify-v1`), config
validity, relay reachability. Exit code is non-zero when something
required is missing.

## Firewall

The LAN fast path and LAN pairing need inbound:

| port | proto | purpose |
|---|---|---|
| 17893 | UDP | LAN beacons (broadcast discovery) |
| 17894 | TCP | direct peer links |
| 17895 | TCP | pairing handshake |

A host firewall with `policy drop` (nftables, ufw, firewalld) silently
eats all three — the symptoms are misleading: the phone reports *"can't
reach the laptop — same wi-fi? invite still open?"* although both are
true. nftables example:

```
udp dport 17893 accept
tcp dport { 17894, 17895 } accept
```

Without these ports the family still works through the relay — slower,
and LAN-only families don't work at all.

## Files

| path | what |
|---|---|
| `~/.config/murmur/` | config, family key, device registry |
| `$XDG_RUNTIME_DIR/murmur.sock` | newline-JSON control socket (murmurctl) |
| `$XDG_RUNTIME_DIR/murmur-screen.sock` | screen mirror fan-out to the local viewer — [screen.md](screen.md) |
| `~/.cache/murmur/` | album art cache, content-hashed |
| `~/.config/systemd/user/murmurd.service` | the unit |

## Compositor matrix

| compositor | clipboard | idle/lock presence | notes |
|---|---|---|---|
| Hyprland / sway / wlroots | ✓ | ✓ | full island support |
| KDE Plasma | ✓ | ✓ | island untested |
| GNOME | ✗ | partial | no data-control/idle-notify — clipboard idles out, everything else works |

VPN note: a VPN on the **phone** (not the laptop) breaks phone→laptop
LAN reachability on stock Android — exclude murmur in the VPN app's
per-app settings, or use the relay path.

## Building from source & updating

`cargo build --release` in `laptop/` (workspace builds all four binaries),
`./gradlew assembleDebug` in `mobile/` for the apk — though nothing in the
system requires self-builds: the installers pull release binaries.

There is no self-updater on purpose — updating is re-running the same
installer; config, keys and family membership live outside the binary
paths and survive. When a protocol generation bumps, `murmurctl status`
and the phone's status card both say "proto mismatch — upgrade the peer"
instead of leaving you guessing at a silent offline.

## Non-interactive install

`install-client.sh` accepts flags for unattended setups (server URL,
bootstrap code, family kind) — they're documented in the script header.
Interactive by default; fully scriptable when needed.

**Next:** runtime control — [murmurctl.md](murmurctl.md). Pairing the
phone — [pairing.md](pairing.md).
