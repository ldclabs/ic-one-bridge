use alloy_primitives::{B256, Bytes, U64, U256, b256, hex::FromHex, keccak256};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::sync::LazyLock;

use crate::outcall::{
    Agreement, BLOCK_RESPONSE, HttpOutcall, LARGE_RESPONSE, OutcallOptions, RpcCall,
    SMALL_RESPONSE, as_is, higher, json_rpc_batch_two, json_rpc_call, json_rpc_call_with_fallback,
    json_rpc_call_with_options, lower, same, transform_mode, two_provider_verdict,
};

pub use alloy_primitives::{Address, TxHash};

/// `keccak256("Transfer(address,address,uint256)")`, the topic of the ERC-20
/// transfer event.
pub const TRANSFER_EVENT: B256 =
    b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");

/// `keccak256("BridgeDeposit(address,address,address,uint256,string,string)")`,
/// emitted by `OneBridgeRouter.deposit`.
pub static BRIDGE_DEPOSIT_EVENT: LazyLock<B256> =
    LazyLock::new(|| keccak256(b"BridgeDeposit(address,address,address,uint256,string,string)"));

/// 4-byte selector for `OneBridgeRouter.batchTransfer(address,address[],uint256[])`.
pub static BATCH_TRANSFER_SELECTOR: LazyLock<[u8; 4]> = LazyLock::new(|| {
    let hash = keccak256(b"batchTransfer(address,address[],uint256[])");
    [hash[0], hash[1], hash[2], hash[3]]
});

fn is_false(v: &bool) -> bool {
    !*v
}

/// One event of a receipt, the fields a `Transfer` or `BridgeDeposit` is recognised by.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EvmLog {
    pub address: Address,
    #[serde(default)]
    pub topics: Vec<B256>,
    #[serde(default)]
    pub data: Bytes,
    #[serde(default, skip_serializing_if = "is_false")]
    pub removed: bool,
}

/// Decoded `OneBridgeRouter.BridgeDeposit` log entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvmDepositEvent {
    pub token: Address,
    pub sender: Address,
    pub bridge: Address,
    pub amount: U256,
    pub to_chain: String,
    pub recipient: String,
}

/// The receipt fields finalization needs: the transaction identity, its
/// inclusion height and status, and the events that prove what it moved.
///
/// The quantity fields are [`U64`], whose deserializer accepts both `"0x1"`
/// and a bare JSON number — providers disagree on which they send.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EvmReceipt {
    pub transaction_hash: TxHash,
    #[serde(default)]
    pub block_hash: Option<B256>,
    #[serde(default)]
    block_number: Option<U64>,
    status: U64,
    #[serde(default)]
    logs: Vec<EvmLog>,
}

impl EvmReceipt {
    pub fn canonical(mut self) -> Self {
        self.logs.retain(|log| !log.removed);
        self
    }

    pub fn block_number(&self) -> Option<u64> {
        self.block_number.map(|value| value.to::<u64>())
    }

    pub fn succeeded(&self) -> bool {
        self.status == U64::from(1)
    }

    /// How much the `Transfer` events of `token` in this receipt moved from
    /// `from` to `to`. A successful status only says the call did not revert;
    /// this says what actually arrived.
    pub fn transferred(&self, token: &Address, from: &Address, to: &Address) -> U256 {
        self.logs
            .iter()
            .filter(|log| {
                !log.removed
                    && log.address == *token
                    && log.topics.len() == 3
                    && log.topics[0] == TRANSFER_EVENT
                    && topic_address(&log.topics[1]) == Some(*from)
                    && topic_address(&log.topics[2]) == Some(*to)
                    && log.data.len() == 32
            })
            .fold(U256::ZERO, |sum, log| {
                sum.saturating_add(U256::from_be_slice(&log.data))
            })
    }

    /// Extracts canonical `OneBridgeRouter.BridgeDeposit` events matching
    /// `(router, token, bridge)`.
    pub fn bridge_deposits(
        &self,
        router: &Address,
        token: &Address,
        bridge: &Address,
    ) -> Result<Vec<EvmDepositEvent>, String> {
        let mut out = Vec::new();
        for log in &self.logs {
            if log.removed || log.address != *router {
                continue;
            }
            if log.topics.len() != 4 || log.topics[0] != *BRIDGE_DEPOSIT_EVENT {
                continue;
            }
            let (Some(log_token), Some(sender), Some(log_bridge)) = (
                topic_address(&log.topics[1]),
                topic_address(&log.topics[2]),
                topic_address(&log.topics[3]),
            ) else {
                continue;
            };
            if log_token != *token || log_bridge != *bridge {
                continue;
            }
            let (amount, to_chain, recipient) = decode_bridge_deposit_data(&log.data)?;
            out.push(EvmDepositEvent {
                token: log_token,
                sender,
                bridge: log_bridge,
                amount,
                to_chain,
                recipient,
            });
        }
        Ok(out)
    }
}

fn topic_address(topic: &B256) -> Option<Address> {
    if topic[..12] != [0u8; 12] {
        return None;
    }
    Some(Address::from_slice(&topic[12..]))
}

fn abi_read_usize(data: &[u8], offset: usize) -> Result<usize, String> {
    let end = offset
        .checked_add(32)
        .filter(|e| *e <= data.len())
        .ok_or_else(|| "ABI word out of bounds".to_string())?;
    let value = U256::from_be_slice(&data[offset..end]);
    usize::try_from(value).map_err(|_| "ABI offset overflow".to_string())
}

fn abi_read_string(data: &[u8], offset: usize, max_len: usize) -> Result<String, String> {
    let len = abi_read_usize(data, offset)?;
    if len > max_len {
        return Err("ABI string exceeds maximum length".into());
    }
    let start = offset
        .checked_add(32)
        .ok_or_else(|| "ABI string offset overflow".to_string())?;
    let end = start
        .checked_add(len)
        .filter(|e| *e <= data.len())
        .ok_or_else(|| "ABI string out of bounds".to_string())?;
    String::from_utf8(data[start..end].to_vec()).map_err(|_| "ABI string is not UTF-8".to_string())
}

/// Decodes ABI-encoded `(uint256 amount, string toChain, string recipient)`.
fn decode_bridge_deposit_data(data: &[u8]) -> Result<(U256, String, String), String> {
    if data.len() < 96 {
        return Err("BridgeDeposit log data too short".into());
    }
    let amount = U256::from_be_slice(&data[0..32]);
    let chain_off = abi_read_usize(data, 32)?;
    let recipient_off = abi_read_usize(data, 64)?;
    let to_chain = abi_read_string(data, chain_off, 16)?;
    let recipient = abi_read_string(data, recipient_off, 128)?;
    Ok((amount, to_chain, recipient))
}

/// Two providers agree on a receipt only when they return the same one. One
/// that has it while the other does not yet, or two different ones during a
/// reorg, count as no receipt at all: the transaction is simply not confirmed
/// yet, and asking again later costs nothing.
pub fn same_or_absent(
    a: Option<EvmReceipt>,
    b: Option<EvmReceipt>,
) -> Result<Option<EvmReceipt>, String> {
    Ok(if a == b { a } else { None })
}

