# murmurctl — the one command center

Everything a laptop user ever runs is `murmurctl <verb>`. The daemon,
the viewer, the island are implementation details — `murmurctl` drives
them all. Talks to `murmurd` over the unix control socket with
newline-JSON; designed for scripting: **branch on exit codes, not on
prose**.

## The lifecycle

```
murmurctl join <code>     join a family with an invite or bootstrap code
murmurctl found           found a new serverless (lan-only) family here
murmurctl status          who is in the family, what is alive  (bare `murmurctl` too)
murmurctl leave           leave the family, wipe keys — binaries stay
murmurctl uninstall       remove every murmur artifact (--yes)
```

`join` provisions, writes the systemd unit and starts the daemon — one
command, done. First device of a relay family uses the bootstrap code:

```
murmurctl join XXXX-XXXX --server wss://relay-host:8770/murmur
```

## The family

```
murmurctl devices         family members (--all for revoked)
murmurctl invite          invite a device: QR + interactive walkthrough
murmurctl kick <name|id>  kick a device out — any member can, both family kinds
murmurctl rename <name>   rename this laptop
murmurctl rotate          rotate the family key (automatic after a kick)
```

Kicking works the same everywhere: serverless members rotate the key
around the kicked device; in a relay family the relay revokes it and
the members rotate. The relay operator can also kick by hand —
`murmurs kick`, see [murmurs.md](murmurs.md).

## Daily use

```
murmurctl screen          open the phone screen mirror window
murmurctl doctor          diagnose the whole setup (daemon, wayland, island)
murmurctl island …        the waybar widget: install / uninstall / doctor
murmurctl dial <ip>       manual lan dial when broadcast can't pass
```

`screen` execs the `murmur-screen` viewer binary — the window is the
receiving end; capture consent always happens on the phone. The whole
pipeline: [screen.md](screen.md).

## Exit codes

| code | meaning |
|---|---|
| 0 | ok |
| 2 | daemon down (no control socket) |
| 3 | daemon-reported failure |
| 4 | target unreachable |

Script example — retry only unreachable, never config errors:

```sh
until murmurctl dial 192.168.31.46; rc=$?; [ $rc -ne 4 ]; do
    [ $rc -eq 0 ] && break
    sleep 5
done
```

## Pairing flow

1. member device: `murmurctl invite` — prints a QR + a `XXXX-XXXX` code,
   armed for 10 minutes, then waits and walks the request interactively.
2. new device: scan in the Android app, or `murmurctl join XXXX-XXXX`
   on a laptop.
3. both sides show the same six digits — compare them out of band, the
   inviter confirms right in the invite walkthrough.

`dial` is the manual escape hatch when broadcast discovery can't cross
your network segmentation — the daemon keeps redialing in the background
and the hint is remembered across DHCP changes.

**Next:** the waybar island internals — [murmurt.md](murmurt.md).
