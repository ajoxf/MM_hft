# Running MM_hft on a server (Stage A)

Detailed step-by-step version for a first install: [docs/SETUP_STAGE_A.md](../docs/SETUP_STAGE_A.md).

Stage A = paper trading (no orders are ever sent) on live OKX market data, from a server close
to the exchanges, with the Binance/Bybit reference feeds working. It runs the top-10 large caps.

## 1. The server

* Cloud server in **Tokyo** (AWS `ap-northeast-1`): 4 vCPU, 8 GB RAM, 50 GB SSD, Ubuntu 24.04.
* Before installing, confirm from that server that the reference feeds are not blocked:
  `curl -s -o /dev/null -w '%{http_code}\n' https://fapi.binance.com/fapi/v1/time` must print `200`
  (451 or 403 = blocked from that country: pick another region).
* Note the server's public IP: the OKX API key will be whitelisted to it.

## 2. Install

```bash
sudo git clone -b claude/wonderful-bardeen-m7mguq https://github.com/ajoxf/MM_hft.git /opt/mm_hft/app
sudo git config --global --add safe.directory /opt/mm_hft/app
sudo /opt/mm_hft/app/deploy/install.sh --region tokyo --capital 300000
```

It installs packages and time sync, builds the engine, creates the `mm` service user, an empty
private key file `/opt/mm_hft/.env`, the `mm-engine` service (starts on boot, restarts after a
crash, cancels orders on stop) and a daily journal backup. Run it again any time: it never
overwrites the key file. `--dry-run` shows every step without changing anything.

It also starts two more paper desks for the **side-by-side tests**, same pairs and spreads:
`mm-engine-noref` (desk B) cannot see Binance/Bybit (monitor 127.0.0.1:8081, journal
`/opt/mm_hft/data/noref/`) and `mm-engine-ew` (desk C) adds the early warning (monitor
127.0.0.1:8082, journal `/opt/mm_hft/data/ew/`). `sudo python3 /opt/mm_hft/app/deploy/compare.py`
shows whether the reference feed reduces the price move after our fills (A vs B); add `--test ew`
for the early warning (C vs A). `--no-side-by-side` removes desks B and C. The
paper exchange's delay is measured to OKX at install time (`--sim-latency-ms N` to set it).

## 3. Open the monitor

The monitor only listens on the server itself. From your own computer:

```bash
ssh -L 8080:127.0.0.1:8080 <you>@<server-ip>
```

then open http://localhost:8080. On the **Exchanges** page press **Test all**: OKX, Binance and
Bybit must all be OK. Add the Telegram bot token and chat id with **Test & save**, then:

```bash
sudo systemctl restart mm-engine
```

## 4. Everyday commands

| What | Command |
|---|---|
| Is it healthy? | `bash /opt/mm_hft/app/deploy/check.sh` |
| Side-by-side results | `sudo python3 /opt/mm_hft/app/deploy/compare.py` (Binance feed), add `--test ew` (early warning) |
| Live log | `journalctl -u mm-engine -f` |
| Stop (cancels all orders) | `sudo systemctl stop mm-engine` |
| Start | `sudo systemctl start mm-engine` |
| Update to the latest code | `sudo git -C /opt/mm_hft/app pull && sudo /opt/mm_hft/app/deploy/install.sh --capital 300000` |
| Backups | `/opt/mm_hft/backups/journal-YYYYMMDD.sqlite.gz` (14 days) |

## 5. Telegram alerts

Sent automatically once the token and chat id are saved: engine start/stop (with a session
summary), desk halts, trading link down for more than 5 s and restored, every warning from the
risk system (pair auto-drops, stress test, limits), drawdown or daily loss passing 50% and 80% of
its limit, journal problems, and a daily summary at 00:00 UTC. Repeats of the same warning are
collapsed (at most one per 10 minutes, with a count). Telegram cannot send commands to the
engine: a phone message can never trade.

## 6. Stage A pass marks (48 hours)

Stage A passes, and Stage B (OKX demo account) can start, when all of these hold:

1. Net P&L is positive **at the normal fee tier** (the Analysis page re-prices at any tier).
2. The 5-second price move after our quote fills is smaller than the edge at the fill.
3. Binance or Bybit reference feed connected the whole time (no long "no-ref" periods).
4. No stale-data incidents that were not caught, no engine restarts, journal backlog 0.
5. Max drawdown within 1% of capital.

Live trading is never switched on by this script: it needs `mode: live` in the config **and**
`MM_LIVE_CONFIRM=yes`, set by hand after Stages B and C.
