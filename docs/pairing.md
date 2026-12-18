# Pairing the phone — a visual walkthrough

The whole flow takes about a minute once the app is installed. Everything
here is real captures from a live family.

## 0. Install the app — over adb, not by tapping

> [!WARNING]
> **The APK installs only through `adb install`.** murmur mirrors your
> notifications, and notification access is one of Android's *restricted
> permissions*. The APK is signed with our own key, not a store signature —
> so Android treats a tapped install as an untrusted sideload and hides the
> notification-access grant behind "restricted settings". Apps installed
> over adb are exempt from that restriction.

Download `murmur-android.apk` from
[Releases](https://github.com/koloideal/murmur/releases) onto a machine
with adb, enable **USB debugging** on the phone (developer options),
connect it and run:

```sh
adb install murmur-android.apk
```

Updating later is the same command with `-r` (replace):

```sh
adb install -r murmur-android.apk
```

## 1. First launch

Open the app. It explains what it does before asking for anything:

<img src="assets/phone-welcome.png" width="320" alt="welcome to murmur">

Grant what Android asks on the next screen — notification access is the
important one (notifications are mirrored encrypted end to end, never
stored). Battery-optimization exemption keeps the link alive in the
background.

## 2. Choose the family kind

<img src="assets/phone-family-kind.png" width="320" alt="serverful or serverless">

**serverful** — through your relay, works from anywhere. **serverless** —
direct on one network, no server ever. Pick what your laptops run; the
choice must match the family's.

## 3. Pair

On a laptop that's already a member:

```console
$ murmurctl invite
```

The laptop prints a QR and a `XXXX-XXXX` code, armed for 10 minutes.
Scan the QR in the app — or type the code manually (the laptop IP field
is only needed if the code isn't found on the network):

<img src="assets/phone-pair.png" width="320" alt="pair this phone">

## 4. Verify the SAS

Both screens now show six digits — compare them. This is the MITM check:
a relay or network attacker substituting keys would produce different
numbers on the two screens. Confirm on both sides.

<img src="assets/phone-sas.png" width="320" alt="SAS verification — 090 516">

> **Pairing fails with "can't reach the laptop"?** Both errors it suggests
> can be lying: the common cause is a host firewall eating TCP `17895` —
> see [murmurd.md#firewall](murmurd.md#firewall). A VPN running on the
> phone breaks LAN reachability the same way — exclude murmur in the
> VPN app's per-app settings.

## 5. Done — the dashboard

<img src="assets/phone-dashboard.png" width="320" alt="connected dashboard">

The card goes **online**, family members appear with latencies. The
toggles below control notification mirroring and clipboard sharing.
The `?` button opens a cheat sheet of what murmur does:

<img src="assets/phone-help.png" width="320" alt="help sheet">

## More laptops

Same flow without the phone: `murmurctl invite` on any member, then
`murmurctl join XXXX-XXXX` on the new machine — the invite walkthrough
confirms the SAS interactively. Details: [murmurctl.md](murmurctl.md).

## What's next

- what the app does in the background, its permissions and the quick
  settings tile: [android.md](android.md)
- if anything is offline or misbehaving: `murmurctl doctor` on the laptop —
  [murmurd.md](murmurd.md)
