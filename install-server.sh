#!/bin/sh
# murmur relay installer — run as root:
#   curl -fsSL https://raw.githubusercontent.com/koloideal/murmur/main/install-server.sh | sudo sh
#
# Interactive: asks for the public domain, detects the proxy stack on
# the box (nginx → vhost + certbot, caddy → Caddyfile block w/ auto TLS),
# tunes whichever firewall exists (ufw / firewalld), installs the
# systemd service and prints the bootstrap code.
# Flags for non-interactive runs:
#   --domain D  --addr A  --email E  --family-name N  --no-proxy  --no-firewall  --yes
# (… | sudo sh -s -- --help lists them)
set -eu

REPO="${MURMUR_REPO:-koloideal/murmur}"
PREFIX="${PREFIX:-/usr/local/bin}"

DOMAIN="" ADDR="" EMAIL="" FAMILY="" YES=""
PROXY_CFG=auto FW_CFG=auto
usage() {
    cat <<'EOF'
usage: install-server.sh [--domain D] [--addr HOST:PORT] [--email E] [--family-name N]
                         [--no-proxy] [--no-firewall] [--yes]

  --domain D         public domain for wss:// (empty = plain ws, no TLS)
  --addr HOST:PORT   relay listen address (default 127.0.0.1:8770 behind a proxy,
                     0.0.0.0:8770 otherwise)
  --email E          Let's Encrypt account email
  --family-name N    family name shown in status / list-devices
  --no-proxy         don't configure nginx/caddy
  --no-firewall      don't touch ufw/firewalld
  --yes, -y          take every default, ask nothing
  --help, -h         this text
EOF
}
# val NARGS FLAG [VALUE] — a flag needs a value (may be '') that isn't another flag
val() {
    if [ "$1" -lt 2 ] || case "${3-}" in -*) true ;; *) false ;; esac; then
        usage >&2; echo "install-server.sh: $2 needs a value" >&2; exit 2
    fi
}
while [ $# -gt 0 ]; do
    case "$1" in
        --domain)      val $# "$1" "${2-}"; DOMAIN="$2"; shift 2 ;;
        --addr)        val $# "$1" "${2-}"; ADDR="$2"; shift 2 ;;
        --email)       val $# "$1" "${2-}"; EMAIL="$2"; shift 2 ;;
        --family-name) val $# "$1" "${2-}"; FAMILY="$2"; shift 2 ;;
        --no-proxy)    PROXY_CFG=no; shift ;;
        --no-firewall) FW_CFG=no; shift ;;
        --yes|-y)      YES=yes; shift ;;
        -h|--help)     usage; exit 0 ;;
        *) usage >&2; echo "install-server.sh: unknown flag: $1" >&2; exit 2 ;;
    esac
done

# ---- pretty
if [ -t 1 ]; then
    B=$(printf '\033[1m') D2=$(printf '\033[2m') R0=$(printf '\033[0m')
    C_AC=$(printf '\033[38;5;141m') C_CY=$(printf '\033[36m')
    C_GR=$(printf '\033[32m') C_YL=$(printf '\033[33m') C_RD=$(printf '\033[31m')
else
    B='' D2='' R0='' C_AC='' C_CY='' C_GR='' C_YL='' C_RD=''
fi

step() { printf '\n%s  ›%s %s\n' "$C_AC$B" "$R0" "$*"; }
ok()   { printf '%s  ✓%s %s\n' "$C_GR" "$R0" "$*"; }
warn() { printf '%s  !%s %s\n' "$C_YL" "$R0" "$*" >&2; }
die()  { printf '%s  ✗%s %s\n' "$C_RD" "$R0" "$*" >&2; exit 1; }

banner() {
    printf '%s%s' "$B" "$C_AC"
    cat <<'EOF'

   _ __ ___  _   _ _ __ _ __ ___  _   _ _ __
  | '_ ` _ \| | | | '__| '_ ` _ \| | | | '__|
  | | | | | | |_| | |  | | | | | | |_| | |
  |_| |_| |_|\__,_|_|  |_| |_| |_|\__,_|_|
EOF
    printf '%s' "$R0"
    printf '  %srelay installer — private device sync, self-hosted%s\n' "$D2" "$R0"
}

