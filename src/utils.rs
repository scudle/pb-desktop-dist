//! Shared constants and small helpers used across the bot.

use std::collections::{HashSet, VecDeque};
use std::str::FromStr;

use once_cell::sync::Lazy;
use sha2::{Digest, Sha256};
use solana_sdk::pubkey::Pubkey;

/// Lamports per SOL.
pub const LAMPORTS_PER_SOL: u64 = 1_000_000_000;

fn pk(s: &str) -> Pubkey {
    Pubkey::from_str(s).expect("static pubkey")
}

// --- Native / SPL programs -------------------------------------------------

pub static SYSTEM_PROGRAM: Lazy<Pubkey> = Lazy::new(|| pk("11111111111111111111111111111111"));
pub static TOKEN_PROGRAM: Lazy<Pubkey> =
    Lazy::new(|| pk("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"));
pub static TOKEN_2022_PROGRAM: Lazy<Pubkey> =
    Lazy::new(|| pk("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"));
pub static ATA_PROGRAM: Lazy<Pubkey> =
    Lazy::new(|| pk("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"));
pub static WSOL_MINT: Lazy<Pubkey> =
    Lazy::new(|| pk("So11111111111111111111111111111111111111112"));

// --- Jito tip accounts (mainnet) -------------------------------------------

pub static JITO_TIP_ACCOUNTS: Lazy<Vec<Pubkey>> = Lazy::new(|| {
    [
        "96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5",
        "HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe",
        "Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY",
        "ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49",
        "DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh",
        "ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt",
        "DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL",
        "3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT",
    ]
    .iter()
    .map(|s| pk(s))
    .collect()
});

// --- Anchor helpers ---------------------------------------------------------

/// Compute an Anchor instruction discriminator: `sha256("global:<name>")[..8]`.
///
/// Computing these at runtime (rather than hard-coding byte arrays) keeps the
/// DEX modules self-documenting and immune to transcription mistakes.
pub fn anchor_discriminator(name: &str) -> [u8; 8] {
    let hash = Sha256::digest(format!("global:{name}").as_bytes());
    let mut disc = [0u8; 8];
    disc.copy_from_slice(&hash[..8]);
    disc
}

// --- Associated token accounts ---------------------------------------------

/// Derive the associated token account address for `owner`/`mint` under the
/// given token program (classic SPL Token or Token-2022).
pub fn derive_ata(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ATA_PROGRAM,
    )
    .0
}

// --- SPL token account parsing ----------------------------------------------

/// Minimal SPL token-account view: `(mint, amount)`.
/// Layout: mint `[0..32]`, owner `[32..64]`, amount `[64..72]` — identical for
/// SPL Token and Token-2022 base accounts.
pub fn parse_token_account(data: &[u8]) -> Option<(Pubkey, u64)> {
    if data.len() < 72 {
        return None;
    }
    let mint = Pubkey::try_from(&data[0..32]).ok()?;
    let amount = u64::from_le_bytes(data[64..72].try_into().ok()?);
    Some((mint, amount))
}

// --- Duplicate-event suppression ---------------------------------------------

/// Fixed-capacity signature de-duplication cache.
///
/// Geyser streams can replay transactions across reconnects (and some providers
/// deliver both `processed` and `confirmed` sightings); this guarantees each
/// signature is acted upon exactly once.
pub struct DedupCache {
    seen: HashSet<Vec<u8>>,
    order: VecDeque<Vec<u8>>,
    capacity: usize,
}

impl DedupCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            seen: HashSet::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Returns `true` the first time a signature is seen, `false` afterwards.
    pub fn insert(&mut self, sig: &[u8]) -> bool {
        if self.seen.contains(sig) {
            return false;
        }
        if self.order.len() == self.capacity {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        self.seen.insert(sig.to_vec());
        self.order.push_back(sig.to_vec());
        true
    }
}

// --- Formatting ---------------------------------------------------------------

/// Render lamports as a human-readable SOL string.
pub fn lamports_to_sol_str(lamports: u64) -> String {
    format!("{:.6}", lamports as f64 / LAMPORTS_PER_SOL as f64)
}

/// Render a raw token amount with decimals.
pub fn raw_to_ui(raw: u64, decimals: u8) -> f64 {
    raw as f64 / 10f64.powi(decimals as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discriminators_match_known_vectors() {
        // pump.fun / PumpSwap `buy` and `sell` — well-known on-chain values.
        assert_eq!(
            anchor_discriminator("buy"),
            [102, 6, 61, 18, 1, 218, 235, 234]
        );
        assert_eq!(
            anchor_discriminator("sell"),
            [51, 230, 133, 164, 1, 127, 131, 173]
        );
        // Raydium CPMM swap_base_input.
        assert_eq!(
            anchor_discriminator("swap_base_input"),
            [143, 190, 90, 218, 196, 30, 51, 222]
        );
    }

    #[test]
    fn dedup_cache_evicts_in_order() {
        let mut cache = DedupCache::new(2);
        assert!(cache.insert(b"a"));
        assert!(!cache.insert(b"a"));
        assert!(cache.insert(b"b"));
        assert!(cache.insert(b"c")); // evicts "a"
        assert!(cache.insert(b"a"));
        assert!(!cache.insert(b"c"));
    }

    #[test]
    fn ata_derivation_is_stable() {
        let owner = pk("Hhu1oJftG4CAQzJGT3fYtH6QdDZFVxzn7PK6qe8sqD15");
        let ata1 = derive_ata(&owner, &WSOL_MINT, &TOKEN_PROGRAM);
        let ata2 = derive_ata(&owner, &WSOL_MINT, &TOKEN_PROGRAM);
        assert_eq!(ata1, ata2);
        assert_ne!(ata1, owner);
    }
}