fn prefer_same_receipt(
    a: &Option<EvmReceipt>,
    b: &Option<EvmReceipt>,
) -> Option<Option<EvmReceipt>> {
    (a == b).then(|| a.clone())
}

/// Batched pre-signing reads for an EVM transaction (`1` HTTP POST per provider).
#[derive(Clone, Debug)]
pub struct EvmPreflight {
    pub nonce: u64,
    pub gas_quote: Option<(u128, u128)>,
    pub balance: Option<U256>,
    pub token_balance: Option<U256>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct BlockHeader {
    number: U64,
    #[serde(default)]
    hash: Option<B256>,
}

pub struct EvmClient<T: HttpOutcall> {
    pub providers: Vec<String>,
    /// How deep a transaction has to be before it counts as final, or `0` to
    /// rely on the chain's own `finalized` block tag instead.
    pub max_confirmations: u64,
    outcall: T,
}

// https://ethereum.org/en/developers/docs/apis/json-rpc/
impl<H: HttpOutcall> EvmClient<H> {
    pub fn new(providers: Vec<String>, max_confirmations: u64, outcall: H) -> Self {
        Self {
            providers,
            max_confirmations,
            outcall,
        }
    }

    pub async fn chain_id(&self) -> Result<u64, String> {
        self.call(
            "eth_chainId",
            &[],
            SMALL_RESPONSE,
            hex_to_u64,
            Agreement::Two(same),
        )
        .await
    }

    pub async fn gas_price(&self) -> Result<u128, String> {
        self.call(
            "eth_gasPrice",
            &[],
            SMALL_RESPONSE,
            hex_to_u128,
            Agreement::Two(higher),
        )
        .await
    }

    pub async fn max_priority_fee_per_gas(&self) -> Result<u128, String> {
        self.call(
            "eth_maxPriorityFeePerGas",
            &[],
            SMALL_RESPONSE,
            hex_to_u128,
            Agreement::Two(higher),
        )
        .await
    }

    /// The latest block height, the lower of two providers' views.
    pub async fn block_number(&self) -> Result<u64, String> {
        self.call(
            "eth_blockNumber",
            &[],
            SMALL_RESPONSE,
            hex_to_u64,
            Agreement::Two(lower),
        )
        .await
    }

    /// The height of the latest block the chain itself reports as finalized,
    /// the lower of two providers' views. Not every chain supports the tag.
    pub async fn finalized_block_number(&self) -> Result<u64, String> {
        self.block_header(
            "finalized".into(),
            |header: Option<BlockHeader>| {
                header
                    .map(|header| header.number.to::<u64>())
                    .ok_or_else(|| "the chain has no finalized block".to_string())
            },
            Agreement::Two(lower),
        )
        .await
    }

    /// The nonce of the next transaction of `address`, as two providers agree
    /// on it.
    pub async fn get_transaction_count(&self, address: &Address) -> Result<u64, String> {
        self.call(
            "eth_getTransactionCount",
            &[address.to_string().into(), "latest".into()],
            SMALL_RESPONSE,
            hex_to_u64,
            Agreement::Two(same),
        )
        .await
    }

    /// The native balance of `address` in wei, the lower of two providers'
    /// views.
    #[cfg(test)]
    pub async fn get_balance(&self, address: &Address) -> Result<U256, String> {
        self.call(
            "eth_getBalance",
            &[address.to_string().into(), "latest".into()],
            SMALL_RESPONSE,
            hex_to_u256,
            Agreement::Two(lower),
        )
        .await
    }

    /// The receipt of `tx_hash`, when two providers return the same one.
    pub async fn get_transaction_receipt(
        &self,
        tx_hash: &TxHash,
    ) -> Result<Option<EvmReceipt>, String> {
        self.call(
            "eth_getTransactionReceipt",
            &[tx_hash.to_string().into()],
            LARGE_RESPONSE,
            |r: Option<EvmReceipt>| Ok(r.map(EvmReceipt::canonical)),
            Agreement::TwoPrefer {
                prefer: prefer_same_receipt,
                fallback: same_or_absent,
            },
        )
        .await
    }

    /// Replicated receipt fetch achieving full subnet consensus before
    /// crediting high-value or final deposits.
    pub async fn get_transaction_receipt_replicated(
        &self,
        tx_hash: &TxHash,
    ) -> Result<Option<EvmReceipt>, String> {
        let options = OutcallOptions::replicated(vec![transform_mode::EVM_RECEIPT]);
        json_rpc_call_with_options(
            &self.outcall,
            &self.providers,
            RpcCall {
                method: "eth_getTransactionReceipt",
                params: &[tx_hash.to_string().into()],
                max_response_bytes: LARGE_RESPONSE,
            },
            None,
            |r: Option<EvmReceipt>| Ok(r.map(EvmReceipt::canonical)),
            Agreement::TwoPrefer {
                prefer: prefer_same_receipt,
                fallback: same_or_absent,
            },
            &options,
        )
        .await
    }

    /// Fetches multiple transaction receipts in a single JSON-RPC batch POST
    /// per provider (2 HTTPS outcalls total instead of 2N).
    pub async fn batch_get_receipts(
        &self,
        tx_hashes: &[TxHash],
    ) -> Result<Vec<Result<Option<EvmReceipt>, String>>, String> {
        if tx_hashes.is_empty() {
            return Ok(Vec::new());
        }
        if tx_hashes.len() == 1 {
            return Ok(vec![self.get_transaction_receipt(&tx_hashes[0]).await]);
        }
        let param_vecs: Vec<[Value; 1]> =
            tx_hashes.iter().map(|h| [h.to_string().into()]).collect();
        let calls: Vec<RpcCall<'_>> = param_vecs
            .iter()
            .map(|params| RpcCall {
                method: "eth_getTransactionReceipt",
                params: params.as_slice(),
                max_response_bytes: LARGE_RESPONSE,
            })
            .collect();
        let batches = json_rpc_batch_two(&self.outcall, &self.providers, &calls).await?;
        let mut out = Vec::with_capacity(tx_hashes.len());
        for i in 0..tx_hashes.len() {
            enum Decoded {
                Ok(Option<EvmReceipt>),
                Malformed(String),
                RpcErr(String),
            }
            let decode = |res: &Result<Value, String>| -> Decoded {
                let val = match res {
                    Ok(v) => v,
                    Err(e) => return Decoded::RpcErr(e.clone()),
                };
                match serde_json::from_value::<Option<EvmReceipt>>(val.clone()) {
                    Ok(r) => Decoded::Ok(r.map(EvmReceipt::canonical)),
                    Err(e) => Decoded::Malformed(format!("undecodable receipt: {e}")),
                }
            };
            let result = match (decode(&batches[0][i]), decode(&batches[1][i])) {
                (Decoded::Ok(a), Decoded::Ok(b)) if a == b => Ok(a),
                (Decoded::Ok(_), Decoded::Ok(_))
                | (Decoded::Malformed(_), _)
                | (_, Decoded::Malformed(_))
                    if self.providers.len() > 2 =>
                {
                    self.get_transaction_receipt(&tx_hashes[i]).await
                }
                (Decoded::Ok(_), Decoded::Ok(_)) => Ok(None),
                (Decoded::Malformed(err) | Decoded::RpcErr(err), _)
                | (_, Decoded::Malformed(err) | Decoded::RpcErr(err)) => Err(err),
            };
            out.push(result);
        }
        Ok(out)
    }