dl() { # dl URL DEST
    if [ -t 1 ]; then curl -fL --connect-timeout 15 --progress-bar "$1" -o "$2"
    else curl -fsSL --connect-timeout 15 "$1" -o "$2"; fi
    _rc=$?
    printf '\n'
    return $_rc
}

# remote_etag URL — last ETag header from a HEAD request, empty on failure
remote_etag() {
    curl -fsSIL --connect-timeout 10 "$1" 2>/dev/null | tr -d '\r' \
        | awk 'tolower($1) == "etag:" {e=$2} END {print e}'
}

# latest_tag — the newest release tag INCLUDING prereleases: the
# /releases/latest endpoint systematically ignores pre-releases, which
# makes alpha channels invisible through it. The API list is ordered
# newest-first, so per_page=1 is the answer. Empty on failure — callers
# fall back to the `latest` redirect (stable-only, better than nothing).
# MURMUR_RELEASE_TAG pins a specific tag when set.
latest_tag() {
    if [ -n "${MURMUR_RELEASE_TAG:-}" ]; then
        printf '%s' "$MURMUR_RELEASE_TAG"
        return
    fi
    curl -fsSL --connect-timeout 10 \
        "https://api.github.com/repos/$REPO/releases?per_page=1" 2>/dev/null \
        | tr -d '\r' | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -1
}

# release_url ASSET — download URL for the asset on the resolved tag
release_url() {
    _tag=$(latest_tag)
    if [ -n "$_tag" ]; then
        printf 'https://github.com/%s/releases/download/%s/%s' "$REPO" "$_tag" "$1"
    else
        printf 'https://github.com/%s/releases/latest/download/%s' "$REPO" "$1"
    fi
}

# dl_cached URL DEST — skip the download when DEST's stored etag
# already matches the remote one; installs atomically otherwise.
dl_cached() {
    _url=$1 _dest=$2 _etagf="$_dest.etag"
    _etag=$(remote_etag "$_url")
    if [ -f "$_dest" ] && [ -n "$_etag" ] && \
       [ "$_etag" = "$(cat "$_etagf" 2>/dev/null)" ]; then
        ok "$_dest — already latest, skipping download"
        return 0
    fi
    # a failed/partial download must never reach DEST — drop the staging file
    if ! dl "$_url" "$_dest.new"; then rm -f "$_dest.new"; return 1; fi
    if ! install -m 755 "$_dest.new" "$_dest"; then rm -f "$_dest.new"; return 1; fi
    rm -f "$_dest.new"
    if [ -n "$_etag" ]; then printf '%s' "$_etag" > "$_etagf"; fi
    ok "$_dest"
}

# -r/-w on the device node always pass (it's 0666) — the real test is
# whether it OPENS (ENXIO without a controlling terminal). `true` not `:`:
# a failed redirect on a special builtin/compound cmd is fatal in POSIX sh,
# while `true` just returns non-zero. 2>/dev/null first so the error is muted
have_tty() { true 2>/dev/null < /dev/tty; }

# ---- validators: print a friendly hint to stderr, return 1 on bad input
v_domain() {
    [ -z "$1" ] && return 0
    printf '%s' "$1" | grep -Eq '^([A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.)+[A-Za-z]{2,63}$' && return 0
    printf '  %s✗%s expected a domain like relay.example.com (or empty)\n' "$C_RD" "$R0" >&2
    return 1
}

v_addr() {
    case "$1" in
        \[*\]:*) host=${1%\]:*}; host=${host#\[}; port=${1##*:} ;;   # [v6]:port
        *:*)     host=${1%:*};   port=${1##*:} ;;          # host:port / v4:port
        *)       host=""; port="" ;;
    esac
    [ -n "$host" ] || {
        printf '  %s✗%s expected HOST:PORT — e.g. 127.0.0.1:8770\n' "$C_RD" "$R0" >&2; return 1; }
    case "$port" in
        ''|*[!0-9]*) printf '  %s✗%s port must be a number — e.g. 127.0.0.1:8770\n' "$C_RD" "$R0" >&2; return 1 ;;
    esac
    [ "$port" -ge 1 ] && [ "$port" -le 65535 ] && return 0
    printf '  %s✗%s port must be between 1 and 65535\n' "$C_RD" "$R0" >&2
    return 1
}

