use candid::CandidType;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::str::FromStr;

pub use solana_hash::Hash;
pub use solana_pubkey::Pubkey;
pub use solana_transaction::{Message, Signature, Transaction};

/// The subset of a Solana account returned by `getAccountInfo` that contract
/// registration needs. Keeping the parsed payload untyped avoids pulling the
/// validator-side account decoder and its large dependency graph into the
/// canister Wasm.
#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct UiAccount {
    pub data: Value,
    pub owner: String,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LatestBlockhash {
    pub blockhash: String,
    pub last_valid_block_height: u64,
    #[serde(default)]
    pub context_slot: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct SolValidity {
    pub blockhash: String,
    pub context_slot: u64,
    /// Diagnostic only. Expiry is established for the actual blockhash.
    pub last_valid_block_height: u64,
}

impl From<LatestBlockhash> for SolValidity {
    fn from(value: LatestBlockhash) -> Self {
        Self {
            blockhash: value.blockhash,
            context_slot: value.context_slot,
            last_valid_block_height: value.last_valid_block_height,
        }
    }
}

impl LatestBlockhash {
    pub fn to_hash(&self) -> Result<Hash, String> {
        Hash::from_str(&self.blockhash).map_err(|e| format!("Failed to parse blockhash: {}", e))
    }
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SignatureStatus {
    pub slot: u64,
    pub confirmations: Option<u64>,
    // `processed`, `confirmed` or `finalized`
    pub confirmation_status: Option<String>,
    pub err: Option<Value>,
}

impl SignatureStatus {
    /// A transaction only counts as finalized when it also succeeded: a failed
    /// transaction still reaches the `finalized` commitment level, but it moved
    /// no funds and must never be treated as a completed transfer.
    pub fn is_finalized(&self) -> bool {
        !self.is_error()
            && self
                .confirmation_status
                .as_deref()
                .map(|s| s == "finalized")
                .unwrap_or(false)
    }

    pub fn is_error(&self) -> bool {
        self.err.is_some()
    }
}

/// Where a Solana transaction has got to, as far as the queried providers can
/// tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SolTxStatus {
    /// No provider has the signature in its ledger.
    Unknown,
    /// At least one provider has it, but it is not final on both yet.
    Landed,
    /// Finalized and successful on every provider asked.
    Finalized,
    /// Landed and failed on every provider asked: it moved nothing.
    Failed(String),
}

impl SolTxStatus {
    pub fn from_signature_status(status: Option<SignatureStatus>) -> Self {
        match status {
            None => Self::Unknown,
            Some(status)
                if status.is_error()
                    && status.confirmation_status.as_deref() == Some("finalized") =>
            {
                Self::Failed(status.err.map(|err| err.to_string()).unwrap_or_default())
            }
            Some(status) if status.is_finalized() => Self::Finalized,
            Some(_) => Self::Landed,
        }
    }

    /// The verdict two providers support together. Only a status both report
    /// is acted on; anything they disagree on is treated as a transaction that
    /// exists but is not final, which only ever delays.
    pub fn reconcile(a: Self, b: Self) -> Result<Self, String> {
        Ok(match (a, b) {
            (Self::Finalized, Self::Finalized) => Self::Finalized,
            (Self::Failed(err), Self::Failed(_)) => Self::Failed(err),
            (Self::Unknown, Self::Unknown) => Self::Unknown,
            _ => Self::Landed,
        })
    }
}

#[cfg(test)]
pub fn get_mint_decimals(account: &UiAccount) -> Result<u8, String> {
    Ok(mint_config(account)?.decimals)
}

pub const TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
pub const TOKEN_2022_PROGRAM: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintConfig {
    pub program: String,
    pub decimals: u8,
    pub token_account_size: u64,
}

/// Only fixed-unit tokens without mint extensions are supported. In particular,
/// fee/hook/interest/confidential-transfer semantics cannot enter the accounting.
pub fn mint_config(account: &UiAccount) -> Result<MintConfig, String> {
    if account.owner != TOKEN_PROGRAM && account.owner != TOKEN_2022_PROGRAM {
        return Err("unsupported token program".into());
    }
    if account
        .data
        .pointer("/parsed/info/isInitialized")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err("mint must be initialized".into());
    }
    if let Some(extensions) = account.data.pointer("/parsed/info/extensions")
        && !extensions.as_array().is_some_and(Vec::is_empty)
    {
        return Err("mint extensions are not supported; transfer fees and hooks must not change bridge amounts".into());
    }
    if let Some(space) = account.data.pointer("/space").and_then(Value::as_u64)
        && space != 82
    {
        return Err(format!(
            "mint account size {space} indicates unsupported extensions (expected 82 bytes)"
        ));
    }
    let account_type = account
        .data
        .pointer("/parsed/type")
        .and_then(Value::as_str)
        .ok_or_else(|| "account data is not JSON-parsed token data".to_string())?;
    if account_type != "mint" {
        return Err("account is not a token mint account".to_string());
    }

    let decimals = account
        .data
        .pointer("/parsed/info/decimals")
        .and_then(Value::as_u64)
        .ok_or_else(|| "token mint decimals are missing or invalid".to_string())?;
    let decimals =
        u8::try_from(decimals).map_err(|_| "token mint decimals exceed u8".to_string())?;
    Ok(MintConfig {
        program: account.owner.clone(),
        decimals,
        token_account_size: if account.owner == TOKEN_PROGRAM {
            165
        } else {
            170
        },
    })
}