    /// Batches pre-signing reads (`nonce`, optional `gasPrice` + tip, optional
    /// native + ERC-20 balances) into 1 HTTP POST per provider (2 outcalls
    /// instead of 6–10).
    pub async fn batch_preflight(
        &self,
        from: &Address,
        token_contract: Option<&Address>,
        verify_funds: bool,
        fetch_gas: bool,
    ) -> Result<EvmPreflight, String> {
        let addr_str = from.to_string();
        let nonce_params = vec![json!(addr_str), json!("latest")];
        let bal_params = vec![json!(addr_str), json!("latest")];
        let tok_params = token_contract.map(|contract| {
            vec![
                json!({
                    "to": contract.to_string(),
                    "data": Bytes::from(encode_erc20_balance_of(from)).to_string(),
                }),
                json!("latest"),
            ]
        });
        let mut calls = vec![RpcCall {
            method: "eth_getTransactionCount",
            params: &nonce_params,
            max_response_bytes: SMALL_RESPONSE,
        }];
        let mut gas_idx = None;
        if fetch_gas {
            gas_idx = Some(calls.len());
            calls.push(RpcCall {
                method: "eth_gasPrice",
                params: &[],
                max_response_bytes: SMALL_RESPONSE,
            });
            calls.push(RpcCall {
                method: "eth_maxPriorityFeePerGas",
                params: &[],
                max_response_bytes: SMALL_RESPONSE,
            });
        }
        let mut bal_idx = None;
        let mut tok_idx = None;
        if verify_funds {
            bal_idx = Some(calls.len());
            calls.push(RpcCall {
                method: "eth_getBalance",
                params: &bal_params,
                max_response_bytes: SMALL_RESPONSE,
            });
            if let Some(params) = tok_params.as_deref() {
                tok_idx = Some(calls.len());
                calls.push(RpcCall {
                    method: "eth_call",
                    params,
                    max_response_bytes: SMALL_RESPONSE,
                });
            }
        }
        if calls.len() == 1 {
            return Ok(EvmPreflight {
                nonce: self.get_transaction_count(from).await?,
                gas_quote: None,
                balance: None,
                token_balance: None,
            });
        }
        let batches = json_rpc_batch_two(&self.outcall, &self.providers, &calls).await?;
        let parse_str = |batch: &[Result<Value, String>], idx: usize| -> Result<String, String> {
            let val = batch[idx].as_ref().map_err(Clone::clone)?;
            serde_json::from_value::<String>(val.clone())
                .map_err(|e| format!("expected hex string: {e}"))
        };
        let n_a = hex_to_u64(parse_str(&batches[0], 0)?)?;
        let n_b = hex_to_u64(parse_str(&batches[1], 0)?)?;
        let nonce = if n_a == n_b {
            n_a
        } else if self.providers.len() > 2 {
            self.get_transaction_count(from).await?
        } else {
            return Err("the providers disagree".into());
        };
        let gas_quote = if let Some(idx) = gas_idx {
            let gp_a = hex_to_u128(parse_str(&batches[0], idx)?)?;
            let gp_b = hex_to_u128(parse_str(&batches[1], idx)?)?;
            let tip_a = hex_to_u128(parse_str(&batches[0], idx + 1)?)?;
            let tip_b = hex_to_u128(parse_str(&batches[1], idx + 1)?)?;
            Some((gp_a.max(gp_b), tip_a.max(tip_b)))
        } else {
            None
        };
        let balance = if let Some(idx) = bal_idx {
            let b_a = hex_to_u256(parse_str(&batches[0], idx)?)?;
            let b_b = hex_to_u256(parse_str(&batches[1], idx)?)?;
            Some(b_a.min(b_b))
        } else {
            None
        };
        let token_balance = if let Some(idx) = tok_idx {
            let decode_tok = |s: String| -> Result<U256, String> {
                let s = s.strip_prefix("0x").unwrap_or(&s);
                let bytes = <Vec<u8>>::from_hex(s).map_err(|err| err.to_string())?;
                decode_abi_uint(&bytes)
            };
            let t_a = decode_tok(parse_str(&batches[0], idx)?)?;
            let t_b = decode_tok(parse_str(&batches[1], idx)?)?;
            Some(t_a.min(t_b))
        } else {
            None
        };
        Ok(EvmPreflight {
            nonce,
            gas_quote,
            balance,
            token_balance,
        })
    }

    /// Replicated height threshold check (`>= min_block`) using a clamping
    /// transform so moving chain tips stay deterministic across all replicas.
    pub async fn height_at_least_replicated(
        &self,
        min_block: u64,
        finalized: bool,
    ) -> Result<bool, String> {
        let options = OutcallOptions::replicated(transform_mode::with_u64(
            transform_mode::EVM_MIN_BLOCK,
            min_block,
        ));
        let height = if finalized {
            json_rpc_call_with_options(
                &self.outcall,
                &self.providers,
                RpcCall {
                    method: "eth_getHeaderByNumber",
                    params: &["finalized".into()],
                    max_response_bytes: LARGE_RESPONSE,
                },
                Some(RpcCall {
                    method: "eth_getBlockByNumber",
                    params: &["finalized".into(), false.into()],
                    max_response_bytes: BLOCK_RESPONSE,
                }),
                |header: Option<BlockHeader>| {
                    header
                        .map(|h| h.number.to::<u64>())
                        .ok_or_else(|| "the chain has no finalized block".to_string())
                },
                Agreement::Two(lower),
                &options,
            )
            .await?
        } else {
            json_rpc_call_with_options(
                &self.outcall,
                &self.providers,
                RpcCall {
                    method: "eth_blockNumber",
                    params: &[],
                    max_response_bytes: SMALL_RESPONSE,
                },
                None,
                hex_to_u64,
                Agreement::Two(lower),
                &options,
            )
            .await?
        };
        Ok(height >= min_block)
    }

    /// Called after the finality-height check. A receipt captured before an
    /// intervening reorg must still belong to the canonical finalized prefix.
    pub async fn receipt_is_canonical(&self, receipt: &EvmReceipt) -> Result<bool, String> {
        self.receipt_is_canonical_with_options(receipt, &OutcallOptions::default())
            .await
    }

    pub async fn receipt_is_canonical_replicated(
        &self,
        receipt: &EvmReceipt,
    ) -> Result<bool, String> {
        let options = OutcallOptions::replicated(vec![transform_mode::EVM_BLOCK_HEADER]);
        self.receipt_is_canonical_with_options(receipt, &options)
            .await
    }

