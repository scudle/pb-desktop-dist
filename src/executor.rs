//! Trade execution: builds, signs, submits and confirms copy trades.
//!
//! Hot-path design (target <100ms from detection to submission):
//!
//! * **No RPC on the critical path.** The swap instruction is mirrored from
//!   the target's transaction (see [`crate::monitor`]); the recent blockhash
//!   comes from a background cache refreshed every 400ms; ATAs are derived
//!   locally; WSOL wrapping happens inside the same transaction.
//! * **Dual submission.** Every transaction is sent to the Jito Block Engine
//!   and the regular RPC simultaneously. The Jito tip is an instruction inside
//!   the transaction, so whichever path includes it first wins (identical
//!   signature — no duplicate risk).
//! * **Safe retries.** A transaction is only rebuilt and resent after its
//!   blockhash has provably expired (checked via `isBlockhashValid`), which
//!   guarantees the original can no longer land — eliminating double-buys.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_client::rpc_config::RpcSendTransactionConfig;
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::hash::Hash;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::message::{v0, VersionedMessage};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use solana_sdk::system_instruction;
use solana_sdk::transaction::VersionedTransaction;
use solana_transaction_status::TransactionConfirmationStatus;
use tokio::sync::{mpsc, watch, Mutex, RwLock, Semaphore};
use tracing::{debug, error, info, warn};

use crate::config::{Config, SellMode};
use crate::dex;
use crate::jito::JitoClient;
use crate::risk::RiskEngine;
use crate::types::{ExitReason, Position, Side, SwapAmounts, SwapTemplate, TradeEvent};
use crate::utils::{
    derive_ata, lamports_to_sol_str, raw_to_ui, TOKEN_2022_PROGRAM, TOKEN_PROGRAM, WSOL_MINT,
};
use crate::wallet::{close_account_ix, create_ata_idempotent_ix, sync_native_ix, Wallet};

/// Maximum serialized transaction size (Solana packet limit).
const MAX_TX_SIZE: usize = 1232;

/// Outcome of waiting for a submitted transaction.
enum ConfirmOutcome {
    /// Landed successfully at >= confirmed commitment.
    Landed,
    /// Landed but the program errored.
    Failed(String),
    /// Blockhash expired without inclusion — safe to rebuild and resend.
    Expired,
    /// Hard deadline hit while the blockhash was still valid. NOT safe to
    /// resend (the original could still land); treated as a failure.
    Timeout,
}

pub struct Executor {
    cfg: Arc<Config>,
    wallet: Arc<Wallet>,
    rpc: Arc<RpcClient>,
    jito: Option<JitoClient>,
    risk: Arc<RiskEngine>,
    blockhash: Arc<RwLock<Option<Hash>>>,
    /// Mints with a buy currently in flight (prevents duplicate entries).
    in_flight_buys: Mutex<HashSet<Pubkey>>,
    /// Bounds concurrent trade executions.
    semaphore: Arc<Semaphore>,
    /// HTTP client for the optional Jupiter exit fallback.
    http: reqwest::Client,
}

/// Spawn the background task that keeps a fresh recent blockhash available to
/// the hot path with zero latency cost.
pub fn spawn_blockhash_refresher(
    rpc: Arc<RpcClient>,
    mut shutdown: watch::Receiver<bool>,
) -> Arc<RwLock<Option<Hash>>> {
    let cell: Arc<RwLock<Option<Hash>>> = Arc::new(RwLock::new(None));
    let out = cell.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(400));
        let mut consecutive_errors = 0u32;
        loop {
            tokio::select! {
                _ = shutdown.changed() => { if *shutdown.borrow() { return; } }
                _ = ticker.tick() => {
                    match rpc.get_latest_blockhash().await {
                        Ok(hash) => {
                            *cell.write().await = Some(hash);
                            consecutive_errors = 0;
                        }
                        Err(e) => {
                            consecutive_errors += 1;
                            // Log sparsely — a flapping RPC shouldn't flood the log.
                            if consecutive_errors % 10 == 1 {
                                warn!(error = %e, "blockhash refresh failing");
                            }
                        }
                    }
                }
            }
        }
    });
    out
}

