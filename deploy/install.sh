#!/usr/bin/env bash
# MM_hft server install (Ubuntu 22.04 / 24.04). Run as root on a fresh server:
#
#   git clone <repo> /opt/mm_hft/app && sudo /opt/mm_hft/app/deploy/install.sh
#
# What it does (safe to run again; it never overwrites your keys):
#   1. system packages, chrony time sync (signed OKX requests need an accurate clock)
#   2. a dedicated "mm" user that owns /opt/mm_hft; nothing runs as root
#   3. the pinned Rust toolchain and a release build of the engine
#   4. /opt/mm_hft/.env for keys (mode 0600, created empty; fill it on the Exchanges page)
#   5. a systemd service: starts on boot, restarts after a crash, stops cleanly (cancels orders)
#   6. a daily journal backup at 00:15 UTC, kept 14 days
#   7. Stage A settings: paper trading (no orders) on live OKX data, top-10 large caps
#
# Options:
#   --stage a        Stage A paper trading (default). Live trading is never enabled by this script.
#   --region NAME    Label shown on the dashboard and in Telegram (default: tokyo).
#   --capital USD    capital_usd for the risk limits (default: 50000).
#   --no-build       Skip the cargo build (use the existing binary).
#   --no-start       Install everything but do not start the service.
#   --dry-run        Print what would be done; change nothing.
set -Eeuo pipefail

PREFIX=/opt/mm_hft
APP="${MM_APP:-$PREFIX/app}"   # MM_APP: only to test this script against another checkout
MM_USER=mm
STAGE=a
REGION=tokyo
CAPITAL=50000
BUILD=1
START=1
DRY=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --stage) STAGE="$2"; shift 2 ;;
    --region) REGION="$2"; shift 2 ;;
    --capital) CAPITAL="$2"; shift 2 ;;
    --no-build) BUILD=0; shift ;;
    --no-start) START=0; shift ;;
    --dry-run) DRY=1; shift ;;
    -h|--help) sed -n '2,24p' "$0"; exit 0 ;;
    *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
  esac
done

say()  { printf '\n\033[1m== %s\033[0m\n' "$*"; }
warn() { printf '\033[33mWARNING: %s\033[0m\n' "$*" >&2; }
die()  { printf '\033[31mERROR: %s\033[0m\n' "$*" >&2; exit 1; }
run()  { if [[ $DRY -eq 1 ]]; then printf '  [dry-run] %s\n' "$*"; else "$@"; fi; }
# write FILE MODE OWNER < content   (shows the content in dry-run)
write() {
  local file="$1" mode="$2" owner="$3" tmp
  if [[ $DRY -eq 1 ]]; then printf '  [dry-run] write %s (%s %s):\n' "$file" "$mode" "$owner"; sed 's/^/      /'; return; fi
  tmp="$(mktemp)"; cat > "$tmp"
  install -m "$mode" -o "${owner%%:*}" -g "${owner##*:}" "$tmp" "$file"; rm -f "$tmp"
}
as_mm() { run sudo -u "$MM_USER" -H bash -lc "$*"; }

[[ "$STAGE" == "a" ]] || die "only --stage a is supported by this script (live trading is enabled by hand, see deploy/README.md)"
[[ "$CAPITAL" =~ ^[0-9]+$ ]] || die "--capital must be a whole number of USD"
[[ "$REGION" =~ ^[A-Za-z0-9_-]+$ ]] || die "--region: letters, digits, - and _ only"
if [[ $DRY -eq 0 && $EUID -ne 0 ]]; then die "run as root (sudo)"; fi
[[ -f "$APP/Cargo.toml" ]] || die "expected the repository at $APP (git clone it there first)"
if [[ -r /etc/os-release ]]; then
  . /etc/os-release
  [[ "${ID:-}" == "ubuntu" ]] || warn "tested on Ubuntu 22.04/24.04; this is ${PRETTY_NAME:-unknown}"
fi

say "1/7 System packages and time sync"
run env DEBIAN_FRONTEND=noninteractive apt-get update -q
run env DEBIAN_FRONTEND=noninteractive apt-get install -y -q \
  build-essential pkg-config git curl ca-certificates chrony sqlite3 gzip python3 sudo
run systemctl enable --now chrony

say "2/7 Service user and folders"
if ! id "$MM_USER" >/dev/null 2>&1; then
  run useradd --system --create-home --home-dir "$PREFIX/home" --shell /bin/bash "$MM_USER"
fi
for d in "$PREFIX" "$PREFIX/data" "$PREFIX/data/intents" "$PREFIX/logs" "$PREFIX/backups"; do
  run install -d -m 0750 -o "$MM_USER" -g "$MM_USER" "$d"
done
run chown -R "$MM_USER:$MM_USER" "$APP"

say "3/7 Rust toolchain and release build"
if [[ $BUILD -eq 1 ]]; then
  as_mm 'command -v rustup >/dev/null 2>&1 || curl --proto =https --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none'
  # rust-toolchain.toml pins the exact version; cargo installs it on first use.
  as_mm "cd '$APP' && ~/.cargo/bin/cargo build --release -p mm-engine"
