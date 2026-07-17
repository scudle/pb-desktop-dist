//! DEX abstraction layer.
//!
//! The bot executes swaps **directly against each DEX program** (no Jupiter on
//! the hot path). Rather than re-deriving pools, vaults, tick arrays and bin
//! arrays via RPC — which costs hundreds of milliseconds — every module works
//! from a [`SwapTemplate`]: the exact instruction the target wallet just
//! executed, with user-specific accounts remapped to our wallet and the amount
//! fields patched.
//!
//! Each venue module supplies four capabilities, dispatched from here:
//!
//! * `identify`  — does this (program, data) pair encode a supported swap?
//! * `roles`     — which account indices are user-specific (signer, token in/out)?
//! * `patch`     — rewrite the amount fields for our size/slippage.
//! * `flip`      — turn a captured *buy* template into a *sell* instruction for
//!                 risk-engine exits (take-profit / stop-loss / trailing stop).
//!
//! Modules also expose price sources so the risk engine can mark positions to
//! market without any indexer dependency.

pub mod meteora;
pub mod orca;
pub mod pumpfun;
pub mod raydium;

use anyhow::{bail, Result};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::pubkey::Pubkey;

use crate::types::{Side, SwapAmounts, SwapTemplate};
use crate::utils::{parse_token_account, WSOL_MINT};

/// Supported execution venues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DexKind {
    PumpFunBondingCurve,
    PumpSwapAmm,
    RaydiumAmmV4,
    RaydiumCpmm,
    RaydiumClmm,
    MeteoraDlmm,
    MeteoraDammV1,
    MeteoraDammV2,
    OrcaWhirlpool,
}

impl std::fmt::Display for DexKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            DexKind::PumpFunBondingCurve => "pump.fun",
            DexKind::PumpSwapAmm => "pumpswap",
            DexKind::RaydiumAmmV4 => "raydium-amm-v4",
            DexKind::RaydiumCpmm => "raydium-cpmm",
            DexKind::RaydiumClmm => "raydium-clmm",
            DexKind::MeteoraDlmm => "meteora-dlmm",
            DexKind::MeteoraDammV1 => "meteora-damm-v1",
            DexKind::MeteoraDammV2 => "meteora-damm-v2",
            DexKind::OrcaWhirlpool => "orca-whirlpool",
        };
        write!(f, "{name}")
    }
}

/// User-specific account indices within a swap instruction.
#[derive(Debug, Clone, Copy)]
pub struct Roles {
    /// Index of the user/signer account.
    pub user: usize,
    /// User's *input* token account (`None` = native SOL input, pump.fun buys).
    pub token_in: Option<usize>,
    /// User's *output* token account (`None` = native SOL output, pump.fun sells).
    pub token_out: Option<usize>,
}

/// Where the risk engine can read a price for a position on this venue.
#[derive(Debug, Clone, Copy)]
pub enum PriceSource {
    /// pump.fun bonding curve account (virtual reserves).
    BondingCurve(Pubkey),
    /// Two pool token vaults; price = SOL-side balance / token-side balance.
    VaultPair(Pubkey, Pubkey),
    /// Orca Whirlpool state account (sqrt price).
    WhirlpoolState(Pubkey),
    /// Raydium CLMM pool state account (sqrt price).
    ClmmState(Pubkey),
    /// Meteora DLMM LbPair account (active bin id + bin step).
    DlmmState(Pubkey),
}

/// Try to recognise a supported swap instruction.
///
/// Returns the venue and, where the instruction encoding itself implies a
/// direction (pump.fun / PumpSwap buy vs sell), that implied side — used as a
/// consistency check against the balance-delta classification.
pub fn identify(program_id: &Pubkey, data: &[u8], num_accounts: usize) -> Option<(DexKind, Option<Side>)> {
    pumpfun::identify(program_id, data, num_accounts)
        .or_else(|| raydium::identify(program_id, data, num_accounts))
        .or_else(|| meteora::identify(program_id, data, num_accounts))
        .or_else(|| orca::identify(program_id, data, num_accounts))
}

/// Resolve the user-specific account indices for a template.
pub fn roles(t: &SwapTemplate) -> Result<Roles> {
    match t.dex {
        DexKind::PumpFunBondingCurve | DexKind::PumpSwapAmm => pumpfun::roles(t),
        DexKind::RaydiumAmmV4 | DexKind::RaydiumCpmm | DexKind::RaydiumClmm => raydium::roles(t),
        DexKind::MeteoraDlmm | DexKind::MeteoraDammV1 | DexKind::MeteoraDammV2 => meteora::roles(t),
        DexKind::OrcaWhirlpool => orca::roles(t),
    }
}