    async fn receipt_is_canonical_with_options(
        &self,
        receipt: &EvmReceipt,
        options: &OutcallOptions,
    ) -> Result<bool, String> {
        let (Some(number), Some(hash)) = (receipt.block_number(), receipt.block_hash) else {
            return Err("receipt is missing its block identity".into());
        };
        let tag = format!("0x{number:x}");
        let header = json_rpc_call_with_options(
            &self.outcall,
            &self.providers,
            RpcCall {
                method: "eth_getHeaderByNumber",
                params: &[tag.clone().into()],
                max_response_bytes: LARGE_RESPONSE,
            },
            Some(RpcCall {
                method: "eth_getBlockByNumber",
                params: &[tag.into(), false.into()],
                max_response_bytes: BLOCK_RESPONSE,
            }),
            |header: Option<BlockHeader>| {
                header.ok_or_else(|| "receipt block is unavailable".to_string())
            },
            Agreement::Two(same),
            options,
        )
        .await?;
        Ok(header.number.to::<u64>() == number && header.hash == Some(hash))
    }

    /// `eth_getBlockByNumber(..., false)` still returns every transaction hash.
    /// Prefer headers so even very busy blocks fit in a small response. Older
    /// providers can fall back to a bounded full block, without weakening either
    /// the identity quorum or the number/hash checks performed by the caller.
    async fn block_header<T: Clone>(
        &self,
        tag: String,
        interpret: impl Fn(Option<BlockHeader>) -> Result<T, String>,
        agreement: Agreement<T>,
    ) -> Result<T, String> {
        json_rpc_call_with_fallback(
            &self.outcall,
            &self.providers,
            RpcCall {
                method: "eth_getHeaderByNumber",
                params: &[tag.clone().into()],
                max_response_bytes: LARGE_RESPONSE,
            },
            Some(RpcCall {
                method: "eth_getBlockByNumber",
                params: &[tag.into(), false.into()],
                max_response_bytes: BLOCK_RESPONSE,
            }),
            interpret,
            agreement,
        )
        .await
    }

    /// Broadcasts a signed transaction.
    ///
    /// The result is deliberately decoded as an untyped [`Value`]: by the time it
    /// is parsed the transaction is already on its way to the mempool, and no
    /// caller reads it — they all know the hash from the transaction they signed.
    /// Insisting on a string here would turn a provider that answers with a null
    /// or an unexpected shape into a failed broadcast that did happen.
    pub async fn send_raw_transaction(&self, signed_tx: String) -> Result<Value, String> {
        self.call(
            "eth_sendRawTransaction",
            &[signed_tx.into()],
            SMALL_RESPONSE,
            as_is,
            Agreement::First,
        )
        .await
    }

    /// Whether a transaction `sender` signed with `nonce` can no longer be
    /// mined: the sender's nonce has moved past it, yet the transaction has
    /// no receipt.
    ///
    /// Both facts are read from the same provider, one provider at a time:
    /// a provider that has processed the block spending the nonce also has
    /// the receipt, if the transaction is what spent it, so a mixed view —
    /// the nonce from one provider and the receipt from another that lags
    /// behind — is exactly the view that would declare a mined deposit dead.
    /// Two providers have to reach the verdict, see [`two_provider_verdict`].
    pub async fn replaced(
        &self,
        sender: &Address,
        nonce: u64,
        tx_hash: &TxHash,
    ) -> Result<bool, String> {
        self.replaced_with_replication(sender, nonce, tx_hash, false)
            .await
    }

    /// Read the receipt after the same provider has observed a spent nonce.
    /// JSON-RPC batches may execute their elements in any order.
    pub async fn replaced_with_replication(
        &self,
        sender: &Address,
        nonce: u64,
        tx_hash: &TxHash,
        replicated: bool,
    ) -> Result<bool, String> {
        two_provider_verdict(&self.providers, "replacement check", |one| async move {
            let tag = if self.max_confirmations == 0 {
                "finalized".to_string()
            } else {
                let tip = json_rpc_call(
                    &self.outcall,
                    one,
                    RpcCall {
                        method: "eth_blockNumber",
                        params: &[],
                        max_response_bytes: SMALL_RESPONSE,
                    },
                    hex_to_u64,
                    Agreement::First,
                )
                .await?;
                if replicated {
                    let options = OutcallOptions::replicated(transform_mode::with_u64(
                        transform_mode::EVM_MIN_BLOCK,
                        tip,
                    ));
                    let verified = json_rpc_call_with_options(
                        &self.outcall,
                        one,
                        RpcCall {
                            method: "eth_blockNumber",
                            params: &[],
                            max_response_bytes: SMALL_RESPONSE,
                        },
                        None,
                        hex_to_u64,
                        Agreement::First,
                        &options,
                    )
                    .await?;
                    if verified < tip {
                        return Ok(false);
                    }
                }
                format!("0x{:x}", tip.saturating_sub(self.max_confirmations))
            };
            let nonce_opts = if replicated {
                OutcallOptions::replicated(transform_mode::with_u64(
                    transform_mode::EVM_MIN_NONCE,
                    nonce,
                ))
            } else {
                OutcallOptions::default()
            };
            let current: u64 = json_rpc_call_with_options(
                &self.outcall,
                one,
                RpcCall {
                    method: "eth_getTransactionCount",
                    params: &[sender.to_string().into(), tag.into()],
                    max_response_bytes: SMALL_RESPONSE,
                },
                None,
                hex_to_u64,
                Agreement::First,
                &nonce_opts,
            )
            .await?;
            if current <= nonce {
                return Ok(false);
            }
            let receipt_opts = if replicated {
                OutcallOptions::replicated(vec![transform_mode::EVM_RECEIPT])
            } else {
                OutcallOptions::default()
            };
            let receipt: Option<EvmReceipt> = json_rpc_call_with_options(
                &self.outcall,
                one,
                RpcCall {
                    method: "eth_getTransactionReceipt",
                    params: &[tx_hash.to_string().into()],
                    max_response_bytes: LARGE_RESPONSE,
                },
                None,
                as_is,
                Agreement::First,
                &receipt_opts,
            )
            .await?;
            Ok(receipt.is_none())
        })
        .await
    }

    async fn eth_call<T: Clone>(
        &self,
        contract: &Address,
        call_data: Vec<u8>,
        interpret: fn(Vec<u8>) -> Result<T, String>,
        agreement: Agreement<T>,
    ) -> Result<T, String> {
        let call_object = serde_json::json!({
            "to": contract.to_string(),
            "data": Bytes::from(call_data).to_string(),
        });
        self.call(
            "eth_call",
            &[call_object, "latest".into()],
            SMALL_RESPONSE,
            move |res: String| {
                let res = res.strip_prefix("0x").unwrap_or(&res);
                let bytes = <Vec<u8>>::from_hex(res).map_err(|err| err.to_string())?;
                interpret(bytes)
            },
            agreement,
        )
        .await
    }

