//! Core data types shared between the monitor, executor and risk engine.

use std::time::Instant;

use solana_sdk::{instruction::AccountMeta, pubkey::Pubkey};

use crate::dex::DexKind;

/// Direction of a trade from the perspective of the traded (non-SOL) token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

impl std::fmt::Display for Side {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Side::Buy => write!(f, "BUY"),
            Side::Sell => write!(f, "SELL"),
        }
    }
}

/// A captured DEX swap instruction, lifted verbatim from the target wallet's
/// transaction (with lookup-table addresses already resolved).
///
/// This is the cornerstone of the bot's latency profile: instead of
/// re-deriving pools, vaults, tick arrays and bin arrays via RPC, we reuse the
/// exact account set the target's transaction proved valid moments ago, remap
/// the user-specific accounts to our wallet and patch the amounts.
#[derive(Debug, Clone)]
pub struct SwapTemplate {
    pub dex: DexKind,
    pub program_id: Pubkey,
    /// Fully resolved account list in instruction order. Signer flags are
    /// cleared; the executor re-marks our own wallet as the signer.
    pub accounts: Vec<AccountMeta>,
    /// Raw instruction data as observed on-chain.
    pub data: Vec<u8>,
    /// Side of the swap as originally observed.
    pub side: Side,
}

/// A fully-parsed trade performed by the target wallet.
#[derive(Debug, Clone)]
pub struct TradeEvent {
    /// Base58 signature of the target's transaction.
    pub signature: String,
    pub slot: u64,
    pub side: Side,
    /// The traded (non-SOL) mint.
    pub mint: Pubkey,
    /// Token program owning the mint (SPL Token or Token-2022).
    pub token_program: Pubkey,
    pub token_decimals: u8,
    /// Raw token amount the target bought/sold.
    pub token_amount: u64,
    /// Lamports the target spent (buy) or received (sell), incl. wrapped SOL.
    pub sol_amount: u64,
    /// Target's token balance *before* the trade (raw units). Used for
    /// proportional sell sizing.
    pub target_pre_token_amount: u64,
    pub dex: DexKind,
    pub template: SwapTemplate,
    /// Wall-clock instant the event was decoded — anchor for latency metrics.
    pub detected_at: Instant,
}

impl TradeEvent {
    /// Observed execution price in lamports per raw token unit.
    pub fn observed_price(&self) -> f64 {
        if self.token_amount == 0 {
            return 0.0;
        }
        self.sol_amount as f64 / self.token_amount as f64
    }
}

/// Amounts for an outgoing swap, pre-computed with slippage so each DEX module
/// only has to pick the fields matching its encoding.
#[derive(Debug, Clone, Copy)]
pub struct SwapAmounts {
    /// Exact input amount (lamports for buys, raw tokens for sells).
    pub in_amount: u64,
    /// Expected output at the observed price (raw tokens for buys, lamports
    /// for sells).
    pub est_out: u64,
    /// Minimum acceptable output (slippage-adjusted) for in-specified swaps.
    pub min_out: u64,
    /// Maximum acceptable input (slippage-adjusted) for out-specified swaps.
    pub max_in: u64,
}

/// Why a position is being closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// The target wallet sold, and we are mirroring it.
    CopySell,
    TakeProfit,
    StopLoss,
    TrailingStop,
}

impl std::fmt::Display for ExitReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExitReason::CopySell => write!(f, "copy-sell"),
            ExitReason::TakeProfit => write!(f, "take-profit"),
            ExitReason::StopLoss => write!(f, "stop-loss"),
            ExitReason::TrailingStop => write!(f, "trailing-stop"),
        }
    }
}

/// An open position held by the bot.
#[derive(Debug, Clone)]
pub struct Position {
    pub mint: Pubkey,
    pub token_program: Pubkey,
    pub decimals: u8,
    pub dex: DexKind,
    /// The buy-side template captured at entry; risk-triggered exits flip it.
    pub template: SwapTemplate,
    /// Raw token units currently held.
    pub size_raw: u64,
    /// Lamports spent to open (cost basis for the current size).
    pub cost_lamports: u64,
    /// Entry price in lamports per raw token.
    pub entry_price: f64,
    /// Highest price observed since entry (trailing-stop reference).
    pub high_water: f64,
    /// Most recent price observation.
    pub last_price: f64,
    /// Set while an exit transaction is in flight to avoid double-sells.
    pub exiting: bool,
    pub opened_at: chrono::DateTime<chrono::Utc>,
}

impl Position {
    /// Unrealized PnL in lamports at the last observed price.
    pub fn unrealized_lamports(&self) -> i64 {
        let value = self.last_price * self.size_raw as f64;
        value as i64 - self.cost_lamports as i64
    }

    /// Unrealized PnL as a percentage of cost.
    pub fn unrealized_percent(&self) -> f64 {
        if self.cost_lamports == 0 {
            return 0.0;
        }
        self.unrealized_lamports() as f64 / self.cost_lamports as f64 * 100.0
    }
}
