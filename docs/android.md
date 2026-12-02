# The Android app

A foreground service plus a small UI, written in Kotlin. The phone is a
full family member: it holds the family key, speaks the same sealed
envelope protocol as the laptops, and bridges Android's notification,
media and clipboard systems into it.

## Why adb install is required

The APK in [Releases](https://github.com/koloideal/murmur/releases) is
signed with our own key — there is no Play Store signature behind it.
That makes every tapped install an *untrusted sideload* in Android's
eyes, and since Android 13 such apps land under **restricted settings**:
the system refuses to enable notification access for them until you dig
through a hidden per-app dialog — and some vendors hide it further.

murmur cannot function without notification access (it is how
notifications and media sessions are read), so the supported install
path is adb, which is exempt from restricted settings:

```sh
adb install murmur-android.apk      # first install
adb install -r murmur-android.apk   # update in place
```

USB debugging lives in the phone's developer options. After the install
adb can be disconnected — it is an install-time concern only, nothing in
the running app depends on it.

## The three mandatory grants

The first screen after the welcome is a gate — until all three are
granted, the gate *is* the app:

| grant | why murmur needs it |
|---|---|
| **Notification access** | reads notifications to mirror them, and media sessions to expose the phone as a player. End-to-end encrypted, never stored |
| **Battery optimization exemption** | a relay link that dozes off is a disconnected family |
| **Post notifications** (Android 13+) | the foreground service's persistent status notification |

Camera is asked later, only when you scan a pairing QR.

## What lives inside

- **`MurmurService`** — the foreground service holding the relay link,
  LAN beacons and the direct-link mesh. Declared as `specialUse` because
  a persistent encrypted link is exactly that; it restarts across reboots
  (`BOOT_COMPLETED`) and network changes.
- **Notification bridge** — a `NotificationListenerService` mirroring
  notifications both ways: posted on the phone → native desktop popups;
  dismissed anywhere → dismissed everywhere.
- **Media bridge** — exposes the phone's media sessions as a player the
  laptops publish over MPRIS2: desktop media keys control the phone.
- **Clipboard bridge** — selection events both ways; received image
  clips are shared to pasting apps through a cache-backed `content://`
  provider, never world-readable.
- **Screen mirror** — a `mediaProjection` foreground service capturing
  the display into a hardware H.264 encoder, and a user-enabled
  accessibility service executing taps/swipes/text from laptops.
  Per-session capture consent, per OS rules. The full pipeline:
  [screen.md](screen.md).
- **Quick settings tile** — a toggleable tile for the service.
- **Share targets** — `Send to laptop` in the share sheet and in the
  text-selection menu pushes text/links to the active laptop's clipboard.

## Privacy posture

`allowBackup=false`, and both cloud backup and device-to-device transfer
exclude the app's prefs — the family key never leaves the device through
backups. Cleartext traffic is *permitted* on purpose: a self-hosted relay
on a bare IP speaks plain `ws://`, and payloads are end-to-end sealed
either way — but the dashboard warns when the relay login itself travels
in the clear. There is no analytics, no crash reporting, no third-party
servers: the only endpoints are your relay and your own LAN.

## If the phone keeps going offline

1. Battery exemption is the first suspect — recheck the grant, some
   vendors (Xiaomi, Samsung) layer additional killers on top; murmur
   must be unrestricted in the vendor's battery settings too.
2. A VPN on the phone breaks LAN reachability — exclude murmur in the
   VPN app's per-app settings, or the family falls back to the relay.
3. `murmurctl status` on a laptop shows whether the phone is reachable
   through the relay at all — that splits "phone problem" from
   "network problem".