v_email() {
    [ -z "$1" ] && return 0
    printf '%s' "$1" | grep -Eq '^[^@[:space:]]+@[^@[:space:]]+\.[A-Za-z]{2,}$' && return 0
    printf '  %s✗%s that does not look like an email — e.g. you@example.com (or empty)\n' "$C_RD" "$R0" >&2
    return 1
}

# ask VALIDATOR DEFAULT PROMPT — re-asks until valid; --yes/non-tty = DEFAULT.
ask() {
    _v=$1
    while :; do
        if [ -n "$YES" ] || ! have_tty; then echo "$2"; return; fi
        printf '\n' > /dev/tty
        printf '%s  ?%s %s %s[%s]%s\n' "$C_CY" "$R0" "$3" "$D2" "${2:-—}" "$R0" > /dev/tty
        printf '%s  ›%s ' "$C_AC" "$R0" > /dev/tty
        read -r _a < /dev/tty || _a=""
        _a=${_a:-$2}
        if [ -z "$_v" ] || "$_v" "$_a"; then echo "$_a"; return; fi
    done
}

# askyn DEFAULT PROMPT — re-asks until y/n; empty = DEFAULT.
askyn() {
    while :; do
        _a=$(ask "" "$1" "$2 (y/n)")
        case "$_a" in
            y|Y|yes) return 0 ;;
            n|N|no)  return 1 ;;
            "")      [ "$1" = "y" ]; return ;;
            *)       printf '  %s✗%s answer y or n (Enter = %s)\n' "$C_RD" "$R0" "$1" > /dev/tty ;;
        esac
    done
}

# fw_open PORT — ufw / firewalld / print the nft rule for the rest.
fw_open() {
    port=$1
    if command -v ufw >/dev/null 2>&1; then
        if ufw status 2>/dev/null | grep -q "^$port/tcp"; then
            ok "ufw: $port/tcp already open"
        else
            # shellcheck disable=SC2015 # ok() never fails, so || only catches the rule
            ufw allow "$port/tcp" >/dev/null && ok "ufw: $port/tcp allowed" || \
                warn "ufw allow $port/tcp failed"
        fi
    elif command -v firewall-cmd >/dev/null 2>&1; then
        if firewall-cmd --query-port="$port/tcp" >/dev/null 2>&1; then
            ok "firewalld: $port/tcp already open"
        else
            # shellcheck disable=SC2015 # ok() never fails, so || only catches the rule
            firewall-cmd --permanent --add-port="$port/tcp" >/dev/null && \
                firewall-cmd --reload >/dev/null && ok "firewalld: $port/tcp allowed" || \
                warn "firewalld rule for $port/tcp failed"
        fi
    elif command -v nft >/dev/null 2>&1; then
        warn "nftables: open $port/tcp — nft add rule inet filter input tcp dport $port accept"
    elif command -v iptables >/dev/null 2>&1; then
        warn "iptables: open $port/tcp — iptables -A INPUT -p tcp --dport $port -j ACCEPT"
    else
        warn "no firewall tool found — open $port/tcp manually if needed"
    fi
}

banner
[ "$(id -u)" -eq 0 ] || die "needs root — run: curl -fsSL ... | sudo sh"

if ! have_tty; then
    warn "no tty — running non-interactive: every question takes its default"
    warn "re-run in a real terminal to be asked, or steer with flags (--domain/--addr/--no-proxy/--no-firewall)"
    printf '\n' >&2
fi

# ---- questions first, so failures don't waste the user's time
if [ -z "$DOMAIN" ] && [ "$PROXY_CFG" != "no" ]; then
    DOMAIN=$(ask v_domain "" "public domain for the wss endpoint (empty = plain ws, no TLS)")
fi

# Proxy detection: prefer what's already installed. nginx needs certbot
# for TLS; caddy issues certs itself.
PROXY=""
if [ -n "$DOMAIN" ] && [ "$PROXY_CFG" != "no" ]; then
    if command -v nginx >/dev/null 2>&1; then found=nginx
    elif command -v caddy >/dev/null 2>&1; then found=caddy
    else found=""
    fi
    if [ -n "$found" ]; then
        askyn y "configure $found as TLS proxy for $DOMAIN?" && PROXY=$found || PROXY=none
    else
        warn "no nginx/caddy found — relay stays plain ws, TLS is on you"
        PROXY=none
    fi
    [ "$PROXY" = "none" ] && \
        warn "no TLS proxy configured — the endpoint will be ws://, not wss://"
