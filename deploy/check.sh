#!/usr/bin/env bash
# Server health check for MM_hft. Safe to run any time; changes nothing.
#   bash /opt/mm_hft/app/deploy/check.sh
set -uo pipefail
fail=0
ok()   { printf '  \033[32mOK\033[0m    %s\n' "$*"; }
bad()  { printf '  \033[31mFAIL\033[0m  %s\n' "$*"; fail=1; }
note() { printf '  \033[33mWARN\033[0m  %s\n' "$*"; }

echo "Time sync"
if command -v chronyc >/dev/null 2>&1; then
  off=$(chronyc tracking 2>/dev/null | awk '/^System time/ {print $4}')
  if [[ -n "${off:-}" ]] && awk -v o="$off" 'BEGIN{exit !(o < 0.05)}'; then ok "clock within ${off}s of NTP"; else bad "clock offset ${off:-unknown}s (chrony not synced yet? wait a minute)"; fi
else
  bad "chrony not installed"
fi

echo "Exchanges reachable from this server"
probe() { # name url
  local code ms
  read -r code ms < <(curl -s -o /dev/null -m 10 -w '%{http_code} %{time_total}' "$2" 2>/dev/null || echo "000 0")
  ms=$(awk -v t="$ms" 'BEGIN{printf "%.0f", t*1000}')
  case "$code" in
    200) ok "$1 (${ms} ms)";;
    451|403) bad "$1 HTTP $code: blocked from this country; this server cannot get that feed";;
    000) bad "$1 unreachable";;
    *) note "$1 HTTP $code";;
  esac
}
probe "OKX REST"      https://www.okx.com/api/v5/public/time
probe "Binance futures (reference price)" https://fapi.binance.com/fapi/v1/time
probe "Bybit (reference price)"           https://api.bybit.com/v5/market/time

echo "Disk"
avail=$(df -Pm /opt/mm_hft 2>/dev/null | awk 'NR==2{print $4}')
if [[ -n "${avail:-}" && "$avail" -gt 5000 ]]; then ok "${avail} MB free"; else bad "only ${avail:-?} MB free on /opt/mm_hft"; fi

echo "Keys file"
f=/opt/mm_hft/.env
if [[ -f $f ]]; then
  perm=$(stat -c %a "$f")
  [[ "$perm" == "600" ]] && ok ".env is private (600)" || bad ".env permissions are $perm (should be 600): chmod 600 $f"
  grep -q '^TELEGRAM_BOT_TOKEN=' "$f" && ok "Telegram configured" || note "Telegram not configured (add it on the Exchanges page)"
else
  note ".env not created yet"
fi

echo "Services"
if command -v systemctl >/dev/null 2>&1 && systemctl list-unit-files mm-engine.service >/dev/null 2>&1; then
  systemctl is-enabled --quiet mm-engine && ok "mm-engine enabled at boot" || note "mm-engine not enabled"
  systemctl is-active --quiet mm-engine && ok "mm-engine running" || note "mm-engine not running"
  systemctl is-active --quiet mm-backup.timer && ok "daily backup timer active" || note "backup timer not active"
  curl -s -m 3 -o /dev/null http://127.0.0.1:8080/api/engine/status && ok "monitor answering on 127.0.0.1:8080" || note "monitor not answering (engine starting or stopped)"
  if systemctl list-unit-files mm-engine-noref.service 2>/dev/null | grep -q noref; then
    systemctl is-active --quiet mm-engine-noref && ok "side-by-side desk B running (no reference feed)" || note "side-by-side desk B not running"
    curl -s -m 3 -o /dev/null http://127.0.0.1:8081/api/engine/status && ok "desk B monitor answering on 127.0.0.1:8081" || note "desk B monitor not answering"
  fi
  if systemctl list-unit-files mm-engine-ew.service 2>/dev/null | grep -q mm-engine-ew; then
    systemctl is-active --quiet mm-engine-ew && ok "side-by-side desk C running (early warning)" || note "side-by-side desk C not running"
    curl -s -m 3 -o /dev/null http://127.0.0.1:8082/api/engine/status && ok "desk C monitor answering on 127.0.0.1:8082" || note "desk C monitor not answering"
  fi
fi
exit $fail