    pub async fn erc20_decimals(&self, contract: &Address) -> Result<u8, String> {
        self.eth_call(
            contract,
            DECIMALS_SELECTOR.to_vec(),
            |bytes| {
                let value = decode_abi_uint(&bytes)?;
                u8::try_from(value).map_err(|_| "decimals overflow u8".to_string())
            },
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

const TRANSFER_SELECTOR: [u8; 4] = [0xa9, 0x05, 0x9c, 0xbb]; // keccak256("transfer(address,uint256)")[:4]
const APPROVE_SELECTOR: [u8; 4] = [0x09, 0x5e, 0xa7, 0xb3]; // keccak256("approve(address,uint256)")[:4]
const BALANCE_OF_SELECTOR: [u8; 4] = [0x70, 0xa0, 0x82, 0x31]; // keccak256("balanceOf(address)")[:4]
const DECIMALS_SELECTOR: [u8; 4] = [0x31, 0x3c, 0xe5, 0x67]; // keccak256("decimals()")[:4]

pub fn encode_erc20_transfer(to: &Address, value: u128) -> Vec<u8> {
    let mut call_data = Vec::with_capacity(4 + 32 + 32);
    call_data.extend_from_slice(&TRANSFER_SELECTOR);
    call_data.extend_from_slice(&padded_address(to));
    call_data.extend_from_slice(&U256::from(value).to_be_bytes::<32>());
    call_data
}

pub fn encode_erc20_approve(spender: &Address, value: u128) -> Vec<u8> {
    let mut call_data = Vec::with_capacity(4 + 32 + 32);
    call_data.extend_from_slice(&APPROVE_SELECTOR);
    call_data.extend_from_slice(&padded_address(spender));
    call_data.extend_from_slice(&U256::from(value).to_be_bytes::<32>());
    call_data
}

/// ABI-encodes `OneBridgeRouter.batchTransfer(address token, address[] recipients, uint256[] amounts)`.
pub fn encode_batch_transfer(
    token: &Address,
    recipients: &[Address],
    amounts: &[u128],
) -> Result<Vec<u8>, String> {
    if recipients.is_empty() || recipients.len() != amounts.len() {
        return Err("batchTransfer requires nonempty equal-length slices".into());
    }
    let n = recipients.len();
    let recipients_offset = 96u64;
    let amounts_offset = 96u64
        .checked_add(32)
        .and_then(|v| v.checked_add((n as u64).checked_mul(32)?))
        .ok_or_else(|| "batchTransfer offset overflow".to_string())?;
    let mut out = Vec::with_capacity(4 + 32 * (5 + 2 * n));
    out.extend_from_slice(&*BATCH_TRANSFER_SELECTOR);
    out.extend_from_slice(&padded_address(token));
    out.extend_from_slice(&U256::from(recipients_offset).to_be_bytes::<32>());
    out.extend_from_slice(&U256::from(amounts_offset).to_be_bytes::<32>());
    out.extend_from_slice(&U256::from(n).to_be_bytes::<32>());
    for addr in recipients {
        out.extend_from_slice(&padded_address(addr));
    }
    out.extend_from_slice(&U256::from(n).to_be_bytes::<32>());
    for amount in amounts {
        out.extend_from_slice(&U256::from(*amount).to_be_bytes::<32>());
    }
    Ok(out)
}

fn encode_erc20_balance_of(owner: &Address) -> Vec<u8> {
    let mut call_data = Vec::with_capacity(4 + 32);
    call_data.extend_from_slice(&BALANCE_OF_SELECTOR);
    call_data.extend_from_slice(&padded_address(owner));
    call_data
}

fn padded_address(address: &Address) -> [u8; 32] {
    let mut padded = [0u8; 32];
    padded[12..].copy_from_slice(address.as_slice());
    padded
}

fn hex_to_u64(s: String) -> Result<u64, String> {
    let s = s.strip_prefix("0x").unwrap_or(&s);
    u64::from_str_radix(s, 16).map_err(|err| err.to_string())
}

fn hex_to_u128(s: String) -> Result<u128, String> {
    let s = s.strip_prefix("0x").unwrap_or(&s);
    u128::from_str_radix(s, 16).map_err(|err| err.to_string())
}

fn hex_to_u256(s: String) -> Result<U256, String> {
    let s = s.strip_prefix("0x").unwrap_or(&s);
    U256::from_str_radix(s, 16).map_err(|err| err.to_string())
}

fn decode_abi_uint(bytes: &[u8]) -> Result<U256, String> {
    if bytes.len() != 32 {
        return Err("abi uint result must be 32 bytes".to_string());
    }
    Ok(U256::from_be_slice(bytes))
}

#[cfg(test)]
mod header_tests {
    use super::*;
    use ic_cdk_management_canister::{HttpRequestArgs, HttpRequestResult};
    use std::{cell::RefCell, rc::Rc};

    struct HeaderRpc {
        block: Value,
        compact_error: Option<i64>,
        fail_second: bool,
        requests: Rc<RefCell<Vec<HttpRequestArgs>>>,
    }

    impl HeaderRpc {
        fn new() -> Self {
            Self {
                block: serde_json::from_slice(include_bytes!(
                    "../tests/fixtures/data/bnb-block-34500000.json"
                ))
                .unwrap(),
                compact_error: None,
                fail_second: false,
                requests: Rc::default(),
            }
        }
        fn receipt(&self) -> EvmReceipt {
            serde_json::from_value(serde_json::json!({
                "transactionHash": B256::from([1; 32]),
                "blockNumber": self.block["result"]["number"],
                "blockHash": self.block["result"]["hash"],
                "status": "0x1", "logs": []
            }))
            .unwrap()
        }
        fn make_huge(&mut self) {
            self.block["result"]["transactions"] = serde_json::json!(
                (0..40_000u64)
                    .map(|i| format!("0x{i:064x}"))
                    .collect::<Vec<_>>()
            );
            assert!(serde_json::to_vec(&self.block).unwrap().len() > BLOCK_RESPONSE as usize);
        }
    }

    impl HttpOutcall for HeaderRpc {
        async fn request(&self, args: &HttpRequestArgs) -> Result<HttpRequestResult, String> {
            self.requests.borrow_mut().push(args.clone());
            if self.fail_second && args.url == "https://b.example" {
                return Err("second provider unavailable".into());
            }
            let request: Value = serde_json::from_slice(args.body.as_ref().unwrap()).unwrap();
            let mut response = self.block.clone();
            match request["method"].as_str().unwrap() {
                "eth_getHeaderByNumber" => {
                    assert_eq!(request["params"].as_array().unwrap().len(), 1);
                    if let Some(code) = self.compact_error {
                        response = serde_json::json!({"jsonrpc":"2.0", "id":1,
                            "error":{"code":code,"message":"provider RPC error"}});
                    } else {
                        response["result"]
                            .as_object_mut()
                            .unwrap()
                            .remove("transactions");
                    }
                }
                "eth_getBlockByNumber" => assert_eq!(request["params"][1], false),
                method => panic!("unexpected method {method}"),
            }
            let body = serde_json::to_vec(&response).unwrap();
            if body.len() as u64 > args.max_response_bytes.unwrap() {
                return Err("response exceeds max_response_bytes".into());
            }
            Ok(HttpRequestResult {
                status: 200u64.into(),
                headers: vec![],
                body,
            })
        }
    }

    fn client(rpc: HeaderRpc) -> EvmClient<HeaderRpc> {
        EvmClient::new(
            vec!["https://a.example".into(), "https://b.example".into()],
            3,
            rpc,
        )
    }

    #[test]
    fn real_and_larger_blocks_use_only_compact_headers() {
        for huge in [false, true] {
            let mut rpc = HeaderRpc::new();
            assert!(serde_json::to_vec(&rpc.block).unwrap().len() > LARGE_RESPONSE as usize);
            if huge {
                rpc.make_huge();
            }
            let receipt = rpc.receipt();
            let requests = rpc.requests.clone();
            let client = client(rpc);
            assert_eq!(
                futures::executor::block_on(client.receipt_is_canonical(&receipt)),
                Ok(true)
            );
            assert_eq!(
                futures::executor::block_on(client.finalized_block_number()),
                Ok(34_500_000)
            );
            assert_eq!(requests.borrow().len(), 4);
            for request in requests.borrow().iter() {
                let body: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
                assert_eq!(body["method"], "eth_getHeaderByNumber");
                assert_eq!(request.max_response_bytes, Some(LARGE_RESPONSE));
            }
        }
    }

    #[test]
    fn unsupported_compact_methods_use_bounded_full_blocks_and_still_need_two_providers() {
        for code in [-32601, -32004] {
            for fail_second in [false, true] {
                let mut rpc = HeaderRpc::new();
                rpc.compact_error = Some(code);
                rpc.fail_second = fail_second;
                let receipt = rpc.receipt();
                let requests = rpc.requests.clone();
                let result =
                    futures::executor::block_on(client(rpc).receipt_is_canonical(&receipt));
                assert_eq!(result.is_ok(), !fail_second);
                for request in requests.borrow().iter() {
                    let body: Value =
                        serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
                    if body["method"] == "eth_getBlockByNumber" {
                        assert_eq!(request.max_response_bytes, Some(BLOCK_RESPONSE));
                    }
                }
            }
        }
    }

    #[test]
    fn an_oversized_fallback_and_a_wrong_block_hash_cannot_confirm() {
        let mut rpc = HeaderRpc::new();
        rpc.make_huge();
        rpc.compact_error = Some(-32601);
        let receipt = rpc.receipt();
        assert!(futures::executor::block_on(client(rpc).receipt_is_canonical(&receipt)).is_err());

        let rpc = HeaderRpc::new();
        let mut receipt = rpc.receipt();
        receipt.block_hash = Some(B256::ZERO);
        assert_eq!(
            futures::executor::block_on(client(rpc).receipt_is_canonical(&receipt)),
            Ok(false)
        );

        let rpc = HeaderRpc::new();
        let mut receipt = rpc.receipt();
        receipt.block_number = Some(U64::from(34_500_001));
        assert_eq!(
            futures::executor::block_on(client(rpc).receipt_is_canonical(&receipt)),
            Ok(false)
        );
    }

    #[test]
    fn rate_limits_do_not_trigger_expensive_fallbacks() {
        let mut rpc = HeaderRpc::new();
        rpc.compact_error = Some(-32005);
        let receipt = rpc.receipt();
        let requests = rpc.requests.clone();
        assert!(futures::executor::block_on(client(rpc).receipt_is_canonical(&receipt)).is_err());
        assert_eq!(requests.borrow().len(), 2);
        for request in requests.borrow().iter() {
            assert_eq!(request.max_response_bytes, Some(LARGE_RESPONSE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcall::tests::{MockHttpOutcall, result, success_response};

    fn client(mock: &MockHttpOutcall, providers: usize) -> EvmClient<MockHttpOutcall> {
        EvmClient::new(
            (0..providers).map(|i| format!("https://rpc{i}")).collect(),
            0,
            mock.clone(),
        )
    }

    #[test]
    fn test_encode_erc20_transfer() {
        let addr = Address::from_hex("0x00112233445566778899aabbccddeeff00112233").unwrap();
        let encoded = encode_erc20_transfer(&addr, 12345);

        let mut expected = vec![0xa9, 0x05, 0x9c, 0xbb];
        expected.extend(vec![0u8; 12]);
        expected.extend_from_slice(addr.as_ref());
        expected.extend(U256::from(12345u128).to_be_bytes::<32>());

        assert_eq!(encoded, expected);

        let balance_of = encode_erc20_balance_of(&addr);
        assert_eq!(&balance_of[..4], &BALANCE_OF_SELECTOR);
        assert_eq!(&balance_of[16..], addr.as_slice());
    }

    #[test]
    fn test_hex_conversions() {
        assert_eq!(hex_to_u64("0x2a".into()).unwrap(), 42);
        assert_eq!(hex_to_u128("0xff".into()).unwrap(), 255);
        assert_eq!(hex_to_u256("0x10".into()).unwrap(), U256::from(16));
        assert!(hex_to_u64("g1".into()).is_err());
        assert!(hex_to_u128("xyz".into()).is_err());
    }

    #[test]
    fn test_decode_abi_uint() {
        let value = U256::from(999u64).to_be_bytes::<32>();
        assert_eq!(decode_abi_uint(&value).unwrap(), U256::from(999u64));
        assert!(decode_abi_uint(&value[..31]).is_err());
    }

    #[test]
    fn chain_id_needs_two_agreeing_providers() {
        let mock = MockHttpOutcall::new(vec![result("0x2a".into()), result("0x2a".into())]);
        let value = futures::executor::block_on(client(&mock, 2).chain_id()).unwrap();
        assert_eq!(value, 42);
        assert_eq!(mock.max_response_bytes(), vec![Some(SMALL_RESPONSE); 2]);

        let mock = MockHttpOutcall::new(vec![result("0x2a".into()), result("0x38".into())]);
        assert!(futures::executor::block_on(client(&mock, 2).chain_id()).is_err());
    }

    #[test]
    fn heights_and_balances_take_the_lower_view() {
        let mock = MockHttpOutcall::new(vec![result("0xa".into()), result("0x9".into())]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).block_number()),
            Ok(9)
        );

        let mock = MockHttpOutcall::new(vec![result("0x64".into()), result("0x65".into())]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).get_balance(&Address::ZERO)),
            Ok(U256::from(100))
        );

        let mock = MockHttpOutcall::new(vec![
            result(serde_json::json!({"number": "0x10", "hash": B256::ZERO})),
            result(serde_json::json!({"number": "0xf"})),
        ]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).finalized_block_number()),
            Ok(15)
        );
        assert_eq!(mock.max_response_bytes(), vec![Some(LARGE_RESPONSE); 2]);
    }

    #[test]
    fn gas_requires_two_providers_uses_the_higher_quote_and_broadcasts_require_one() {
        let mock = MockHttpOutcall::new(vec![
            Err("down".into()),
            result("0x3b9aca00".into()),
            result("0x77359400".into()),
        ]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 3).gas_price()),
            Ok(2_000_000_000)
        );
        assert_eq!(mock.urls().len(), 3);