impl Executor {
    pub fn new(
        cfg: Arc<Config>,
        wallet: Arc<Wallet>,
        rpc: Arc<RpcClient>,
        risk: Arc<RiskEngine>,
        blockhash: Arc<RwLock<Option<Hash>>>,
    ) -> Result<Self> {
        let jito = if cfg.jito_enabled {
            Some(JitoClient::new(&cfg.jito_block_engine_url)?)
        } else {
            None
        };
        Ok(Self {
            semaphore: Arc::new(Semaphore::new(cfg.max_concurrent_executions)),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .context("building http client")?,
            cfg,
            wallet,
            rpc,
            jito,
            risk,
            blockhash,
            in_flight_buys: Mutex::new(HashSet::new()),
        })
    }

    /// Consume trade events until shutdown, executing each concurrently
    /// (bounded by `MAX_CONCURRENT_EXECUTIONS`).
    pub async fn run(
        self: Arc<Self>,
        mut rx: mpsc::Receiver<TradeEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        loop {
            tokio::select! {
                _ = shutdown.changed() => { if *shutdown.borrow() { return; } }
                ev = rx.recv() => {
                    let Some(ev) = ev else { return };
                    let exec = self.clone();
                    tokio::spawn(async move {
                        let Ok(_permit) = exec.semaphore.clone().acquire_owned().await else { return };
                        exec.handle_event(ev).await;
                    });
                }
            }
        }
    }

    async fn handle_event(&self, ev: TradeEvent) {
        match ev.side {
            Side::Buy => self.execute_buy(ev).await,
            Side::Sell => self.execute_copy_sell(ev).await,
        }
    }

    // =========================================================================
    // Buys
    // =========================================================================

    async fn execute_buy(&self, ev: TradeEvent) {
        let mint = ev.mint;

        // Fast, purely in-memory risk checks first.
        if let Err(reason) = self.risk.pre_buy_check(&mint).await {
            info!(mint = %mint, %reason, "buy rejected by risk engine");
            return;
        }

        // One in-flight buy per mint.
        {
            let mut guard = self.in_flight_buys.lock().await;
            if !guard.insert(mint) {
                debug!(mint = %mint, "buy already in flight; skipping duplicate");
                return;
            }
        }

        let result = self.try_buy(&ev).await;
        self.in_flight_buys.lock().await.remove(&mint);

        if let Err(e) = result {
            error!(mint = %mint, dex = %ev.dex, error = format!("{e:#}"), "buy failed");
        }
    }

    async fn try_buy(&self, ev: &TradeEvent) -> Result<()> {
        // Optional RPC-backed filters (liquidity / market cap / holders).
        if let Err(reason) = self.risk.run_filters(ev).await {
            info!(mint = %ev.mint, %reason, "buy rejected by pre-trade filter");
            return Ok(());
        }

        let price = ev.observed_price();
        if price <= 0.0 {
            bail!("observed price is zero; cannot size trade");
        }
        let slip = self.cfg.slippage_fraction();
        let in_amount = self.cfg.copy_sol_lamports;
        let est_out = (in_amount as f64 / price) as u64;
        if est_out == 0 {
            bail!("estimated token output is zero");
        }
        let amounts = SwapAmounts {
            in_amount,
            est_out,
            min_out: (est_out as f64 * (1.0 - slip)) as u64,
            max_in: (in_amount as f64 * (1.0 + slip)) as u64,
        };

        // Mirror the target's swap instruction with our accounts and size.
        let mut template = ev.template.clone();
        self.remap_template(&mut template, &ev.mint, &ev.token_program)?;
        let data = dex::patch(&template, &amounts)?;
        let swap_ix = Instruction {
            program_id: template.program_id,
            accounts: template.accounts.clone(),
            data,
        };

        let us = self.wallet.pubkey();
        let native_sol = dex::uses_native_sol(template.dex);
        let mut ixs = self.budget_instructions();
        // The token ATA must exist to receive the buy (idempotent, cheap).
        ixs.push(create_ata_idempotent_ix(&us, &us, &ev.mint, &ev.token_program));
        if !native_sol {
            // Wrap exactly what this venue's encoding can pull.
            let wrap = dex::wrap_amount_for_buy(&template, &amounts);
            let wsol_ata = self.wallet.wsol_ata();
            ixs.push(create_ata_idempotent_ix(&us, &us, &WSOL_MINT, &TOKEN_PROGRAM));
            ixs.push(system_instruction::transfer(&us, &wsol_ata, wrap));
            ixs.push(sync_native_ix(&wsol_ata));
            ixs.push(swap_ix);
            // Unwrap leftovers (and reclaim rent) in the same transaction.
            ixs.push(close_account_ix(&wsol_ata, &us, &us));
        } else {
            ixs.push(swap_ix);
        }
        self.push_tip(&mut ixs);

        let Some(signature) = self
            .sign_send_confirm(&ixs, "buy", &ev.detected_at)
            .await?
        else {
            return Ok(()); // dry run
        };

        // Position sizing: read what actually arrived in our ATA. This also
        // reconciles any difference between estimated and executed fill.
        let size_raw = self
            .token_balance_with_retry(&self.wallet.ata(&ev.mint, &ev.token_program))
            .await
            .unwrap_or(amounts.est_out);
        if size_raw == 0 {
            bail!("buy confirmed but token balance is zero — check {signature} manually");
        }

        let entry_price = in_amount as f64 / size_raw as f64;
        let position = Position {
            mint: ev.mint,
            token_program: ev.token_program,
            decimals: ev.token_decimals,
            dex: ev.dex,
            template: ev.template.clone(), // pristine target-side buy template
            size_raw,
            cost_lamports: in_amount,
            entry_price,
            high_water: entry_price,
            last_price: entry_price,
            exiting: false,
            opened_at: chrono::Utc::now(),
        };
        self.risk.open_position(position).await;

        info!(
            mint = %ev.mint,
            dex = %ev.dex,
            signature = %signature,
            spent_sol = %lamports_to_sol_str(in_amount),
            tokens = %raw_to_ui(size_raw, ev.token_decimals),
            total_latency_ms = ev.detected_at.elapsed().as_millis() as u64,
            "position opened"
        );
        Ok(())
    }