fi

case "$PROXY" in
    nginx|caddy) ADDR=$(ask v_addr "127.0.0.1:8770" "relay listen address (localhost — proxy terminates TLS)") ;;
    *)           ADDR=$(ask v_addr "0.0.0.0:8770" "relay listen address") ;;
esac

if [ -z "$FAMILY" ]; then
    FAMILY=$(ask "" "" "family name — shown in list-devices/status (optional)")
fi

# flag-supplied values are validated too (interactive answers already are)
v_domain "$DOMAIN" || exit 1
v_addr "$ADDR"     || exit 1
v_email "$EMAIL"   || exit 1
# a | in the family name would split the summary box (it IFSes on |)
FAMILY=$(printf '%s' "$FAMILY" | tr '|' ' ')

# ---- binary
case "$(uname -m)" in
    x86_64)        TARGET=x86_64-unknown-linux-musl ;;
    aarch64|arm64) TARGET=aarch64-unknown-linux-musl ;;
    *) die "unsupported arch: $(uname -m)" ;;
esac

URL=$(release_url "murmurs-$TARGET")
step "murmurs binary ($TARGET)"
dl_cached "$URL" "$PREFIX/murmurs" || \
    die "download failed: $URL — check the network and that the release ships murmurs-$TARGET"
# a typo'd command is harmless on every murmurs version; exit ≥126
# means the binary itself can't execute on this box
_rc=0; "$PREFIX/murmurs" __probe >/dev/null 2>&1 || _rc=$?
[ "$_rc" -lt 126 ] || die "$PREFIX/murmurs can't execute here (exit $_rc) — wrong arch or noexec $PREFIX?"

# ---- PATH: the binary must be invocable by name, not just by path —
# every hint this installer prints says `murmurs ...`, and on minimal
# server images /usr/local/bin is outside the default PATH, leaving the
# user with a relay they can't administer.
case ":$PATH:" in
    *":$PREFIX:"*) : ;;
    *)
        if [ -d /usr/bin ] && case ":$PATH:" in *":/usr/bin:"*) true ;; *) false ;; esac; then
            if [ ! -e /usr/bin/murmurs ] || \
               [ "$(readlink -f /usr/bin/murmurs 2>/dev/null)" = "$PREFIX/murmurs" ]; then
                ln -sf "$PREFIX/murmurs" /usr/bin/murmurs
                ok "PATH: $PREFIX not in PATH — symlinked /usr/bin/murmurs → $PREFIX/murmurs"
            elif [ -e /usr/bin/murmurs ]; then
                warn "PATH: $PREFIX not in PATH and /usr/bin/murmurs exists — not touching it;"
                warn "  invoke the binary by full path: $PREFIX/murmurs"
            fi
        else
            warn "PATH: $PREFIX is not in PATH — invoke the binary by full path: $PREFIX/murmurs"
            warn "  or add it permanently:  echo 'export PATH=$PREFIX:\$PATH' >> /etc/profile.d/murmur.sh"
        fi ;;
esac

# ---- proxy config + TLS
case "$PROXY" in
    nginx)
        step "nginx vhost for $DOMAIN"
        # Debian-layout (sites-available/enabled) vs conf.d (RHEL/Arch/default)
        if [ -d /etc/nginx/sites-available ] && [ -d /etc/nginx/sites-enabled ]; then
            vh="/etc/nginx/sites-available/$DOMAIN"
            en="/etc/nginx/sites-enabled/$DOMAIN"
        else
            vh="/etc/nginx/conf.d/$DOMAIN.conf"
            en=""
        fi
        vh_tmp=$(mktemp)
        cat > "$vh_tmp" <<EOF
