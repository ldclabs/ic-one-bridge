use ic_auth_types::ByteBufB64;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::types::*;
use crate::outcall::{
    Agreement, HttpOutcall, LARGE_RESPONSE, OutcallOptions, RpcCall, SMALL_RESPONSE, as_is,
    json_rpc_batch_one, json_rpc_batch_two, json_rpc_call, json_rpc_call_with_options,
    json_rpc_first_with_identity, lower, provider_identity, same, transform_mode,
    two_provider_verdict,
};

/// Response budget for a parsed Solana transaction (`claim_deposit`).
const SOL_TX_RESPONSE: u64 = 64 * 1024;

/// Commitment a blockhash is fetched and a transaction is sent at, and that
/// balances are read at.
const COMMITMENT: &str = "confirmed";

/// Commitment the block height is read at when deciding whether a transaction
/// can still land: a finalized height lags the tip, which errs towards waiting.
const FINALIZED: &str = "finalized";

pub struct SvmClient<T: HttpOutcall> {
    pub providers: Vec<String>,
    outcall: T,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct RpcContext {
    pub slot: u64,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct RpcContextValue<T> {
    pub context: RpcContext,
    pub value: T,
}

#[derive(Debug, Deserialize)]
struct TokenAmount {
    amount: String,
}

impl<H: HttpOutcall> SvmClient<H> {
    pub fn new(providers: Vec<String>, outcall: H) -> Self {
        Self { providers, outcall }
    }

    /// A candidate is obtained once, then a second *independent* provider must
    /// recognize that exact hash at a view at least as new as the candidate's
    /// context (2 HTTPS outcalls instead of 3 — never re-asks the issuer).
    pub async fn get_latest_blockhash(&self) -> Result<LatestBlockhash, String> {
        let (candidate, issuer_id) = json_rpc_first_with_identity(
            &self.outcall,
            &self.providers,
            RpcCall {
                method: "getLatestBlockhash",
                params: &[json!({ "commitment": COMMITMENT })],
                max_response_bytes: SMALL_RESPONSE,
            },
            |res: RpcContextValue<LatestBlockhash>| {
                let mut value = res.value;
                value.to_hash()?;
                value.context_slot = res.context.slot;
                Ok(value)
            },
        )
        .await?;
        let others: Vec<String> = self
            .providers
            .iter()
            .filter(|url| provider_identity(url).is_ok_and(|id| id != issuer_id))
            .cloned()
            .collect();
        if others.is_empty() {
            return Err("2 independent HTTPS providers are required".into());
        }
        json_rpc_call(
            &self.outcall,
            &others,
            RpcCall {
                method: "isBlockhashValid",
                params: &[
                    json!(candidate.blockhash),
                    json!({"commitment": COMMITMENT, "minContextSlot": candidate.context_slot}),
                ],
                max_response_bytes: SMALL_RESPONSE,
            },
            |res: RpcContextValue<bool>| {
                if res.context.slot < candidate.context_slot {
                    return Err("blockhash provider is behind its required context".into());
                }
                res.value.then_some(()).ok_or_else(|| {
                    "independent provider did not validate the recent blockhash".into()
                })
            },
            Agreement::First,
        )
        .await?;
        Ok(candidate)
    }

    /// The status of a transaction, as two providers support it together; see
    /// [`SolTxStatus::reconcile`].
    pub async fn get_signature_status(&self, signature: &str) -> Result<SolTxStatus, String> {
        self.get_signature_statuses(&[signature.to_string()])
            .await?
            .pop()
            .ok_or_else(|| "missing signature status".to_string())
    }

    pub async fn get_signature_status_replicated(
        &self,
        signature: &str,
        min_slot: u64,
    ) -> Result<SolTxStatus, String> {
        let options = OutcallOptions::replicated(transform_mode::with_u64(
            transform_mode::SOL_STATUSES,
            min_slot,
        ));
        let mut statuses = json_rpc_call_with_options(
            &self.outcall,
            &self.providers,
            RpcCall {
                method: "getSignatureStatuses",
                params: &[
                    json!([signature]),
                    json!({ "searchTransactionHistory": true }),
                ],
                max_response_bytes: SMALL_RESPONSE,
            },
            None,
            |res: RpcContextValue<Vec<Option<SignatureStatus>>>| {
                if res.context.slot < min_slot {
                    return Err("signature status provider is behind required context slot".into());
                }
                if res.value.len() != 1 {
                    return Err("missing signature status".into());
                }
                Ok(res
                    .value
                    .into_iter()
                    .map(SolTxStatus::from_signature_status)
                    .collect::<Vec<_>>())
            },
            Agreement::Two(reconcile_status_batch),
            &options,
        )
        .await?;
        statuses
            .pop()
            .ok_or_else(|| "missing signature status".to_string())
    }

    pub async fn get_signature_statuses(
        &self,
        signatures: &[String],
    ) -> Result<Vec<SolTxStatus>, String> {
        if signatures.is_empty() {
            return Ok(Vec::new());
        }
        if signatures.len() > 32 {
            return Err("at most 32 signatures per batch".into());
        }
        let max_response_bytes = if signatures.len() <= 4 {
            SMALL_RESPONSE
        } else {
            LARGE_RESPONSE
        };
        self.call(
            "getSignatureStatuses",
            &[
                json!(signatures),
                json!({ "searchTransactionHistory": true }),
            ],
            max_response_bytes,
            |res: RpcContextValue<Vec<Option<SignatureStatus>>>| {
                if res.value.len() != signatures.len() {
                    return Err("missing signature status".into());
                }
                Ok(res
                    .value
                    .into_iter()
                    .map(SolTxStatus::from_signature_status)
                    .collect::<Vec<_>>())
            },
            Agreement::Two(reconcile_status_batch),
        )
        .await
    }

    /// Never uses the advertised lastValidBlockHeight as evidence. Each provider
    /// must have finalized the original context, reject the actual hash, retain
    /// the relevant history and report no signature **at a context slot at least
    /// as new as the finalized `isBlockhashValid` reply**. Unknown history is an error.
    #[cfg(test)]
    pub async fn expired(&self, signature: &str, validity: &SolValidity) -> Result<bool, String> {
        self.expired_observed_slot(signature, validity)
            .await
            .map(|slot| slot.is_some())
    }

    /// Returns `Ok(Some(max_expiry_slot))` once two independent providers agree
    /// the blockhash expired at `finalized` and the signature is absent at a
    /// `context.slot >= valid.context.slot`. The caller passes that exact slot
    /// into `expired_replicated` so all subnet replicas enforce the same floor.
    pub async fn expired_observed_slot(
        &self,
        signature: &str,
        validity: &SolValidity,
    ) -> Result<Option<u64>, String> {
        let max_slot = std::cell::Cell::new(validity.context_slot);
        let dead = two_provider_verdict(&self.providers, "expiry check", |one| {
            let max_slot = &max_slot;
            async move {
                let p_valid = [
                    json!(validity.blockhash),
                    json!({ "commitment": FINALIZED, "minContextSlot": validity.context_slot }),
                ];
                let p_sig = [
                    Value::Array(vec![signature.into()]),
                    json!({ "searchTransactionHistory": true }),
                ];
                let calls = [
                    RpcCall {
                        method: "isBlockhashValid",
                        params: &p_valid,
                        max_response_bytes: SMALL_RESPONSE,
                    },
                    RpcCall {
                        method: "getFirstAvailableBlock",
                        params: &[],
                        max_response_bytes: SMALL_RESPONSE,
                    },
                    RpcCall {
                        method: "getSignatureStatuses",
                        params: &p_sig,
                        max_response_bytes: SMALL_RESPONSE,
                    },
                ];
                let replies = json_rpc_batch_one(&self.outcall, &one[0], &calls).await?;
                let valid: RpcContextValue<bool> =
                    serde_json::from_value(replies[0].clone()?).map_err(|e| e.to_string())?;
                if valid.context.slot < validity.context_slot || valid.value {
                    return Ok(false);
                }
                let first_slot: u64 =
                    serde_json::from_value(replies[1].clone()?).map_err(|e| e.to_string())?;
                if first_slot > validity.context_slot {
                    return Err("provider history no longer covers this transaction; manual reconciliation required".into());
                }
                let status_res: RpcContextValue<Vec<Option<SignatureStatus>>> =
                    serde_json::from_value(replies[2].clone()?).map_err(|e| e.to_string())?;
                if status_res.context.slot < valid.context.slot {
                    return Err(
                        "signature status backend lagged behind blockhash expiry context".into(),
                    );
                }
                let status = status_res
                    .value
                    .into_iter()
                    .next()
                    .map(SolTxStatus::from_signature_status)
                    .ok_or_else(|| "missing signature status".to_string())?;
                if status == SolTxStatus::Unknown {
                    max_slot.set(max_slot.get().max(valid.context.slot));
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        })
        .await?;
        Ok(dead.then(|| max_slot.get()))
    }

    pub async fn expired_replicated(
        &self,
        signature: &str,
        validity: &SolValidity,
        min_expiry_slot: u64,
    ) -> Result<bool, String> {
        let required_slot = min_expiry_slot.max(validity.context_slot);
        two_provider_verdict(&self.providers, "replicated expiry check", |one| async move {
            let valid_opts = OutcallOptions::replicated(transform_mode::with_u64(
                transform_mode::SOL_BOOL_MIN_SLOT,
                required_slot,
            ));
            let valid: RpcContextValue<bool> = json_rpc_call_with_options(
                &self.outcall,
                one,
                RpcCall {
                    method: "isBlockhashValid",
                    params: &[
                        json!(validity.blockhash),
                        json!({ "commitment": FINALIZED, "minContextSlot": required_slot }),
                    ],
                    max_response_bytes: SMALL_RESPONSE,
                },
                None,
                as_is,
                Agreement::First,
                &valid_opts,
            )
            .await?;
            if valid.context.slot < required_slot || valid.value {
                return Ok(false);
            }
            let hist_opts = OutcallOptions::replicated(transform_mode::with_u64(
                transform_mode::SOL_MAX_SLOT,
                validity.context_slot,
            ));
            let first_slot: u64 = json_rpc_call_with_options(
                &self.outcall,
                one,
                RpcCall {
                    method: "getFirstAvailableBlock",
                    params: &[],
                    max_response_bytes: SMALL_RESPONSE,
                },
                None,
                as_is,
                Agreement::First,
                &hist_opts,
            )
            .await?;
            if first_slot > validity.context_slot {
                return Err("provider history no longer covers this transaction; manual reconciliation required".into());
            }
            let status_opts = OutcallOptions::replicated(transform_mode::with_u64(
                transform_mode::SOL_STATUSES,
                required_slot,
            ));
            let status = json_rpc_call_with_options(
                &self.outcall,
                one,
                RpcCall {
                    method: "getSignatureStatuses",
                    params: &[
                        Value::Array(vec![signature.into()]),
                        json!({ "searchTransactionHistory": true }),
                    ],
                    max_response_bytes: SMALL_RESPONSE,
                },
                None,
                |res: RpcContextValue<Vec<Option<SignatureStatus>>>| {
                    if res.context.slot < required_slot {
                        return Err(
                            "signature status backend lagged behind blockhash expiry context"
                                .into(),
                        );
                    }
                    res.value
                        .into_iter()
                        .next()
                        .map(SolTxStatus::from_signature_status)
                        .ok_or_else(|| "missing signature status".to_string())
                },
                Agreement::First,
                &status_opts,
            )
            .await?;
            Ok(status == SolTxStatus::Unknown)
        })
        .await
    }

    /// Batches pre-signing balance & optional destination ATA existence checks
    /// into 1 HTTP POST per provider (2 outcalls instead of 4–6).
    pub async fn batch_spl_preflight(
        &self,
        owner: &str,
        owner_ata: &str,
        check_to_ata: Option<&str>,
    ) -> Result<(u64, u64, bool), String> {
        let p_bal = [
            Value::String(owner.to_string()),
            json!({ "commitment": COMMITMENT }),
        ];
        let p_tok = [
            Value::String(owner_ata.to_string()),
            json!({ "commitment": COMMITMENT }),
        ];
        let p_ata = check_to_ata.map(|ata| {
            [
                json!(ata),
                json!({"commitment": COMMITMENT, "encoding": "base64", "dataSlice": {"offset": 0, "length": 0}}),
            ]
        });
        let mut calls = vec![
            RpcCall {
                method: "getBalance",
                params: &p_bal,
                max_response_bytes: SMALL_RESPONSE,
            },
            RpcCall {
                method: "getTokenAccountBalance",
                params: &p_tok,
                max_response_bytes: SMALL_RESPONSE,
            },
        ];
        if let Some(params) = p_ata.as_ref() {
            calls.push(RpcCall {
                method: "getAccountInfo",
                params,
                max_response_bytes: SMALL_RESPONSE,
            });
        }
        let batches = json_rpc_batch_two(&self.outcall, &self.providers, &calls).await?;
        let lamports_a: RpcContextValue<u64> =
            serde_json::from_value(batches[0][0].clone()?).map_err(|e| e.to_string())?;
        let lamports_b: RpcContextValue<u64> =
            serde_json::from_value(batches[1][0].clone()?).map_err(|e| e.to_string())?;
        let tok_a: RpcContextValue<TokenAmount> =
            serde_json::from_value(batches[0][1].clone()?).map_err(|e| e.to_string())?;
        let tok_b: RpcContextValue<TokenAmount> =
            serde_json::from_value(batches[1][1].clone()?).map_err(|e| e.to_string())?;
        let amt_a = tok_a
            .value
            .amount
            .parse::<u64>()
            .map_err(|e| format!("token amount {}: {e}", tok_a.value.amount))?;
        let amt_b = tok_b
            .value
            .amount
            .parse::<u64>()
            .map_err(|e| format!("token amount {}: {e}", tok_b.value.amount))?;
        let ata_exists = if let Some(ata) = check_to_ata {
            let e_a: RpcContextValue<Option<Value>> =
                serde_json::from_value(batches[0][2].clone()?).map_err(|e| e.to_string())?;
            let e_b: RpcContextValue<Option<Value>> =
                serde_json::from_value(batches[1][2].clone()?).map_err(|e| e.to_string())?;
            match (e_a.value.is_some(), e_b.value.is_some()) {
                (true, true) => true,
                (false, false) => false,
                _ if self.providers.len() > 2 => self.account_exists(ata).await?,
                _ => false,
            }
        } else {
            true
        };
        Ok((
            lamports_a.value.min(lamports_b.value),
            amt_a.min(amt_b),
            ata_exists,
        ))
    }

    /// Reads and parses a finalized direct SPL deposit transaction for `claim_deposit`.
    pub async fn get_finalized_deposit(
        &self,
        signature: &str,
        mint: &str,
        bridge_owner: &str,
        bridge_ata: &str,
        replicated: bool,
    ) -> Result<ParsedSolDeposit, String> {
        let options = if replicated {
            OutcallOptions::replicated(vec![transform_mode::SOL_PARSED_TX])
        } else {
            OutcallOptions::default()
        };
        json_rpc_call_with_options(
            &self.outcall,
            &self.providers,
            RpcCall {
                method: "getTransaction",
                params: &[
                    json!(signature),
                    json!({
                        "encoding": "jsonParsed",
                        "commitment": FINALIZED,
                        "maxSupportedTransactionVersion": 0,
                    }),
                ],
                max_response_bytes: SOL_TX_RESPONSE,
            },
            None,
            |res: Option<Value>| {
                let tx = res.ok_or_else(|| "finalized Solana transaction not found".to_string())?;
                if tx
                    .pointer("/transaction/signatures/0")
                    .and_then(Value::as_str)
                    != Some(signature)
                {
                    return Err("Solana transaction signature does not match the claim".into());
                }
                parse_sol_deposit(&tx, mint, bridge_owner, bridge_ata)
            },
            Agreement::Two(same),
            &options,
        )
        .await
    }

    /// The lamports `pubkey` holds, the lower of two providers' views.
    pub async fn get_balance(&self, pubkey: &str) -> Result<u64, String> {
        self.call(
            "getBalance",
            &[
                Value::String(pubkey.to_string()),
                json!({ "commitment": COMMITMENT }),
            ],
            SMALL_RESPONSE,
            |res: RpcContextValue<u64>| Ok(res.value),
            Agreement::Two(lower),
        )
        .await
    }

    /// The token units a token account holds, the lower of two providers'
    /// views. An account that does not exist is a JSON-RPC error.
    #[cfg(test)]
    pub async fn get_token_account_balance(&self, account: &str) -> Result<u64, String> {
        self.call(
            "getTokenAccountBalance",
            &[
                Value::String(account.to_string()),
                json!({ "commitment": COMMITMENT }),
            ],
            SMALL_RESPONSE,
            |res: RpcContextValue<TokenAmount>| {
                res.value
                    .amount
                    .parse::<u64>()
                    .map_err(|err| format!("token amount {}: {err}", res.value.amount))
            },
            Agreement::Two(lower),
        )
        .await
    }

    /// Preflight is always skipped: the canister signs complete transactions
    /// and polls their status itself, and a preflight simulation would only add
    /// a second chance for a provider to reject a transaction it has already
    /// been handed.
    pub async fn send_transaction(&self, transaction: ByteBufB64) -> Result<String, String> {
        self.call(
            "sendTransaction",
            &[
                Value::String(transaction.to_base64()),
                json!({
                    "encoding": "base64",
                    "commitment": COMMITMENT,
                    "skipPreflight": true,
                }),
            ],
            SMALL_RESPONSE,
            as_is,
            Agreement::First,
        )
        .await
    }

    pub async fn get_mint_config(&self, pubkey: &str) -> Result<MintConfig, String> {
        self.call(
            "getAccountInfo",
            &[
                Value::String(pubkey.to_string()),
                json!({ "commitment": COMMITMENT, "encoding": "jsonParsed" }),
            ],
            LARGE_RESPONSE,
            |res: RpcContextValue<Option<UiAccount>>| {
                mint_config(
                    &res.value
                        .ok_or_else(|| "mint account does not exist".to_string())?,
                )
            },
            Agreement::Two(same),
        )
        .await
    }

    pub async fn account_exists(&self, pubkey: &str) -> Result<bool, String> {
        self.call(
            "getAccountInfo",
            &[
                json!(pubkey),
                json!({"commitment": COMMITMENT, "encoding":"base64", "dataSlice":{"offset":0,"length":0}}),
            ],
            SMALL_RESPONSE,
            |res: RpcContextValue<Option<Value>>| Ok(res.value.is_some()),
            Agreement::TwoPrefer {
                prefer: |a, b| (*a == *b).then_some(*a),
                fallback: |a, b| Ok(a && b),
            },
        )
        .await
    }

    pub async fn account_rent(&self, size: u64) -> Result<u64, String> {
        self.call(
            "getMinimumBalanceForRentExemption",
            &[json!(size), json!({"commitment": COMMITMENT})],
            SMALL_RESPONSE,
            as_is,
            Agreement::Two(same),
        )
        .await
    }

    async fn call<R: DeserializeOwned, T: Clone>(
        &self,
        method: &str,
        params: &[Value],
        max_response_bytes: u64,
        interpret: impl Fn(R) -> Result<T, String>,
        agreement: Agreement<T>,
    ) -> Result<T, String> {
        json_rpc_call(
            &self.outcall,
            &self.providers,
            RpcCall {
                method,
                params,
                max_response_bytes,
            },
            interpret,
            agreement,
        )
        .await
    }
}

fn reconcile_status_batch(
    a: Vec<SolTxStatus>,
    b: Vec<SolTxStatus>,
) -> Result<Vec<SolTxStatus>, String> {
    if a.len() != b.len() {
        return Err("signature batch lengths disagree".into());
    }
    a.into_iter()
        .zip(b)
        .map(|(a, b)| SolTxStatus::reconcile(a, b))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcall::tests::{MockHttpOutcall, result, success_response};

    fn client(mock: &MockHttpOutcall, providers: usize) -> SvmClient<MockHttpOutcall> {
        SvmClient::new(
            (0..providers).map(|i| format!("https://sol{i}")).collect(),
            mock.clone(),
        )
    }

    fn blockhash_json() -> Value {
        json!({
            "context": { "slot": 1234 },
            "value": {
                "blockhash": "3Xdj6drp4pKAM9PH2vZ4w8NHygd8Epp7FKCvzX29VLLH",
                "lastValidBlockHeight": 355385114
            }
        })
    }

    #[test]
    fn test_get_latest_blockhash() {
        // Fetches candidate from sol0 and validates strictly on independent sol1 (2 outcalls, not 3).
        let mock = MockHttpOutcall::new(vec![
            result(blockhash_json()),
            result(json!({"context":{"slot":1235},"value":true})),
        ]);

        let response =
            futures::executor::block_on(client(&mock, 2).get_latest_blockhash()).unwrap();

        assert_eq!(
            response.to_hash().unwrap().to_string(),
            "3Xdj6drp4pKAM9PH2vZ4w8NHygd8Epp7FKCvzX29VLLH"
        );
        assert_eq!(response.last_valid_block_height, 355385114);
        assert_eq!(
            mock.urls(),
            vec!["https://sol0".to_string(), "https://sol1".to_string()]
        );
        assert_eq!(mock.max_response_bytes(), vec![Some(SMALL_RESPONSE); 2]);
    }

    #[test]
    fn test_http_request_fallbacks_between_providers() {
        let mock = MockHttpOutcall::new(vec![
            Err("timeout".to_string()),
            result(blockhash_json()),
            result(json!({"context":{"slot":1234},"value":true})),
        ]);

        futures::executor::block_on(client(&mock, 2).get_latest_blockhash()).unwrap();

        assert_eq!(
            mock.urls(),
            vec![
                "https://sol0".to_string(),
                "https://sol1".to_string(),
                "https://sol0".to_string(),
            ]
        );
    }

    #[test]
    fn test_call_handles_error_payload() {
        let mock = MockHttpOutcall::new(vec![success_response(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {"code": -32000, "message": "custom error"}
        }))]);

        let result = futures::executor::block_on(client(&mock, 2).get_balance("pk"));
        assert!(result.unwrap_err().contains("custom error"));
    }

    #[test]
    fn test_send_transaction_returns_signature() {
        let mock = MockHttpOutcall::new(vec![result("5N7signature".into())]);

        let signature =
            futures::executor::block_on(client(&mock, 2).send_transaction([1, 2, 3, 4].into()))
                .unwrap();

        assert_eq!(signature, "5N7signature");
    }

    #[test]
    fn signature_status_is_the_verdict_two_providers_support() {
        let finalized = json!({
            "context": {"slot": 321},
            "value": [{"slot": 320, "confirmations": null, "confirmationStatus": "finalized", "err": null}]
        });
        let confirmed = json!({
            "context": {"slot": 321},
            "value": [{"slot": 320, "confirmations": 5, "confirmationStatus": "confirmed", "err": null}]
        });
        let unknown = json!({"context": {"slot": 321}, "value": [null]});

        let mock = MockHttpOutcall::new(vec![result(finalized.clone()), result(finalized.clone())]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).get_signature_status("sig")),
            Ok(SolTxStatus::Finalized)
        );
        assert_eq!(mock.max_response_bytes(), vec![Some(SMALL_RESPONSE); 2]);

        // one provider is still catching up: landed, not yet final
        let mock = MockHttpOutcall::new(vec![result(finalized.clone()), result(confirmed)]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).get_signature_status("sig")),
            Ok(SolTxStatus::Landed)
        );

        // one provider has it and one does not: it exists somewhere
        let mock = MockHttpOutcall::new(vec![result(finalized), result(unknown.clone())]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).get_signature_status("sig")),
            Ok(SolTxStatus::Landed)
        );

        let mock = MockHttpOutcall::new(vec![result(unknown.clone()), result(unknown)]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).get_signature_status("sig")),
            Ok(SolTxStatus::Unknown)
        );

        let empty = json!({"context": {"slot": 321}, "value": []});
        let mock = MockHttpOutcall::new(vec![result(empty.clone()), result(empty)]);
        let err =
            futures::executor::block_on(client(&mock, 2).get_signature_status("sig")).unwrap_err();
        assert!(err.contains("missing signature status"), "{err}");
    }

    #[test]
    fn expiry_uses_the_hash_context_and_history_not_an_advertised_height() {
        crate::outcall::clear_method_cache();
        let validity = SolValidity {
            blockhash: "hash".into(),
            context_slot: 100,
            last_valid_block_height: 1,
        };
        let batch = |valid: Value, first_slot: u64, status: Value| {
            success_response(json!([
                {"jsonrpc": "2.0", "id": 1, "result": valid},
                {"jsonrpc": "2.0", "id": 2, "result": first_slot},
                {"jsonrpc": "2.0", "id": 3, "result": status}
            ]))
        };
        let unknown = json!({"context":{"slot":300},"value":[null]});
        let expired = json!({"context":{"slot":300},"value":false});

        // 2 batched HTTP POSTs instead of 6 separate outcalls.
        let mock = MockHttpOutcall::new(vec![
            batch(expired.clone(), 50, unknown.clone()),
            batch(expired.clone(), 50, unknown.clone()),
        ]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).expired("sig", &validity)),
            Ok(true)
        );
        assert_eq!(mock.urls(), vec!["https://sol0", "https://sol1"]);

        // Still valid blockhash -> false after 1 provider.
        let mock = MockHttpOutcall::new(vec![batch(
            json!({"context":{"slot":300},"value":true}),
            50,
            unknown.clone(),
        )]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).expired("sig", &validity)),
            Ok(false)
        );

        // Provider behind original context slot -> false.
        let mock = MockHttpOutcall::new(vec![batch(
            json!({"context":{"slot":99},"value":false}),
            50,
            unknown.clone(),
        )]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).expired("sig", &validity)),
            Ok(false)
        );

        // Pruned history -> error.
        let mock = MockHttpOutcall::new(vec![
            batch(expired.clone(), 101, unknown.clone()),
            batch(expired.clone(), 101, unknown),
        ]);
        assert!(futures::executor::block_on(client(&mock, 2).expired("sig", &validity)).is_err());

        // Lagging getSignatureStatuses backend (context.slot 299 < valid.context.slot 300) -> rejected!
        let lagged = json!({"context":{"slot":299},"value":[null]});
        let mock = MockHttpOutcall::new(vec![
            batch(expired.clone(), 50, lagged.clone()),
            batch(expired, 50, lagged),
        ]);
        assert!(futures::executor::block_on(client(&mock, 2).expired("sig", &validity)).is_err());
    }

    #[test]
    fn ata_existence_does_not_depend_on_a_mutable_balance() {
        let mock = MockHttpOutcall::new(vec![
            result(json!({"context":{"slot":1},"value":{"balance":10}})),
            result(json!({"context":{"slot":2},"value":{"balance":11}})),
        ]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).account_exists("ata")),
            Ok(true)
        );
    }

    #[test]
    fn a_signature_batch_uses_only_two_outcalls() {
        let response = json!({"context":{"slot":1},"value":[null,null,null]});
        let mock = MockHttpOutcall::new(vec![result(response.clone()), result(response)]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).get_signature_statuses(&[
                "a".into(),
                "b".into(),
                "c".into()
            ])),
            Ok(vec![SolTxStatus::Unknown; 3])
        );
        assert_eq!(mock.urls().len(), 2);
    }

    #[test]
    fn balances_take_the_lower_view() {
        let mock = MockHttpOutcall::new(vec![
            result(json!({"context": {"slot": 1}, "value": 5000})),
            result(json!({"context": {"slot": 1}, "value": 4000})),
        ]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).get_balance("pk")),
            Ok(4000)
        );

        let mock = MockHttpOutcall::new(vec![
            result(
                json!({"context": {"slot": 1}, "value": {"amount": "12", "decimals": 8, "uiAmount": 1.2e-7}}),
            ),
            result(
                json!({"context": {"slot": 1}, "value": {"amount": "10", "decimals": 8, "uiAmount": 1.0e-7}}),
            ),
        ]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).get_token_account_balance("ata")),
            Ok(10)
        );
    }
}
