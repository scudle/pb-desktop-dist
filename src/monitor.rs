//! Real-time wallet monitoring over Yellowstone Geyser gRPC.
//!
//! A single server-side-filtered subscription delivers every transaction that
//! mentions the target wallet, at `processed` commitment, with lookup-table
//! addresses already resolved — no polling anywhere. Parsing happens inline in
//! this process (typically well under a millisecond), so detection latency is
//! effectively the network hop from the Geyser node.
//!
//! Classification is DEX-agnostic and robust: buys/sells are derived from the
//! target's pre/post token- and SOL-balance deltas in the transaction meta
//! (which also covers aggregator-routed swaps), while the concrete swap
//! instruction — outer or inner — is located by program id + discriminator and
//! captured as a [`SwapTemplate`] for the executor to mirror.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use solana_sdk::instruction::AccountMeta;
use solana_sdk::pubkey::Pubkey;
use tokio::sync::{mpsc, watch};
use tonic::transport::ClientTlsConfig;
use tracing::{debug, error, info, warn};
use yellowstone_grpc_client::GeyserGrpcClient;
use yellowstone_grpc_proto::prelude::{
    subscribe_update::UpdateOneof, CommitmentLevel, SubscribeRequest,
    SubscribeRequestFilterTransactions, SubscribeRequestPing, SubscribeUpdateTransaction,
};

use crate::config::Config;
use crate::dex;
use crate::types::{Side, SwapTemplate, TradeEvent};
use crate::utils::{DedupCache, WSOL_MINT};

/// Reconnect backoff bounds.
const BACKOFF_MIN: Duration = Duration::from_millis(500);
const BACKOFF_MAX: Duration = Duration::from_secs(10);
/// Keep-alive ping cadence.
const PING_INTERVAL: Duration = Duration::from_secs(15);

