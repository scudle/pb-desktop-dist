//! Raydium support: legacy AMM v4, the CPMM (constant-product) program and the
//! CLMM (concentrated liquidity) program.
//!
//! ## AMM v4 (`675kPX...1Mp8`) — not an Anchor program
//! `swap_base_in`  = tag 9:  `[9][amount_in:u64][minimum_amount_out:u64]`
//! `swap_base_out` = tag 11: `[11][max_amount_in:u64][amount_out:u64]`
//! Account order (18-account form; a 17-account form omits `amm_target_orders`):
//! ```text
//! 0 token_program, 1 amm, 2 amm_authority, 3 amm_open_orders,
//! [4 amm_target_orders], 5 pool_coin_vault, 6 pool_pc_vault,
//! 7 market_program, 8 market, 9 bids, 10 asks, 11 event_queue,
//! 12 market_coin_vault, 13 market_pc_vault, 14 market_vault_signer,
//! 15 user_source, 16 user_destination, 17 user_owner
//! ```
//! The last three accounts are always `source / destination / owner`, so roles
//! are resolved relative to the tail and work for both forms.
//!
//! ## CPMM (`CPMMoo8L...KP1C`)
//! `swap_base_input(amount_in, minimum_amount_out)` /
//! `swap_base_output(max_amount_in, amount_out)`.
//! ```text
//! 0 payer, 1 authority, 2 amm_config, 3 pool_state,
//! 4 input_token_account, 5 output_token_account, 6 input_vault,
//! 7 output_vault, 8 input_token_program, 9 output_token_program,
//! 10 input_token_mint, 11 output_token_mint, 12 observation_state
//! ```
//!
//! ## CLMM (`CAMMCzo5...rWqK`)
//! `swap` (v1) / `swap_v2`: `[disc][amount:u64][other_amount_threshold:u64]
//! [sqrt_price_limit_x64:u128][is_base_input:bool]`. Tick arrays ride as
//! remaining accounts and are reused verbatim from the target's transaction —
//! they were provably valid an instant ago, which is what makes mirroring so
//! much faster than re-deriving them.

use std::str::FromStr;

use anyhow::{bail, Result};
use once_cell::sync::Lazy;
use solana_sdk::pubkey::Pubkey;

use crate::types::{Side, SwapAmounts, SwapTemplate};
use crate::utils::{anchor_discriminator, WSOL_MINT};

use super::{require_accounts, write_u128, write_u64, DexKind, PriceSource, Roles};

pub static RAYDIUM_AMM_V4: Lazy<Pubkey> =
    Lazy::new(|| Pubkey::from_str("675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8").unwrap());
pub static RAYDIUM_CPMM: Lazy<Pubkey> =
    Lazy::new(|| Pubkey::from_str("CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C").unwrap());
pub static RAYDIUM_CLMM: Lazy<Pubkey> =
    Lazy::new(|| Pubkey::from_str("CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK").unwrap());

static SWAP_BASE_INPUT: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("swap_base_input"));
static SWAP_BASE_OUTPUT: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("swap_base_output"));
static CLMM_SWAP: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("swap"));
static CLMM_SWAP_V2: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("swap_v2"));

const AMM_V4_SWAP_BASE_IN: u8 = 9;
const AMM_V4_SWAP_BASE_OUT: u8 = 11;

// Raydium CLMM sqrt-price bounds (Q64.64). Exits pass a value strictly inside
// the bounds, which the program accepts as "no limit".
const CLMM_MIN_SQRT_PRICE_X64: u128 = 4295048016;
const CLMM_MAX_SQRT_PRICE_X64: u128 = 79226673521066979257578248091;

pub fn identify(
    program_id: &Pubkey,
    data: &[u8],
    num_accounts: usize,
) -> Option<(DexKind, Option<Side>)> {
    if program_id == &*RAYDIUM_AMM_V4 {
        if data.len() >= 17
            && (data[0] == AMM_V4_SWAP_BASE_IN || data[0] == AMM_V4_SWAP_BASE_OUT)
            && num_accounts >= 17
        {
            return Some((DexKind::RaydiumAmmV4, None));
        }
        return None;
    }
    if data.len() < 8 {
        return None;
    }
    let disc = &data[..8];
    if program_id == &*RAYDIUM_CPMM
        && num_accounts >= 13
        && (disc == SWAP_BASE_INPUT.as_slice() || disc == SWAP_BASE_OUTPUT.as_slice())
    {
        return Some((DexKind::RaydiumCpmm, None));
    }
    if program_id == &*RAYDIUM_CLMM
        && num_accounts >= 10
        && (disc == CLMM_SWAP.as_slice() || disc == CLMM_SWAP_V2.as_slice())
    {
        return Some((DexKind::RaydiumClmm, None));
    }
    None
}

