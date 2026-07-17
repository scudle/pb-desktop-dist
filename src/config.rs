//! Environment-driven configuration with validation.
//!
//! Every knob is read once at startup from the process environment (a `.env`
//! file is loaded first if present). Invalid values fail fast with a clear
//! message rather than surfacing as strange runtime behaviour.

use std::collections::HashSet;
use std::str::FromStr;

use anyhow::{bail, Context, Result};
use solana_sdk::commitment_config::CommitmentConfig;
use solana_sdk::pubkey::Pubkey;

use crate::utils::LAMPORTS_PER_SOL;

/// What to do with our position when the target wallet sells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SellMode {
    /// Sell the entire position.
    Full,
    /// Sell the same fraction of our position as the target sold of theirs.
    Proportional,
    /// Always sell a fixed percentage of our position.
    Percent,
}

impl FromStr for SellMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(SellMode::Full),
            "proportional" => Ok(SellMode::Proportional),
            "percent" | "percentage" | "fixed" => Ok(SellMode::Percent),
            other => bail!("invalid SELL_MODE '{other}' (expected full | proportional | percent)"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    // Wallet
    pub private_key: String,
    pub target_wallet: Pubkey,

    // RPC / streaming
    pub rpc_https: String,
    #[allow(dead_code)] // reserved for future WS-based confirmation tracking
    pub rpc_wss: Option<String>,
    pub grpc_endpoint: String,
    pub grpc_x_token: Option<String>,
    pub grpc_commitment: String,

    // Copy trading
    pub copy_sol_lamports: u64,
    pub sell_mode: SellMode,
    pub sell_percent: f64,
    pub slippage_bps: u64,

    // Risk management
    pub take_profit_percent: Option<f64>,
    pub stop_loss_percent: Option<f64>,
    pub trailing_stop_percent: Option<f64>,
    pub max_position_sol: f64,
    pub max_open_positions: usize,
    pub max_daily_loss_sol: f64,
    pub blacklist_mints: HashSet<Pubkey>,
    pub whitelist_mints: HashSet<Pubkey>,
    pub min_liquidity_sol: Option<f64>,
    pub min_market_cap_sol: Option<f64>,
    pub min_holder_count: Option<u64>,

    // Transaction settings
    pub priority_fee_microlamports: u64,
    pub compute_unit_limit: u32,
    pub jito_enabled: bool,
    pub jito_block_engine_url: String,
    pub jito_tip_lamports: u64,
    pub jupiter_fallback: bool,

    // Operational
    pub log_level: String,
    pub log_format: String,
    pub confirm_timeout_secs: u64,
    pub max_tx_retries: u32,
    pub price_poll_ms: u64,
    pub status_log_secs: u64,
    pub max_concurrent_executions: usize,
    pub dry_run: bool,
}

fn env_string(key: &str) -> Result<String> {
    std::env::var(key).with_context(|| format!("missing required env var {key}"))
}

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn env_parse<T: FromStr>(key: &str, default: T) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    match env_opt(key) {
        None => Ok(default),
        Some(raw) => raw
            .trim()
            .parse::<T>()
            .map_err(|e| anyhow::anyhow!("invalid value for {key} ('{raw}'): {e}")),
    }
}

/// Parse an optional positive float; `0`, negative or empty disables the knob.
fn env_opt_positive(key: &str) -> Result<Option<f64>> {
    match env_opt(key) {
        None => Ok(None),
        Some(raw) => {
            let v: f64 = raw
                .trim()
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid value for {key} ('{raw}'): {e}"))?;
            Ok(if v > 0.0 { Some(v) } else { None })
        }
    }
}

fn parse_mint_list(key: &str) -> Result<HashSet<Pubkey>> {
    let mut set = HashSet::new();
    if let Some(raw) = env_opt(key) {
        for part in raw.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let pk = Pubkey::from_str(part)
                .map_err(|e| anyhow::anyhow!("invalid pubkey '{part}' in {key}: {e}"))?;
            set.insert(pk);
        }
    }
    Ok(set)
}

