//! Solana memecoin copy trading bot.
//!
//! Task layout (all fully async, communicating over channels):
//!
//! ```text
//!  ┌────────────┐  TradeEvent   ┌────────────┐    swaps    ┌──────────────┐
//!  │  monitor   │ ────────────► │  executor  │ ──────────► │ Jito + RPC   │
//!  │ (Geyser    │   mpsc        │ (mirror,   │             └──────────────┘
//!  │  gRPC)     │               │  sign,     │
//!  └────────────┘               │  submit)   │◄─── exits ──┐
//!        ▲                      └────────────┘             │
//!        │ reconnect                  │ positions   ┌────────────┐
//!        └── auto                     ▼             │ risk engine│
//!                                position book ◄────│ (TP/SL/    │
//!                                                   │  trailing) │
//!                                                   └────────────┘
//! ```

mod config;
mod dex;
mod executor;
mod jito;
mod monitor;
mod risk;
mod types;
mod utils;
mod wallet;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use solana_client::nonblocking::rpc_client::RpcClient;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::executor::Executor;
use crate::risk::RiskEngine;
use crate::utils::{lamports_to_sol_str, LAMPORTS_PER_SOL};
use crate::wallet::Wallet;

fn init_tracing(cfg: &Config) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(cfg.log_level.clone()));
    if cfg.log_format.eq_ignore_ascii_case("json") {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .with_current_span(false)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = Arc::new(Config::load().context("loading configuration")?);
    init_tracing(&cfg);

    info!("sol-copy-bot starting");
    info!(
        target_wallet = %cfg.target_wallet,
        copy_sol = %lamports_to_sol_str(cfg.copy_sol_lamports),
        sell_mode = ?cfg.sell_mode,
        slippage_bps = cfg.slippage_bps,
        jito = cfg.jito_enabled,
        dry_run = cfg.dry_run,
        "configuration loaded"
    );
    if cfg.dry_run {
        warn!("DRY_RUN is enabled — transactions will be built and signed but NOT submitted");
    }

    let wallet = Arc::new(Wallet::from_private_key(&cfg.private_key).context("loading wallet")?);
    info!(wallet = %wallet.pubkey(), "trading wallet loaded");

    let rpc = Arc::new(RpcClient::new_with_commitment(
        cfg.rpc_https.clone(),
        cfg.rpc_commitment(),
    ));

    // Sanity-check connectivity and funding before going live.
    match wallet.sol_balance(&rpc).await {
        Ok(balance) => {
            info!(balance_sol = %lamports_to_sol_str(balance), "wallet balance");
            let per_trade = cfg.copy_sol_lamports
                + cfg.jito_tip_lamports
                + LAMPORTS_PER_SOL / 100; // fees + rent headroom
            if balance < per_trade {
                warn!(
                    needed_per_trade = %lamports_to_sol_str(per_trade),
                    "wallet balance may be too low to execute a copy trade"
                );
            }
        }
        Err(e) => warn!(error = %e, "could not fetch wallet balance (RPC problem?)"),
    }

    // Shutdown signal shared by every task.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Background blockhash cache — keeps the hot path RPC-free.
    let blockhash = executor::spawn_blockhash_refresher(rpc.clone(), shutdown_rx.clone());

    let risk = Arc::new(RiskEngine::new(cfg.clone(), rpc.clone()));
    let exec = Arc::new(Executor::new(
        cfg.clone(),
        wallet.clone(),
        rpc.clone(),
        risk.clone(),
        blockhash,
    )?);

    let (event_tx, event_rx) = mpsc::channel(1024);

    let monitor_handle = tokio::spawn(monitor::run(
        cfg.clone(),
        event_tx,
        shutdown_rx.clone(),
    ));
    let executor_handle = tokio::spawn(exec.clone().run(event_rx, shutdown_rx.clone()));
    let price_monitor_handle = tokio::spawn(risk::run_price_monitor(
        risk.clone(),
        exec.clone(),
        shutdown_rx.clone(),
    ));
    let status_handle = tokio::spawn(risk::run_status_logger(risk.clone(), shutdown_rx.clone()));

    info!("all tasks started; press Ctrl-C to stop");
    tokio::signal::ctrl_c().await.context("waiting for ctrl-c")?;
    info!("shutdown signal received; stopping tasks");
    let _ = shutdown_tx.send(true);

    // Give in-flight work a moment to wind down.
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        let _ = monitor_handle.await;
        let _ = executor_handle.await;
        let _ = price_monitor_handle.await;
        let _ = status_handle.await;
    })
    .await;

    info!("goodbye");
    Ok(())
}
