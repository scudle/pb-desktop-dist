//! Meteora support: DLMM (dynamic liquidity market maker), Dynamic AMM v1 and
//! DAMM v2 (cp-amm).
//!
//! ## DLMM (`LBUZKhRx...wxo`)
//! `swap(amount_in, min_amount_out)` and `swap2(amount_in, min_amount_out,
//! remaining_accounts_info)`; both share the account prefix:
//! ```text
//! 0 lb_pair, 1 bin_array_bitmap_extension, 2 reserve_x, 3 reserve_y,
//! 4 user_token_in, 5 user_token_out, 6 token_x_mint, 7 token_y_mint,
//! 8 oracle, 9 host_fee_in, 10 user, 11 token_x_program, 12 token_y_program,
//! [13 memo_program (swap2 only)], event_authority, program, bin arrays...
//! ```
//! Bin arrays are direction-agnostic around the active bin, so a flipped exit
//! can reuse the ones captured at entry.
//!
//! ## Dynamic AMM v1 (`Eo7WjKq6...5UaB`)
//! `swap(in_amount, minimum_out_amount)`:
//! ```text
//! 0 pool, 1 user_source_token, 2 user_destination_token, 3 a_vault,
//! 4 b_vault, 5 a_token_vault, 6 b_token_vault, 7 a_vault_lp_mint,
//! 8 b_vault_lp_mint, 9 a_vault_lp, 10 b_vault_lp, 11 protocol_token_fee,
//! 12 user, 13 vault_program, 14 token_program
//! ```
//! `protocol_token_fee` is the fee account of the *input* side, so flipping a
//! buy into an exit requires one pool-state read to find the other side's fee
//! account (self-validated by mint comparison).
//!
//! ## DAMM v2 / cp-amm (`cpamdpZC...sGG`)
//! `swap(amount_in, minimum_amount_out)`:
//! ```text
//! 0 pool_authority, 1 pool, 2 input_token_account, 3 output_token_account,
//! 4 token_a_vault, 5 token_b_vault, 6 token_a_mint, 7 token_b_mint,
//! 8 payer, 9 token_a_program, 10 token_b_program, 11 referral (optional),
//! 12 event_authority, 13 program
//! ```

use std::str::FromStr;

use anyhow::{bail, Context, Result};
use once_cell::sync::Lazy;
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::pubkey::Pubkey;

use crate::types::{Side, SwapAmounts, SwapTemplate};
use crate::utils::{anchor_discriminator, WSOL_MINT};

use super::{require_accounts, write_u64, DexKind, PriceSource, Roles};

pub static METEORA_DLMM: Lazy<Pubkey> =
    Lazy::new(|| Pubkey::from_str("LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo").unwrap());
pub static METEORA_DAMM_V1: Lazy<Pubkey> =
    Lazy::new(|| Pubkey::from_str("Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB").unwrap());
pub static METEORA_DAMM_V2: Lazy<Pubkey> =
    Lazy::new(|| Pubkey::from_str("cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG").unwrap());

static SWAP_DISC: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("swap"));
static SWAP2_DISC: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("swap2"));

pub fn identify(
    program_id: &Pubkey,
    data: &[u8],
    num_accounts: usize,
) -> Option<(DexKind, Option<Side>)> {
    if data.len() < 24 {
        return None;
    }
    let disc = &data[..8];
    if program_id == &*METEORA_DLMM
        && num_accounts >= 15
        && (disc == SWAP_DISC.as_slice() || disc == SWAP2_DISC.as_slice())
    {
        return Some((DexKind::MeteoraDlmm, None));
    }
    if program_id == &*METEORA_DAMM_V1 && num_accounts >= 15 && disc == SWAP_DISC.as_slice() {
        return Some((DexKind::MeteoraDammV1, None));
    }
    if program_id == &*METEORA_DAMM_V2 && num_accounts >= 14 && disc == SWAP_DISC.as_slice() {
        return Some((DexKind::MeteoraDammV2, None));
    }
    None
}

