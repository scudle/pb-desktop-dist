//! Jito Block Engine submission.
//!
//! Transactions carrying a tip instruction are POSTed to the block engine's
//! JSON-RPC `sendTransaction` endpoint (`/api/v1/transactions`), which
//! forwards them to the current and upcoming Jito-enabled leaders for fast
//! inclusion. No authentication keypair is required for this endpoint.
//!
//! The bot always *also* submits through the regular RPC in parallel: the tip
//! instruction is part of the transaction, so whichever path lands it first
//! wins and there is no double-spend risk (identical signature).

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use rand::Rng;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::transaction::VersionedTransaction;

use crate::utils::JITO_TIP_ACCOUNTS;

pub struct JitoClient {
    http: reqwest::Client,
    endpoint: String,
}

impl JitoClient {
    pub fn new(block_engine_url: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .context("building jito http client")?;
        Ok(Self {
            http,
            endpoint: format!("{}/api/v1/transactions", block_engine_url.trim_end_matches('/')),
        })
    }

    /// Pick a random Jito tip account (spreads writes across tip accounts to
    /// avoid write-lock contention between our own transactions).
    pub fn random_tip_account() -> Pubkey {
        let idx = rand::thread_rng().gen_range(0..JITO_TIP_ACCOUNTS.len());
        JITO_TIP_ACCOUNTS[idx]
    }

    /// Submit a signed transaction to the block engine.
    pub async fn send_transaction(&self, tx: &VersionedTransaction) -> Result<String> {
        let serialized = bincode::serialize(tx).context("serializing transaction for jito")?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(serialized);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sendTransaction",
            "params": [encoded, { "encoding": "base64" }],
        });

        let resp = self
            .http
            .post(&self.endpoint)
            .json(&body)
            .send()
            .await
            .context("jito sendTransaction request failed")?;

        let status = resp.status();
        let json: serde_json::Value = resp
            .json()
            .await
            .with_context(|| format!("jito returned non-JSON response (http {status})"))?;

        if let Some(err) = json.get("error") {
            return Err(anyhow!("jito rejected transaction: {err}"));
        }
        json.get("result")
            .and_then(|r| r.as_str())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("jito response missing result: {json}"))
    }
}