server {
    server_name $DOMAIN;
    location / {
        proxy_pass http://$ADDR;
        proxy_http_version 1.1;
        # Cloudflare strips Upgrade to origin — hardcode it (WS-only vhost).
        proxy_set_header Upgrade "websocket";
        proxy_set_header Connection "upgrade";
        proxy_read_timeout 86400s;
        proxy_send_timeout 86400s;
    }
    listen 80;
    listen [::]:80;
}
EOF
        if cmp -s "$vh_tmp" "$vh" 2>/dev/null; then
            rm -f "$vh_tmp"
            ok "$vh unchanged"
        else
            mkdir -p "$(dirname "$vh")"
            mv "$vh_tmp" "$vh"
            [ -n "$en" ] && ln -sf "$vh" "$en"
            if nginx -t && systemctl reload nginx; then
                ok "$vh enabled"
            else
                warn "nginx -t failed — vhost written but not enabled; fix nginx and reload manually"
            fi
        fi

        if ! command -v certbot >/dev/null 2>&1; then
            if command -v apt-get >/dev/null 2>&1 && \
               askyn y "certbot not installed — install certbot + nginx plugin via apt?"; then
                if apt-get update -qq && \
                   DEBIAN_FRONTEND=noninteractive apt-get install -y -qq certbot python3-certbot-nginx >/dev/null; then
                    ok "certbot installed"
                else
                    warn "apt install of certbot failed"
                fi
            fi
        fi
        if command -v certbot >/dev/null 2>&1; then
            if askyn y "issue/install a Let's Encrypt cert for $DOMAIN via certbot?"; then
                if [ -z "$EMAIL" ]; then
                    EMAIL=$(ask v_email "" "email for Let's Encrypt (empty = --register-unsafely-without-email)")
                fi
                [ -n "$EMAIL" ] && ef="--email $EMAIL" || ef="--register-unsafely-without-email"
                # shellcheck disable=SC2086 # ef expands into either one or two certbot flags
                if certbot --nginx -d "$DOMAIN" --non-interactive --agree-tos $ef --redirect; then
                    ok "https://$DOMAIN — certificate installed"
                else
                    warn "certbot failed — run it manually: certbot --nginx -d $DOMAIN"
                fi
            else
                warn "skipping TLS — vhost stays on :80; add the cert yourself when ready"
            fi
        else
            warn "no certbot — get the cert yourself, then add 443 to $vh"
        fi
        ;;
    caddy)
        step "caddy site for $DOMAIN"
        cf="/etc/caddy/Caddyfile"
        # domain-as-regex: escape dots, require a boundary so "example.com"
        # doesn't match "myexample.com" — and only anchored site lines count
        dom_esc=$(printf '%s' "$DOMAIN" | sed 's/\./\\./g')
        if ! grep -Eq "^${dom_esc}([[:space:]{}]|$)" "$cf" 2>/dev/null; then
            mkdir -p "$(dirname "$cf")"
            cat >> "$cf" <<EOF

$DOMAIN {
    reverse_proxy $ADDR
}
EOF
        fi
        if systemctl reload caddy 2>/dev/null || caddy reload --config "$cf" 2>/dev/null; then
            ok "https://$DOMAIN — caddy issues the cert itself"
        else
            warn "caddy reload failed — site appended to $cf but not live; run: systemctl reload caddy"
        fi
        ;;
esac