/// Rewrite the amount fields of a template's instruction data for our trade
/// size and slippage limits. All non-amount fields (flags, sqrt price limits,
/// remaining-accounts metadata) are preserved verbatim.
pub fn patch(t: &SwapTemplate, amounts: &SwapAmounts) -> Result<Vec<u8>> {
    match t.dex {
        DexKind::PumpFunBondingCurve | DexKind::PumpSwapAmm => pumpfun::patch(t, amounts),
        DexKind::RaydiumAmmV4 | DexKind::RaydiumCpmm | DexKind::RaydiumClmm => raydium::patch(t, amounts),
        DexKind::MeteoraDlmm | DexKind::MeteoraDammV1 | DexKind::MeteoraDammV2 => meteora::patch(t, amounts),
        DexKind::OrcaWhirlpool => orca::patch(t, amounts),
    }
}

/// How many lamports must be wrapped into WSOL to fund a buy on this template.
///
/// Venues whose buy encoding is *output-specified* (PumpSwap, out-specified
/// Whirlpool/CLMM mirrors) can pull up to `max_in`, so the slippage headroom
/// must be funded; in-specified encodings only ever pull `in_amount`.
pub fn wrap_amount_for_buy(t: &SwapTemplate, amounts: &SwapAmounts) -> u64 {
    match t.dex {
        DexKind::PumpSwapAmm => amounts.max_in,
        DexKind::OrcaWhirlpool => orca::wrap_amount(t, amounts),
        DexKind::RaydiumClmm => raydium::clmm_wrap_amount(t, amounts),
        _ => amounts.in_amount,
    }
}

/// Whether the SOL leg of this venue is *native* lamports (no WSOL account).
pub fn uses_native_sol(kind: DexKind) -> bool {
    matches!(kind, DexKind::PumpFunBondingCurve)
}

/// Build the opposite-direction instruction from a captured buy template, for
/// risk-engine exits. Async because Meteora Dynamic AMM v1 needs one pool-state
/// read to locate the opposite protocol-fee account.
pub async fn flip(t: &SwapTemplate, rpc: &RpcClient, traded_mint: &Pubkey) -> Result<SwapTemplate> {
    if t.side != Side::Buy {
        bail!("flip() only supports buy->sell templates");
    }
    match t.dex {
        DexKind::PumpFunBondingCurve | DexKind::PumpSwapAmm => pumpfun::flip(t),
        DexKind::RaydiumAmmV4 | DexKind::RaydiumCpmm | DexKind::RaydiumClmm => raydium::flip(t),
        DexKind::MeteoraDlmm | DexKind::MeteoraDammV2 => meteora::flip(t),
        DexKind::MeteoraDammV1 => meteora::flip_damm_v1(t, rpc, traded_mint).await,
        DexKind::OrcaWhirlpool => orca::flip(t),
    }
}

/// Re-derive user-owned PDAs (e.g. pump.fun volume accumulators) for our
/// wallet. No-op for venues without user PDAs.
pub fn remap_user_pdas(t: &mut SwapTemplate, target: &Pubkey, us: &Pubkey) {
    if matches!(t.dex, DexKind::PumpFunBondingCurve | DexKind::PumpSwapAmm) {
        pumpfun::remap_user_pdas(t, target, us);
    }
}

/// Price source for marking a position to market.
pub fn price_source(t: &SwapTemplate) -> Option<PriceSource> {
    match t.dex {
        DexKind::PumpFunBondingCurve | DexKind::PumpSwapAmm => pumpfun::price_source(t),
        DexKind::RaydiumAmmV4 | DexKind::RaydiumCpmm | DexKind::RaydiumClmm => raydium::price_source(t),
        DexKind::MeteoraDlmm | DexKind::MeteoraDammV1 | DexKind::MeteoraDammV2 => meteora::price_source(t),
        DexKind::OrcaWhirlpool => orca::price_source(t),
    }
}