        let mock = MockHttpOutcall::new(vec![result(Value::Null)]);
        assert!(
            futures::executor::block_on(client(&mock, 2).send_raw_transaction("0x00".into()))
                .is_ok()
        );
        assert_eq!(mock.urls().len(), 1);
    }

    #[test]
    fn test_call_handles_error_payload() {
        let error_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {"code": -32000, "message": "execution reverted"}
        });
        let mock = MockHttpOutcall::new(vec![success_response(error_body)]);

        let result = futures::executor::block_on(client(&mock, 2).block_number());
        assert!(result.unwrap_err().contains("execution reverted"));
    }

    fn receipt_json(status: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "0x2",
            "from": "0x9ac6b9ffbb4269fc51cf0ef7bcd322cefb3e5e14",
            "to": "0xe74583edaff618d88463554b84bc675196b36990",
            "status": status,
            "cumulativeGasUsed": "0x3e45f",
            "logsBloom": "0x0000000000008000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000c000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000210800000000000000000000000000000000000000000000000000100000000000000000000004000000000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000800000000000000000000000000020000000000000000000000000000000000000000800000000000000",
            "logs": [
                {
                    "address": "0xe74583edaff618d88463554b84bc675196b36990",
                    "topics": [
                        "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef",
                        "0x0000000000000000000000009ac6b9ffbb4269fc51cf0ef7bcd322cefb3e5e14",
                        "0x0000000000000000000000009792cc010fe26155c676d0cc0057a3c66564fbcd"
                    ],
                    "data": "0x0000000000000000000000000000000000000000000000000de0b6b3a7640000",
                    "blockNumber": "0x418f472",
                    "transactionHash": "0xbbded599a5f088cb82d9b439043ff691857ebff4f480225d5d563aed4ef11aaa",
                    "transactionIndex": "0x3",
                    "blockHash": "0xc2259f320a755bb1f21ab3cd3590f6838a48c8167268088dcf648acee2362b15",
                    "logIndex": "0x5",
                    "removed": false
                }
            ],
            "transactionHash": "0xbbded599a5f088cb82d9b439043ff691857ebff4f480225d5d563aed4ef11aaa",
            "contractAddress": null,
            "gasUsed": "0xcbdb",
            "blockHash": "0xc2259f320a755bb1f21ab3cd3590f6838a48c8167268088dcf648acee2362b15",
            "blockNumber": "0x418f472",
            "transactionIndex": "0x3",
            "effectiveGasPrice": "0x7270e00"
        })
    }

    #[test]
    fn a_receipt_is_used_only_when_two_providers_return_the_same_one() {
        let tx_hash =
            TxHash::from_hex("0xbbded599a5f088cb82d9b439043ff691857ebff4f480225d5d563aed4ef11aaa")
                .unwrap();

        // one provider lags: not confirmed yet
        let mock = MockHttpOutcall::new(vec![result(receipt_json("0x1")), result(Value::Null)]);
        let receipt =
            futures::executor::block_on(client(&mock, 2).get_transaction_receipt(&tx_hash))
                .unwrap();
        assert!(receipt.is_none());

        let mock = MockHttpOutcall::new(vec![
            result(receipt_json("0x1")),
            result(receipt_json("0x1")),
        ]);
        let payload_len = serde_json::to_vec(&receipt_json("0x1")).unwrap().len();
        let receipt =
            futures::executor::block_on(client(&mock, 2).get_transaction_receipt(&tx_hash))
                .unwrap()
                .unwrap();
        assert_eq!(receipt.block_number(), Some(0x418f472));
        assert!(receipt.succeeded());

        // a real receipt, bloom filter and logs included, has to fit in the
        // response the outcall reserved for it
        assert!(payload_len < LARGE_RESPONSE as usize);
        assert_eq!(mock.max_response_bytes(), vec![Some(LARGE_RESPONSE); 2]);

        // the events say what the transfer delivered, and to whom
        let token = Address::from_hex("0xe74583edaff618d88463554b84bc675196b36990").unwrap();
        let from = Address::from_hex("0x9ac6b9ffbb4269fc51cf0ef7bcd322cefb3e5e14").unwrap();
        let to = Address::from_hex("0x9792cc010fe26155c676d0cc0057a3c66564fbcd").unwrap();
        assert_eq!(
            receipt.transferred(&token, &from, &to),
            U256::from(1_000_000_000_000_000_000u128)
        );
        assert_eq!(receipt.transferred(&token, &to, &from), U256::ZERO);
        assert_eq!(receipt.transferred(&Address::ZERO, &from, &to), U256::ZERO);
    }

    #[test]
    fn a_replacement_verdict_needs_two_providers_each_seeing_nonce_and_receipt() {
        let sender = Address::from([1; 20]);
        let tx_hash = TxHash::from([2; 32]);

        // both providers: nonce moved past 4, no receipt
        let mock = MockHttpOutcall::new(vec![
            result("0x5".into()),
            result(Value::Null),
            result("0x5".into()),
            result(Value::Null),
        ]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).replaced(&sender, 4, &tx_hash)),
            Ok(true)
        );
        assert_eq!(
            mock.urls(),
            vec![
                "https://rpc0",
                "https://rpc0",
                "https://rpc1",
                "https://rpc1"
            ]
        );
        assert_eq!(
            mock.methods(),
            vec![
                "eth_getTransactionCount",
                "eth_getTransactionReceipt",
                "eth_getTransactionCount",
                "eth_getTransactionReceipt"
            ]
        );

        // the second provider lags: its nonce has not moved, so no verdict
        let mock = MockHttpOutcall::new(vec![
            result("0x5".into()),
            result(Value::Null),
            result("0x4".into()),
        ]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).replaced(&sender, 4, &tx_hash)),
            Ok(false)
        );
        assert_eq!(mock.urls().len(), 3);

        // a provider that has the receipt: the nonce was spent by this very
        // transaction, whatever another provider says
        let mock = MockHttpOutcall::new(vec![
            result("0x5".into()),
            result(receipt_json("0x1")),
            result("0x5".into()),
            result(Value::Null),
        ]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).replaced(&sender, 4, &tx_hash)),
            Ok(false)
        );

        // one provider down: one verdict is not enough
        let mock = MockHttpOutcall::new(vec![
            Err("down".into()),
            result("0x5".into()),
            result(Value::Null),
        ]);
        assert!(
            futures::executor::block_on(client(&mock, 2).replaced(&sender, 4, &tx_hash)).is_err()
        );
    }

    #[test]
    fn strict_transfer_log_rejects_removed_extra_topics_and_nonzero_padding() {
        let token = Address::from([0x11; 20]);
        let from = Address::from([0x22; 20]);
        let to = Address::from([0x33; 20]);
        let mut dirty_from = [0u8; 32];
        dirty_from[0] = 1; // non-zero upper padding
        dirty_from[12..].copy_from_slice(from.as_slice());
        let good_from = padded_address(&from);
        let good_to = padded_address(&to);
        let amount = U256::from(500u64).to_be_bytes::<32>();
        let receipt = EvmReceipt {
            transaction_hash: TxHash::ZERO,
            block_hash: Some(B256::ZERO),
            block_number: Some(U64::from(1)),
            status: U64::from(1),
            logs: vec![
                // removed log ignored
                EvmLog {
                    address: token,
                    topics: vec![TRANSFER_EVENT, B256::from(good_from), B256::from(good_to)],
                    data: Bytes::from(amount.to_vec()),
                    removed: true,
                },
                // extra 4th topic ignored
                EvmLog {
                    address: token,
                    topics: vec![
                        TRANSFER_EVENT,
                        B256::from(good_from),
                        B256::from(good_to),
                        B256::ZERO,
                    ],
                    data: Bytes::from(amount.to_vec()),
                    removed: false,
                },
                // non-zero padded upper 12 bytes ignored
                EvmLog {
                    address: token,
                    topics: vec![TRANSFER_EVENT, B256::from(dirty_from), B256::from(good_to)],
                    data: Bytes::from(amount.to_vec()),
                    removed: false,
                },
            ],
        };
        assert_eq!(receipt.transferred(&token, &from, &to), U256::ZERO);
    }

    #[test]
    fn router_batch_transfer_and_bridge_deposit_abi_round_trip() {
        let token = Address::from([0xaa; 20]);
        let r1 = Address::from([0xbb; 20]);
        let r2 = Address::from([0xcc; 20]);
        let encoded = encode_batch_transfer(&token, &[r1, r2], &[100, 250]).unwrap();
        assert_eq!(&encoded[..4], &*BATCH_TRANSFER_SELECTOR);
        assert_eq!(&encoded[16..36], token.as_slice());
        // recipients offset = 96, amounts offset = 96 + 32 + 64 = 192
        assert_eq!(U256::from_be_slice(&encoded[36..68]), U256::from(96));
        assert_eq!(U256::from_be_slice(&encoded[68..100]), U256::from(192));
        assert_eq!(U256::from_be_slice(&encoded[100..132]), U256::from(2));
        assert_eq!(&encoded[144..164], r1.as_slice());
        assert_eq!(&encoded[176..196], r2.as_slice());
        assert_eq!(U256::from_be_slice(&encoded[196..228]), U256::from(2));
        assert_eq!(U256::from_be_slice(&encoded[228..260]), U256::from(100));
        assert_eq!(U256::from_be_slice(&encoded[260..292]), U256::from(250));

        // Build canonical BridgeDeposit(uint256,string,string) log data.
        let router = Address::from([0xdd; 20]);
        let sender = Address::from([0xee; 20]);
        let bridge = Address::from([0xff; 20]);
        let mut data = Vec::new();
        data.extend_from_slice(&U256::from(12345u64).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(96u64).to_be_bytes::<32>()); // toChain offset
        data.extend_from_slice(&U256::from(160u64).to_be_bytes::<32>()); // recipient offset
        data.extend_from_slice(&U256::from(3u64).to_be_bytes::<32>());
        let mut w = [0u8; 32];
        w[..3].copy_from_slice(b"ICP");
        data.extend_from_slice(&w);
        let recip = b"2vxsx-fae";
        data.extend_from_slice(&U256::from(recip.len()).to_be_bytes::<32>());
        let mut w2 = [0u8; 32];
        w2[..recip.len()].copy_from_slice(recip);
        data.extend_from_slice(&w2);

        let receipt = EvmReceipt {
            transaction_hash: TxHash::ZERO,
            block_hash: Some(B256::ZERO),
            block_number: Some(U64::from(10)),
            status: U64::from(1),
            logs: vec![EvmLog {
                address: router,
                topics: vec![
                    *BRIDGE_DEPOSIT_EVENT,
                    B256::from(padded_address(&token)),
                    B256::from(padded_address(&sender)),
                    B256::from(padded_address(&bridge)),
                ],
                data: Bytes::from(data),
                removed: false,
            }],
        };
        let events = receipt.bridge_deposits(&router, &token, &bridge).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].amount, U256::from(12345));
        assert_eq!(events[0].to_chain, "ICP");
        assert_eq!(events[0].recipient, "2vxsx-fae");
    }

    #[test]
    fn minimal_receipt_preserves_revert_status() {
        let receipt: EvmReceipt = serde_json::from_value(serde_json::json!({
            "transactionHash": "0xbbded599a5f088cb82d9b439043ff691857ebff4f480225d5d563aed4ef11aaa",
            "blockNumber": "0x2a",
            "status": "0x0",
            "logs": [],
            "logsBloom": "0x00"
        }))
        .unwrap();

        assert_eq!(receipt.block_number(), Some(42));
        assert!(!receipt.succeeded());
    }

    #[test]
    fn a_receipt_from_another_fork_cannot_be_confirmed_by_height_alone() {
        let a: EvmReceipt = serde_json::from_value(receipt_json("0x1")).unwrap();
        let mut value = receipt_json("0x1");
        value["blockHash"] = serde_json::json!(B256::from([7; 32]));
        let b: EvmReceipt = serde_json::from_value(value).unwrap();
        assert!(same_or_absent(Some(a.clone()), Some(b)).unwrap().is_none());
        let other =
            serde_json::json!({"number":a.block_number().unwrap(),"hash":B256::from([7;32])});
        let mock = MockHttpOutcall::new(vec![result(other.clone()), result(other)]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).receipt_is_canonical(&a)),
            Ok(false)
        );
        let canonical =
            serde_json::json!({"number":a.block_number().unwrap(),"hash":a.block_hash.unwrap()});
        let mock = MockHttpOutcall::new(vec![result(canonical.clone()), result(canonical)]);
        assert_eq!(
            futures::executor::block_on(client(&mock, 2).receipt_is_canonical(&a)),
            Ok(true)
        );
    }

    #[test]
    fn receipt_accepts_numeric_quantities() {
        // Some providers serialize receipt quantities as bare JSON numbers
        // rather than hex strings; both forms must decode.
        let receipt: EvmReceipt = serde_json::from_value(serde_json::json!({
            "transactionHash": "0xbbded599a5f088cb82d9b439043ff691857ebff4f480225d5d563aed4ef11aaa",
            "blockNumber": 68_680_818,
            "status": 1
        }))
        .unwrap();

        assert_eq!(receipt.block_number(), Some(68_680_818));
        assert!(receipt.succeeded());

        let receipt: EvmReceipt = serde_json::from_value(serde_json::json!({
            "transactionHash": "0xbbded599a5f088cb82d9b439043ff691857ebff4f480225d5d563aed4ef11aaa",
            "status": "0x1"
        }))
        .unwrap();

        assert_eq!(receipt.block_number(), None);
        assert!(receipt.succeeded());
    }

    #[test]
    fn batch_get_receipts_fails_over_to_third_provider_on_malformed_result() {
        crate::outcall::clear_method_cache();
        let h1 = TxHash::from([0x11; 32]);
        let h2 = TxHash::from([0x22; 32]);
        let ok_rec = receipt_json("0x1");
        let mock = MockHttpOutcall::new(vec![
            // Provider 0: h1 valid, h2 malformed JSON string.
            success_response(json!([
                {"jsonrpc": "2.0", "id": 1, "result": ok_rec.clone()},
                {"jsonrpc": "2.0", "id": 2, "result": "not-a-receipt"}
            ])),
            // Provider 1: both valid.
            success_response(json!([
                {"jsonrpc": "2.0", "id": 1, "result": ok_rec.clone()},
                {"jsonrpc": "2.0", "id": 2, "result": ok_rec.clone()}
            ])),
            // Single-call 2-of-N fallback for h2 across providers 0, 1, 2:
            result(json!("not-a-receipt")),
            result(ok_rec.clone()),
            result(ok_rec),
        ]);
        let res = futures::executor::block_on(client(&mock, 3).batch_get_receipts(&[h1, h2]))
            .expect("batch outer ok");
        assert_eq!(res.len(), 2);
        assert!(res[0].as_ref().unwrap().is_some());
        assert!(res[1].as_ref().unwrap().is_some());
    }
}