/// Run the monitor until shutdown. Reconnects automatically with exponential
/// backoff on any stream error — no user intervention required.
pub async fn run(
    cfg: Arc<Config>,
    sender: mpsc::Sender<TradeEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = BACKOFF_MIN;
    let mut dedup = DedupCache::new(8192);

    loop {
        if *shutdown.borrow() {
            return;
        }
        match stream_once(&cfg, &sender, &mut dedup, &mut shutdown, &mut backoff).await {
            Ok(()) => return, // clean shutdown
            Err(e) => {
                error!(error = format!("{e:#}"), "geyser stream failed; reconnecting in {:?}", backoff);
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = shutdown.changed() => return,
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
        }
    }
}

/// One connect-subscribe-consume cycle. Returns `Ok(())` only on shutdown.
async fn stream_once(
    cfg: &Config,
    sender: &mpsc::Sender<TradeEvent>,
    dedup: &mut DedupCache,
    shutdown: &mut watch::Receiver<bool>,
    backoff: &mut Duration,
) -> Result<()> {
    let commitment = match cfg.grpc_commitment.as_str() {
        "finalized" => CommitmentLevel::Finalized,
        "confirmed" => CommitmentLevel::Confirmed,
        _ => CommitmentLevel::Processed,
    };

    let request = SubscribeRequest {
        transactions: HashMap::from([(
            "copytrade".to_string(),
            SubscribeRequestFilterTransactions {
                vote: Some(false),
                failed: Some(false),
                account_include: vec![cfg.target_wallet.to_string()],
                ..Default::default()
            },
        )]),
        commitment: Some(commitment as i32),
        ..Default::default()
    };

    info!(endpoint = %cfg.grpc_endpoint, "connecting to geyser gRPC");
    let mut builder = GeyserGrpcClient::build_from_shared(cfg.grpc_endpoint.clone())
        .context("invalid GRPC_ENDPOINT")?
        .x_token(cfg.grpc_x_token.clone())
        .context("invalid GRPC_X_TOKEN")?
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    if cfg.grpc_endpoint.starts_with("https://") {
        // Bundled Mozilla roots (compiled into the binary) so TLS to the gRPC
        // endpoint works on any host regardless of its OS trust-store state —
        // important for a portable Windows/VPS binary.
        builder = builder
            .tls_config(ClientTlsConfig::new().with_webpki_roots())
            .context("tls config")?;
    }
    let mut client = builder.connect().await.context("geyser connect")?;

    let (mut sink, mut stream) = client
        .subscribe_with_request(Some(request))
        .await
        .context("geyser subscribe")?;

    info!(target = %cfg.target_wallet, commitment = %cfg.grpc_commitment, "monitoring target wallet");

    let mut ping_timer = tokio::time::interval(PING_INTERVAL);
    let mut ping_id: i32 = 0;

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() { return Ok(()); }
            }
            _ = ping_timer.tick() => {
                ping_id += 1;
                // Keep-alive: some providers drop idle streams without this.
                let _ = sink
                    .send(SubscribeRequest { ping: Some(SubscribeRequestPing { id: ping_id }), ..Default::default() })
                    .await;
            }
            msg = stream.next() => {
                let Some(msg) = msg else {
                    anyhow::bail!("geyser stream closed by server");
                };
                let update = msg.context("geyser stream error")?;
                // Any successful message proves the connection is healthy.
                *backoff = BACKOFF_MIN;
                match update.update_oneof {
                    Some(UpdateOneof::Transaction(tx_update)) => {
                        handle_transaction(cfg, sender, dedup, tx_update).await;
                    }
                    Some(UpdateOneof::Ping(_)) => {
                        ping_id += 1;
                        let _ = sink
                            .send(SubscribeRequest { ping: Some(SubscribeRequestPing { id: ping_id }), ..Default::default() })
                            .await;
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn handle_transaction(
    cfg: &Config,
    sender: &mpsc::Sender<TradeEvent>,
    dedup: &mut DedupCache,
    update: SubscribeUpdateTransaction,
) {
    let detected_at = Instant::now();
    let Some(info) = &update.transaction else { return };

    // Exactly-once per signature, across reconnects and commitment replays.
    if !dedup.insert(&info.signature) {
        return;
    }

    match parse_transaction(&update, &cfg.target_wallet, detected_at) {
        Some(event) => {
            info!(
                side = %event.side,
                mint = %event.mint,
                dex = %event.dex,
                sol = %crate::utils::lamports_to_sol_str(event.sol_amount),
                tokens = event.token_amount,
                signature = %event.signature,
                slot = event.slot,
                parse_us = detected_at.elapsed().as_micros() as u64,
                "trade detected"
            );
            if let Err(e) = sender.send(event).await {
                error!(error = %e, "executor channel closed; dropping event");
            }
        }
        None => {
            debug!(
                signature = %bs58::encode(&info.signature).into_string(),
                "target transaction ignored (not a supported SOL-quoted swap)"
            );
        }
    }
}

/// Decode a Geyser transaction update into a [`TradeEvent`].
///
/// Returns `None` for anything that isn't a successful, target-signed,
/// SOL-quoted swap on a supported venue.
fn parse_transaction(
    update: &SubscribeUpdateTransaction,
    target: &Pubkey,
    detected_at: Instant,
) -> Option<TradeEvent> {
    let info = update.transaction.as_ref()?;
    if info.is_vote {
        return None;
    }
    let meta = info.meta.as_ref()?;
    if meta.err.is_some() {
        return None;
    }
    let tx = info.transaction.as_ref()?;
    let message = tx.message.as_ref()?;
    let header = message.header.as_ref()?;

    // Full resolved account list: static keys ++ ALT-writable ++ ALT-readonly.
    let mut keys: Vec<Pubkey> = Vec::with_capacity(
        message.account_keys.len()
            + meta.loaded_writable_addresses.len()
            + meta.loaded_readonly_addresses.len(),
    );
    for k in message
        .account_keys
        .iter()
        .chain(meta.loaded_writable_addresses.iter())
        .chain(meta.loaded_readonly_addresses.iter())
    {
        keys.push(Pubkey::try_from(k.as_slice()).ok()?);
    }

    // The target must have SIGNED this transaction. Without this check, a
    // random transfer that merely credits the target would look like a "buy".
    let target_index = keys.iter().position(|k| k == target)?;
    let num_signers = header.num_required_signatures as usize;
    if target_index >= num_signers {
        return None;
    }

    // Writability per index, from the message header + ALT sections.
    let n_static = message.account_keys.len();
    let n_ro_signed = header.num_readonly_signed_accounts as usize;
    let n_ro_unsigned = header.num_readonly_unsigned_accounts as usize;
    let n_loaded_writable = meta.loaded_writable_addresses.len();
    let is_writable = |i: usize| -> bool {
        if i < num_signers {
            i < num_signers - n_ro_signed
        } else if i < n_static {
            i < n_static - n_ro_unsigned
        } else {
            i < n_static + n_loaded_writable
        }
    };

    // --- Token balance deltas for the target owner --------------------------
    let wsol = WSOL_MINT.to_string();
    let target_str = target.to_string();

    // account_index -> (mint, raw amount, decimals, token program)
    let mut pre: HashMap<u32, (String, u64)> = HashMap::new();
    let mut token_meta: HashMap<u32, (String, u8, String)> = HashMap::new();
    for tb in &meta.pre_token_balances {
        if tb.owner != target_str {
            continue;
        }
        let ui = tb.ui_token_amount.as_ref()?;
        pre.insert(tb.account_index, (tb.mint.clone(), ui.amount.parse().ok()?));
        token_meta.insert(
            tb.account_index,
            (tb.mint.clone(), ui.decimals as u8, tb.program_id.clone()),
        );
    }
    let mut post: HashMap<u32, (String, u64)> = HashMap::new();
    for tb in &meta.post_token_balances {
        if tb.owner != target_str {
            continue;
        }
        let ui = tb.ui_token_amount.as_ref()?;
        post.insert(tb.account_index, (tb.mint.clone(), ui.amount.parse().ok()?));
        token_meta.insert(
            tb.account_index,
            (tb.mint.clone(), ui.decimals as u8, tb.program_id.clone()),
        );
    }

    // Net delta per mint (raw units), and WSOL delta separately.
    let mut deltas: HashMap<String, i128> = HashMap::new();
    let mut pre_by_mint: HashMap<String, u64> = HashMap::new();
    let mut wsol_delta: i128 = 0;
    for (idx, (mint, _, _)) in &token_meta {
        let p = pre.get(idx).map(|(_, a)| *a).unwrap_or(0);
        let q = post.get(idx).map(|(_, a)| *a).unwrap_or(0);
        let d = q as i128 - p as i128;
        if *mint == wsol {
            wsol_delta += d;
        } else {
            *deltas.entry(mint.clone()).or_default() += d;
            *pre_by_mint.entry(mint.clone()).or_default() += p;
        }
    }

    // Traded mint = largest absolute token movement.
    let (mint_str, token_delta) = deltas
        .into_iter()
        .max_by_key(|(_, d)| d.unsigned_abs())?;
    if token_delta == 0 {
        return None;
    }
    let side = if token_delta > 0 { Side::Buy } else { Side::Sell };
    let token_amount = token_delta.unsigned_abs() as u64;
    let mint = Pubkey::from_str(&mint_str).ok()?;

    // --- SOL flow ------------------------------------------------------------
    // Native delta (fee added back if the target paid it) + WSOL delta.
    let pre_lamports = *meta.pre_balances.get(target_index)? as i128;
    let post_lamports = *meta.post_balances.get(target_index)? as i128;
    let mut sol_flow = post_lamports - pre_lamports + wsol_delta;
    if target_index == 0 {
        sol_flow += meta.fee as i128; // the fee is not part of the trade
    }
    // A buy must spend SOL; a sell must receive SOL. Anything else is a
    // token-for-token trade or airdrop-like event we don't copy.
    let sol_amount = match side {
        Side::Buy if sol_flow < 0 => (-sol_flow) as u64,
        Side::Sell if sol_flow > 0 => sol_flow as u64,
        _ => return None,
    };
    if sol_amount == 0 {
        return None;
    }

    // --- Locate the DEX swap instruction (outer or inner) --------------------
    // Collect (program, account indices, data) triples from the whole tx.
    let mut candidates: Vec<(dex::DexKind, Option<Side>, Vec<u8>, Vec<u8>)> = Vec::new();
    let mut consider = |program_idx: u32, accounts: &[u8], data: &[u8]| {
        let Some(program) = keys.get(program_idx as usize) else { return };
        if let Some((kind, implied)) = dex::identify(program, data, accounts.len()) {
            if accounts.iter().all(|&i| (i as usize) < keys.len()) {
                candidates.push((kind, implied, accounts.to_vec(), data.to_vec()));
            }
        }
    };
    for ix in &message.instructions {
        consider(ix.program_id_index, &ix.accounts, &ix.data);
    }
    for inner in &meta.inner_instructions {
        for ix in &inner.instructions {
            consider(ix.program_id_index, &ix.accounts, &ix.data);
        }
    }
    if candidates.is_empty() {
        return None;
    }

    // Prefer the instruction that touches the target's token account for the
    // traded mint (disambiguates multi-hop / aggregator routes); fall back to
    // the last candidate (final hop) otherwise.
    let target_token_accounts: Vec<u8> = token_meta
        .iter()
        .filter(|(_, (m, _, _))| *m == mint_str)
        .map(|(idx, _)| *idx as u8)
        .collect();
    let chosen = candidates
        .iter()
        .rev()
        .find(|(_, _, accs, _)| accs.iter().any(|i| target_token_accounts.contains(i)))
        .or_else(|| candidates.last())?;
    let (kind, implied_side, account_indices, data) = chosen;

    // Consistency check: where the instruction encoding implies a direction
    // (pump.fun buy/sell), it must agree with the balance-delta classification.
    if let Some(implied) = implied_side {
        if *implied != side {
            warn!(
                mint = %mint_str,
                "instruction direction disagrees with balance deltas; skipping"
            );
            return None;
        }
    }

    let accounts: Vec<AccountMeta> = account_indices
        .iter()
        .map(|&i| {
            let i = i as usize;
            AccountMeta {
                pubkey: keys[i],
                is_signer: false, // executor re-marks our own wallet
                is_writable: is_writable(i),
            }
        })
        .collect();
    let program_id = dex_program_for_kind(*kind);

    // Token program + decimals for the traded mint.
    let (_, decimals, token_program_str) = token_meta
        .values()
        .find(|(m, _, _)| *m == mint_str)?
        .clone();
    let token_program = Pubkey::from_str(&token_program_str).ok()?;

    let template = SwapTemplate {
        dex: *kind,
        program_id,
        accounts,
        data: data.clone(),
        side,
    };

    Some(TradeEvent {
        signature: bs58::encode(&info.signature).into_string(),
        slot: update.slot,
        side,
        mint,
        token_program,
        token_decimals: decimals,
        token_amount,
        sol_amount,
        target_pre_token_amount: pre_by_mint.get(&mint_str).copied().unwrap_or(0),
        dex: *kind,
        template,
        detected_at,
    })
}

/// Every supported venue maps 1:1 kind → program id.
fn dex_program_for_kind(kind: dex::DexKind) -> Pubkey {
    use crate::dex::{meteora, orca, pumpfun, raydium};
    match kind {
        dex::DexKind::PumpFunBondingCurve => *pumpfun::PUMP_FUN_PROGRAM,
        dex::DexKind::PumpSwapAmm => *pumpfun::PUMP_AMM_PROGRAM,
        dex::DexKind::RaydiumAmmV4 => *raydium::RAYDIUM_AMM_V4,
        dex::DexKind::RaydiumCpmm => *raydium::RAYDIUM_CPMM,
        dex::DexKind::RaydiumClmm => *raydium::RAYDIUM_CLMM,
        dex::DexKind::MeteoraDlmm => *meteora::METEORA_DLMM,
        dex::DexKind::MeteoraDammV1 => *meteora::METEORA_DAMM_V1,
        dex::DexKind::MeteoraDammV2 => *meteora::METEORA_DAMM_V2,
        dex::DexKind::OrcaWhirlpool => *orca::ORCA_WHIRLPOOL,
    }
}