pub fn roles(t: &SwapTemplate) -> Result<Roles> {
    match t.dex {
        DexKind::MeteoraDlmm => {
            require_accounts(t, 15)?;
            Ok(Roles { user: 10, token_in: Some(4), token_out: Some(5) })
        }
        DexKind::MeteoraDammV1 => {
            require_accounts(t, 15)?;
            Ok(Roles { user: 12, token_in: Some(1), token_out: Some(2) })
        }
        DexKind::MeteoraDammV2 => {
            require_accounts(t, 14)?;
            Ok(Roles { user: 8, token_in: Some(2), token_out: Some(3) })
        }
        other => bail!("meteora::roles called with {other}"),
    }
}

/// All three Meteora programs are in-specified:
/// `[disc:8][amount_in:u64][min_amount_out:u64]` (+ tail for DLMM swap2).
pub fn patch(t: &SwapTemplate, amounts: &SwapAmounts) -> Result<Vec<u8>> {
    let mut data = t.data.clone();
    write_u64(&mut data, 8, amounts.in_amount)?;
    write_u64(&mut data, 16, amounts.min_out)?;
    Ok(data)
}

/// Flip for DLMM and DAMM v2 — pure account permutation, no chain reads.
pub fn flip(t: &SwapTemplate) -> Result<SwapTemplate> {
    let mut accounts = t.accounts.clone();
    match t.dex {
        DexKind::MeteoraDlmm => {
            require_accounts(t, 15)?;
            accounts.swap(4, 5); // user token in/out
        }
        DexKind::MeteoraDammV2 => {
            require_accounts(t, 14)?;
            accounts.swap(2, 3); // input/output token accounts (vaults are a/b-fixed)
        }
        other => bail!("meteora::flip called with {other}"),
    }
    Ok(SwapTemplate {
        dex: t.dex,
        program_id: t.program_id,
        accounts,
        data: t.data.clone(),
        side: Side::Sell,
    })
}

/// Flip for Dynamic AMM v1. The `protocol_token_fee` account must match the
/// input side, so we read the pool state once and select the other side's fee
/// account.
///
/// Pool layout (relevant prefix): `[disc:8][lp_mint:32][token_a_mint:32]
/// [token_b_mint:32][a_vault:32][b_vault:32][a_vault_lp:32][b_vault_lp:32]
/// [a_vault_lp_bump:1][enabled:1][protocol_token_a_fee:32]
/// [protocol_token_b_fee:32]...`
///
/// The chosen offsets are self-validating: if the parsed mints don't include
/// the traded mint the flip fails loudly instead of sending a broken swap.
pub async fn flip_damm_v1(
    t: &SwapTemplate,
    rpc: &RpcClient,
    traded_mint: &Pubkey,
) -> Result<SwapTemplate> {
    require_accounts(t, 15)?;
    let pool_key = t.accounts[0].pubkey;
    let pool = rpc
        .get_account(&pool_key)
        .await
        .context("fetching meteora dynamic-amm pool state for exit")?;
    let data = &pool.data;
    if data.len() < 298 {
        bail!("meteora dynamic-amm pool account unexpectedly small ({} bytes)", data.len());
    }
    let token_a_mint = Pubkey::try_from(&data[40..72]).unwrap();
    let token_b_mint = Pubkey::try_from(&data[72..104]).unwrap();
    let protocol_token_a_fee = Pubkey::try_from(&data[234..266]).unwrap();
    let protocol_token_b_fee = Pubkey::try_from(&data[266..298]).unwrap();

    // Exiting means the *input* is the traded token.
    let fee_account = if token_a_mint == *traded_mint {
        protocol_token_a_fee
    } else if token_b_mint == *traded_mint {
        protocol_token_b_fee
    } else {
        bail!(
            "meteora pool {pool_key} mints ({token_a_mint}, {token_b_mint}) \
             don't include traded mint {traded_mint} — refusing to flip"
        );
    };

    let mut accounts = t.accounts.clone();
    accounts.swap(1, 2); // user source/destination
    accounts[11].pubkey = fee_account;
    Ok(SwapTemplate {
        dex: t.dex,
        program_id: t.program_id,
        accounts,
        data: t.data.clone(),
        side: Side::Sell,
    })
}

