# Stage A setup guide: Tokyo server, step by step

This guide takes a new AWS server in Tokyo to a running Stage A paper-trading desk. Paper trading
means no orders are ever sent: the engine watches live OKX prices and keeps a simulated book.
Allow about 45 minutes, most of it waiting for the program to build.

You will copy commands into a terminal. Copy **one grey box at a time**, paste it, press Enter
and wait for it to finish before the next one.

**What you need**

* The EC2 server in Tokyo (done) and the `.pem` key file AWS gave you when you created it.
* Telegram on your phone.
* **No API keys.** Stage A uses public market data only. See section 9 about Binance keys.

---

## 1. Check the server in the AWS console

Open the AWS console, top-right region **Asia Pacific (Tokyo)**, then **EC2 > Instances** and
click your server. Check:

| Setting | Should be | Where to see it |
|---|---|---|
| Operating system | Ubuntu Server 24.04 LTS | Details tab, "AMI name" |
| Size | 4 vCPU, 8 GB memory or more (e.g. `c7i.xlarge`, `m7i.xlarge`) | "Instance type" |
| Disk | 50 GB or more | Storage tab |
| State | Running | top of the page |

If the disk is smaller: Storage tab > click the volume > **Actions > Modify volume** > 50 > Modify.
Then reboot the server from **Instance state > Reboot**.

## 2. Give the server a fixed IP address

Without this the address changes whenever the server restarts, and later the OKX key (which is
locked to one address) would stop working.

1. **EC2 > Network & Security > Elastic IPs > Allocate Elastic IP address > Allocate.**
2. Select the new address > **Actions > Associate Elastic IP address**.
3. Instance: pick your server > **Associate**.
4. Write the address down. This guide calls it **YOUR-IP** from now on.

## 3. Lock the front door (security group)

1. Click your server > **Security** tab > click the security group name.
2. **Inbound rules** must contain exactly one rule:
   * Type **SSH**, port **22**, source **My IP**.
3. If there is anything else (port 8080, "0.0.0.0/0" on any port other than 22, "All traffic"),
   **Edit inbound rules** and delete it.

The dashboard is never opened to the internet. You reach it through the SSH connection (step 8).

> If you later work from a different place (home vs office), SSH will "time out". Come back here
> and set the SSH rule's source to **My IP** again.

## 4. Connect to the server

**Mac:** open **Terminal** (Applications > Utilities). First make the key private (once only):

```bash
chmod 400 ~/Downloads/YOUR-KEY.pem
```

**Windows:** open **PowerShell** (Start menu, type PowerShell). If ssh later complains that the
key is "UNPROTECTED", run this once:

```powershell
icacls $HOME\Downloads\YOUR-KEY.pem /inheritance:r /grant:r "$($env:USERNAME):R"
```

Then connect (both Mac and Windows; replace the key name and YOUR-IP):

```bash
ssh -i ~/Downloads/YOUR-KEY.pem ubuntu@YOUR-IP
```

The first time it asks "Are you sure you want to continue connecting?": type `yes`.
You are in when the prompt looks like `ubuntu@ip-172-...:~$`. Every command from now on is typed
into this window.

## 5. Confirm the reference exchanges are reachable

This is the reason the server is in Tokyo: it must see Binance and Bybit prices.

```bash
curl -s -o /dev/null -w '%{http_code}\n' https://fapi.binance.com/fapi/v1/time
```

```bash
curl -s -o /dev/null -w '%{http_code}\n' https://api.bybit.com/v5/market/time
```

```bash
curl -s -o /dev/null -w '%{http_code}\n' https://www.okx.com/api/v5/public/time
```

All three must print **200**. If any prints 451 or 403, stop and send me the numbers.

## 6. Download the code

```bash
sudo git clone -b claude/wonderful-bardeen-m7mguq https://github.com/ajoxf/MM_hft.git /opt/mm_hft/app
```

It should end with `Resolving deltas: 100%`. Then:

```bash
sudo git config --global --add safe.directory /opt/mm_hft/app
```

## 7. Install

```bash
sudo /opt/mm_hft/app/deploy/install.sh --region tokyo --capital 300000
```