fn is_clmm_v2(data: &[u8]) -> bool {
    data.len() >= 8 && data[..8] == *CLMM_SWAP_V2
}

pub fn roles(t: &SwapTemplate) -> Result<Roles> {
    match t.dex {
        DexKind::RaydiumAmmV4 => {
            require_accounts(t, 17)?;
            let n = t.accounts.len();
            Ok(Roles { user: n - 1, token_in: Some(n - 3), token_out: Some(n - 2) })
        }
        DexKind::RaydiumCpmm => {
            require_accounts(t, 13)?;
            Ok(Roles { user: 0, token_in: Some(4), token_out: Some(5) })
        }
        DexKind::RaydiumClmm => {
            require_accounts(t, 10)?;
            Ok(Roles { user: 0, token_in: Some(3), token_out: Some(4) })
        }
        other => bail!("raydium::roles called with {other}"),
    }
}

pub fn patch(t: &SwapTemplate, amounts: &SwapAmounts) -> Result<Vec<u8>> {
    let mut data = t.data.clone();
    match t.dex {
        DexKind::RaydiumAmmV4 => {
            if data.len() < 17 {
                bail!("raydium v4 swap data too short");
            }
            if data[0] == AMM_V4_SWAP_BASE_IN {
                data[1..9].copy_from_slice(&amounts.in_amount.to_le_bytes());
                data[9..17].copy_from_slice(&amounts.min_out.to_le_bytes());
            } else {
                data[1..9].copy_from_slice(&amounts.max_in.to_le_bytes());
                data[9..17].copy_from_slice(&amounts.est_out.to_le_bytes());
            }
        }
        DexKind::RaydiumCpmm => {
            if data[..8] == *SWAP_BASE_INPUT {
                write_u64(&mut data, 8, amounts.in_amount)?;
                write_u64(&mut data, 16, amounts.min_out)?;
            } else {
                write_u64(&mut data, 8, amounts.max_in)?;
                write_u64(&mut data, 16, amounts.est_out)?;
            }
        }
        DexKind::RaydiumClmm => {
            // [amount][other_amount_threshold][sqrt_price_limit][is_base_input]
            if data.len() < 41 {
                bail!("raydium clmm swap data too short");
            }
            let is_input_specified = data[40] != 0;
            if is_input_specified {
                write_u64(&mut data, 8, amounts.in_amount)?;
                write_u64(&mut data, 16, amounts.min_out)?;
            } else {
                write_u64(&mut data, 8, amounts.est_out)?;
                write_u64(&mut data, 16, amounts.max_in)?;
            }
            // sqrt_price_limit is kept verbatim: we trade the same direction
            // as the observed swap, so the target's bound remains valid.
        }
        other => bail!("raydium::patch called with {other}"),
    }
    Ok(data)
}

/// Lamports to wrap for a CLMM buy (out-specified mirrors need headroom).
pub fn clmm_wrap_amount(t: &SwapTemplate, amounts: &SwapAmounts) -> u64 {
    if t.data.len() >= 41 && t.data[40] == 0 {
        amounts.max_in
    } else {
        amounts.in_amount
    }
}

pub fn flip(t: &SwapTemplate) -> Result<SwapTemplate> {
    let mut accounts = t.accounts.clone();
    let mut data = t.data.clone();
    match t.dex {
        DexKind::RaydiumAmmV4 => {
            require_accounts(t, 17)?;
            let n = accounts.len();
            accounts.swap(n - 3, n - 2); // source <-> destination
            // Always emit an in-specified swap for exits.
            data = vec![0u8; 17];
            data[0] = AMM_V4_SWAP_BASE_IN;
        }
        DexKind::RaydiumCpmm => {
            require_accounts(t, 13)?;
            accounts.swap(4, 5); // user token accounts
            accounts.swap(6, 7); // vaults
            accounts.swap(8, 9); // token programs
            accounts.swap(10, 11); // mints
            data = Vec::with_capacity(24);
            data.extend_from_slice(SWAP_BASE_INPUT.as_slice());
            data.extend_from_slice(&[0u8; 16]);
        }
        DexKind::RaydiumClmm => {
            require_accounts(t, 10)?;
            accounts.swap(3, 4); // user token accounts
            accounts.swap(5, 6); // vaults
            if is_clmm_v2(&t.data) && accounts.len() >= 13 {
                accounts.swap(11, 12); // vault mints (swap_v2 only)
            }
            if data.len() < 41 {
                bail!("raydium clmm swap data too short");
            }
            // Opposite direction: pick the no-limit sentinel on the other
            // side of the current price. The original (successful) swap's
            // limit tells us which direction it traded.
            let orig_limit = u128::from_le_bytes(data[24..40].try_into().unwrap());
            let new_limit = if orig_limit <= u64::MAX as u128 {
                CLMM_MAX_SQRT_PRICE_X64 - 1
            } else {
                CLMM_MIN_SQRT_PRICE_X64 + 1
            };
            write_u64(&mut data, 8, 0)?;
            write_u64(&mut data, 16, 0)?;
            write_u128(&mut data, 24, new_limit)?;
            data[40] = 1; // we always specify the input (token) amount
            data.truncate(41); // drop any trailing bytes from the original
        }
        other => bail!("raydium::flip called with {other}"),
    }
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
        DexKind::RaydiumAmmV4 => {
            let (a, b) = v4_vaults(t)?;
            Some(PriceSource::VaultPair(a, b))
        }
        DexKind::RaydiumCpmm => Some(PriceSource::VaultPair(
            t.accounts.get(6)?.pubkey,
            t.accounts.get(7)?.pubkey,
        )),
        DexKind::RaydiumClmm => Some(PriceSource::ClmmState(t.accounts.get(2)?.pubkey)),
        _ => None,
    }
}

