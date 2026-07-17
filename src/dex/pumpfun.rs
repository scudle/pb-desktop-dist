//! pump.fun support: the bonding-curve program and the PumpSwap AMM
//! (where tokens trade after graduating from the curve).
//!
//! ## Bonding curve (`6EF8rr...F6P`)
//! * `buy(amount, max_sol_cost)`  — amount is the desired *token* output; the
//!   program debits native SOL up to `max_sol_cost`.
//! * `sell(amount, min_sol_output)` — amount is the token input; proceeds are
//!   native SOL.
//!
//! Canonical account order (fees-v2 era, 2025+):
//! ```text
//! buy:  0 global, 1 fee_recipient, 2 mint, 3 bonding_curve,
//!       4 associated_bonding_curve, 5 associated_user, 6 user,
//!       7 system_program, 8 token_program, 9 creator_vault,
//!       10 event_authority, 11 program,
//!       [12 global_volume_accumulator, 13 user_volume_accumulator,
//!        14 fee_config, 15 fee_program]
//! sell: identical except indices 8/9 are swapped (creator_vault before
//!       token_program) and the volume accumulators are absent.
//! ```
//!
//! ## PumpSwap AMM (`pAMMBay...XEA`)
//! * `buy(base_amount_out, max_quote_amount_in)` / `sell(base_amount_in,
//!   min_quote_amount_out)`; quote is WSOL. Buy and sell share the same
//!   account order; buys additionally carry the volume-accumulator PDAs.
//!
//! Because templates are lifted from live transactions, trailing accounts
//! added by future program upgrades are carried along automatically; only
//! user-derived PDAs need re-derivation (see [`remap_user_pdas`]).

use std::str::FromStr;

use anyhow::{bail, Result};
use once_cell::sync::Lazy;
use solana_sdk::pubkey::Pubkey;

use crate::types::{Side, SwapAmounts, SwapTemplate};
use crate::utils::anchor_discriminator;

use super::{require_accounts, write_u64, DexKind, PriceSource, Roles};

pub static PUMP_FUN_PROGRAM: Lazy<Pubkey> =
    Lazy::new(|| Pubkey::from_str("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P").unwrap());
pub static PUMP_AMM_PROGRAM: Lazy<Pubkey> =
    Lazy::new(|| Pubkey::from_str("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA").unwrap());

static BUY_DISC: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("buy"));
static SELL_DISC: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("sell"));

pub fn identify(
    program_id: &Pubkey,
    data: &[u8],
    num_accounts: usize,
) -> Option<(DexKind, Option<Side>)> {
    if data.len() < 24 {
        return None;
    }
    let disc = &data[..8];
    if program_id == &*PUMP_FUN_PROGRAM && num_accounts >= 12 {
        if disc == BUY_DISC.as_slice() {
            return Some((DexKind::PumpFunBondingCurve, Some(Side::Buy)));
        }
        if disc == SELL_DISC.as_slice() {
            return Some((DexKind::PumpFunBondingCurve, Some(Side::Sell)));
        }
    }
    if program_id == &*PUMP_AMM_PROGRAM && num_accounts >= 17 {
        if disc == BUY_DISC.as_slice() {
            return Some((DexKind::PumpSwapAmm, Some(Side::Buy)));
        }
        if disc == SELL_DISC.as_slice() {
            return Some((DexKind::PumpSwapAmm, Some(Side::Sell)));
        }
    }
    None
}

fn is_buy(data: &[u8]) -> bool {
    data.len() >= 8 && data[..8] == *BUY_DISC
}

pub fn roles(t: &SwapTemplate) -> Result<Roles> {
    match t.dex {
        DexKind::PumpFunBondingCurve => {
            require_accounts(t, 12)?;
            // Native SOL leg: only the token ATA (index 5) is a token account.
            if is_buy(&t.data) {
                Ok(Roles { user: 6, token_in: None, token_out: Some(5) })
            } else {
                Ok(Roles { user: 6, token_in: Some(5), token_out: None })
            }
        }
        DexKind::PumpSwapAmm => {
            require_accounts(t, 17)?;
            // 5 = user_base_token_account (memecoin), 6 = user_quote (WSOL).
            if is_buy(&t.data) {
                Ok(Roles { user: 1, token_in: Some(6), token_out: Some(5) })
            } else {
                Ok(Roles { user: 1, token_in: Some(5), token_out: Some(6) })
            }
        }
        other => bail!("pumpfun::roles called with {other}"),
    }
}

/// Patch amounts. Both programs use `[disc:8][amount:u64][limit:u64]`, with
/// buys being *output-specified* and sells *input-specified*. Any trailing
/// bytes (e.g. the buy `track_volume` flag) are preserved.
pub fn patch(t: &SwapTemplate, amounts: &SwapAmounts) -> Result<Vec<u8>> {
    let mut data = t.data.clone();
    if is_buy(&data) {
        // amount = desired tokens out, limit = max SOL in.
        write_u64(&mut data, 8, amounts.est_out)?;
        write_u64(&mut data, 16, amounts.max_in)?;
    } else {
        // amount = tokens in, limit = min SOL out.
        write_u64(&mut data, 8, amounts.in_amount)?;
        write_u64(&mut data, 16, amounts.min_out)?;
    }
    Ok(data)
}

/// PDA of the per-user volume accumulator (`user_volume_accumulator`, user).
fn user_volume_accumulator(program: &Pubkey, user: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"user_volume_accumulator", user.as_ref()], program).0
}

/// PDA of the global volume accumulator.
fn global_volume_accumulator(program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"global_volume_accumulator"], program).0
}