It works through 7 numbered steps (`== 1/7 ...` to `== 7/7 ...`). Step 3 (building the program)
takes 10 to 15 minutes and prints a lot; that is normal. Do not close the window.

At the end it prints a health check. Expected:

```
Time sync
  OK    clock within 0.0003s of NTP
Exchanges reachable from this server
  OK    OKX REST (40 ms)
  OK    Binance futures (reference price) (20 ms)
  OK    Bybit (reference price) (30 ms)
Disk
  OK    45000 MB free
Keys file
  OK    .env is private (600)
  WARN  Telegram not configured (add it on the Exchanges page)
Services
  OK    mm-engine enabled at boot
  OK    mm-engine running
  OK    daily backup timer active
  OK    monitor answering on 127.0.0.1:8080
```

The Telegram WARN is expected (step 9). If the clock line says FAIL, wait one minute and run
`bash /opt/mm_hft/app/deploy/check.sh` again. Any other FAIL: send me the output.

Three paper desks are now running side by side (section 12a explains why):

* **Desk A** (`mm-engine`): sees Binance and Bybit prices. Dashboard on port 8080.
* **Desk B** (`mm-engine-noref`): identical, but blind to Binance and Bybit. Dashboard on port 8081.
* **Desk C** (`mm-engine-ew`): identical to A plus the **early warning**. Dashboard on port 8082.

The install also measured the delay to OKX from this server and set the paper exchange to it (the
line `round trip to OKX: ... ms`). Send me that line.

## 8. Open the dashboard

Type `exit` to leave the server, then connect again **with the dashboard tunnel**:

```bash
ssh -i ~/Downloads/YOUR-KEY.pem -L 8080:127.0.0.1:8080 -L 8081:127.0.0.1:8081 -L 8082:127.0.0.1:8082 ubuntu@YOUR-IP
```

Keep this window open, and in your browser go to **http://localhost:8080** (desk A). Desk B is at
**http://localhost:8081** and desk C at **http://localhost:8082**.

* **Dashboard**: P&L, pairs, quotes, risk.
* **Exchanges**: press **Test all**. OKX, Binance and Bybit must all be green.

Closing the window only closes the dashboard. The desk keeps running on the server.

## 9. Telegram alerts

1. In Telegram, search **@BotFather** > Start > send `/newbot`. Pick a name (e.g. `MM Tokyo`) and a
   username ending in `bot`. BotFather replies with a **token** (looks like `123456:ABC-...`).
2. Open your new bot (the link BotFather gives) and press **Start**. A bot cannot message you until
   you have messaged it.
3. Search **@userinfobot** > Start. It replies with your **Id** (a number): that is the chat id.
4. In the dashboard: **Exchanges > Telegram**: paste the token and chat id > **Test & save**.
   Your phone gets a test message; only then is it saved.
5. In the server window:

```bash
sudo systemctl restart mm-engine
```

Within a few seconds your phone gets a "started" message from the desk.

## 10. About Binance API keys: do not send them to anyone, including me

* **Stage A does not need them.** The Binance price feed the engine uses is public.
* **Never paste a key or secret into a chat, email or document.** Keys only go into the dashboard's
  Exchanges page (which saves them to a file only the engine can read), and only when a stage needs
  them.
* Binance keys become useful only if we later hedge on Binance (selling ETH on Binance while long
  ETH on OKX). That is a later feature; when it is built the Exchanges page will get a Binance key
  box. Create the key then, with: **Read + Futures trading only, Withdrawals OFF, restricted to
  YOUR-IP**.

The same rules apply to the OKX key at Stage B (demo account first).

## 11. Everyday use

| What | Command (in the server window) |
|---|---|
| Is it healthy? | `bash /opt/mm_hft/app/deploy/check.sh` |
| Binance feed result (A vs B) | `sudo python3 /opt/mm_hft/app/deploy/compare.py` |
| Early warning result (C vs A) | `sudo python3 /opt/mm_hft/app/deploy/compare.py --test ew` |
| Either, last 6 hours only | add `--hours 6` |
| Watch the live log | `journalctl -u mm-engine -f` (Ctrl-C to stop watching) |
| Stop / start desk A | `sudo systemctl stop mm-engine` / `sudo systemctl start mm-engine` |
| Stop / start desk B | `sudo systemctl stop mm-engine-noref` / `sudo systemctl start mm-engine-noref` |
| Stop / start desk C | `sudo systemctl stop mm-engine-ew` / `sudo systemctl start mm-engine-ew` |
| Update to new code | `sudo git -C /opt/mm_hft/app pull && sudo /opt/mm_hft/app/deploy/install.sh --capital 300000` |
| Backups | daily at 00:15 UTC in `/opt/mm_hft/backups/` (14 days kept) |

