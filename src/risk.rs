//! Risk management: position book, pre-trade checks, optional on-chain
//! filters, and the take-profit / stop-loss / trailing-stop monitor.
//!
//! Prices for open positions are read straight from pool state (bonding-curve
//! virtual reserves, AMM vault balances, CL sqrt prices) — no third-party
//! price API, no indexer. Trade *detection* never polls; this monitor loop is
//! the only polling component and it only watches positions we already hold.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::{NaiveDate, Utc};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::pubkey::Pubkey;
use tokio::sync::{watch, RwLock};
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::dex::{self, PriceSource};
use crate::executor::Executor;
use crate::types::{ExitReason, Position, TradeEvent};
use crate::utils::{lamports_to_sol_str, raw_to_ui, LAMPORTS_PER_SOL};

struct Book {
    positions: HashMap<Pubkey, Position>,
    /// Realized PnL (lamports) for the current UTC day.
    daily_realized: i64,
    day: NaiveDate,
    /// Realized PnL (lamports) since process start.
    total_realized: i64,
}

pub struct RiskEngine {
    cfg: Arc<Config>,
    rpc: Arc<RpcClient>,
    http: reqwest::Client,
    book: RwLock<Book>,
}

impl RiskEngine {
    pub fn new(cfg: Arc<Config>, rpc: Arc<RpcClient>) -> Self {
        Self {
            cfg,
            rpc,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("http client"),
            book: RwLock::new(Book {
                positions: HashMap::new(),
                daily_realized: 0,
                day: Utc::now().date_naive(),
                total_realized: 0,
            }),
        }
    }

    // =========================================================================
    // Pre-trade checks (in-memory, microseconds)
    // =========================================================================

    pub async fn pre_buy_check(&self, mint: &Pubkey) -> Result<(), String> {
        // Defense in depth: also validated at config load.
        let copy_sol = self.cfg.copy_sol_lamports as f64 / LAMPORTS_PER_SOL as f64;
        if copy_sol > self.cfg.max_position_sol {
            return Err(format!(
                "copy amount {copy_sol} SOL exceeds MAX_POSITION_SOL {}",
                self.cfg.max_position_sol
            ));
        }
        if self.cfg.blacklist_mints.contains(mint) {
            return Err("mint is blacklisted".into());
        }
        if !self.cfg.whitelist_mints.is_empty() && !self.cfg.whitelist_mints.contains(mint) {
            return Err("mint not in whitelist".into());
        }

        let book = self.book.read().await;
        if book.positions.contains_key(mint) {
            return Err("position already open for this mint".into());
        }
        if book.positions.len() >= self.cfg.max_open_positions {
            return Err(format!(
                "max open positions reached ({})",
                self.cfg.max_open_positions
            ));
        }
        let max_daily_loss_lamports = (self.cfg.max_daily_loss_sol * LAMPORTS_PER_SOL as f64) as i64;
        if book.day == Utc::now().date_naive() && book.daily_realized <= -max_daily_loss_lamports {
            return Err(format!(
                "daily loss limit hit ({} SOL realized today)",
                book.daily_realized as f64 / 1e9
            ));
        }
        Ok(())
    }

    // =========================================================================
    // Optional RPC-backed filters (only run when configured)
    // =========================================================================

    pub async fn run_filters(&self, ev: &TradeEvent) -> Result<(), String> {
        if let Some(min_liquidity_sol) = self.cfg.min_liquidity_sol {
            let liquidity = self.pool_sol_liquidity(ev).await;
            match liquidity {
                Some(lamports) => {
                    let sol = lamports as f64 / LAMPORTS_PER_SOL as f64;
                    if sol < min_liquidity_sol {
                        return Err(format!(
                            "liquidity {sol:.3} SOL below minimum {min_liquidity_sol}"
                        ));
                    }
                }
                None => warn!(mint = %ev.mint, "liquidity filter: could not read pool; allowing"),
            }
        }

        if let Some(min_mcap_sol) = self.cfg.min_market_cap_sol {
            match self.rpc.get_token_supply(&ev.mint).await {
                Ok(supply) => {
                    if let Ok(raw) = supply.amount.parse::<u64>() {
                        let mcap_sol =
                            raw as f64 * ev.observed_price() / LAMPORTS_PER_SOL as f64;
                        if mcap_sol < min_mcap_sol {
                            return Err(format!(
                                "market cap {mcap_sol:.1} SOL below minimum {min_mcap_sol}"
                            ));
                        }
                    }
                }
                Err(e) => warn!(mint = %ev.mint, error = %e, "market-cap filter: supply fetch failed; allowing"),
            }
        }

        if let Some(min_holders) = self.cfg.min_holder_count {
            match self.holder_count(&ev.mint, min_holders).await {
                Some(count) if count < min_holders => {
                    return Err(format!("holder count {count} below minimum {min_holders}"));
                }
                Some(_) => {}
                None => warn!(
                    mint = %ev.mint,
                    "holder filter needs a Helius RPC (getTokenAccounts); allowing"
                ),
            }
        }
        Ok(())
    }

