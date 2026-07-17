# sol-copy-bot — High-Speed Solana Copy Trading Bot

A production-ready, ultra-low-latency copy trading bot for Solana memecoins,
written in Rust on the Tokio async runtime.

The bot monitors a target wallet in real time over **Yellowstone Geyser gRPC**
(no polling anywhere on the detection path) and mirrors its trades with a
fixed SOL amount, executing **directly against the DEX** the target used —
pump.fun, PumpSwap, Raydium (AMM v4 / CPMM / CLMM), Meteora (DLMM / Dynamic
AMM / DAMM v2) and Orca Whirlpool — with Jito Block Engine submission,
priority fees, and a full risk-management engine (take-profit, stop-loss,
trailing stop, position and daily-loss limits, black/whitelists, optional
liquidity/market-cap/holder filters).

> ⚠️ **Trading memecoins is extremely risky.** This software executes real
> trades with real money, automatically. You are fully responsible for the
> keys you load and the funds you lose. Start with `DRY_RUN=true`, a
> throwaway wallet, and tiny amounts.

---

## Table of contents

1. [Architecture](#architecture)
2. [How latency is minimized](#how-latency-is-minimized)
3. [Supported DEXs](#supported-dexs)
4. [Installation](#installation)
5. [Configuration](#configuration)
6. [Obtaining Helius API keys](#obtaining-helius-api-keys)
7. [Setting up Yellowstone Geyser](#setting-up-yellowstone-geyser)
8. [Running locally](#running-locally)
9. [Running on Ubuntu / a VPS](#running-on-ubuntu--a-vps)
10. [Recommended VPS specifications](#recommended-vps-specifications)
11. [Performance tuning](#performance-tuning)
12. [Risk management](#risk-management)
13. [Reliability behaviour](#reliability-behaviour)
14. [Logging](#logging)
15. [Troubleshooting](#troubleshooting)
16. [Future extensions](#future-extensions)
17. [Project layout](#project-layout)

---

## Architecture

```text
 ┌─────────────┐  TradeEvent   ┌─────────────┐   dual submit   ┌───────────────┐
 │   monitor   │ ────────────► │  executor   │ ──────────────► │ Jito + RPC    │
 │ (Yellowstone│    (mpsc)     │ (mirror,    │                 └───────────────┘
 │  gRPC)      │               │  sign,      │
 └─────────────┘               │  submit)    │ ◄── exits ──┐
       ▲                       └─────────────┘             │
       │ auto-reconnect               │ positions   ┌─────────────┐
       └──────────────                ▼             │ risk engine │
                                position book ◄─────│ TP/SL/trail │
                                                    └─────────────┘
```

Five long-lived async tasks communicate over channels:

| Task | File | Job |
|---|---|---|
| **Monitor** | `src/monitor.rs` | Holds a server-side-filtered Geyser gRPC subscription for the target wallet, parses each transaction into a `TradeEvent`, deduplicates, auto-reconnects with exponential backoff. |
| **Executor** | `src/executor.rs` | Turns events into signed v0 transactions: mirrors the DEX instruction, wraps/unwraps WSOL in-transaction, adds compute-budget + Jito tip, submits to Jito and RPC concurrently, confirms, retries safely. |
| **Blockhash cache** | `src/executor.rs` | Refreshes the recent blockhash every 400 ms so the hot path never waits on RPC. |
| **Risk engine / price monitor** | `src/risk.rs` | Position book, TP/SL/trailing-stop evaluation from on-chain pool state, daily-loss accounting, pre-trade checks and filters. |
| **Status logger** | `src/risk.rs` | Periodic structured report of open positions and PnL. |

The DEX layer (`src/dex/`) contains one module per venue family, each knowing
its programs' instruction encodings, user-account positions, price sources and
buy→sell "flip" rules.

### The core trick: transaction mirroring

Classic copy bots detect a trade, then spend several RPC round-trips looking
up the pool, vaults, tick arrays, bin arrays, fee accounts… before they can
build their own swap. This bot doesn't. The target's transaction — delivered
by Geyser with all address-lookup-table accounts already resolved — *is* the
pool lookup:

1. The parser classifies the trade from the target's pre/post balance deltas
   (robust against aggregators and multi-instruction transactions) and locates
   the concrete DEX swap instruction, outer or inner (CPI).
2. The executor **clones that instruction's account list**, replaces the
   user-specific slots (signer, token accounts, user PDAs such as pump.fun's
   volume accumulator) with our wallet's, and patches the amount fields for
   our fixed size and slippage.
3. Compute-budget, ATA-creation, WSOL wrap/unwrap and Jito tip instructions
   are added around it, and the transaction is signed and fired.

Every pool-side account (tick arrays included) was proven valid by the chain
moments earlier, so the copy executes with **zero RPC calls on the hot path**.

## How latency is minimized

| Source of latency | Mitigation |
|---|---|
| Trade detection | Geyser gRPC push stream at `processed` commitment; server-side filtering on the target account; parsing is in-process (<1 ms). No WebSocket log-subscribes, no polling. |
| Pool discovery | Eliminated entirely — transaction mirroring (see above). |
| Blockhash fetch | Background cache refreshed every 400 ms; hot path reads it from memory. |
| ATA lookups | ATAs are derived locally (pure computation). |
| WSOL handling | Wrap + sync + swap + unwrap happen inside the single swap transaction. |
| Quote/price for slippage | Derived from the *observed execution price* of the copied trade — no quote API. |
| Submission | Concurrent fire to Jito Block Engine (`/api/v1/transactions`) and your RPC with `skip_preflight=true`; the tip instruction rides inside the transaction, so whichever path lands first wins with no duplicate risk. |
| Confirmation | Non-blocking; runs after submission and never delays the next event (bounded concurrency per mint). |

Typical numbers with a good gRPC feed and a co-located VPS: detection <20 ms
after the transaction is processed by the leader, detection→submission in the
low tens of milliseconds, inclusion 1–3 slots with a sensible tip.

## Supported DEXs

| Venue | Program | Buys | Mirror sells | Risk-exit (flip) |
|---|---|---|---|---|
| pump.fun bonding curve | `6EF8rrecthR5…` | ✅ native SOL | ✅ | ✅ |
| PumpSwap AMM | `pAMMBay6oceH…` | ✅ | ✅ | ✅ |
| Raydium AMM v4 | `675kPX9MHTjS…` | ✅ | ✅ | ✅ |
| Raydium CPMM | `CPMMoo8L3F4N…` | ✅ | ✅ | ✅ |
| Raydium CLMM | `CAMMCzo5YL8w…` | ✅ | ✅ | ✅ (reuses entry tick arrays) |
| Meteora DLMM | `LBUZKhRxPF3X…` | ✅ (`swap` + `swap2`) | ✅ | ✅ (reuses entry bin arrays) |
| Meteora Dynamic AMM v1 | `Eo7WjKq67rjJ…` | ✅ | ✅ | ✅ (one pool read for the fee account) |
| Meteora DAMM v2 | `cpamdpZCGKUy…` | ✅ | ✅ | ✅ |
| Orca Whirlpool | `whirLbMiicVd…` | ✅ (`swap` + `swap_v2`) | ✅ | ✅ |

Aggregator-routed trades (e.g. the target used Jupiter) are still copied when
the final hop is one of the venues above — the parser finds the inner CPI.
Only SOL-quoted trades are mirrored; token-for-token swaps are skipped by
design. Jupiter is **never** used for entries; it can optionally serve as an
exit fallback (`JUPITER_FALLBACK=true`) for positions whose venue became
un-tradable after entry (e.g. a bonding curve that migrated).

## Installation

### 1. Install Rust (stable)

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
rustc --version   # 1.79+ required; latest stable recommended
```

### 2. Install build dependencies

Ubuntu / Debian:

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libssl-dev protobuf-compiler
```

macOS:

```bash
xcode-select --install
brew install protobuf
```

> `protobuf-compiler` (`protoc`) is needed to build the Yellowstone gRPC
> proto definitions.

### 3. Clone and build

```bash
git clone <this-repository>
cd sol-copy-bot
cargo build --release
```

The binary lands at `target/release/sol-copy-bot`. For maximum runtime
performance (fat LTO, single codegen unit — slower to compile):

```bash
cargo build --profile maxperf
```

### 4. Configure

```bash
cp .env.example .env
$EDITOR .env        # fill in PRIVATE_KEY, RPC + gRPC endpoints, sizing
```

## Configuration

Every knob lives in `.env` (see the fully commented [`.env.example`](.env.example)).
The essentials:

```env
PRIVATE_KEY=...                    # base58 (Phantom) or JSON array (solana-keygen)
TARGET_WALLET=Hhu1oJftG4CAQzJGT3fYtH6QdDZFVxzn7PK6qe8sqD15

RPC_HTTPS=https://mainnet.helius-rpc.com/?api-key=KEY
GRPC_ENDPOINT=https://your-grpc.helius-rpc.com
GRPC_X_TOKEN=                      # if your provider issues one

COPY_SOL_AMOUNT=0.035              # fixed size per copied buy
SELL_MODE=full                     # full | proportional | percent
SLIPPAGE=15                        # percent

TAKE_PROFIT_PERCENT=10
STOP_LOSS_PERCENT=5
TRAILING_STOP_PERCENT=3
MAX_POSITION_SOL=0.20
MAX_OPEN_POSITIONS=5
MAX_DAILY_LOSS_SOL=1

PRIORITY_FEE=100000                # micro-lamports per CU
COMPUTE_UNIT_LIMIT=1400000
JITO_ENABLED=true
JITO_BLOCK_ENGINE_URL=https://ny.mainnet.block-engine.jito.wtf
JITO_TIP_VALUE=0.001               # SOL

DRY_RUN=true                       # keep true until you trust the setup!
```

Notes:

* **`SELL_MODE`** — `full` dumps the whole position when the target sells;
  `proportional` sells the same *fraction* of our position that the target
  sold of theirs; `percent` always sells `SELL_PERCENT`% of our position.
* **Filters** (`MIN_LIQUIDITY_SOL`, `MIN_MARKET_CAP_SOL`, `MIN_HOLDER_COUNT`)
  each cost one extra RPC round-trip *before* a buy. Leave them empty for the
  lowest latency. The holder filter requires a Helius endpoint (DAS
  `getTokenAccounts`).
* **`DRY_RUN=true`** builds and signs every transaction but never submits —
  the recommended first run. Dry-run does not open (simulated) positions.

## Obtaining Helius API keys

1. Create an account at <https://dashboard.helius.dev>.
2. Create an API key — this immediately gives you:
   * HTTPS RPC: `https://mainnet.helius-rpc.com/?api-key=<KEY>`
   * WebSocket: `wss://mainnet.helius-rpc.com/?api-key=<KEY>`
3. For the gRPC stream, enable **LaserStream** (Yellowstone-compatible
   Geyser gRPC) in the dashboard. You will get a regional endpoint such as
   `https://laserstream-mainnet-ewr.helius-rpc.com`; use it as
   `GRPC_ENDPOINT` and your API key as `GRPC_X_TOKEN`.
4. Pick the region closest to your server (see VPS section) — this is the
   single biggest latency lever.

Free tiers are fine for testing; for production copy trading use a paid plan
with dedicated rate limits, and consider a dedicated node.

## Setting up Yellowstone Geyser

Any Yellowstone-compatible provider works — the bot only needs
`SubscribeRequestFilterTransactions` support:

* **Helius LaserStream** — easiest; see above.
* **Triton One** — commercial Yellowstone gRPC endpoints (`GRPC_X_TOKEN`
  is the access token they issue).
* **Your own node** — run [agave](https://github.com/anza-xyz/agave) with the
  [yellowstone-grpc](https://github.com/rpcpool/yellowstone-grpc) Geyser
  plugin. Minimal plugin config:

```json
{
  "libpath": "target/release/libyellowstone_grpc_geyser.so",
  "grpc": { "address": "0.0.0.0:10000" }
}
```

Then set `GRPC_ENDPOINT=http://<node-ip>:10000` (plain HTTP is supported for
self-hosted nodes; TLS is auto-enabled for `https://` endpoints).

The bot subscribes with `account_include=[TARGET_WALLET]`,
`vote=false, failed=false` at `processed` commitment (configurable via
`GRPC_COMMITMENT`), sends keep-alive pings every 15 s, answers server pings,
and reconnects automatically with exponential backoff (0.5 s → 10 s).

## Running locally

```bash
cp .env.example .env && $EDITOR .env    # set DRY_RUN=true the first time
cargo run --release
```

You should see:

```text
INFO sol-copy-bot starting
INFO configuration loaded target_wallet=Hhu1... copy_sol=0.035000 ...
INFO trading wallet loaded wallet=YourPubkey...
INFO wallet balance balance_sol=0.512345
INFO connecting to geyser gRPC endpoint=https://...
INFO monitoring target wallet target=Hhu1... commitment=processed
INFO all tasks started; press Ctrl-C to stop
```

When the target trades you'll see `trade detected`, then either a `DRY RUN`
line or `transaction submitted` → `transaction confirmed` → `position opened`
with latency figures on every step. Stop with Ctrl-C.

## Running on Ubuntu / a VPS

Everything from [Installation](#installation) applies. For an unattended
production deployment use systemd:

```bash
sudo useradd -r -m -s /usr/sbin/nologin copybot
sudo mkdir -p /opt/sol-copy-bot
sudo cp target/release/sol-copy-bot /opt/sol-copy-bot/
sudo cp .env /opt/sol-copy-bot/.env
sudo chown -R copybot:copybot /opt/sol-copy-bot
sudo chmod 600 /opt/sol-copy-bot/.env
```

`/etc/systemd/system/sol-copy-bot.service`:

```ini
[Unit]
Description=Solana copy trading bot
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=copybot
WorkingDirectory=/opt/sol-copy-bot
ExecStart=/opt/sol-copy-bot/sol-copy-bot
Restart=always
RestartSec=3
# Hardening
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/opt/sol-copy-bot
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now sol-copy-bot
journalctl -u sol-copy-bot -f        # follow logs
```

`Restart=always` plus the bot's internal stream reconnection means the
service self-heals from both process crashes and network incidents.

## Recommended VPS specifications

| Component | Minimum | Recommended |
|---|---|---|
| CPU | 2 vCPU | 4+ dedicated vCPU (AMD EPYC / Intel Ice Lake or newer) |
| RAM | 2 GB | 4–8 GB |
| Disk | 20 GB SSD | 40 GB NVMe (mostly for build artifacts/logs) |
| Network | 1 Gbps | 1–10 Gbps, low-jitter |
| OS | Ubuntu 22.04 LTS | Ubuntu 24.04 LTS |

**Location matters more than size.** Place the VPS in the same metro as your
Geyser/RPC provider and a Jito block-engine region:

* **New York / New Jersey (ewr)** — Helius ewr + `ny.mainnet.block-engine.jito.wtf`
* **Frankfurt (fra)** — Helius fra + `frankfurt.mainnet.block-engine.jito.wtf`
* **Amsterdam / Tokyo / Salt Lake City** — matching Jito regions exist for each

Ping both your gRPC endpoint and the block engine from the box before
committing: 1–2 ms is achievable in-metro and directly shows up in fill
quality.

## Performance tuning

* **Build with `cargo build --profile maxperf`** for fat-LTO binaries.
* **Co-locate** (see above) — network distance dominates everything else.
* **`GRPC_COMMITMENT=processed`** (default) detects 1–2 slots earlier than
  `confirmed`; the trade-off is acting on a fork in rare cases. With
  `failed=false` filtering and slippage limits the risk is bounded to a
  wasted fee.
* **Priority fee / tip**: during hot memecoin launches, `PRIORITY_FEE`
  100k–1M micro-lamports and tips of 0.001–0.005 SOL are common. The tip is
  the stronger lever when submitting through Jito.
* **`COMPUTE_UNIT_LIMIT`**: 1.4M is a safe ceiling; individual swaps rarely
  exceed ~120k CU on pump.fun / ~200k on CL venues. Lowering it (e.g.
  300_000) reduces the priority-fee cost per transaction *and* improves
  scheduling priority.
* **Dedicated RPC**: the blockhash cache, confirmations and price polls are
  light, but shared free-tier RPCs throttle at the worst moments. A dedicated
  or high-tier endpoint removes 429 noise.
* **OS**: enable `chrony` (accurate clocks help you read the latency logs),
  raise `nofile` limits (done in the systemd unit), and avoid CPU-burst
  instance types whose steal time spikes.

## Risk management

All checks run before a buy; the price monitor drives exits afterwards.

| Control | Env var | Behaviour |
|---|---|---|
| Take profit | `TAKE_PROFIT_PERCENT` | Close when price ≥ entry × (1+x%). |
| Stop loss | `STOP_LOSS_PERCENT` | Close when price ≤ entry × (1−x%). |
| Trailing stop | `TRAILING_STOP_PERCENT` | Once above entry, close when price drops x% from its peak. Evaluated before TP so runners are ridden. |
| Max position | `MAX_POSITION_SOL` | Hard cap on SOL allocated per position. |
| Max open positions | `MAX_OPEN_POSITIONS` | New buys rejected at the cap. |
| Daily loss limit | `MAX_DAILY_LOSS_SOL` | Realized-loss circuit breaker per UTC day; trading resumes next day. |
| Blacklist / whitelist | `BLACKLIST_MINTS` / `WHITELIST_MINTS` | Comma-separated mints; whitelist (when non-empty) is exclusive. |
| Liquidity filter | `MIN_LIQUIDITY_SOL` | SOL-side pool reserve (bonding-curve real reserves on pump.fun). |
| Market-cap filter | `MIN_MARKET_CAP_SOL` | supply × observed price, in SOL. |
| Holder filter | `MIN_HOLDER_COUNT` | Helius DAS `getTokenAccounts` page count. |

Exit priority per price tick: **stop-loss → trailing stop → take-profit**.
Positions are marked `exiting` while a sell is in flight so triggers can't
double-fire; a failed exit clears the flag and re-arms on the next tick.

Prices are read directly from on-chain state: bonding-curve virtual reserves,
AMM vault balances, and sqrt-price/active-bin for CLMM/Whirlpool/DLMM. For
concentrated-liquidity venues the *liquidity filter* (vault balances) is an
approximation; prices themselves come from the pool's own price fields.
Realized PnL uses the slippage-bounded proceeds estimate of each sell (exact
to within your slippage setting).

## Reliability behaviour

| Failure | Handling |
|---|---|
| gRPC disconnect / provider restart | Automatic reconnect with exponential backoff (0.5 s → 10 s), keep-alive pings, no user intervention. |
| Duplicate stream events | Signature LRU dedup cache (8192 entries) — each transaction is acted on exactly once, across reconnects. |
| Duplicate buys | Per-mint in-flight guard + one-position-per-mint rule. |
| Blockhash expiration | Detected via `isBlockhashValid`; the transaction is rebuilt and resent **only after** the old hash provably died (no double-execution window), up to `MAX_TX_RETRIES`. |
| RPC failures / rate limits | Blockhash cache logs sparsely and keeps retrying; confirmation polls back off on errors; submissions retry ×3 with backoff (idempotent — same signature). |
| Failed swaps (slippage, curve migrated…) | On-chain error is logged with the program error; buys simply don't open a position; failed exits re-arm and can fall back to Jupiter (`JUPITER_FALLBACK=true`). |
| Partial fills / size drift | Position size is reconciled from the actual post-buy token balance, and sells size from the tracked position, so we never try to sell more than we hold. |
| Target sells while our buy confirms | Copy-sell waits up to 10 s for the position to materialize before giving up. |
| Router/delegate trades (Telegram bots that don't sign as the wallet) | Detected and refused — mirroring another program's PDA accounts would produce invalid transactions. |
| Process crash | systemd `Restart=always`; state is intentionally in-memory only (see Troubleshooting). |

## Logging

Structured logging via `tracing`:

* `LOG_LEVEL` — `trace|debug|info|warn|error` or any `RUST_LOG`-style filter
  (e.g. `info,sol_copy_bot::monitor=debug`). `RUST_LOG` overrides it.
* `LOG_FORMAT=json` emits one JSON object per line (ready for Loki /
  Elasticsearch / CloudWatch); `pretty` is human-friendly.

Logged events include: `trade detected` (side, mint, DEX, amounts, signature,
slot, parse time), `transaction submitted` / `confirmed` (with detect→submit
and detect→confirm latency in ms), `position opened`, `sell executed`
(trigger, proceeds, realized PnL), risk rejections with the exact reason,
stream reconnects, and a periodic `status` report (open positions, daily and
total PnL, unrealized PnL).

## Troubleshooting

**`missing required env var PRIVATE_KEY`** — no `.env` in the working
directory (systemd: `WorkingDirectory` must contain it) or the var is empty.

**`PRIVATE_KEY must decode to a 64-byte secret key`** — you pasted a public
key or a seed phrase. Export the *private key* from your wallet (base58), or
paste the JSON array from `solana-keygen`.

**`geyser stream failed; reconnecting`** — endpoint/token wrong, or the plan
doesn't include gRPC. Test reachability: `grpcurl -H "x-token: <TOKEN>"
<host>:443 list`. If it reconnects repeatedly but works in between, that's
normal provider churn — the backoff handles it.

**`error trying to connect: invalid peer certificate`** — your
`GRPC_ENDPOINT` uses `https://` but a proxy intercepts TLS, or the host only
speaks plain HTTP (self-hosted nodes: use `http://host:10000`).

**Trades detected but every buy fails with a custom program error** — usually
slippage (`0x1771`-style errors on pump.fun/Raydium). Raise `SLIPPAGE`, raise
the tip so you land closer to the copied trade, or accept fewer fills.

**`transaction too large`** — extremely account-heavy CLMM/DLMM routes plus
tip can exceed the 1232-byte packet limit; those trades are skipped and
logged. Rare in practice.

**`confirmation timed out ... verify manually`** — the RPC lost track of the
transaction while its blockhash was still valid. The bot deliberately does
*not* resend (the original might still land). Check the signature in an
explorer; if tokens arrived without a position record, sell manually.

**Buys land but `position opened` shows more tokens than expected** — the
ATA already held dust from earlier manual trading. The bot treats the whole
ATA balance as the position; use a clean trading wallet.

**429 / rate-limit warnings** — upgrade the RPC plan or raise
`PRICE_POLL_MS`; the detection path is unaffected (gRPC push).

**Restart loses open positions** — state is in-memory by design (simplicity
and speed). After a restart the bot no longer manages previously opened
positions; sell them manually or with the target's next sell… and consider
the persistence extension below.

## Future extensions

The module boundaries were chosen to make these straightforward:

* **Multiple target wallets** — subscribe with several `account_include`
  entries and tag `TradeEvent` with the source wallet; per-wallet sizing in
  `Config`.
* **Telegram / Discord notifications** — add a notifier task consuming a
  broadcast channel of trade/PnL events (mirror of the status logger).
* **Position persistence** — serialize the position book to disk (or SQLite)
  on change, reload at startup, and re-attach the price monitor.
* **Dynamic priority fees** — sample `getRecentPrioritizationFees` in the
  blockhash refresher and scale `PRIORITY_FEE` with congestion.
* **Per-DEX quoting for exits** — exact CLMM/DLMM quotes (tick/bin walking)
  instead of last-observed price for `min_out` on risk exits.
* **Wallet analytics** — score target wallets (win rate, hold time) and
  auto-adjust `COPY_SOL_AMOUNT` per signal quality.
* **Bundle submission** — submit buy + exit-guard as a Jito bundle for
  atomic entry+protection.

## Project layout

```text
Cargo.toml
.env.example
src/
    main.rs        # task wiring, startup checks, graceful shutdown
    config.rs      # env config + validation
    monitor.rs     # Yellowstone gRPC stream + transaction parser
    executor.rs    # hot path: mirror → sign → Jito+RPC → confirm
    wallet.rs      # keypair loading, ATA & WSOL instruction helpers
    risk.rs        # position book, TP/SL/trailing, limits, filters
    jito.rs        # Block Engine client + tip accounts
    types.rs       # TradeEvent, SwapTemplate, Position, ...
    utils.rs       # constants, discriminators, dedup cache
    dex/
        mod.rs     # venue dispatch, price sources, patch/flip API
        pumpfun.rs # pump.fun bonding curve + PumpSwap AMM
        raydium.rs # AMM v4, CPMM, CLMM
        meteora.rs # DLMM, Dynamic AMM v1, DAMM v2
        orca.rs    # Whirlpool swap / swap_v2
```

`cargo test` runs the unit suite (instruction encoding, discriminators,
flips, dedup). `cargo build --release` produces the production binary.

---

*This project is provided as-is, without warranty. Nothing here is financial
advice. Comply with your local regulations.*