    // =========================================================================
    // Sells
    // =========================================================================

    /// Mirror a sell by the target wallet, using the fresh sell template from
    /// their transaction.
    async fn execute_copy_sell(&self, ev: TradeEvent) {
        // The corresponding buy may still be confirming — wait briefly.
        let deadline = Instant::now() + Duration::from_secs(10);
        let position = loop {
            if let Some(p) = self.risk.get_position(&ev.mint).await {
                break Some(p);
            }
            let buying = self.in_flight_buys.lock().await.contains(&ev.mint);
            if !buying || Instant::now() > deadline {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let Some(position) = position else {
            debug!(mint = %ev.mint, "target sold but we hold no position");
            return;
        };
        if position.exiting {
            info!(mint = %ev.mint, "exit already in flight; ignoring copy-sell");
            return;
        }

        // Size the sell per SELL_MODE.
        let portion = match self.cfg.sell_mode {
            SellMode::Full => 1.0,
            SellMode::Proportional => {
                (ev.token_amount as f64 / ev.target_pre_token_amount.max(1) as f64).min(1.0)
            }
            SellMode::Percent => self.cfg.sell_percent / 100.0,
        };
        let mut tokens = (position.size_raw as f64 * portion) as u64;
        // Avoid leaving unsellable dust behind.
        if tokens as f64 >= position.size_raw as f64 * 0.999 {
            tokens = position.size_raw;
        }
        if tokens == 0 {
            return;
        }

        self.risk.mark_exiting(&ev.mint, true).await;
        let result = self
            .sell_with_template(
                ev.template.clone(),
                &position,
                tokens,
                ev.observed_price(),
                &ExitReason::CopySell.to_string(),
                &ev.detected_at,
            )
            .await;
        if let Err(e) = result {
            error!(mint = %ev.mint, error = format!("{e:#}"), "copy-sell failed");
            // Fallback owns the `exiting` flag from here: it either completes
            // the sell or clears the flag so the risk monitor can retry.
            self.try_jupiter_fallback(&position, tokens).await;
        }
    }

    /// Close a position because a risk rule fired (TP / SL / trailing stop).
    /// The sell instruction is derived by flipping the buy template captured
    /// at entry.
    pub async fn execute_risk_exit(&self, mint: Pubkey, reason: ExitReason) {
        let Some(position) = self.risk.get_position(&mint).await else { return };
        if position.exiting {
            return;
        }
        self.risk.mark_exiting(&mint, true).await;

        let started = Instant::now();
        let price_hint = if position.last_price > 0.0 {
            position.last_price
        } else {
            position.entry_price
        };

        let result = match dex::flip(&position.template, &self.rpc, &mint).await {
            Ok(sell_template) => {
                self.sell_with_template(
                    sell_template,
                    &position,
                    position.size_raw,
                    price_hint,
                    &reason.to_string(),
                    &started,
                )
                .await
            }
            Err(e) => Err(e.context("building exit instruction")),
        };

        if let Err(e) = result {
            error!(mint = %mint, %reason, error = format!("{e:#}"), "risk exit failed");
            // Fallback owns the `exiting` flag from here (see copy-sell path).
            self.try_jupiter_fallback(&position, position.size_raw).await;
        }
    }

    /// Shared sell path. `template` must be a sell-side template still holding
    /// the *target's* user accounts (it is remapped here).
    async fn sell_with_template(
        &self,
        mut template: SwapTemplate,
        position: &Position,
        tokens: u64,
        price_hint: f64,
        label: &str,
        started: &Instant,
    ) -> Result<()> {
        if template.side != Side::Sell {
            bail!("sell_with_template called with a buy template");
        }
        let slip = self.cfg.slippage_fraction();
        let est_out = (tokens as f64 * price_hint) as u64;
        let amounts = SwapAmounts {
            in_amount: tokens,
            est_out,
            min_out: (est_out as f64 * (1.0 - slip)) as u64,
            max_in: u64::MAX,
        };

        self.remap_template(&mut template, &position.mint, &position.token_program)?;
        let data = dex::patch(&template, &amounts)?;
        let swap_ix = Instruction {
            program_id: template.program_id,
            accounts: template.accounts.clone(),
            data,
        };

        let us = self.wallet.pubkey();
        let native_sol = dex::uses_native_sol(template.dex);
        let mut ixs = self.budget_instructions();
        if !native_sol {
            // Proceeds arrive as WSOL — ensure the ATA exists, then unwrap.
            let wsol_ata = self.wallet.wsol_ata();
            ixs.push(create_ata_idempotent_ix(&us, &us, &WSOL_MINT, &TOKEN_PROGRAM));
            ixs.push(swap_ix);
            ixs.push(close_account_ix(&wsol_ata, &us, &us));
        } else {
            ixs.push(swap_ix);
        }
        self.push_tip(&mut ixs);

        let Some(signature) = self.sign_send_confirm(&ixs, label, started).await? else {
            self.risk.mark_exiting(&position.mint, false).await;
            return Ok(()); // dry run
        };

        let (closed, realized) = self
            .risk
            .apply_sell(&position.mint, tokens, est_out)
            .await;
        info!(
            mint = %position.mint,
            dex = %template.dex,
            trigger = label,
            signature = %signature,
            sold_tokens = %raw_to_ui(tokens, position.decimals),
            received_sol_est = %lamports_to_sol_str(est_out),
            realized_pnl_sol = format!("{:+.6}", realized as f64 / 1e9),
            position_closed = closed,
            latency_ms = started.elapsed().as_millis() as u64,
            "sell executed"
        );
        Ok(())
    }

    // =========================================================================
    // Template remapping
    // =========================================================================

    /// Rewrite a captured template so it executes from *our* wallet:
    /// * every occurrence of the target wallet becomes our pubkey (signer),
    /// * the structural user token-account slots become our ATAs,
    /// * user-derived PDAs (pump.fun volume accumulators) are re-derived.
    fn remap_template(
        &self,
        t: &mut SwapTemplate,
        mint: &Pubkey,
        token_program: &Pubkey,
    ) -> Result<()> {
        let target = self.cfg.target_wallet;
        let us = self.wallet.pubkey();
        let roles = dex::roles(t)?;

        // If the instruction's user isn't the target wallet itself, the swap
        // ran through a delegate/router PDA we cannot impersonate.
        if t.accounts[roles.user].pubkey != target {
            bail!(
                "swap user {} is not the target wallet (router/delegate flow); refusing to mirror",
                t.accounts[roles.user].pubkey
            );
        }

        for meta in &mut t.accounts {
            if meta.pubkey == target {
                meta.pubkey = us;
            }
        }
        t.accounts[roles.user] = AccountMeta::new(us, true);

        // Structural token-account slots. Which slot is the SOL side depends
        // on the template's direction.
        let our_token_ata = self.wallet.ata(mint, token_program);
        let our_wsol_ata = self.wallet.wsol_ata();
        let (sol_slot, token_slot) = match t.side {
            Side::Buy => (roles.token_in, roles.token_out),
            Side::Sell => (roles.token_out, roles.token_in),
        };
        if let Some(i) = token_slot {
            t.accounts[i] = AccountMeta::new(our_token_ata, false);
        }
        if let Some(i) = sol_slot {
            t.accounts[i] = AccountMeta::new(our_wsol_ata, false);
        }

        // Belt and suspenders: some venues reference the user's ATAs in more
        // than one slot; replace any leftover occurrences.
        for tp in [*TOKEN_PROGRAM, *TOKEN_2022_PROGRAM] {
            let their_token_ata = derive_ata(&target, mint, &tp);
            for meta in &mut t.accounts {
                if meta.pubkey == their_token_ata {
                    meta.pubkey = our_token_ata;
                }
            }
        }
        let their_wsol = derive_ata(&target, &WSOL_MINT, &TOKEN_PROGRAM);
        for meta in &mut t.accounts {
            if meta.pubkey == their_wsol {
                meta.pubkey = our_wsol_ata;
            }
        }

        dex::remap_user_pdas(t, &target, &us);
        Ok(())
    }

    // =========================================================================
    // Transaction plumbing
    // =========================================================================

    fn budget_instructions(&self) -> Vec<Instruction> {
        vec![
            ComputeBudgetInstruction::set_compute_unit_limit(self.cfg.compute_unit_limit),
            ComputeBudgetInstruction::set_compute_unit_price(self.cfg.priority_fee_microlamports),
        ]
    }

    fn push_tip(&self, ixs: &mut Vec<Instruction>) {
        if self.jito.is_some() && self.cfg.jito_tip_lamports > 0 {
            ixs.push(system_instruction::transfer(
                &self.wallet.pubkey(),
                &JitoClient::random_tip_account(),
                self.cfg.jito_tip_lamports,
            ));
        }
    }

    /// Build, sign, submit and confirm a transaction; rebuilds with a fresh
    /// blockhash if the previous one provably expired without inclusion.
    /// Returns `None` in dry-run mode.
    async fn sign_send_confirm(
        &self,
        ixs: &[Instruction],
        label: &str,
        started: &Instant,
    ) -> Result<Option<Signature>> {
        let payer = self.wallet.pubkey();
        let mut attempt: u32 = 0;

        loop {
            let blockhash = self.wait_for_blockhash().await?;
            let message = v0::Message::try_compile(&payer, ixs, &[], blockhash)
                .context("compiling transaction message")?;
            let tx =
                VersionedTransaction::try_new(VersionedMessage::V0(message), &[self.wallet.keypair()])
                    .context("signing transaction")?;
            let size = bincode::serialize(&tx)?.len();
            if size > MAX_TX_SIZE {
                bail!("transaction too large ({size} > {MAX_TX_SIZE} bytes)");
            }

            if self.cfg.dry_run {
                info!(
                    label,
                    tx_bytes = size,
                    would_submit = true,
                    latency_ms = started.elapsed().as_millis() as u64,
                    "DRY RUN — transaction built and signed but not submitted"
                );
                return Ok(None);
            }

            let signature = tx.signatures[0];
            self.submit(&tx).await?;
            info!(
                label,
                signature = %signature,
                attempt,
                submit_latency_ms = started.elapsed().as_millis() as u64,
                "transaction submitted"
            );

            match self.confirm(&signature, &blockhash).await {
                ConfirmOutcome::Landed => {
                    info!(
                        label,
                        signature = %signature,
                        confirm_latency_ms = started.elapsed().as_millis() as u64,
                        "transaction confirmed"
                    );
                    return Ok(Some(signature));
                }
                ConfirmOutcome::Failed(err) => {
                    bail!("transaction {signature} failed on-chain: {err}");
                }
                ConfirmOutcome::Expired => {
                    attempt += 1;
                    if attempt > self.cfg.max_tx_retries {
                        bail!("blockhash expired {attempt} times without inclusion; giving up");
                    }
                    warn!(label, attempt, "blockhash expired without inclusion; rebuilding");
                    continue;
                }
                ConfirmOutcome::Timeout => {
                    bail!(
                        "confirmation timed out for {signature} while its blockhash was still \
                         valid — NOT retrying (it may still land); verify manually"
                    );
                }
            }
        }
    }

    /// The blockhash cache fills within one refresh tick of startup.
    async fn wait_for_blockhash(&self) -> Result<Hash> {
        for _ in 0..20 {
            if let Some(h) = *self.blockhash.read().await {
                return Ok(h);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("blockhash cache is empty — RPC unreachable?")
    }

    /// Fire the transaction at Jito and the RPC concurrently. Succeeds if at
    /// least one path accepts it; transient submission errors are retried
    /// (same signature — idempotent).
    async fn submit(&self, tx: &VersionedTransaction) -> Result<()> {
        let rpc_config = RpcSendTransactionConfig {
            skip_preflight: true,
            max_retries: Some(2),
            ..Default::default()
        };
        for attempt in 0..3u32 {
            let jito_fut = async {
                match &self.jito {
                    Some(jito) => jito.send_transaction(tx).await.map(Some),
                    None => Ok(None),
                }
            };
            let rpc_fut = self.rpc.send_transaction_with_config(tx, rpc_config);
            let (jito_res, rpc_res) = tokio::join!(jito_fut, rpc_fut);

            let jito_ok = match &jito_res {
                Ok(_) => self.jito.is_some(),
                Err(e) => {
                    warn!(error = format!("{e:#}"), "jito submission failed");
                    false
                }
            };
            let rpc_ok = match &rpc_res {
                Ok(_) => true,
                Err(e) => {
                    warn!(error = %e, "rpc submission failed");
                    false
                }
            };
            if jito_ok || rpc_ok {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(200 * (attempt + 1) as u64)).await;
        }
        bail!("all submission paths failed")
    }

    /// Poll signature status until it lands, fails, or its blockhash expires.
    async fn confirm(&self, signature: &Signature, blockhash: &Hash) -> ConfirmOutcome {
        let soft_deadline = Instant::now() + Duration::from_secs(self.cfg.confirm_timeout_secs);
        // Hard cap: blockhashes live ~60-90s; past this we stop waiting even
        // if the RPC never reports expiry.
        let hard_deadline = soft_deadline + Duration::from_secs(60);
        let mut last_expiry_check = Instant::now();

        loop {
            match self.rpc.get_signature_statuses(&[*signature]).await {
                Ok(resp) => {
                    if let Some(Some(status)) = resp.value.first() {
                        if let Some(err) = &status.err {
                            return ConfirmOutcome::Failed(err.to_string());
                        }
                        if matches!(
                            status.confirmation_status,
                            Some(TransactionConfirmationStatus::Confirmed)
                                | Some(TransactionConfirmationStatus::Finalized)
                        ) {
                            return ConfirmOutcome::Landed;
                        }
                    }
                }
                Err(e) => {
                    // Rate limits and transient errors: back off, keep waiting.
                    debug!(error = %e, "status poll failed; backing off");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }

            // Only declare expiry when the chain proves the blockhash is dead —
            // that's what makes a resend safe (no double-execution window).
            if Instant::now() > soft_deadline && last_expiry_check.elapsed() > Duration::from_secs(3)
            {
                last_expiry_check = Instant::now();
                if let Ok(resp) = self
                    .rpc
                    .is_blockhash_valid(blockhash, self.cfg.rpc_commitment())
                    .await
                {
                    if !resp {
                        // Final status check to catch a just-landed tx.
                        if let Ok(resp) = self.rpc.get_signature_statuses(&[*signature]).await {
                            if let Some(Some(status)) = resp.value.first() {
                                if status.err.is_none() {
                                    return ConfirmOutcome::Landed;
                                }
                                return ConfirmOutcome::Failed(
                                    status.err.as_ref().unwrap().to_string(),
                                );
                            }
                        }
                        return ConfirmOutcome::Expired;
                    }
                }
            }
            if Instant::now() > hard_deadline {
                return ConfirmOutcome::Timeout;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    async fn token_balance_with_retry(&self, ata: &Pubkey) -> Option<u64> {
        for _ in 0..3 {
            if let Ok(balance) = self.rpc.get_token_account_balance(ata).await {
                if let Ok(amount) = balance.amount.parse::<u64>() {
                    return Some(amount);
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        warn!(ata = %ata, "could not read post-buy token balance; using estimate");
        None
    }

    // =========================================================================
    // Jupiter fallback (exits only, opt-in)
    // =========================================================================

    /// Route an exit through Jupiter when direct DEX execution failed (e.g. a
    /// pump.fun curve that migrated after entry). Only runs when
    /// `JUPITER_FALLBACK=true`.
    async fn try_jupiter_fallback(&self, position: &Position, tokens: u64) {
        if !self.cfg.jupiter_fallback || self.cfg.dry_run {
            // No fallback: re-arm the position so the risk monitor can retry.
            self.risk.mark_exiting(&position.mint, false).await;
            return;
        }
        info!(mint = %position.mint, "attempting jupiter fallback exit");
        match self.jupiter_exit(position, tokens).await {
            Ok(received) => {
                let (closed, realized) = self
                    .risk
                    .apply_sell(&position.mint, tokens, received)
                    .await;
                info!(
                    mint = %position.mint,
                    received_sol_est = %lamports_to_sol_str(received),
                    realized_pnl_sol = format!("{:+.6}", realized as f64 / 1e9),
                    position_closed = closed,
                    "jupiter fallback exit succeeded"
                );
            }
            Err(e) => {
                self.risk.mark_exiting(&position.mint, false).await;
                error!(
                    mint = %position.mint,
                    error = format!("{e:#}"),
                    "jupiter fallback exit failed; position remains open"
                );
            }
        }
    }

    async fn jupiter_exit(&self, position: &Position, tokens: u64) -> Result<u64> {
        // 1. Quote.
        let quote_url = format!(
            "https://quote-api.jup.ag/v6/quote?inputMint={}&outputMint={}&amount={}&slippageBps={}",
            position.mint,
            *WSOL_MINT,
            tokens,
            self.cfg.slippage_bps
        );
        let quote: serde_json::Value = self
            .http
            .get(&quote_url)
            .send()
            .await
            .context("jupiter quote request")?
            .json()
            .await
            .context("jupiter quote response")?;
        if quote.get("error").is_some() {
            bail!("jupiter quote error: {quote}");
        }
        let out_amount: u64 = quote
            .get("outAmount")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow!("jupiter quote missing outAmount"))?;

        // 2. Swap transaction.
        let swap_body = serde_json::json!({
            "quoteResponse": quote,
            "userPublicKey": self.wallet.pubkey().to_string(),
            "wrapAndUnwrapSol": true,
            "dynamicComputeUnitLimit": true,
            "prioritizationFeeLamports": self.cfg.jito_tip_lamports.max(10_000),
        });
        let swap: serde_json::Value = self
            .http
            .post("https://quote-api.jup.ag/v6/swap")
            .json(&swap_body)
            .send()
            .await
            .context("jupiter swap request")?
            .json()
            .await
            .context("jupiter swap response")?;
        let tx_b64 = swap
            .get("swapTransaction")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("jupiter swap missing swapTransaction: {swap}"))?;

        // 3. Deserialize, re-sign, submit, confirm.
        let tx_bytes = base64::engine::general_purpose::STANDARD
            .decode(tx_b64)
            .context("decoding jupiter transaction")?;
        let unsigned: VersionedTransaction =
            bincode::deserialize(&tx_bytes).context("deserializing jupiter transaction")?;
        let blockhash = *unsigned.message.recent_blockhash();
        let tx = VersionedTransaction::try_new(unsigned.message, &[self.wallet.keypair()])
            .context("signing jupiter transaction")?;
        let signature = tx.signatures[0];
        self.submit(&tx).await?;

        match self.confirm(&signature, &blockhash).await {
            ConfirmOutcome::Landed => Ok(out_amount),
            ConfirmOutcome::Failed(err) => bail!("jupiter exit failed on-chain: {err}"),
            ConfirmOutcome::Expired => bail!("jupiter exit expired without inclusion"),
            ConfirmOutcome::Timeout => bail!("jupiter exit confirmation timed out"),
        }
    }
}