/// Pool token vaults usable for the (optional) minimum-liquidity filter.
/// For concentrated-liquidity venues the vault balances are an approximation.
pub fn liquidity_vaults(t: &SwapTemplate) -> Option<(Pubkey, Pubkey)> {
    match t.dex {
        DexKind::PumpFunBondingCurve => None, // liquidity read from the curve itself
        DexKind::PumpSwapAmm => pumpfun::liquidity_vaults(t),
        DexKind::RaydiumAmmV4 | DexKind::RaydiumCpmm | DexKind::RaydiumClmm => {
            raydium::liquidity_vaults(t)
        }
        DexKind::MeteoraDlmm | DexKind::MeteoraDammV1 | DexKind::MeteoraDammV2 => {
            meteora::liquidity_vaults(t)
        }
        DexKind::OrcaWhirlpool => orca::liquidity_vaults(t),
    }
}

/// Fetch the current price (lamports per raw token unit) for a position.
///
/// Used by the take-profit / stop-loss / trailing-stop engine. Returns `None`
/// when the price cannot be determined this tick (transient RPC issue, pool
/// migrated, unexpected layout) — the caller simply retries next tick.
pub async fn fetch_price(rpc: &RpcClient, t: &SwapTemplate, mint: &Pubkey) -> Option<f64> {
    let source = price_source(t)?;
    match source {
        PriceSource::BondingCurve(curve) => {
            let acc = rpc.get_account(&curve).await.ok()?;
            pumpfun::bonding_curve_price(&acc.data)
        }
        PriceSource::VaultPair(a, b) => {
            let accounts = rpc.get_multiple_accounts(&[a, b]).await.ok()?;
            vault_pair_price(
                accounts[0].as_ref().map(|a| a.data.as_slice()),
                accounts[1].as_ref().map(|a| a.data.as_slice()),
                mint,
            )
        }
        PriceSource::WhirlpoolState(pool) => {
            let acc = rpc.get_account(&pool).await.ok()?;
            orca::whirlpool_price(&acc.data, mint)
        }
        PriceSource::ClmmState(pool) => {
            let acc = rpc.get_account(&pool).await.ok()?;
            raydium::clmm_price(&acc.data, mint)
        }
        PriceSource::DlmmState(pair) => {
            let acc = rpc.get_account(&pair).await.ok()?;
            meteora::dlmm_price(&acc.data, mint)
        }
    }
}

/// Price from a pair of pool vaults: SOL-side balance / token-side balance.
/// Vault order is irrelevant — sides are identified by each vault's mint.
pub fn vault_pair_price(a: Option<&[u8]>, b: Option<&[u8]>, mint: &Pubkey) -> Option<f64> {
    let (mint_a, amount_a) = parse_token_account(a?)?;
    let (mint_b, amount_b) = parse_token_account(b?)?;
    let (sol_side, token_side) = if mint_a == *WSOL_MINT && mint_b == *mint {
        (amount_a, amount_b)
    } else if mint_b == *WSOL_MINT && mint_a == *mint {
        (amount_b, amount_a)
    } else {
        return None; // not a SOL-quoted pool (or unexpected layout)
    };
    if token_side == 0 {
        return None;
    }
    Some(sol_side as f64 / token_side as f64)
}

/// Read the SOL-side liquidity (in lamports) from a pair of pool vaults.
pub fn vault_pair_sol_liquidity(a: Option<&[u8]>, b: Option<&[u8]>) -> Option<u64> {
    let (mint_a, amount_a) = parse_token_account(a?)?;
    let (mint_b, amount_b) = parse_token_account(b?)?;
    if mint_a == *WSOL_MINT {
        Some(amount_a)
    } else if mint_b == *WSOL_MINT {
        Some(amount_b)
    } else {
        None
    }
}

// --- Shared helpers for the venue modules ------------------------------------

/// Write a little-endian u64 into instruction data at `offset`.
pub(crate) fn write_u64(data: &mut [u8], offset: usize, value: u64) -> Result<()> {
    if data.len() < offset + 8 {
        bail!("instruction data too short to patch u64 at offset {offset}");
    }
    data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Write a little-endian u128 into instruction data at `offset`.
pub(crate) fn write_u128(data: &mut [u8], offset: usize, value: u128) -> Result<()> {
    if data.len() < offset + 16 {
        bail!("instruction data too short to patch u128 at offset {offset}");
    }
    data[offset..offset + 16].copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Ensure a template has at least `n` accounts.
pub(crate) fn require_accounts(t: &SwapTemplate, n: usize) -> Result<()> {
    if t.accounts.len() < n {
        bail!(
            "{} instruction has {} accounts, expected at least {n} — \
             the on-chain program layout may have changed",
            t.dex,
            t.accounts.len()
        );
    }
    Ok(())
}