pub fn price_source(t: &SwapTemplate) -> Option<PriceSource> {
    match t.dex {
        DexKind::MeteoraDlmm => Some(PriceSource::DlmmState(t.accounts.first()?.pubkey)),
        DexKind::MeteoraDammV1 => Some(PriceSource::VaultPair(
            t.accounts.get(5)?.pubkey,
            t.accounts.get(6)?.pubkey,
        )),
        DexKind::MeteoraDammV2 => Some(PriceSource::VaultPair(
            t.accounts.get(4)?.pubkey,
            t.accounts.get(5)?.pubkey,
        )),
        _ => None,
    }
}

pub fn liquidity_vaults(t: &SwapTemplate) -> Option<(Pubkey, Pubkey)> {
    match t.dex {
        DexKind::MeteoraDlmm => Some((t.accounts.get(2)?.pubkey, t.accounts.get(3)?.pubkey)),
        DexKind::MeteoraDammV1 => Some((t.accounts.get(5)?.pubkey, t.accounts.get(6)?.pubkey)),
        DexKind::MeteoraDammV2 => Some((t.accounts.get(4)?.pubkey, t.accounts.get(5)?.pubkey)),
        _ => None,
    }
}

/// Price (lamports per raw token) from a DLMM LbPair account.
///
/// Relevant layout: `active_id: i32` at offset 76, `bin_step: u16` at 80,
/// `token_x_mint` at 88, `token_y_mint` at 120. Bin price is
/// `(1 + bin_step/10000)^active_id`, quoted as raw-Y-per-raw-X.
///
/// Mint comparison doubles as layout validation: if the parsed mints don't
/// match the position we return `None` and the risk engine falls back to
/// retrying next tick.
pub fn dlmm_price(data: &[u8], mint: &Pubkey) -> Option<f64> {
    if data.len() < 152 {
        return None;
    }
    let active_id = i32::from_le_bytes(data[76..80].try_into().ok()?);
    let bin_step = u16::from_le_bytes(data[80..82].try_into().ok()?);
    let token_x = Pubkey::try_from(&data[88..120]).ok()?;
    let token_y = Pubkey::try_from(&data[120..152]).ok()?;
    if bin_step == 0 {
        return None;
    }
    let price_y_per_x = (1.0 + bin_step as f64 / 10_000.0).powi(active_id);
    if token_x == *mint && token_y == *WSOL_MINT {
        Some(price_y_per_x)
    } else if token_x == *WSOL_MINT && token_y == *mint {
        Some(1.0 / price_y_per_x)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sdk::instruction::AccountMeta;

    #[test]
    fn dlmm_flip_swaps_user_accounts_only() {
        let accounts: Vec<AccountMeta> = (0..16)
            .map(|_| AccountMeta::new(Pubkey::new_unique(), false))
            .collect();
        let a4 = accounts[4].pubkey;
        let a5 = accounts[5].pubkey;
        let mut data = Vec::new();
        data.extend_from_slice(SWAP_DISC.as_slice());
        data.extend_from_slice(&[0u8; 16]);
        let t = SwapTemplate {
            dex: DexKind::MeteoraDlmm,
            program_id: *METEORA_DLMM,
            accounts,
            data,
            side: Side::Buy,
        };
        let flipped = flip(&t).unwrap();
        assert_eq!(flipped.accounts[4].pubkey, a5);
        assert_eq!(flipped.accounts[5].pubkey, a4);
        assert_eq!(flipped.accounts[0].pubkey, t.accounts[0].pubkey);
    }
}