pub fn liquidity_vaults(t: &SwapTemplate) -> Option<(Pubkey, Pubkey)> {
    match t.dex {
        DexKind::RaydiumAmmV4 => v4_vaults(t),
        DexKind::RaydiumCpmm => Some((t.accounts.get(6)?.pubkey, t.accounts.get(7)?.pubkey)),
        DexKind::RaydiumClmm => Some((t.accounts.get(5)?.pubkey, t.accounts.get(6)?.pubkey)),
        _ => None,
    }
}

/// Pool vault indices differ between the 17- and 18-account forms of AMM v4.
fn v4_vaults(t: &SwapTemplate) -> Option<(Pubkey, Pubkey)> {
    let (a, b) = if t.accounts.len() >= 18 { (5, 6) } else { (4, 5) };
    Some((t.accounts.get(a)?.pubkey, t.accounts.get(b)?.pubkey))
}

/// Price (lamports per raw token) from CLMM pool state.
///
/// PoolState layout: `[disc:8][bump:1][amm_config:32][owner:32]
/// [token_mint_0:32][token_mint_1:32][vault_0:32][vault_1:32]
/// [observation_key:32][dec0:1][dec1:1][tick_spacing:2][liquidity:16]
/// [sqrt_price_x64:16]...` — sqrt price is token1-per-token0 in Q64.64.
pub fn clmm_price(data: &[u8], mint: &Pubkey) -> Option<f64> {
    if data.len() < 269 {
        return None;
    }
    let mint0 = Pubkey::try_from(&data[73..105]).ok()?;
    let mint1 = Pubkey::try_from(&data[105..137]).ok()?;
    let sqrt_price_x64 = u128::from_le_bytes(data[253..269].try_into().ok()?);
    let sqrt = sqrt_price_x64 as f64 / 2f64.powi(64);
    let price_1_per_0 = sqrt * sqrt; // raw token1 per raw token0
    if price_1_per_0 <= 0.0 {
        return None;
    }
    if mint0 == *mint && mint1 == *WSOL_MINT {
        Some(price_1_per_0)
    } else if mint0 == *WSOL_MINT && mint1 == *mint {
        Some(1.0 / price_1_per_0)
    } else {
        None // not SOL-quoted or layout mismatch — caller retries/skips
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sdk::instruction::AccountMeta;

    #[test]
    fn v4_patch_and_flip() {
        let accounts: Vec<AccountMeta> = (0..18)
            .map(|_| AccountMeta::new(Pubkey::new_unique(), false))
            .collect();
        let src = accounts[15].pubkey;
        let dst = accounts[16].pubkey;
        let mut data = vec![0u8; 17];
        data[0] = AMM_V4_SWAP_BASE_IN;
        let t = SwapTemplate {
            dex: DexKind::RaydiumAmmV4,
            program_id: *RAYDIUM_AMM_V4,
            accounts,
            data,
            side: Side::Buy,
        };
        let amounts = SwapAmounts { in_amount: 7, est_out: 100, min_out: 90, max_in: 8 };
        let patched = patch(&t, &amounts).unwrap();
        assert_eq!(u64::from_le_bytes(patched[1..9].try_into().unwrap()), 7);
        assert_eq!(u64::from_le_bytes(patched[9..17].try_into().unwrap()), 90);

        let flipped = flip(&t).unwrap();
        assert_eq!(flipped.accounts[15].pubkey, dst);
        assert_eq!(flipped.accounts[16].pubkey, src);
        assert_eq!(flipped.side, Side::Sell);
    }
}
