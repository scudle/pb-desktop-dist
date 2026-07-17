//! Orca Whirlpool (concentrated liquidity) support.
//!
//! `swap` (v1) and `swap_v2` share the data layout
//! `[disc:8][amount:u64][other_amount_threshold:u64][sqrt_price_limit:u128]
//! [amount_specified_is_input:bool][a_to_b:bool]` (+ optional
//! remaining-accounts tail on v2).
//!
//! Account order:
//! ```text
//! v1: 0 token_program, 1 token_authority, 2 whirlpool,
//!     3 token_owner_account_a, 4 token_vault_a, 5 token_owner_account_b,
//!     6 token_vault_b, 7 tick_array_0, 8 tick_array_1, 9 tick_array_2,
//!     10 oracle
//! v2: 0 token_program_a, 1 token_program_b, 2 memo_program,
//!     3 token_authority, 4 whirlpool, 5 token_mint_a, 6 token_mint_b,
//!     7 token_owner_account_a, 8 token_vault_a, 9 token_owner_account_b,
//!     10 token_vault_b, 11..13 tick arrays, 14 oracle
//! ```
//!
//! Accounts are positional by token side (a/b), *not* by direction, so a flip
//! only toggles the `a_to_b` flag and moves the sqrt-price limit to the other
//! sentinel — the account list is unchanged. `tick_array_0` always contains
//! the current tick, so the arrays captured at entry remain valid for a
//! flipped exit of ordinary size.

use std::str::FromStr;

use anyhow::{bail, Result};
use once_cell::sync::Lazy;
use solana_sdk::pubkey::Pubkey;

use crate::types::{Side, SwapAmounts, SwapTemplate};
use crate::utils::{anchor_discriminator, WSOL_MINT};

use super::{require_accounts, write_u128, write_u64, DexKind, PriceSource, Roles};

pub static ORCA_WHIRLPOOL: Lazy<Pubkey> =
    Lazy::new(|| Pubkey::from_str("whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc").unwrap());

static SWAP_DISC: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("swap"));
static SWAP_V2_DISC: Lazy<[u8; 8]> = Lazy::new(|| anchor_discriminator("swap_v2"));

// Whirlpool sqrt-price bounds (Q64.64) — the "no limit" sentinels.
const MIN_SQRT_PRICE: u128 = 4295048016;
const MAX_SQRT_PRICE: u128 = 79226673515401279992447579055;

const DATA_LEN: usize = 8 + 8 + 8 + 16 + 1 + 1; // 42
const IS_INPUT_OFFSET: usize = 40;
const A_TO_B_OFFSET: usize = 41;

pub fn identify(
    program_id: &Pubkey,
    data: &[u8],
    num_accounts: usize,
) -> Option<(DexKind, Option<Side>)> {
    if program_id != &*ORCA_WHIRLPOOL || data.len() < DATA_LEN {
        return None;
    }
    let disc = &data[..8];
    if (disc == SWAP_DISC.as_slice() && num_accounts >= 11)
        || (disc == SWAP_V2_DISC.as_slice() && num_accounts >= 15)
    {
        return Some((DexKind::OrcaWhirlpool, None));
    }
    None
}

fn is_v2(data: &[u8]) -> bool {
    data.len() >= 8 && data[..8] == *SWAP_V2_DISC
}

fn a_to_b(data: &[u8]) -> bool {
    data.len() > A_TO_B_OFFSET && data[A_TO_B_OFFSET] != 0
}

pub fn roles(t: &SwapTemplate) -> Result<Roles> {
    let (user, owner_a, owner_b) = if is_v2(&t.data) {
        require_accounts(t, 15)?;
        (3usize, 7usize, 9usize)
    } else {
        require_accounts(t, 11)?;
        (1, 3, 5)
    };
    // Direction decides which owner account is the input.
    let (token_in, token_out) = if a_to_b(&t.data) {
        (owner_a, owner_b)
    } else {
        (owner_b, owner_a)
    };
    Ok(Roles { user, token_in: Some(token_in), token_out: Some(token_out) })
}

pub fn patch(t: &SwapTemplate, amounts: &SwapAmounts) -> Result<Vec<u8>> {
    let mut data = t.data.clone();
    if data.len() < DATA_LEN {
        bail!("whirlpool swap data too short");
    }
    let input_specified = data[IS_INPUT_OFFSET] != 0;
    if input_specified {
        write_u64(&mut data, 8, amounts.in_amount)?;
        write_u64(&mut data, 16, amounts.min_out)?;
    } else {
        write_u64(&mut data, 8, amounts.est_out)?;
        write_u64(&mut data, 16, amounts.max_in)?;
    }
    Ok(data)
}

