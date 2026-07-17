//! Trading wallet: keypair loading and token-account helpers.

use anyhow::{bail, Context, Result};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Keypair;
use solana_sdk::signer::Signer;

use crate::utils::{derive_ata, ATA_PROGRAM, SYSTEM_PROGRAM, TOKEN_PROGRAM, WSOL_MINT};

/// The bot's trading wallet.
pub struct Wallet {
    keypair: Keypair,
    pubkey: Pubkey,
}

impl Wallet {
    /// Load a keypair from either a base58-encoded secret key (Phantom export)
    /// or a JSON byte array (`solana-keygen` file contents pasted inline).
    pub fn from_private_key(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        let bytes: Vec<u8> = if raw.starts_with('[') {
            serde_json::from_str::<Vec<u8>>(raw)
                .context("PRIVATE_KEY looks like JSON but failed to parse as a byte array")?
        } else {
            bs58::decode(raw)
                .into_vec()
                .context("PRIVATE_KEY is not valid base58")?
        };
        if bytes.len() != 64 {
            bail!(
                "PRIVATE_KEY must decode to a 64-byte secret key (got {} bytes)",
                bytes.len()
            );
        }
        let keypair = Keypair::from_bytes(&bytes).context("invalid keypair bytes")?;
        let pubkey = keypair.pubkey();
        Ok(Self { keypair, pubkey })
    }

    pub fn pubkey(&self) -> Pubkey {
        self.pubkey
    }

    pub fn keypair(&self) -> &Keypair {
        &self.keypair
    }

    /// Our associated token account for `mint` under `token_program`.
    pub fn ata(&self, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
        derive_ata(&self.pubkey, mint, token_program)
    }

    /// Our wrapped-SOL associated token account (classic token program).
    pub fn wsol_ata(&self) -> Pubkey {
        self.ata(&WSOL_MINT, &TOKEN_PROGRAM)
    }

    /// Current SOL balance in lamports.
    pub async fn sol_balance(&self, rpc: &RpcClient) -> Result<u64> {
        Ok(rpc.get_balance(&self.pubkey).await?)
    }
}

// --- Instruction builders ----------------------------------------------------
//
// Hand-rolled SPL instructions. We deliberately avoid depending on the
// `spl-token` / `spl-associated-token-account` crates: their instruction
// encodings are trivial and stable, and skipping them removes an entire class
// of solana-program version conflicts from the dependency tree.

/// `CreateIdempotent` on the associated-token-account program.
/// No-op (and no error) if the ATA already exists.
pub fn create_ata_idempotent_ix(
    payer: &Pubkey,
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Instruction {
    let ata = derive_ata(owner, mint, token_program);
    Instruction {
        program_id: *ATA_PROGRAM,
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new(ata, false),
            AccountMeta::new_readonly(*owner, false),
            AccountMeta::new_readonly(*mint, false),
            AccountMeta::new_readonly(*SYSTEM_PROGRAM, false),
            AccountMeta::new_readonly(*token_program, false),
        ],
        data: vec![1], // 1 = CreateIdempotent
    }
}

/// SPL Token `SyncNative` — updates a WSOL account's token amount to match the
/// lamports transferred into it.
pub fn sync_native_ix(wsol_account: &Pubkey) -> Instruction {
    Instruction {
        program_id: *TOKEN_PROGRAM,
        accounts: vec![AccountMeta::new(*wsol_account, false)],
        data: vec![17], // 17 = SyncNative
    }
}

/// SPL Token `CloseAccount` — closes a token account and returns all lamports
/// (rent + any wrapped SOL) to `destination`. This is how WSOL is unwrapped.
pub fn close_account_ix(account: &Pubkey, destination: &Pubkey, owner: &Pubkey) -> Instruction {
    Instruction {
        program_id: *TOKEN_PROGRAM,
        accounts: vec![
            AccountMeta::new(*account, false),
            AccountMeta::new(*destination, false),
            AccountMeta::new_readonly(*owner, true),
        ],
        data: vec![9], // 9 = CloseAccount
    }
}