/// Verified direct SPL deposit parsed from a finalized `getTransaction` reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSolDeposit {
    pub slot: u64,
    pub amount: u64,
    pub memos: Vec<String>,
}

/// Extracts exact SPL token balance increase for `(mint, bridge_owner)` and
/// all SPL Memo UTF-8 strings from a finalized `jsonParsed` Solana transaction.
pub fn parse_sol_deposit(
    tx: &Value,
    mint: &str,
    bridge_owner: &str,
    bridge_ata: &str,
) -> Result<ParsedSolDeposit, String> {
    let slot = tx
        .get("slot")
        .and_then(Value::as_u64)
        .ok_or_else(|| "transaction missing slot".to_string())?;
    let meta = tx
        .get("meta")
        .ok_or_else(|| "transaction missing meta".to_string())?;
    if meta.get("err") != Some(&Value::Null) {
        return Err("Solana transaction did not report successful execution".into());
    }
    let keys = tx
        .pointer("/transaction/message/accountKeys")
        .and_then(Value::as_array)
        .ok_or("transaction missing account keys")?;
    let ata_index = keys
        .iter()
        .position(|k| {
            k.as_str()
                .or_else(|| k.get("pubkey").and_then(Value::as_str))
                == Some(bridge_ata)
        })
        .ok_or("transaction does not include the bridge token account")?;
    let balance = |field: &str| -> Result<Option<u64>, String> {
        let rows = meta
            .get(field)
            .and_then(Value::as_array)
            .ok_or_else(|| format!("transaction missing {field}"))?;
        for row in rows {
            let index = row["accountIndex"]
                .as_u64()
                .ok_or("invalid token balance index")?;
            if index == ata_index as u64 {
                if row["mint"].as_str() != Some(mint) || row["owner"].as_str() != Some(bridge_owner)
                {
                    return Err("incorrect mint or owner for bridge token balance".into());
                }
                let amount = row
                    .pointer("/uiTokenAmount/amount")
                    .and_then(Value::as_str)
                    .and_then(|v| v.parse().ok())
                    .ok_or("invalid bridge token balance")?;
                return Ok(Some(amount));
            }
        }
        Ok(None)
    };
    let pre_amount = match balance("preTokenBalances")? {
        Some(balance) => balance,
        None if meta["preBalances"].get(ata_index).and_then(Value::as_u64) == Some(0) => 0,
        None => return Err("missing opening balance for existing bridge token account".into()),
    };
    let post_amount = balance("postTokenBalances")?
        .ok_or("transaction does not credit the bridge token account")?;
    let amount = post_amount
        .checked_sub(pre_amount)
        .filter(|delta| *delta > 0)
        .ok_or_else(|| "transaction delivered zero net tokens to the bridge".to_string())?;

    let memo_program = super::spl::MEMO_PROGRAM_ID.to_string();
    let legacy_memo_program = "Memo1UhkJRfHyvLMcVucJwxXeuD728EqVDDwQDxFMNo";
    let memos: Vec<String> = tx
        .pointer("/transaction/message/instructions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|ix| {
                    let pid = ix.get("programId").and_then(Value::as_str)?;
                    if pid != memo_program && pid != legacy_memo_program {
                        return None;
                    }
                    ix.get("parsed").and_then(Value::as_str).map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(ParsedSolDeposit {
        slot,
        amount,
        memos,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(confirmation_status: &str, err: Option<Value>) -> SignatureStatus {
        SignatureStatus {
            slot: 1,
            confirmations: None,
            confirmation_status: Some(confirmation_status.to_string()),
            err,
        }
    }

    #[test]
    fn finalized_but_failed_transaction_is_not_finalized() {
        assert!(status("finalized", None).is_finalized());
        assert!(!status("confirmed", None).is_finalized());

        let failed = status(
            "finalized",
            Some(json!({"InstructionError": [0, "Custom"]})),
        );
        assert!(failed.is_error());
        assert!(!failed.is_finalized());
    }

    #[test]
    fn unfinalized_errors_remain_pending_across_forks() {
        for commitment in ["processed", "confirmed"] {
            let failed = status(
                commitment,
                Some(json!({"InstructionError": [1, "InsufficientFunds"]})),
            );
            assert_eq!(
                SolTxStatus::from_signature_status(Some(failed)),
                SolTxStatus::Landed
            );
        }
    }

    #[test]
    fn transfer_fee_mints_are_rejected_before_enabling_bridging() {
        let account = UiAccount {
            owner: "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb".into(),
            data: json!({"parsed":{"type":"mint","info":{"decimals":8,"isInitialized":true,
                "extensions":[{"extension":"transferFeeConfig","state":{}}]}}}),
        };
        assert!(get_mint_decimals(&account).is_err());
    }

    #[test]
    fn a_verdict_needs_both_providers_behind_it() {
        use SolTxStatus::*;
        let failed = || Failed("InstructionError".to_string());

        assert_eq!(
            SolTxStatus::from_signature_status(Some(status("finalized", None))),
            Finalized
        );
        assert_eq!(
            SolTxStatus::from_signature_status(Some(status("confirmed", None))),
            Landed
        );
        assert_eq!(
            SolTxStatus::from_signature_status(Some(status("finalized", Some(json!("x"))))),
            Failed("\"x\"".to_string())
        );
        assert_eq!(SolTxStatus::from_signature_status(None), Unknown);

        assert_eq!(SolTxStatus::reconcile(Finalized, Finalized), Ok(Finalized));
        assert_eq!(SolTxStatus::reconcile(failed(), failed()), Ok(failed()));
        assert_eq!(SolTxStatus::reconcile(Unknown, Unknown), Ok(Unknown));
        assert_eq!(SolTxStatus::reconcile(Finalized, Landed), Ok(Landed));
        assert_eq!(SolTxStatus::reconcile(Finalized, Unknown), Ok(Landed));
        assert_eq!(SolTxStatus::reconcile(failed(), Unknown), Ok(Landed));
        assert_eq!(SolTxStatus::reconcile(Unknown, Landed), Ok(Landed));
    }

    #[test]
    fn extracts_only_the_mint_fields_from_account_info() {
        let account: UiAccount = serde_json::from_value(json!({
            "owner": TOKEN_2022_PROGRAM,
            "lamports": 1_461_600,
            "data": {
                "program": "spl-token-2022",
                "parsed": {
                    "type": "mint",
                    "info": { "decimals": 8, "supply": "1000000", "isInitialized": true }
                },
                "space": 82
            }
        }))
        .unwrap();

        assert_eq!(get_mint_decimals(&account), Ok(8));

        let mut not_a_mint = account;
        not_a_mint.data["parsed"]["type"] = json!("account");
        assert!(get_mint_decimals(&not_a_mint).is_err());

        // Non-82-byte mint space rejects unparsed Token-2022 extensions.
        let oversized = UiAccount {
            owner: TOKEN_2022_PROGRAM.into(),
            data: json!({
                "parsed": { "type": "mint", "info": { "decimals": 8, "isInitialized": true } },
                "space": 182
            }),
        };
        assert!(mint_config(&oversized).is_err());
    }

    #[test]
    fn parse_sol_deposit_extracts_exact_bridge_delta_and_memo() {
        let tx = json!({
            "slot": 42_000,
            "meta": {
                "err": null,
                "preTokenBalances": [{
                    "accountIndex": 1,
                    "mint": "MintAddr",
                    "owner": "BridgeOwner",
                    "uiTokenAmount": { "amount": "500" }
                }],
                "postTokenBalances": [{
                    "accountIndex": 1,
                    "mint": "MintAddr",
                    "owner": "BridgeOwner",
                    "uiTokenAmount": { "amount": "1500" }
                }]
            },
            "transaction": {
                "message": {
                    "accountKeys": ["Sender", "BridgeAta"],
                    "instructions": [{
                        "programId": "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr",
                        "parsed": "1bridge:ICP:druyg-tyaaa-aaaaq-aactq-cai"
                    }]
                }
            }
        });
        let parsed = parse_sol_deposit(&tx, "MintAddr", "BridgeOwner", "BridgeAta").unwrap();
        assert_eq!(parsed.slot, 42_000);
        assert_eq!(parsed.amount, 1_000);
        assert_eq!(
            parsed.memos,
            vec!["1bridge:ICP:druyg-tyaaa-aaaaq-aactq-cai"]
        );

        // Wrong recipient ATA or failed tx rejected.
        assert!(parse_sol_deposit(&tx, "MintAddr", "BridgeOwner", "OtherAta").is_err());
        let mut opening = tx.clone();
        opening["meta"]["preTokenBalances"] = Value::Null;
        assert!(parse_sol_deposit(&opening, "MintAddr", "BridgeOwner", "BridgeAta").is_err());
        opening["meta"]["preTokenBalances"] = json!([]);
        opening["meta"]["preBalances"] = json!([5_000, 1_000]);
        assert!(parse_sol_deposit(&opening, "MintAddr", "BridgeOwner", "BridgeAta").is_err());
        opening["meta"]["preBalances"] = json!([5_000, 0]);
        assert_eq!(
            parse_sol_deposit(&opening, "MintAddr", "BridgeOwner", "BridgeAta")
                .unwrap()
                .amount,
            1_500
        );
        let mut failed = tx;
        failed["meta"]["err"] = json!({"InstructionError": [0, "Custom"]});
        assert!(parse_sol_deposit(&failed, "MintAddr", "BridgeOwner", "BridgeAta").is_err());
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::svm::system_transfer_instruction;

    /// `solana-transaction` dropped its `bincode` feature, so the crate now enables
    /// `serde` instead. Both give `Transaction` the same short-vec wire encoding,
    /// and this pins that down: a wrong layout here would mean signing and
    /// broadcasting malformed transactions.
    #[test]
    fn transaction_bincode_layout_matches_solana_wire_format() {
        let from = Pubkey::new_from_array([1u8; 32]);
        let to = Pubkey::new_from_array([2u8; 32]);
        let blockhash = Hash::new_from_array([3u8; 32]);

        let ix = system_transfer_instruction(&from, &to, 1_000);
        let message = Message::new_with_blockhash(&[ix], Some(&from), &blockhash);
        let tx = Transaction {
            message,
            signatures: vec![Signature::from([7u8; 64])],
        };

        let bytes = bincode::serialize(&tx).unwrap();

        // compact-u16 signature count, then the signature itself
        assert_eq!(bytes[0], 1);
        assert_eq!(&bytes[1..65], &[7u8; 64]);

        // message header: 1 required signature, 0 readonly signed, 1 readonly
        // unsigned (the system program), then a compact-u16 account count
        assert_eq!(&bytes[65..68], &[1, 0, 1]);
        assert_eq!(bytes[68], 3);
        assert_eq!(&bytes[69..101], &[1u8; 32]); // payer
        assert_eq!(&bytes[101..133], &[2u8; 32]); // recipient
        assert_eq!(&bytes[133..165], &[0u8; 32]); // system program
        assert_eq!(&bytes[165..197], &[3u8; 32]); // recent blockhash

        // one instruction: program index 2, accounts [0, 1], 12 bytes of data
        // holding SystemInstruction::Transfer (2) and 1000 lamports little-endian
        assert_eq!(&bytes[197..203], &[1, 2, 2, 0, 1, 12]);
        assert_eq!(&bytes[203..215], &[2, 0, 0, 0, 232, 3, 0, 0, 0, 0, 0, 0]);
        assert_eq!(bytes.len(), 215);
    }
}
