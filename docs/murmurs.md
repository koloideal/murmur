# murmurs — the relay

A dumb, live-only, zero-knowledge relay. Static musl binary, one config
file, no database. It forwards sealed envelopes between family members
and cannot read a single byte of their content — there is nothing on
the server to exfiltrate: no queues, no history, no stored messages.

## Install

```console
$ curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-server.sh | sudo sh
==> bootstrap code: T45K-TP6D
```

Listens on `127.0.0.1:8770` — put a TLS reverse proxy in front, laptops
connect with the `wss://` URL. With caddy it's one block:

```
murmur.example.org {
    reverse_proxy 127.0.0.1:8770
}
```

The installer can drive nginx+certbot interactively instead. Runs as a
systemd system service; updating is re-running the installer.

## Bootstrap code

Printed once at install. The first device to present it becomes the
family founder and mints the family key locally. The code is one-shot:
once the family exists, new members join through `murmurctl invite`
from a member, never through the bootstrap code.

## Administration

`murmurs` keeps only the device registry (device id, SHA-256 of the
auth token, revocation bit). Admin operations go over a local admin
socket — see `murmurs --help`:

```
murmurs status          live overview: uptime, online members, open invites
murmurs devices         the registry table
murmurs kick <name|id>  drop the connection, flip the revoke bit
murmurs bootstrap-code  the first-device join code (while the family is empty)
```

Kicking is immediate: the connection drops and the token never
authenticates again. Members then rotate the family key automatically.
Day-to-day kicks don't need the relay host at all — any member can
`murmurctl kick` over the wire; `murmurs kick` is the operator's
override when no member is at hand.

## What it sees / never sees

| sees | never sees |
|---|---|
| device ids | plaintext of any kind |
| frame sizes, timing | the family key |
| connection metadata | clipboard, notifications, media metadata |

**Next:** the laptop side — [murmurd.md](murmurd.md). Why the relay can
be this dumb: [architecture.md](architecture.md#threat-model).