/// Replace the target wallet's `user_volume_accumulator` PDA with ours.
/// (The executor separately replaces the plain user/ATA accounts.)
pub fn remap_user_pdas(t: &mut SwapTemplate, target: &Pubkey, us: &Pubkey) {
    let theirs = user_volume_accumulator(&t.program_id, target);
    let ours = user_volume_accumulator(&t.program_id, us);
    for meta in &mut t.accounts {
        if meta.pubkey == theirs {
            meta.pubkey = ours;
        }
    }
}

/// Build a sell template from a captured buy template (risk-engine exits).
pub fn flip(t: &SwapTemplate) -> Result<SwapTemplate> {
    let mut accounts = t.accounts.clone();
    let user_idx = match t.dex {
        DexKind::PumpFunBondingCurve => {
            require_accounts(t, 12)?;
            // Buy order has token_program at 8 and creator_vault at 9; the
            // sell instruction expects them swapped.
            accounts.swap(8, 9);
            6
        }
        DexKind::PumpSwapAmm => {
            require_accounts(t, 17)?;
            1 // identical account order for buy and sell
        }
        other => bail!("pumpfun::flip called with {other}"),
    };

    // Sells don't carry the volume-accumulator PDAs — drop them if present.
    let user = accounts[user_idx].pubkey;
    let gva = global_volume_accumulator(&t.program_id);
    let uva = user_volume_accumulator(&t.program_id, &user);
    accounts.retain(|m| m.pubkey != gva && m.pubkey != uva);

    // Fresh sell data; amounts are filled in by a subsequent patch() call.
    let mut data = Vec::with_capacity(24);
    data.extend_from_slice(SELL_DISC.as_slice());
    data.extend_from_slice(&[0u8; 16]);

    Ok(SwapTemplate {
        dex: t.dex,
        program_id: t.program_id,
        accounts,
        data,
        side: Side::Sell,
    })
}

pub fn price_source(t: &SwapTemplate) -> Option<PriceSource> {
    match t.dex {
        DexKind::PumpFunBondingCurve => Some(PriceSource::BondingCurve(t.accounts.get(3)?.pubkey)),
        DexKind::PumpSwapAmm => Some(PriceSource::VaultPair(
            t.accounts.get(7)?.pubkey, // pool_base_token_account
            t.accounts.get(8)?.pubkey, // pool_quote_token_account (WSOL)
        )),
        _ => None,
    }
}

pub fn liquidity_vaults(t: &SwapTemplate) -> Option<(Pubkey, Pubkey)> {
    match t.dex {
        DexKind::PumpSwapAmm => Some((t.accounts.get(7)?.pubkey, t.accounts.get(8)?.pubkey)),
        _ => None,
    }
}

/// Price (lamports per raw token) from bonding-curve virtual reserves.
///
/// Layout: `[disc:8][virtual_token_reserves:u64][virtual_sol_reserves:u64]
/// [real_token_reserves:u64][real_sol_reserves:u64][token_total_supply:u64]
/// [complete:bool]...`. Returns `None` once the curve has completed
/// (graduated to PumpSwap) — the stored price would be stale.
pub fn bonding_curve_price(data: &[u8]) -> Option<f64> {
    if data.len() < 49 {
        return None;
    }
    let virtual_token = u64::from_le_bytes(data[8..16].try_into().ok()?);
    let virtual_sol = u64::from_le_bytes(data[16..24].try_into().ok()?);
    let complete = data[48] != 0;
    if complete || virtual_token == 0 {
        return None;
    }
    Some(virtual_sol as f64 / virtual_token as f64)
}

/// SOL-side liquidity (lamports) from bonding-curve real reserves.
pub fn bonding_curve_sol_liquidity(data: &[u8]) -> Option<u64> {
    if data.len() < 40 {
        return None;
    }
    Some(u64::from_le_bytes(data[32..40].try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sdk::instruction::AccountMeta;

    fn dummy_template(dex: DexKind, n: usize, data: Vec<u8>) -> SwapTemplate {
        SwapTemplate {
            dex,
            program_id: *PUMP_FUN_PROGRAM,
            accounts: (0..n)
                .map(|_| AccountMeta::new(Pubkey::new_unique(), false))
                .collect(),
            data,
            side: Side::Buy,
        }
    }

    #[test]
    fn patch_buy_writes_out_and_max_in() {
        let mut data = Vec::new();
        data.extend_from_slice(BUY_DISC.as_slice());
        data.extend_from_slice(&[0u8; 16]);
        let t = dummy_template(DexKind::PumpFunBondingCurve, 12, data);
        let amounts = SwapAmounts { in_amount: 100, est_out: 5000, min_out: 4500, max_in: 115 };
        let patched = patch(&t, &amounts).unwrap();
        assert_eq!(u64::from_le_bytes(patched[8..16].try_into().unwrap()), 5000);
        assert_eq!(u64::from_le_bytes(patched[16..24].try_into().unwrap()), 115);
    }

    #[test]
    fn flip_produces_sell_disc() {
        let mut data = Vec::new();
        data.extend_from_slice(BUY_DISC.as_slice());
        data.extend_from_slice(&[0u8; 16]);
        let t = dummy_template(DexKind::PumpFunBondingCurve, 12, data);
        let flipped = flip(&t).unwrap();
        assert_eq!(&flipped.data[..8], SELL_DISC.as_slice());
        assert_eq!(flipped.side, Side::Sell);
        // token_program / creator_vault swap preserved account count
        assert_eq!(flipped.accounts.len(), 12);
    }
}