The desk restarts itself after a crash or a server reboot. Telegram tells you if it stops.

## 12. When something goes wrong

| You see | Meaning | Fix |
|---|---|---|
| `ssh: connect ... Operation timed out` | Your IP changed | Step 3: set the SSH source to My IP again |
| `Permission denied (publickey)` on ssh | Wrong key file or user | Use the `.pem` from AWS and user `ubuntu` |
| `fatal: destination path ... already exists` | Already cloned | Skip to step 7 |
| `http://localhost:8080` does not load | Tunnel window closed, or desk stopped | Reconnect with step 8; run the health check |
| Telegram test fails | Bot never received a message from you | Press Start in your bot (step 9.2) |
| Install stopped with `ERROR:` | It explains why on that line | Send me the last 20 lines |

## 12a. The side-by-side tests: Binance feed (A vs B) and early warning (C vs A)

The first live test (from a server that could not see Binance) lost money because the price
usually moved against us within a second of our quotes filling: faster traders hit our quotes just
before a move. The leading explanation is that they see the move on Binance first. This test checks
that directly instead of assuming it.

* Desk A and desk B trade the **same 10 coins, on the same live OKX data, at the same time, with
  the same spreads and position limits**. The only difference: desk A can see Binance and Bybit prices, desk B cannot.
* Both are paper trading. Telegram alerts come from desk A only.
* Run the comparison any time:

```bash
sudo python3 /opt/mm_hft/app/deploy/compare.py
```

It prints both desks next to each other and a verdict once each desk has 200 quote fills:

| Verdict | Meaning | Next step |
|---|---|---|
| The reference feed HELPS | Price moves after our fills are clearly smaller with Binance | Keep desk A; Stage A pass marks decide the rest |
| No clear difference | Binance is not the main cause | Look at spreads (too tight for the market) and the delay to OKX |
| Does NOT help | Something else is wrong | Stop and review before Stage B |

The key line is **"Price move after 5 s"**: closer to 0 is better. Desk A's must also be smaller
than its **"Edge at our fills"** for the desk to make money.

### The early warning (desk C vs desk A)

The early warning pulls the side of our quotes about to be run over, for 1.5 seconds, when:

* **BTC or ETH moves 5 bps or more within 1 second**: every coin pulls its bids on a drop, its
  asks on a rise (the large caps move together and BTC/ETH usually move first);
* **a burst of one-sided aggressive trading** hits a coin at 6x its normal rate or more: that coin
  pulls the side being hit.

In a 2-hour test without Binance (7 Dec) it cut the price move after our fills from -9.1 to
-5.0 bps and the loss per $1,000 traded roughly in half, but on its own it did not make the desk
profitable. Desk C answers whether it still adds anything once Binance is visible:

```bash
sudo python3 /opt/mm_hft/app/deploy/compare.py --test ew
```

Same table and verdict, with desk C on the left and desk A on the right.

To stop the side-by-side tests and keep only desk A:

```bash
sudo /opt/mm_hft/app/deploy/install.sh --capital 300000 --no-side-by-side
```

## 13. Stage A: 48 hours, then the pass marks

Leave it running for 48 hours, then send me the health check output, the output of
`sudo python3 /opt/mm_hft/app/deploy/compare.py` and of
`sudo python3 /opt/mm_hft/app/deploy/compare.py --test ew`, and a screenshot of desk A's Analysis
page. Stage A passes when:

1. Net P&L is positive **at the normal fee tier** (the Analysis page re-prices at any tier).
2. The 5-second price move after our fills is smaller than the edge we earn on them.
3. The Binance or Bybit reference feed stayed connected.
4. No engine restarts or uncaught data problems.
5. Max drawdown stayed within 1% of capital.