# ---- firewall: only what actually needs an opening
if [ "$FW_CFG" != "no" ]; then
    case "$PROXY" in
        nginx|caddy)
            if askyn y "open 80+443/tcp in the firewall (proxy needs them from outside)?"; then
                fw_open 80; fw_open 443
            fi ;;
    esac
    case "$ADDR" in
        127.0.0.1:*|localhost:*|\[::1\]:*) : ;;   # localhost — nothing to open
        *)
            port=${ADDR##*:}
            if askyn y "open $port/tcp in the firewall (relay listens on $ADDR)?"; then
                fw_open "$port"
            fi ;;
    esac
fi

# ---- systemd unit + start (idempotent)
step "systemd service"
was_active=""
if systemctl is-active --quiet murmurs 2>/dev/null; then was_active=yes; fi
# upgrade path: the unit used to be murmur-server.service
if [ -f /etc/systemd/system/murmur-server.service ]; then
    systemctl disable --now murmur-server 2>/dev/null || true
    rm -f /etc/systemd/system/murmur-server.service
    systemctl daemon-reload || true
    was_active=yes
fi
_rc=0
if [ -n "$FAMILY" ]; then
    _out=$("$PREFIX/murmurs" install --addr "$ADDR" --family-name "$FAMILY" 2>&1) || _rc=$?
else
    _out=$("$PREFIX/murmurs" install --addr "$ADDR" 2>&1) || _rc=$?
fi
if [ "$_rc" -ne 0 ]; then
    printf '%s\n' "$_out" >&2
    die "murmurs install failed — details above; logs: journalctl -u murmurs -n 50"
fi
# enable --now only starts an inactive unit — restart when upgrading in place
if [ -n "$was_active" ]; then
    systemctl restart murmurs || die "murmurs failed to restart — journalctl -u murmurs -n 50"
fi
if systemctl is-active --quiet murmurs 2>/dev/null; then
    ok "murmurs.service enabled + started ($ADDR)"
else
    warn "murmurs.service is not running — check: journalctl -u murmurs -n 50"
fi

# the CLI is authoritative; journald scrape is only a fallback (it races
# the journal flush and is empty entirely on non-journald logging setups).
# the admin socket takes a beat after enable --now — retry briefly.
code=""; _i=0
while [ $_i -lt 5 ] && [ -z "$code" ]; do
    out=$("$PREFIX/murmurs" bootstrap-code 2>/dev/null \
        | sed "s/$(printf '\033')\\[[0-9;]*m//g" || true)
    code=$(printf '%s' "$out" | grep -oE '[A-Z0-9]{4}-[A-Z0-9]{4}' | head -1 || true)
    [ -n "$code" ] && break
    printf '%s' "$out" | grep -q 'no bootstrap' && break   # family exists — no point retrying
    sleep 1; _i=$((_i + 1))
done
if [ -z "$code" ]; then
    code=$(journalctl -u murmurs -n 30 --no-pager 2>/dev/null \
        | grep -o 'bootstrap code: [0-9A-Z-]*' | tail -1 || true)
fi

# endpoint must reflect what actually got configured: wss only exists when
# a proxy was set up; otherwise the relay speaks plain ws on its own addr
case "$PROXY" in
    nginx|caddy) EP="wss://$DOMAIN" ;;
    *) case "$ADDR" in
           127.0.0.1:*|localhost:*|\[::1\]:*) EP="ws://$ADDR" ;;
           *) if [ -n "$DOMAIN" ]; then EP="ws://$DOMAIN:${ADDR##*:}"; else EP="ws://$ADDR"; fi ;;
       esac ;;
esac

# vlen: visible length (strip ANSI escapes, count chars not bytes)
vlen() { printf '%s' "$1" | sed "s/$(printf '\033')\\[[0-9;]*m//g" | wc -m; }

# box LINE... — full frame, auto-width on the longest visible line
box() {
    w=0
    for _l in "$@"; do
        _n=$(vlen "$_l")
        if [ "$_n" -gt "$w" ]; then w=$_n; fi
    done
    bar=""; _i=0; while [ $_i -lt $((w + 2)) ]; do bar="${bar}─"; _i=$((_i + 1)); done
    printf '\n  %s╭%s╮%s\n' "$C_AC" "$bar" "$R0"
    for _l in "$@"; do
        printf '  %s│%s %s%*s %s│%s\n' "$C_AC" "$R0" "$_l" $((w - $(vlen "$_l"))) '' "$C_AC" "$R0"
    done
    printf '  %s╰%s╯%s\n\n' "$C_AC" "$bar" "$R0"
}

lines="${B}murmurs is up${R0}|endpoint    ${C_CY}$EP${R0}"
if [ -n "$FAMILY" ]; then lines="$lines|family      $FAMILY"; fi
if [ -n "$code" ]; then
    short=${code##*bootstrap code: }
    lines="$lines|bootstrap   ${B}${C_GR}$short${R0}  ${D2}(one-shot — first device becomes the founder)${R0}"
    lines="$lines||${B}first laptop:${R0}  murmurd join --server $EP --code $short"
    lines="$lines|${D2}lost the code?  sudo murmurs bootstrap-code  (no sudo once in the murmur group)${R0}"
else
    lines="$lines||family exists — invite new devices via ${B}murmurctl invite${R0}"
fi
OLDIFS=$IFS; IFS='|'; set -f
# shellcheck disable=SC2086 # split lines at | into box arguments; globbing disabled
set -- $lines; set +f; IFS=$OLDIFS
box "$@"