impl Config {
    /// Load and validate configuration from the environment.
    pub fn load() -> Result<Self> {
        // Load `.env` if present; real environment variables take precedence.
        let _ = dotenvy::dotenv();

        let copy_sol_amount: f64 = env_parse("COPY_SOL_AMOUNT", 0.0)?;
        if copy_sol_amount <= 0.0 {
            bail!("COPY_SOL_AMOUNT must be a positive SOL amount");
        }

        let slippage_percent: f64 = env_parse("SLIPPAGE", 15.0)?;
        if !(0.0..=100.0).contains(&slippage_percent) {
            bail!("SLIPPAGE must be between 0 and 100 (percent)");
        }

        let sell_mode: SellMode = env_parse("SELL_MODE", SellMode::Full)?;
        let sell_percent: f64 = env_parse("SELL_PERCENT", 100.0)?;
        if sell_mode == SellMode::Percent && !(0.0..=100.0).contains(&sell_percent) {
            bail!("SELL_PERCENT must be between 0 and 100");
        }

        let max_position_sol: f64 = env_parse("MAX_POSITION_SOL", 0.2)?;
        if copy_sol_amount > max_position_sol {
            bail!(
                "COPY_SOL_AMOUNT ({copy_sol_amount}) exceeds MAX_POSITION_SOL ({max_position_sol})"
            );
        }

        let grpc_commitment = env_opt("GRPC_COMMITMENT").unwrap_or_else(|| "processed".into());
        if !["processed", "confirmed", "finalized"].contains(&grpc_commitment.as_str()) {
            bail!("GRPC_COMMITMENT must be processed | confirmed | finalized");
        }

        let jito_tip_sol: f64 = env_parse("JITO_TIP_VALUE", 0.001)?;

        let target_wallet = Pubkey::from_str(env_string("TARGET_WALLET")?.trim())
            .context("TARGET_WALLET is not a valid pubkey")?;

        let cfg = Self {
            private_key: env_string("PRIVATE_KEY")?,
            target_wallet,

            rpc_https: env_string("RPC_HTTPS")?,
            rpc_wss: env_opt("RPC_WSS"),
            grpc_endpoint: env_string("GRPC_ENDPOINT")?,
            grpc_x_token: env_opt("GRPC_X_TOKEN"),
            grpc_commitment,

            copy_sol_lamports: (copy_sol_amount * LAMPORTS_PER_SOL as f64) as u64,
            sell_mode,
            sell_percent,
            slippage_bps: (slippage_percent * 100.0) as u64,

            take_profit_percent: env_opt_positive("TAKE_PROFIT_PERCENT")?,
            stop_loss_percent: env_opt_positive("STOP_LOSS_PERCENT")?,
            trailing_stop_percent: env_opt_positive("TRAILING_STOP_PERCENT")?,
            max_position_sol,
            max_open_positions: env_parse("MAX_OPEN_POSITIONS", 5usize)?,
            max_daily_loss_sol: env_parse("MAX_DAILY_LOSS_SOL", 1.0)?,
            blacklist_mints: parse_mint_list("BLACKLIST_MINTS")?,
            whitelist_mints: parse_mint_list("WHITELIST_MINTS")?,
            min_liquidity_sol: env_opt_positive("MIN_LIQUIDITY_SOL")?,
            min_market_cap_sol: env_opt_positive("MIN_MARKET_CAP_SOL")?,
            min_holder_count: env_opt_positive("MIN_HOLDER_COUNT")?.map(|v| v as u64),

            priority_fee_microlamports: env_parse("PRIORITY_FEE", 100_000u64)?,
            compute_unit_limit: env_parse("COMPUTE_UNIT_LIMIT", 1_400_000u32)?,
            jito_enabled: env_parse("JITO_ENABLED", true)?,
            jito_block_engine_url: env_opt("JITO_BLOCK_ENGINE_URL")
                .unwrap_or_else(|| "https://ny.mainnet.block-engine.jito.wtf".into()),
            jito_tip_lamports: (jito_tip_sol * LAMPORTS_PER_SOL as f64) as u64,
            jupiter_fallback: env_parse("JUPITER_FALLBACK", false)?,

            log_level: env_opt("LOG_LEVEL").unwrap_or_else(|| "info".into()),
            log_format: env_opt("LOG_FORMAT").unwrap_or_else(|| "pretty".into()),
            confirm_timeout_secs: env_parse("CONFIRM_TIMEOUT_SECS", 45u64)?,
            max_tx_retries: env_parse("MAX_TX_RETRIES", 2u32)?,
            price_poll_ms: env_parse("PRICE_POLL_MS", 1500u64)?,
            status_log_secs: env_parse("STATUS_LOG_SECS", 30u64)?,
            max_concurrent_executions: env_parse("MAX_CONCURRENT_EXECUTIONS", 8usize)?,
            dry_run: env_parse("DRY_RUN", false)?,
        };

        Ok(cfg)
    }

    /// Commitment used for transaction confirmation and RPC reads.
    pub fn rpc_commitment(&self) -> CommitmentConfig {
        CommitmentConfig::confirmed()
    }

    /// Slippage as a 0..1 fraction.
    pub fn slippage_fraction(&self) -> f64 {
        self.slippage_bps as f64 / 10_000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sell_mode_parses() {
        assert_eq!("full".parse::<SellMode>().unwrap(), SellMode::Full);
        assert_eq!(
            "Proportional".parse::<SellMode>().unwrap(),
            SellMode::Proportional
        );
        assert_eq!("percent".parse::<SellMode>().unwrap(), SellMode::Percent);
        assert!("bogus".parse::<SellMode>().is_err());
    }
}