    /// SOL-side pool liquidity in lamports.
    async fn pool_sol_liquidity(&self, ev: &TradeEvent) -> Option<u64> {
        if let Some(PriceSource::BondingCurve(curve)) = dex::price_source(&ev.template) {
            let account = self.rpc.get_account(&curve).await.ok()?;
            return dex::pumpfun::bonding_curve_sol_liquidity(&account.data);
        }
        let (a, b) = dex::liquidity_vaults(&ev.template)?;
        let accounts = self.rpc.get_multiple_accounts(&[a, b]).await.ok()?;
        dex::vault_pair_sol_liquidity(
            accounts[0].as_ref().map(|acc| acc.data.as_slice()),
            accounts[1].as_ref().map(|acc| acc.data.as_slice()),
        )
    }

    /// Count holders via the Helius `getTokenAccounts` DAS method, paging just
    /// far enough to answer "are there at least `needed` holders?".
    async fn holder_count(&self, mint: &Pubkey, needed: u64) -> Option<u64> {
        let mut count = 0u64;
        for page in 1..=10u32 {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getTokenAccounts",
                "params": { "mint": mint.to_string(), "page": page, "limit": 1000 }
            });
            let resp: serde_json::Value = self
                .http
                .post(&self.cfg.rpc_https)
                .json(&body)
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            if resp.get("error").is_some() {
                return None; // method unsupported by this RPC
            }
            let batch = resp
                .pointer("/result/token_accounts")?
                .as_array()?
                .len() as u64;
            count += batch;
            if count >= needed || batch < 1000 {
                break;
            }
        }
        Some(count)
    }

    // =========================================================================
    // Position book
    // =========================================================================

    pub async fn open_position(&self, position: Position) {
        let mut book = self.book.write().await;
        book.positions.insert(position.mint, position);
    }

    pub async fn get_position(&self, mint: &Pubkey) -> Option<Position> {
        self.book.read().await.positions.get(mint).cloned()
    }

    pub async fn mark_exiting(&self, mint: &Pubkey, exiting: bool) {
        if let Some(p) = self.book.write().await.positions.get_mut(mint) {
            p.exiting = exiting;
        }
    }

    /// Record a (partial) sell. Returns `(position_closed, realized_lamports)`.
    /// Proceeds are the slippage-bounded estimate from the swap — exact to
    /// within slippage; noted as an estimate in the docs.
    pub async fn apply_sell(&self, mint: &Pubkey, tokens_sold: u64, lamports_received: u64) -> (bool, i64) {
        let mut book = self.book.write().await;
        let Some(position) = book.positions.get_mut(mint) else {
            return (true, 0);
        };
        let sold = tokens_sold.min(position.size_raw);
        let portion = if position.size_raw == 0 {
            1.0
        } else {
            sold as f64 / position.size_raw as f64
        };
        let cost_removed = (position.cost_lamports as f64 * portion) as u64;
        let realized = lamports_received as i64 - cost_removed as i64;

        position.size_raw -= sold;
        position.cost_lamports = position.cost_lamports.saturating_sub(cost_removed);
        position.exiting = false;
        let closed = position.size_raw == 0;
        if closed {
            book.positions.remove(mint);
        }

        book.daily_realized += realized;
        book.total_realized += realized;
        (closed, realized)
    }

    async fn positions_snapshot(&self) -> Vec<Position> {
        self.book.read().await.positions.values().cloned().collect()
    }

    /// Update the latest price for a position and evaluate exit rules.
    /// Priority: stop-loss, then trailing stop, then take-profit.
    async fn update_price_and_evaluate(&self, mint: &Pubkey, price: f64) -> Option<ExitReason> {
        let mut book = self.book.write().await;
        let position = book.positions.get_mut(mint)?;
        position.last_price = price;
        if price > position.high_water {
            position.high_water = price;
        }
        if position.exiting {
            return None;
        }

        let entry = position.entry_price;
        if let Some(sl) = self.cfg.stop_loss_percent {
            if price <= entry * (1.0 - sl / 100.0) {
                return Some(ExitReason::StopLoss);
            }
        }
        if let Some(trail) = self.cfg.trailing_stop_percent {
            if position.high_water > entry && price <= position.high_water * (1.0 - trail / 100.0)
            {
                return Some(ExitReason::TrailingStop);
            }
        }
        if let Some(tp) = self.cfg.take_profit_percent {
            if price >= entry * (1.0 + tp / 100.0) {
                return Some(ExitReason::TakeProfit);
            }
        }
        None
    }

    /// Reset the daily PnL window when the UTC day rolls over.
    async fn roll_day(&self) {
        let today = Utc::now().date_naive();
        let mut book = self.book.write().await;
        if book.day != today {
            info!(
                previous_day = %book.day,
                realized_sol = format!("{:+.6}", book.daily_realized as f64 / 1e9),
                "daily PnL window reset"
            );
            book.day = today;
            book.daily_realized = 0;
        }
    }
}