/// Lamports to wrap for a buy: out-specified mirrors need slippage headroom.
pub fn wrap_amount(t: &SwapTemplate, amounts: &SwapAmounts) -> u64 {
    if t.data.len() > IS_INPUT_OFFSET && t.data[IS_INPUT_OFFSET] == 0 {
        amounts.max_in
    } else {
        amounts.in_amount
    }
}

pub fn flip(t: &SwapTemplate) -> Result<SwapTemplate> {
    let mut data = t.data.clone();
    if data.len() < DATA_LEN {
        bail!("whirlpool swap data too short");
    }
    let new_a_to_b = !a_to_b(&data);
    data[A_TO_B_OFFSET] = new_a_to_b as u8;
    data[IS_INPUT_OFFSET] = 1; // exits always specify the token input amount
    let sentinel = if new_a_to_b { MIN_SQRT_PRICE } else { MAX_SQRT_PRICE };
    write_u64(&mut data, 8, 0)?;
    write_u64(&mut data, 16, 0)?;
    write_u128(&mut data, 24, sentinel)?;
    Ok(SwapTemplate {
        dex: t.dex,
        program_id: t.program_id,
        accounts: t.accounts.clone(), // positional by token side — unchanged
        data,
        side: Side::Sell,
    })
}

pub fn price_source(t: &SwapTemplate) -> Option<PriceSource> {
    let pool_idx = if is_v2(&t.data) { 4 } else { 2 };
    Some(PriceSource::WhirlpoolState(t.accounts.get(pool_idx)?.pubkey))
}

pub fn liquidity_vaults(t: &SwapTemplate) -> Option<(Pubkey, Pubkey)> {
    let (a, b) = if is_v2(&t.data) { (8, 10) } else { (4, 6) };
    Some((t.accounts.get(a)?.pubkey, t.accounts.get(b)?.pubkey))
}

/// Price (lamports per raw token) from Whirlpool state.
///
/// Layout: `[disc:8][whirlpools_config:32][bump:1][tick_spacing:2]
/// [tick_spacing_seed:2][fee_rate:2][protocol_fee_rate:2][liquidity:16]
/// [sqrt_price:16][tick_current:4][protocol_fee_owed_a:8]
/// [protocol_fee_owed_b:8][token_mint_a:32]...[token_mint_b @ 181]`.
/// sqrt price is raw-B-per-raw-A in Q64.64.
pub fn whirlpool_price(data: &[u8], mint: &Pubkey) -> Option<f64> {
    if data.len() < 213 {
        return None;
    }
    let sqrt_price = u128::from_le_bytes(data[65..81].try_into().ok()?);
    let mint_a = Pubkey::try_from(&data[101..133]).ok()?;
    let mint_b = Pubkey::try_from(&data[181..213]).ok()?;
    let sqrt = sqrt_price as f64 / 2f64.powi(64);
    let price_b_per_a = sqrt * sqrt;
    if price_b_per_a <= 0.0 {
        return None;
    }
    if mint_a == *mint && mint_b == *WSOL_MINT {
        Some(price_b_per_a)
    } else if mint_a == *WSOL_MINT && mint_b == *mint {
        Some(1.0 / price_b_per_a)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sdk::instruction::AccountMeta;

    fn v1_template(a_to_b_flag: bool) -> SwapTemplate {
        let accounts: Vec<AccountMeta> = (0..11)
            .map(|_| AccountMeta::new(Pubkey::new_unique(), false))
            .collect();
        let mut data = Vec::new();
        data.extend_from_slice(SWAP_DISC.as_slice());
        data.extend_from_slice(&[0u8; 32]);
        data.push(1); // amount_specified_is_input
        data.push(a_to_b_flag as u8);
        SwapTemplate {
            dex: DexKind::OrcaWhirlpool,
            program_id: *ORCA_WHIRLPOOL,
            accounts,
            data,
            side: Side::Buy,
        }
    }

    #[test]
    fn roles_follow_direction() {
        let t = v1_template(true);
        let r = roles(&t).unwrap();
        assert_eq!(r.token_in, Some(3));
        assert_eq!(r.token_out, Some(5));

        let t = v1_template(false);
        let r = roles(&t).unwrap();
        assert_eq!(r.token_in, Some(5));
        assert_eq!(r.token_out, Some(3));
    }

    #[test]
    fn flip_toggles_direction_and_sets_sentinel() {
        let t = v1_template(true);
        let f = flip(&t).unwrap();
        assert!(!a_to_b(&f.data));
        let limit = u128::from_le_bytes(f.data[24..40].try_into().unwrap());
        assert_eq!(limit, MAX_SQRT_PRICE);
        assert_eq!(f.accounts.len(), t.accounts.len());
    }
}
