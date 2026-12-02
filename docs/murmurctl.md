# murmurctl — control the running daemon

Talks to `murmurd` over the unix control socket with newline-JSON.
Designed for scripting: **branch on exit codes, not on prose**.

## Commands

```
murmurctl status       connection, presence, active node
murmurctl devices      family devices (--all for revoked)
murmurctl invite       invite a device: QR + walkthrough
murmurctl pair         pending pairing requests (accept/SAS-confirm)
murmurctl rotate       rotate the family key
murmurctl revoke       revoke a device (serverless: key rotation kicks it)
murmurctl dial         dial a LAN peer by ip[:port]
murmurctl screen       open the phone screen mirror window
murmurctl uninstall    remove every murmur artifact (--yes)
```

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
   armed for 10 minutes.
2. new device: scan in the Android app, or `murmurd join --code XXXX-XXXX`.
3. both sides show the same six SAS digits — compare them out of band.
   The inviter confirms with `murmurctl pair` (accept → `codes match?`).

`dial` is the manual escape hatch when broadcast discovery can't cross
your network segmentation — the daemon keeps redialing in the background
and the hint is remembered across DHCP changes.

`screen` execs the `murmur-screen` viewer binary — mirroring itself
starts on the phone (dashboard → screen card), the window is just the
receiving end. The whole pipeline: [screen.md](screen.md).

## Kicking devices from the relay host

```
murmurs revoke --id <device>
```

See [murmurs.md](murmurs.md).

**Next:** the waybar island — [murmurt.md](murmurt.md).