else
  echo "  skipped (--no-build)"
fi
[[ $DRY -eq 1 || -x "$APP/target/release/mm-engine" ]] || die "engine binary missing: $APP/target/release/mm-engine"

say "4/7 Key file"
if [[ -f "$PREFIX/.env" ]]; then
  echo "  $PREFIX/.env exists: left untouched"
  run chown "$MM_USER:$MM_USER" "$PREFIX/.env"
  run chmod 0600 "$PREFIX/.env"
else
  write "$PREFIX/.env" 0600 "$MM_USER:$MM_USER" <<'EOF'
# MM_hft keys. Readable only by the mm user. Fill these on the monitor's Exchanges page
# (Test & save), which tests each key before writing it here. Never commit this file.
# OKX key permissions: Read + Trade only (never Withdraw), IP-whitelisted to this server.
EOF
fi

say "5/7 Stage A settings and systemd service"
# Non-secret settings. MM__section__key overrides config/default.yaml.
write "$PREFIX/stage.env" 0644 "root:root" <<EOF
# Stage A: paper trading on live OKX market data. No orders are sent (--exec sim below).
MM_REGION=$REGION
MM__capital_usd=$CAPITAL
MM__universe__mode=majors
MM__universe__majors_count=10
EOF

write /etc/systemd/system/mm-engine.service 0644 "root:root" <<EOF
[Unit]
Description=MM_hft market-making engine (Stage A: paper on live OKX data)
Wants=network-online.target chrony.service
After=network-online.target chrony.service
# Three failed starts within 10 minutes = stop retrying (e.g. it refuses to start on purpose).
StartLimitIntervalSec=600
StartLimitBurst=3

[Service]
Type=simple
User=$MM_USER
Group=$MM_USER
WorkingDirectory=$PREFIX
EnvironmentFile=$PREFIX/stage.env
ExecStart=$APP/target/release/mm-engine --config $APP/config --market okx --pairs 10 --exec sim \\
  --db $PREFIX/data/journal.sqlite --intents $PREFIX/data/intents --logs $PREFIX/logs \\
  --assets $APP/crates/mm-monitor/assets
# SIGTERM: the engine cancels every order and flushes the journal before exiting.
KillSignal=SIGTERM
TimeoutStopSec=30
Restart=on-failure
RestartSec=30
LimitNOFILE=65536
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=$PREFIX
ProtectKernelTunables=true
ProtectControlGroups=true
RestrictSUIDSGID=true

[Install]
WantedBy=multi-user.target
EOF

say "6/7 Daily journal backup (00:15 UTC, 14 days kept)"
write "$PREFIX/backup.sh" 0755 "root:root" <<'EOF'
#!/usr/bin/env bash
# Consistent online copy of the journal (safe while the engine writes), gzipped, 14 days kept.
set -euo pipefail
src=/opt/mm_hft/data/journal.sqlite
dst=/opt/mm_hft/backups/journal-$(date -u +%Y%m%d).sqlite
[[ -f "$src" ]] || { echo "no journal yet"; exit 0; }
sqlite3 "$src" ".backup '$dst'"
[[ "$(sqlite3 "$dst" 'PRAGMA integrity_check;')" == "ok" ]] || { echo "backup failed integrity check" >&2; exit 1; }
gzip -f "$dst"
find /opt/mm_hft/backups -name 'journal-*.sqlite.gz' -mtime +14 -delete
echo "backup ok: $dst.gz"
EOF
write /etc/systemd/system/mm-backup.service 0644 "root:root" <<EOF
[Unit]
Description=MM_hft journal backup

[Service]
Type=oneshot
User=$MM_USER
Group=$MM_USER
ExecStart=$PREFIX/backup.sh
EOF
write /etc/systemd/system/mm-backup.timer 0644 "root:root" <<'EOF'
[Unit]
Description=MM_hft journal backup, daily 00:15 UTC

[Timer]
OnCalendar=*-*-* 00:15:00 UTC
Persistent=true

[Install]
WantedBy=timers.target
EOF
run systemctl daemon-reload
run systemctl enable mm-engine.service mm-backup.timer
run systemctl start mm-backup.timer

say "7/7 Checks"
if [[ $DRY -eq 0 ]]; then
  bash "$APP/deploy/check.sh" || warn "some checks failed: read the lines above before relying on this server"
fi
if [[ $START -eq 1 ]]; then
  run systemctl restart mm-engine.service
  echo "  engine started (paper trading). Follow it with: journalctl -u mm-engine -f"
else
  echo "  not started (--no-start). Start with: systemctl start mm-engine"
fi

cat <<EOF

Done. Next steps:
  1. Open the monitor from your own computer through an SSH tunnel (it never listens publicly):
       ssh -L 8080:127.0.0.1:8080 <you>@<this-server>
     then browse to http://localhost:8080
  2. On the Exchanges page: Test everything; Binance and Bybit must now show OK.
     Add the Telegram bot token + chat id (Test & save), then: sudo systemctl restart mm-engine
  3. Leave Stage A running for 48 hours, then compare with the pass marks in deploy/README.md.
EOF
