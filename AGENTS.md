## Android builds (mobile/)

The system JDK 27 breaks the Kotlin compiler (`JavaVersion.parse` chokes on
the 4-component version `27.0.1.1` — the error message is just the bare
version string). A working Temurin 21 lives in `~/.local/jdks/jdk-21.0.13.1+2`
and `~/.gradle/gradle.properties` (user-global, not in the repo) already points
gradle at it via `org.gradle.java.home`. If that directory is ever missing: download
`https://api.adoptium.net/v3/binary/latest/21/ga/linux/x64/jdk/hotspot/normal/eclipse`
and unpack it there.

The system SDK at `/opt/android-sdk` is root-owned and empty (no build-tools,
no licenses). A working SDK lives in `~/.local/android-sdk` — point gradle at
it via env: `ANDROID_HOME=~/.local/android-sdk ANDROID_SDK_ROOT=~/.local/android-sdk`
(shell profile still exports the /opt path, so pass it per-command).

Verify with: `cd mobile && ./gradlew testDebugUnitTest compileDebugKotlin`

## Verify Rust side

`cd laptop && cargo test` — murmurd has 34 unit+integration tests (election,
dedupe, anti-echo, in-memory duplex, key rotation e2e, dial guards, pairing,
flap settle). Run from the `laptop/` workspace root, not with `--manifest-path`.
Golden wire vectors: `cd shared/proto && cargo test` — byte-exact against
frozen vectors.json. Relay: `cd server && cargo test` — 12 tests incl.
wire-level TCP+WS. Android: `cd mobile && ./gradlew testDebugUnitTest`.

## Daemon control

`systemctl --user restart murmurd` after rebuilding — but FIRST copy the
binary: the systemd unit runs `~/.local/bin/murmurd`, NOT the target dir.
Forgetting the copy means systemd keeps running stale code while you
debug a phantom (happened 2026-12-03: the whole binary-media refactor
"did nothing" because the daemon was a day old). Same for
`murmur-screen` and `murmurctl` in `~/.local/bin/`.
murmurctl exit codes: 0 ok · 2 daemon down · 3 daemon-reported failure ·
4 target unreachable — scripts branch on these, not on prose.

## Verify shell

`git ls-files -z '*.sh' | xargs -0 shellcheck` must stay clean — CI runs it on
every PR (`.github/workflows/shellcheck.yml`). Silence a deliberate pattern
inline with `# shellcheck disable=SCxxxx # why`, not with a global rc.