// =============================================================================
// Background loops
// =============================================================================

/// Price monitor: drives take-profit / stop-loss / trailing-stop exits.
pub async fn run_price_monitor(
    risk: Arc<RiskEngine>,
    executor: Arc<Executor>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(Duration::from_millis(risk.cfg.price_poll_ms));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.changed() => { if *shutdown.borrow() { return; } }
            _ = ticker.tick() => {}
        }
        risk.roll_day().await;

        for position in risk.positions_snapshot().await {
            if position.exiting {
                continue;
            }
            let Some(price) =
                dex::fetch_price(&risk.rpc, &position.template, &position.mint).await
            else {
                debug!(mint = %position.mint, "price unavailable this tick");
                continue;
            };
            if let Some(reason) = risk.update_price_and_evaluate(&position.mint, price).await {
                info!(
                    mint = %position.mint,
                    %reason,
                    entry_price = position.entry_price,
                    current_price = price,
                    "risk exit triggered"
                );
                let executor = executor.clone();
                let mint = position.mint;
                tokio::spawn(async move {
                    executor.execute_risk_exit(mint, reason).await;
                });
            }
        }
    }
}

/// Periodic status report: open positions and PnL.
pub async fn run_status_logger(risk: Arc<RiskEngine>, mut shutdown: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(risk.cfg.status_log_secs));
    loop {
        tokio::select! {
            _ = shutdown.changed() => { if *shutdown.borrow() { return; } }
            _ = ticker.tick() => {}
        }
        let positions = risk.positions_snapshot().await;
        let (daily, total) = {
            let book = risk.book.read().await;
            (book.daily_realized, book.total_realized)
        };
        let unrealized: i64 = positions.iter().map(|p| p.unrealized_lamports()).sum();
        info!(
            open_positions = positions.len(),
            daily_realized_sol = format!("{:+.6}", daily as f64 / 1e9),
            total_realized_sol = format!("{:+.6}", total as f64 / 1e9),
            unrealized_sol = format!("{:+.6}", unrealized as f64 / 1e9),
            "status"
        );
        for p in &positions {
            info!(
                mint = %p.mint,
                dex = %p.dex,
                size = %raw_to_ui(p.size_raw, p.decimals),
                cost_sol = %lamports_to_sol_str(p.cost_lamports),
                pnl_percent = format!("{:+.2}", p.unrealized_percent()),
                opened_at = %p.opened_at.format("%H:%M:%S"),
                exiting = p.exiting,
                "  position"
            );
        }
    }
}
