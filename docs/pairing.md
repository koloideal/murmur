# Pairing the phone — a visual walkthrough

The whole flow takes about a minute. Everything here is real captures
from a live family.

## 1. First launch

Install `murmur-android.apk` from
[Releases](https://github.com/koloideal/murmur/releases) and open it.
The app explains what it does before asking for anything:

<img src="assets/phone-welcome.png" width="320" alt="welcome to murmur">

Grant what Android asks on the next screen — notification access is the
important one (it reads notifications to mirror them, encrypted end to
end, never stored). Battery-optimization exemption keeps the link alive
in the background.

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
`murmurd join --code XXXX-XXXX` on the new machine, confirm the SAS
with `murmurctl pair`. Details: [murmurctl.md](murmurctl.md).
