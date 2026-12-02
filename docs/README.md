# murmur documentation

Reading order — from "get it running" to "how it actually works":

1. [pairing.md](pairing.md) — installing the phone app (adb required) and
   pairing it, with real screen captures. Start here.
2. [murmurs.md](murmurs.md) — the relay: install, bootstrap, administration.
   Skip if you run a serverless LAN family.
3. [murmurd.md](murmurd.md) — the laptop daemon: commands, firewall,
   compositor support, files.
4. [murmurctl.md](murmurctl.md) — the control CLI: commands, exit codes,
   scripting.
5. [murmurt.md](murmurt.md) — the waybar island: install, what it merges,
   compositor support.
6. [android.md](android.md) — the phone app: permissions, why adb install
   is required, what each piece does.
7. [screen.md](screen.md) — screen mirroring and remote control: setup,
   limits, the wire protocol and the local viewer socket.
8. [architecture.md](architecture.md) — the correctness machinery:
   topologies, threat model, adverse-network behavior.
9. [../DESIGN.md](../DESIGN.md) (RU) — the full protocol specification:
   pairing transcript, envelope format, presence election, v1 simplifications.
