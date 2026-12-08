use candid::Principal;
use http::Uri;
use ic_cdk::call::Call;
use ic_cdk_management_canister::{
    HttpHeader, HttpMethod, HttpRequest, HttpRequestArgs, HttpRequestResult, TransformArgs,
    TransformContext, TransformFunc,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use crate::{
    helper::{APP_AGENT, now_ms},
    types::{RPCRequest, RPCResponse, RpcField},
};

/// Response budget for a JSON-RPC call that returns a scalar or a small object.
///
/// Outcalls ask for pricing version 2, which bills what a call consumes, but a
/// subnet that has not enabled it prices them with the legacy fee on
/// `max_response_bytes` — the bytes reserved, not the bytes that come back.
/// Either way the cycles attached up front are sized from it, and leaving it
/// unset reserves the 2 MB maximum. The surplus is refunded, yet it has to be
/// in the balance and stays held while the call runs. So every method names
/// one.
///
/// The budgets are deliberately far larger than the few hundred bytes of JSON
/// these calls answer with. A response that overruns its budget is rejected
/// outright, and the limit counts the provider's headers as well as the body, so
/// a budget shaved close to the payload would take the bridge down the day a
/// provider started sending fatter headers. Past the base fee the difference
/// between a tight budget and a roomy one is small; the difference between a
/// roomy one and none at all is two orders of magnitude.
pub const SMALL_RESPONSE: u64 = 8 * 1024;

/// Response budget for a JSON-RPC call that returns a document: an EVM
/// transaction receipt (logs plus a 512-byte bloom filter), a block header or
/// a parsed Solana account. See [`SMALL_RESPONSE`] for why the budget exists.
pub const LARGE_RESPONSE: u64 = 32 * 1024;

/// Compatibility budget for full block responses when a provider does not
/// implement the compact header RPC. Includes HTTP headers and stays within
/// the management canister's response limit.
pub const BLOCK_RESPONSE: u64 = 2_000_000;

/// Response budget ceiling for a JSON-RPC batch call sent in a single HTTPS
/// POST. Under pricing version 2 only actual bytes are billed.
pub const BATCH_RESPONSE: u64 = 256 * 1024;

/// How much of a provider's answer an error message quotes. Answers are up to
/// [`LARGE_RESPONSE`] long and the message ends up in the pending queue, the
/// archive and users' error strings.
const ERROR_BODY_EXCERPT: usize = 200;

const METHOD_CACHE_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const METHOD_CACHE_LIMIT: usize = 512;
const BATCH_CACHE_METHOD: &str = "__jsonrpc_batch__";
const PROVIDER_COOLDOWN_BASE_MS: u64 = 5_000;
const PROVIDER_COOLDOWN_MAX_MS: u64 = 60_000;
const PROVIDER_HEALTH_LIMIT: usize = 256;

thread_local! {
    static UNSUPPORTED_METHODS: RefCell<BTreeMap<(String, String), u64>> = const { RefCell::new(BTreeMap::new()) };
    /// Per-provider `(consecutive_failures, cooldown_until_ms)`. Unhealthy
    /// providers are moved behind healthy ones instead of wasting the first
    /// outcall on every request.
    static PROVIDER_HEALTH: RefCell<BTreeMap<String, (u32, u64)>> = const { RefCell::new(BTreeMap::new()) };
    /// Starts optimistic with pay-as-you-go pricing v2 estimates so 2 MB
    /// fallback calls do not lock 50B+ legacy cycles in escrow on v2 subnets.
    /// Flips to `true` automatically if the subnet rejects with a v1 cycles
    /// requirement.
    static NEEDS_LEGACY_COST: Cell<bool> = const { Cell::new(false) };
}

pub fn clear_method_cache() {
    UNSUPPORTED_METHODS.with_borrow_mut(BTreeMap::clear);
    PROVIDER_HEALTH.with_borrow_mut(BTreeMap::clear);
}

fn method_unsupported(url: &str, method: &str, now: u64) -> bool {
    UNSUPPORTED_METHODS.with_borrow(|cache| {
        cache
            .get(&(url.into(), method.into()))
            .is_some_and(|expires| *expires > now)
    })
}

fn remember_unsupported(url: &str, method: &str, now: u64) {
    UNSUPPORTED_METHODS.with_borrow_mut(|cache| {
        cache.retain(|_, expires| *expires > now);
        if cache.len() >= METHOD_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(
            (url.into(), method.into()),
            now.saturating_add(METHOD_CACHE_TTL_MS),
        );
    });
}

fn record_provider_ok(url: &str) {
    #[cfg(not(test))]
    PROVIDER_HEALTH.with_borrow_mut(|health| {
        health.remove(url);
    });
    #[cfg(test)]
    let _ = url;
}

fn record_provider_fail(url: &str, now: u64) {
    #[cfg(not(test))]
    record_provider_fail_inner(url, now);
    #[cfg(test)]
    let _ = (url, now);
}

fn record_provider_fail_inner(url: &str, now: u64) {
    PROVIDER_HEALTH.with_borrow_mut(|health| {
        if health.len() >= PROVIDER_HEALTH_LIMIT && !health.contains_key(url) {
            health.retain(|_, (_, until)| *until > now);
            if health.len() >= PROVIDER_HEALTH_LIMIT {
                health.clear();
            }
        }
        let entry = health.entry(url.to_string()).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(1);
        let delay = PROVIDER_COOLDOWN_BASE_MS
            .saturating_mul(1u64 << (entry.0 - 1).min(4))
            .min(PROVIDER_COOLDOWN_MAX_MS);
        entry.1 = now.saturating_add(delay);
    });
}

fn order_providers(urls: Vec<String>, now: u64) -> Vec<String> {
    PROVIDER_HEALTH.with_borrow(|health| {
        if health.is_empty() {
            return urls;
        }
        let mut healthy = Vec::with_capacity(urls.len());
        let mut cooling: Vec<(u64, String)> = Vec::new();
        for url in urls {
            match health.get(&url) {
                Some((_, until)) if *until > now => cooling.push((*until, url)),
                _ => healthy.push(url),
            }
        }
        cooling.sort_by_key(|(until, _)| *until);
        healthy.extend(cooling.into_iter().map(|(_, url)| url));
        healthy
    })
}

/// Optional replication & response canonicalization settings for an HTTPS
/// outcall. Routine polling uses single-replica mode for low cost; final
/// deposit confirmations and dead-payout verdicts can opt into full subnet
/// consensus (`replicated = true`) with a deterministic transform.
#[derive(Clone, Debug, Default)]
pub struct OutcallOptions {
    pub replicated: bool,
    pub transform_context: Option<Vec<u8>>,
}

impl OutcallOptions {
    pub fn replicated(transform_context: Vec<u8>) -> Self {
        Self {
            replicated: true,
            transform_context: Some(transform_context),
        }
    }
}

/// Tag byte selecting deterministic response normalization inside
/// `transform_rpc_response` so replicated calls achieve subnet consensus across
/// moving slots/blocks and non-deterministic HTTP response headers.
pub mod transform_mode {
    pub const STRIP_HEADERS: u8 = 0;
    pub const JSON_SCALAR: u8 = 1;
    pub const EVM_RECEIPT: u8 = 2;
    pub const EVM_BLOCK_HEADER: u8 = 3;
    pub const EVM_MIN_BLOCK: u8 = 4;
    pub const EVM_MIN_NONCE: u8 = 5;
    pub const SOL_STATUSES: u8 = 6;
    pub const SOL_BOOL_MIN_SLOT: u8 = 7;
    pub const SOL_MAX_SLOT: u8 = 8;
    pub const SOL_PARSED_TX: u8 = 9;

    pub fn with_u64(mode: u8, value: u64) -> Vec<u8> {
        let mut ctx = Vec::with_capacity(9);
        ctx.push(mode);
        ctx.extend_from_slice(&value.to_le_bytes());
        ctx
    }
}

fn context_u64(ctx: &[u8]) -> Option<u64> {
    ctx.get(1..9)
        .and_then(|s| s.try_into().ok())
        .map(u64::from_le_bytes)
}

fn parse_json_u64(val: &Value) -> Option<u64> {
    match val {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => u64::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok(),
        _ => None,
    }
}

/// Deterministic HTTP outcall transform registered as a hidden canister query.
/// Strips volatile HTTP response headers and normalizes moving chain tip /
/// slot metadata into exact threshold predicates so all subnet replicas agree.
#[ic_cdk::query(hidden = true)]
pub fn transform_rpc_response(args: TransformArgs) -> HttpRequestResult {
    let mut response = args.response;
    response.headers.clear();
    if response.status < 200u64 || response.status >= 300u64 {
        return response;
    }
    let Some(&mode) = args.context.first() else {
        return response;
    };
    if mode == transform_mode::STRIP_HEADERS {
        return response;
    }
    let Ok(raw) = serde_json::from_slice::<Value>(&response.body) else {
        return response;
    };
    let Some(obj) = raw.as_object() else {
        return response;
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || obj.get("id").and_then(Value::as_u64) != Some(1)
        || obj.contains_key("error")
    {
        return response;
    }
    let Some(result) = obj.get("result") else {
        return response;
    };
    let normalized = match mode {
        transform_mode::JSON_SCALAR => Some(result.clone()),
        transform_mode::EVM_RECEIPT => {
            if result.is_null() {
                Some(Value::Null)
            } else {
                serde_json::from_value::<crate::evm::EvmReceipt>(result.clone())
                    .ok()
                    .and_then(|r| serde_json::to_value(r.canonical()).ok())
            }
        }
        transform_mode::EVM_BLOCK_HEADER => {
            if result.is_null() {
                Some(Value::Null)
            } else {
                let number = result.get("number").and_then(parse_json_u64);
                let hash = result
                    .get("hash")
                    .and_then(Value::as_str)
                    .map(|s| s.to_ascii_lowercase());
                number.map(|n| json!({ "number": format!("0x{n:x}"), "hash": hash }))
            }
        }
        transform_mode::EVM_MIN_BLOCK => context_u64(&args.context).and_then(|min_block| {
            if let Some(n) = parse_json_u64(result) {
                let clamped = if n >= min_block { min_block } else { 0 };
                Some(json!(format!("0x{clamped:x}")))
            } else if let Some(n) = result.get("number").and_then(parse_json_u64) {
                let clamped = if n >= min_block { min_block } else { 0 };
                Some(json!({ "number": format!("0x{clamped:x}"), "hash": Value::Null }))
            } else {
                None
            }
        }),
        transform_mode::EVM_MIN_NONCE => context_u64(&args.context).and_then(|nonce| {
            let current = parse_json_u64(result)?;
            let clamped = if current > nonce {
                nonce.saturating_add(1)
            } else {
                nonce
            };
            Some(json!(format!("0x{clamped:x}")))
        }),
        transform_mode::SOL_STATUSES => context_u64(&args.context).and_then(|min_slot| {
            let slot = result.pointer("/context/slot").and_then(Value::as_u64)?;
            let clamped_slot = if slot >= min_slot { min_slot } else { 0 };
            let items = result.get("value")?.as_array()?;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if item.is_null() {
                    out.push(Value::Null);
                } else {
                    let cs = item
                        .get("confirmationStatus")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let err = item.get("err").cloned().unwrap_or(Value::Null);
                    if cs == "finalized" {
                        let tx_slot = item.get("slot").and_then(Value::as_u64).unwrap_or(0);
                        out.push(json!({
                            "slot": tx_slot,
                            "confirmations": Value::Null,
                            "confirmationStatus": "finalized",
                            "err": err,
                        }));
                    } else {
                        out.push(json!({
                            "slot": 0,
                            "confirmations": Value::Null,
                            "confirmationStatus": "processed",
                            "err": Value::Null,
                        }));
                    }
                }
            }
            Some(json!({ "context": { "slot": clamped_slot }, "value": out }))
        }),
        transform_mode::SOL_BOOL_MIN_SLOT => context_u64(&args.context).and_then(|min_slot| {
            let slot = result.pointer("/context/slot").and_then(Value::as_u64)?;
            let value = result.get("value").and_then(Value::as_bool)?;
            let clamped_slot = if slot >= min_slot { min_slot } else { 0 };
            Some(json!({ "context": { "slot": clamped_slot }, "value": value }))
        }),
        transform_mode::SOL_MAX_SLOT => context_u64(&args.context).and_then(|max_slot| {
            let first_slot = result.as_u64()?;
            let clamped = if first_slot <= max_slot {
                max_slot
            } else {
                u64::MAX
            };
            Some(json!(clamped))
        }),
        transform_mode::SOL_PARSED_TX => {
            if result.is_null() {
                Some(Value::Null)
            } else {
                // Canonicalize token-balance rows by `accountIndex` and strip
                // volatile float representations (`uiAmount`) for 34-replica
                // consensus, while keeping missing fields missing and leaving
                // malformed rows intact so `parse_sol_deposit` still rejects them.
                let canonical_token_balances = |v: &Value| -> Value {
                    let Some(arr) = v.as_array() else {
                        return v.clone();
                    };
                    let mut rows: Vec<(u64, Value)> = Vec::with_capacity(arr.len());
                    for row in arr {
                        let Some(idx) = row.get("accountIndex").and_then(Value::as_u64) else {
                            return v.clone();
                        };
                        let Some(obj) = row.as_object() else {
                            return v.clone();
                        };
                        let mut clean = serde_json::Map::new();
                        clean.insert("accountIndex".into(), json!(idx));
                        if let Some(mint) = obj.get("mint") {
                            clean.insert("mint".into(), mint.clone());
                        }
                        if let Some(owner) = obj.get("owner") {
                            clean.insert("owner".into(), owner.clone());
                        }
                        if let Some(ui) = obj.get("uiTokenAmount") {
                            if let Some(amount) = ui.get("amount") {
                                clean.insert("uiTokenAmount".into(), json!({ "amount": amount }));
                            } else {
                                clean.insert("uiTokenAmount".into(), ui.clone());
                            }
                        }
                        rows.push((idx, Value::Object(clean)));
                    }
                    rows.sort_by_key(|(idx, _)| *idx);
                    Value::Array(rows.into_iter().map(|(_, row)| row).collect())
                };
                Some(json!({
                    "slot": result.get("slot"),
                    "meta": result.get("meta").and_then(Value::as_object).map(|meta| {
                        meta.iter()
                            .filter(|(k, _)| matches!(k.as_str(),
                                "err" | "preBalances" | "preTokenBalances" | "postTokenBalances"))
                            .map(|(k, v)| {
                                let val = if matches!(k.as_str(), "preTokenBalances" | "postTokenBalances") {
                                    canonical_token_balances(v)
                                } else {
                                    v.clone()
                                };
                                (k.as_str(), val)
                            })
                            .collect::<BTreeMap<_, _>>()
                    }),
                    "transaction": {
                        "signatures": result.pointer("/transaction/signatures"),
                        "message": {
                            "accountKeys": result.pointer("/transaction/message/accountKeys"),
                            "instructions": result.pointer("/transaction/message/instructions"),
                        }
                    }
                }))
            }
        }
        _ => None,
    };
    if let Some(result) = normalized
        && let Ok(body) = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":result}))
    {
        response.body = body;
    }
    response
}

/// # Trust model
///
/// Non-replicated requests are an explicit cost/trust choice. Controllers must
/// configure independent official providers. Financial evidence needs two
/// provider identities, but this does not authenticate an HTTPS response against
/// a malicious IC replica: the bridge also trusts the replicas serving outcalls.
/// A broadcast needs one answer. A recent blockhash candidate is independently
/// validated before use; its advertised expiry height is never a death proof.
pub trait HttpOutcall {
    async fn request(&self, args: &HttpRequestArgs) -> Result<HttpRequestResult, String>;
}

pub struct DefaultHttpOutcall;

impl HttpOutcall for DefaultHttpOutcall {
    async fn request(&self, args: &HttpRequestArgs) -> Result<HttpRequestResult, String> {
        // Attach the pay-as-you-go pricing version 2 estimate first so 2 MB
        // fallback responses do not lock tens of billions of legacy cycles in
        // escrow on subnets with pricing v2 enabled. If a subnet downgrades to
        // pricing v1 and rejects for insufficient cycles, remember that once
        // and retry with the legacy fee (surplus is refunded in both modes).
        let request = HttpRequest::from_args(args.clone());
        let v2_cost = request.get_cost();
        let initial_cycles = if NEEDS_LEGACY_COST.get() {
            v2_cost.max(legacy_cost(request.args()))
        } else {
            v2_cost
        };
        let attempt = |cycles: u128| {
            let arg = request.args();
            async move {
                Call::unbounded_wait(Principal::management_canister(), "http_request")
                    .with_arg(arg)
                    .with_cycles(cycles)
                    .await
                    .map_err(|err| err.to_string())?
                    .candid()
                    .map_err(|err| err.to_string())
            }
        };
        match attempt(initial_cycles).await {
            Err(err) if looks_like_cycles_rejection(&err) => {
                let fallback_cycles = v2_cost.max(legacy_cost(request.args()));
                if fallback_cycles > initial_cycles {
                    NEEDS_LEGACY_COST.set(true);
                    attempt(fallback_cycles).await
                } else {
                    Err(err)
                }
            }
            other => other,
        }
    }
}

fn looks_like_cycles_rejection(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("cycle")
        && (lower.contains("require") || lower.contains("insufficient") || lower.contains("sent"))
}

/// The pricing version 1 fee, over the request bytes the replica counts.
fn legacy_cost(args: &HttpRequestArgs) -> u128 {
    let request_size = args.url.len()
        + args
            .headers
            .iter()
            .map(|header| header.name.len() + header.value.len())
            .sum::<usize>()
        + args.body.as_ref().map_or(0, Vec::len)
        + args.transform.as_ref().map_or(0, |transform| {
            transform.function.0.method.len() + transform.context.len()
        });
    ic_cdk::api::cost_http_request(
        request_size as u64,
        // An unset budget is priced as the 2 MB system maximum.
        args.max_response_bytes.unwrap_or(2_000_000),
    )
}

/// A JSON-RPC request and the response budget reserved for its answer.
pub struct RpcCall<'a> {
    pub method: &'a str,
    pub params: &'a [Value],
    pub max_response_bytes: u64,
}

/// How many providers have to answer a call, and how their answers become the
/// one that is acted on.
pub enum Agreement<T> {
    /// The first provider to answer is believed.
    First,
    /// Two providers have to answer, and the function turns their two answers
    /// into one — the same value, the more conservative of the two, or an
    /// error when they cannot be reconciled. When `reconcile` returns `Err`
    /// (for example `same` on two disagreeing providers) and a 3rd+ provider is
    /// configured, additional providers are queried looking for any agreeing pair.
    Two(fn(T, T) -> Result<T, String>),
    /// Like `Two`, but prefers any pair for which `prefer(&a, &b)` yields
    /// `Some(value)` — querying 3rd+ providers when the first two lag or
    /// disagree — and falls back to `fallback(a, b)` once all providers have
    /// been exhausted.
    TwoPrefer {
        prefer: fn(&T, &T) -> Option<T>,
        fallback: fn(T, T) -> Result<T, String>,
    },
}

fn try_reconcile_two<T: Clone>(
    answers: &[T],
    reconcile: fn(T, T) -> Result<T, String>,
) -> Option<Result<T, String>> {
    if answers.len() < 2 {
        return None;
    }
    let mut last_err = None;
    for i in 0..answers.len() {
        for j in (i + 1)..answers.len() {
            match reconcile(answers[i].clone(), answers[j].clone()) {
                Ok(value) => return Some(Ok(value)),
                Err(err) => last_err = Some(err),
            }
        }
    }
    last_err.map(Err)
}

fn try_prefer_pair<T>(answers: &[T], prefer: fn(&T, &T) -> Option<T>) -> Option<T> {
    for i in 0..answers.len() {
        for j in (i + 1)..answers.len() {
            if let Some(value) = prefer(&answers[i], &answers[j]) {
                return Some(value);
            }
        }
    }
    None
}

/// Filters `providers` to unique independent identities and puts healthy
/// providers ahead of ones currently cooling down after failures.
pub fn unique_ordered_providers(providers: &[String]) -> Vec<String> {
    let mut identities = BTreeSet::new();
    let unique: Vec<String> = providers
        .iter()
        .filter_map(|url| {
            let id = provider_identity(url).ok()?;
            identities.insert(id).then(|| url.clone())
        })
        .collect();
    order_providers(unique, now_ms())
}

/// Two answers agree only when they are identical.
pub fn same<T: PartialEq>(a: T, b: T) -> Result<T, String> {
    if a == b {
        Ok(a)
    } else {
        Err("the providers disagree".to_string())
    }
}

/// Two answers are reconciled to the lower one: the fewer confirmations, the
/// lower balance, the earlier block.
pub fn lower<T: Ord>(a: T, b: T) -> Result<T, String> {
    Ok(a.min(b))
}

/// Two fee quotes are reconciled to the higher one. A low quote can leave an
/// EIP-1559 transaction permanently below the chain's base fee, while the
/// configured transaction and hourly limits still bound the higher quote.
pub fn higher<T: Ord>(a: T, b: T) -> Result<T, String> {
    Ok(a.max(b))
}

/// The decoded result, as it is.
pub fn as_is<T>(value: T) -> Result<T, String> {
    Ok(value)
}

/// A verdict that two providers have to reach separately, each from its own
/// view alone.
///
/// `verdict` is handed one provider at a time and answers whether, as far as
/// that provider can see, the thing being asked about is true. Only a `true`
/// both of them reached counts, so one provider lagging behind the other
/// cannot carry a decision on its own. `what` names the check in the error a
/// shortage of answers produces.
///
/// The alternative — asking one question of two providers and the next
/// question of two others — is what this exists to avoid: a verdict that
/// combines a fact from a provider that has caught up with a fact from one
/// that has not is exactly the mixed view that reads a live transaction as
/// dead.
pub async fn two_provider_verdict<'a, F, Fut>(
    providers: &'a [String],
    what: &str,
    verdict: F,
) -> Result<bool, String>
where
    F: Fn(&'a [String]) -> Fut,
    Fut: Future<Output = Result<bool, String>>,
{
    let mut answered = 0;
    let mut identities = BTreeSet::new();
    let mut last_err = "no provider answered".to_string();
    for provider in providers {
        if !identities.insert(provider_identity(provider)?) {
            continue;
        }
        match verdict(std::slice::from_ref(provider)).await {
            Ok(false) => return Ok(false),
            Ok(true) => {
                answered += 1;
                if answered == 2 {
                    return Ok(true);
                }
            }
            Err(err) => last_err = err,
        }
    }
    Err(public_error(
        &format!("only {answered} provider(s) answered the {what}; last failure: {last_err}"),
        providers,
    ))
}

/// Sends a JSON-RPC request to the providers in turn until enough of them have
/// answered, decoding each `result` with `interpret`, and returns the answer
/// `agreement` makes of them.
///
/// A transport failure, a non-2xx status, a body that is not a JSON-RPC
/// response and a result `interpret` rejects all move on to the next
/// provider. JSON-RPC errors also fail over: providers use them for rate limits,
/// node lag and unsupported methods as well as transaction rejection. Broadcasts
/// are idempotent signed transactions, so retrying the same bytes is safe.
pub async fn json_rpc_call<H: HttpOutcall, R: DeserializeOwned, T: Clone>(
    outcall: &H,
    providers: &[String],
    call: RpcCall<'_>,
    interpret: impl Fn(R) -> Result<T, String>,
    agreement: Agreement<T>,
) -> Result<T, String> {
    json_rpc_call_with_options(
        outcall,
        providers,
        call,
        None,
        interpret,
        agreement,
        &OutcallOptions::default(),
    )
    .await
}

/// A method-unsupported response may use a semantically equivalent RPC on the
/// same provider. The fallback is still only one vote from that identity.
pub async fn json_rpc_call_with_fallback<H: HttpOutcall, R: DeserializeOwned, T: Clone>(
    outcall: &H,
    providers: &[String],
    call: RpcCall<'_>,
    fallback: Option<RpcCall<'_>>,
    interpret: impl Fn(R) -> Result<T, String>,
    agreement: Agreement<T>,
) -> Result<T, String> {
    json_rpc_call_with_options(
        outcall,
        providers,
        call,
        fallback,
        interpret,
        agreement,
        &OutcallOptions::default(),
    )
    .await
}

pub async fn json_rpc_call_with_options<H: HttpOutcall, R: DeserializeOwned, T: Clone>(
    outcall: &H,
    providers: &[String],
    call: RpcCall<'_>,
    fallback: Option<RpcCall<'_>>,
    interpret: impl Fn(R) -> Result<T, String>,
    agreement: Agreement<T>,
    options: &OutcallOptions,
) -> Result<T, String> {
    let needed = match agreement {
        Agreement::First => 1,
        Agreement::Two(_) | Agreement::TwoPrefer { .. } => 2,
    };
    if providers.len() < needed {
        return Err(format!(
            "{} provider(s) configured, {needed} must answer",
            providers.len()
        ));
    }
    let providers = unique_ordered_providers(providers);
    if providers.len() < needed {
        return Err(format!("{needed} independent HTTPS providers are required"));
    }

    let args = request_args(&call, options)?;
    let fallback_args = fallback
        .as_ref()
        .map(|f| request_args(f, options))
        .transpose()?;

    let mut answers: Vec<T> = Vec::with_capacity(providers.len());
    let mut cursor = 0;
    let mut last_error = "no provider answered".to_string();
    let mut rpc_error = None;
    while cursor < providers.len() {
        let count = if answers.len() < needed {
            (needed - answers.len()).min(providers.len() - cursor)
        } else {
            // We already have >= 2 replies that disagreed; query one extra
            // independent provider at a time to seek an agreeing pair.
            1
        };
        let replies =
            futures::future::join_all(providers[cursor..cursor + count].iter().map(|url| {
                let mut args = args.clone();
                args.url = url.clone();
                let interpret = &interpret;
                let fallback_args = fallback_args.as_ref();
                async move {
                    if let Some(fallback) = fallback_args
                        && method_unsupported(url, call.method, now_ms())
                    {
                        let mut fallback = fallback.clone();
                        fallback.url = url.clone();
                        return (
                            url.as_str(),
                            provider_reply(outcall, fallback, interpret).await,
                        );
                    }
                    match provider_reply(outcall, args, interpret).await {
                        Err(error) if error.method_unsupported => {
                            if let Some(fallback) = fallback_args {
                                remember_unsupported(url, call.method, now_ms());
                                let mut fallback = fallback.clone();
                                fallback.url = url.clone();
                                (
                                    url.as_str(),
                                    provider_reply(outcall, fallback, interpret).await,
                                )
                            } else {
                                (url.as_str(), Err(error))
                            }
                        }
                        result => (url.as_str(), result),
                    }
                }
            }))
            .await;
        cursor += count;
        for (url, reply) in replies {
            match reply {
                Ok(value) => {
                    record_provider_ok(url);
                    answers.push(value);
                }
                Err(error) => {
                    if !error.rpc {
                        record_provider_fail(url, now_ms());
                    }
                    last_error = public_error(&error.message, &providers);
                    if error.rpc && rpc_error.is_none() {
                        rpc_error = Some(last_error.clone());
                    }
                }
            }
        }
        match &agreement {
            Agreement::First if !answers.is_empty() => {
                return Ok(answers.swap_remove(0));
            }
            Agreement::Two(reconcile) if answers.len() >= 2 => {
                if let Some(Ok(value)) = try_reconcile_two(&answers, *reconcile) {
                    return Ok(value);
                }
            }
            Agreement::TwoPrefer { prefer, .. } if answers.len() >= 2 => {
                if let Some(value) = try_prefer_pair(&answers, *prefer) {
                    return Ok(value);
                }
            }
            _ => {}
        }
    }
    if answers.len() < needed {
        return Err(public_error(
            &if answers.is_empty() {
                rpc_error.unwrap_or(last_error)
            } else {
                format!(
                    "only {} of the {needed} answers needed came back; last failure: {last_error}",
                    answers.len()
                )
            },
            &providers,
        ));
    }
    match agreement {
        Agreement::First => Ok(answers.swap_remove(0)),
        Agreement::Two(reconcile) => try_reconcile_two(&answers, reconcile).expect("two answers"),
        Agreement::TwoPrefer { prefer, fallback } => {
            if let Some(value) = try_prefer_pair(&answers, prefer) {
                Ok(value)
            } else {
                fallback(answers[0].clone(), answers[1].clone())
            }
        }
    }
}

/// Calls a single JSON-RPC method across ordered providers and returns both the
/// decoded answer and the winning provider's identity, so callers (such as
/// Solana blockhash validation) can seek a second vote strictly from a
/// different independent provider.
pub async fn json_rpc_first_with_identity<H: HttpOutcall, R: DeserializeOwned, T>(
    outcall: &H,
    providers: &[String],
    call: RpcCall<'_>,
    interpret: impl Fn(R) -> Result<T, String>,
) -> Result<(T, String), String> {
    let ordered = unique_ordered_providers(providers);
    if ordered.is_empty() {
        return Err("1 independent HTTPS provider is required".into());
    }
    let args = request_args(&call, &OutcallOptions::default())?;
    let mut last_error = "no provider answered".to_string();
    let mut rpc_error = None;
    for url in &ordered {
        let mut req = args.clone();
        req.url = url.clone();
        match provider_reply(outcall, req, &interpret).await {
            Ok(value) => {
                record_provider_ok(url);
                let identity = provider_identity(url)?;
                return Ok((value, identity));
            }
            Err(error) => {
                if !error.rpc {
                    record_provider_fail(url, now_ms());
                }
                last_error = public_error(&error.message, &ordered);
                if error.rpc && rpc_error.is_none() {
                    rpc_error = Some(last_error.clone());
                }
            }
        }
    }
    Err(public_error(&rpc_error.unwrap_or(last_error), &ordered))
}

/// Sends a batch of JSON-RPC requests to one provider in a single HTTPS POST.
/// If the provider rejects JSON-RPC batching, remembers that for 24 hours and
/// transparently falls back to concurrent single calls.
pub async fn json_rpc_batch_one<H: HttpOutcall>(
    outcall: &H,
    url: &str,
    calls: &[RpcCall<'_>],
) -> Result<Vec<Result<Value, String>>, String> {
    if calls.is_empty() {
        return Ok(Vec::new());
    }
    let host = provider_host(url);
    if calls.len() == 1 || method_unsupported(url, BATCH_CACHE_METHOD, now_ms()) {
        return batch_fallback_singles(outcall, url, calls).await;
    }
    let payload: Vec<RPCRequest<'_>> = calls
        .iter()
        .enumerate()
        .map(|(idx, call)| RPCRequest {
            jsonrpc: "2.0",
            method: call.method,
            params: call.params,
            id: (idx + 1) as u64,
        })
        .collect();
    let body = serde_json::to_vec(&payload).map_err(|err| err.to_string())?;
    let max_response_bytes = calls
        .iter()
        .fold(0u64, |acc, c| acc.saturating_add(c.max_response_bytes))
        .clamp(SMALL_RESPONSE, BATCH_RESPONSE);
    let args = HttpRequestArgs {
        url: url.to_string(),
        max_response_bytes: Some(max_response_bytes),
        method: HttpMethod::POST,
        headers: vec![
            HttpHeader {
                name: "content-type".to_string(),
                value: "application/json".to_string(),
            },
            HttpHeader {
                name: "user-agent".to_string(),
                value: APP_AGENT.to_string(),
            },
        ],
        body: Some(body),
        transform: None,
        is_replicated: Some(false),
        pricing_version: Some(2),
    };
    let response = outcall
        .request(&args)
        .await
        .map_err(|err| format!("provider {host} is unreachable: {err}"))?;
    if response.status == 400u64 || response.status == 405u64 || response.status == 415u64 {
        remember_unsupported(url, BATCH_CACHE_METHOD, now_ms());
        return batch_fallback_singles(outcall, url, calls).await;
    }
    if response.status < 200u64 || response.status >= 300u64 {
        return Err(format!(
            "provider {host} answered with status {}: {}",
            response.status,
            excerpt(&response.body)
        ));
    }
    let first = response.body.iter().find(|b| !b.is_ascii_whitespace());
    if first == Some(&b'{') {
        // Some RPC proxies reject JSON-RPC batch arrays with a single error object.
        // A rejected batch has no individual request ID. JSON-RPC uses null here.
        if let Ok(env) = serde_json::from_slice::<Value>(&response.body)
            && env["jsonrpc"] == "2.0"
            && matches!(
                env.pointer("/error/code").and_then(Value::as_i64),
                Some(-32600 | -32601 | -32004)
            )
        {
            remember_unsupported(url, BATCH_CACHE_METHOD, now_ms());
            return batch_fallback_singles(outcall, url, calls).await;
        }
        return Err(format!(
            "provider {host} returned object instead of JSON-RPC batch array"
        ));
    }
    if first != Some(&b'[') {
        return Err(format!(
            "provider {host} did not return a JSON-RPC batch array"
        ));
    }
    let items: Vec<RPCResponse<Value>> = serde_json::from_slice(&response.body).map_err(|err| {
        format!(
            "provider {host} answered with undecodable batch body: {err}, body: {}",
            excerpt(&response.body)
        )
    })?;
    if items.len() != calls.len() {
        return Err(format!(
            "provider {host} returned {} batch replies for {} requests",
            items.len(),
            calls.len()
        ));
    }
    let mut ordered: Vec<Option<Result<Value, String>>> = vec![None; calls.len()];
    for item in items {
        if item.jsonrpc != "2.0" || item.id == 0 || item.id > calls.len() as u64 {
            return Err(format!(
                "provider {host} answered with invalid JSON-RPC batch version or ID"
            ));
        }
        let slot = &mut ordered[(item.id - 1) as usize];
        if slot.is_some() {
            return Err(format!(
                "provider {host} answered with duplicate JSON-RPC batch ID {}",
                item.id
            ));
        }
        *slot = Some(match (item.result, item.error) {
            (RpcField::Present(value), RpcField::Missing) => Ok(value),
            (RpcField::Missing, RpcField::Present(err)) => Err(format!(
                "provider {host}: JSON-RPC {}: {}",
                err.code, err.message
            )),
            _ => {
                return Err(format!(
                    "provider {host} batch item must contain exactly one of result or error"
                ));
            }
        });
    }
    Ok(ordered
        .into_iter()
        .map(|slot| slot.expect("every batch ID validated"))
        .collect())
}

async fn batch_fallback_singles<H: HttpOutcall>(
    outcall: &H,
    url: &str,
    calls: &[RpcCall<'_>],
) -> Result<Vec<Result<Value, String>>, String> {
    let options = OutcallOptions::default();
    let results = futures::future::join_all(calls.iter().map(|call| {
        let built = request_args(call, &options);
        async move {
            let mut args = built?;
            args.url = url.to_string();
            provider_reply(outcall, args, &as_is::<Value>)
                .await
                .map_err(|e| e.message)
        }
    }))
    .await;
    if results.iter().all(Result::is_err) {
        return Err(results
            .into_iter()
            .next()
            .and_then(Result::err)
            .unwrap_or_else(|| "all single fallback calls failed".into()));
    }
    Ok(results)
}

/// Collect two independent replies per method. A provider may support one
/// method in a batch but fail another; only the missing votes need a fallback.
pub async fn json_rpc_batch_two<H: HttpOutcall>(
    outcall: &H,
    providers: &[String],
    calls: &[RpcCall<'_>],
) -> Result<[Vec<Result<Value, String>>; 2], String> {
    let ordered = unique_ordered_providers(providers);
    if ordered.len() < 2 {
        return Err("2 independent HTTPS providers are required".into());
    }
    let mut votes = vec![Vec::new(); calls.len()];
    let mut failures = vec![None; calls.len()];
    let mut last_error = "no provider answered".to_string();
    let mut cursor = 0;
    while cursor < ordered.len() {
        let needed = votes.iter().map(|v| 2 - v.len()).max().unwrap_or(0);
        if needed == 0 {
            break;
        }
        let end = (cursor + needed).min(ordered.len());
        let replies = futures::future::join_all(
            ordered[cursor..end]
                .iter()
                .map(|url| async move { (url, json_rpc_batch_one(outcall, url, calls).await) }),
        )
        .await;
        cursor = end;
        for (url, reply) in replies {
            match reply {
                Ok(batch) => {
                    if batch.iter().any(Result::is_ok) {
                        record_provider_ok(url);
                    } else if !batch.is_empty() {
                        record_provider_fail(url, now_ms());
                    }
                    for (i, item) in batch.into_iter().enumerate() {
                        match item {
                            Ok(v) if votes[i].len() < 2 => votes[i].push(v),
                            Err(err) => failures[i] = Some(public_error(&err, &ordered)),
                            _ => {}
                        }
                    }
                }
                Err(err) => {
                    record_provider_fail(url, now_ms());
                    last_error = public_error(&err, &ordered);
                }
            }
        }
    }
    let mut pair = [
        Vec::with_capacity(calls.len()),
        Vec::with_capacity(calls.len()),
    ];
    for (votes, failure) in votes.into_iter().zip(failures) {
        let mut votes = votes.into_iter();
        for row in &mut pair {
            row.push(
                votes
                    .next()
                    .ok_or_else(|| failure.as_ref().unwrap_or(&last_error).clone()),
            );
        }
    }
    Ok(pair)
}

fn request_args(call: &RpcCall<'_>, options: &OutcallOptions) -> Result<HttpRequestArgs, String> {
    let body = serde_json::to_vec(&RPCRequest {
        jsonrpc: "2.0",
        method: call.method,
        params: call.params,
        id: 1,
    })
    .map_err(|err| err.to_string())?;
    let transform = options
        .transform_context
        .as_ref()
        .map(|context| TransformContext {
            function: TransformFunc(candid::Func {
                principal: crate::helper::canister_id(),
                method: "transform_rpc_response".to_string(),
            }),
            context: context.clone(),
        });
    Ok(HttpRequestArgs {
        url: String::new(),
        max_response_bytes: Some(call.max_response_bytes),
        method: HttpMethod::POST,
        headers: vec![
            HttpHeader {
                name: "content-type".to_string(),
                value: "application/json".to_string(),
            },
            HttpHeader {
                name: "user-agent".to_string(),
                value: APP_AGENT.to_string(),
            },
        ],
        body: Some(body),
        transform,
        is_replicated: Some(options.replicated),
        pricing_version: Some(2),
    })
}

struct ProviderError {
    message: String,
    rpc: bool,
    method_unsupported: bool,
}
async fn provider_reply<H: HttpOutcall, R: DeserializeOwned, T>(
    outcall: &H,
    args: HttpRequestArgs,
    interpret: &impl Fn(R) -> Result<T, String>,
) -> Result<T, ProviderError> {
    let host = provider_host(&args.url);
    let response = outcall
        .request(&args)
        .await
        .map_err(|error| ProviderError {
            message: format!("provider {host} is unreachable: {error}"),
            rpc: false,
            method_unsupported: false,
        })?;
    if response.status < 200u64 || response.status >= 300u64 {
        return Err(ProviderError {
            message: format!(
                "provider {host} answered with status {}: {}",
                response.status,
                excerpt(&response.body)
            ),
            rpc: false,
            method_unsupported: false,
        });
    }
    // Serde structs can also deserialize from positional arrays. A single
    // JSON-RPC reply must be an object, not a batch or a struct-shaped array.
    if response
        .body
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        != Some(&b'{')
    {
        return Err(ProviderError {
            message: format!("provider {host} did not return a JSON-RPC response object"),
            rpc: false,
            method_unsupported: false,
        });
    }
    let answer = match serde_json::from_slice::<RPCResponse<R>>(&response.body) {
        Ok(answer) if answer.jsonrpc != "2.0" || answer.id != 1 => {
            Err("invalid JSON-RPC version or response ID".to_string())
        }
        Ok(RPCResponse {
            result: RpcField::Missing,
            error: RpcField::Present(error),
            ..
        }) => {
            let lower_msg = error.message.to_ascii_lowercase();
            let unsupported = matches!(error.code, -32601 | -32004)
                || (error.code == -32600
                    && (lower_msg.contains("unsupported")
                        || lower_msg.contains("not supported")
                        || lower_msg.contains("does not exist")
                        || lower_msg.contains("not found")));
            return Err(ProviderError {
                message: format!(
                    "provider {host}: JSON-RPC {}: {}",
                    error.code, error.message
                ),
                rpc: true,
                method_unsupported: unsupported,
            });
        }
        Ok(RPCResponse {
            result: RpcField::Present(result),
            error: RpcField::Missing,
            ..
        }) => interpret(result),
        Ok(_) => Err("JSON-RPC response must contain exactly one of result or error".into()),
        Err(error) => Err(format!(
            "undecodable body: {error}, body: {}",
            excerpt(&response.body)
        )),
    };
    answer.map_err(|error| ProviderError {
        message: format!("provider {host} answered with {error}"),
        rpc: false,
        method_unsupported: false,
    })
}

/// The host of a provider URL: the part that identifies the provider without
/// the path and query, which may carry an API key.
pub fn provider_host(url: &str) -> String {
    url.parse::<Uri>()
        .ok()
        .and_then(|uri| uri.host().map(str::to_string))
        .unwrap_or_else(|| "<invalid url>".to_string())
}

/// Browser RPCs are explicitly public, or anonymous origins with no path/query.
/// Never turn a credential-bearing URL into a fabricated, nonworking endpoint.
pub fn browser_providers(private: &[String], public: Option<&Vec<String>>) -> Vec<String> {
    if let Some(public) = public {
        return public.clone();
    }
    private
        .iter()
        .filter(|url| {
            url.parse::<Uri>().is_ok_and(|uri| {
                uri.query().is_none()
                    && matches!(uri.path(), "" | "/")
                    && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
            })
        })
        .cloned()
        .collect()
}

/// URLs differing only in credentials, paths, port or known provider subdomains
/// do not provide independent evidence. Other hosts remain controller-approved.
pub fn provider_identity(url: &str) -> Result<String, String> {
    let uri: Uri = url
        .parse()
        .map_err(|_| "invalid provider URL".to_string())?;
    if uri.scheme_str() != Some("https") || uri.authority().is_none_or(|a| a.as_str().contains('@'))
    {
        return Err("providers must use HTTPS without user information".to_string());
    }
    let host = uri
        .host()
        .ok_or_else(|| "provider host is missing".to_string())?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err("provider host is missing".into());
    }
    for family in [
        "alchemy.com",
        "alchemyapi.io",
        "ankr.com",
        "nodereal.io",
        "publicnode.com",
        "bnbchain.org",
        "infura.io",
        "quiknode.pro",
        "quicknode.com",
        "solana.com",
    ] {
        if host == family || host.ends_with(&format!(".{family}")) {
            return Ok(match family {
                "alchemyapi.io" => "alchemy.com",
                "quiknode.pro" => "quicknode.com",
                other => other,
            }
            .to_string());
        }
    }
    Ok(host)
}

pub fn public_error(message: &str, providers: &[String]) -> String {
    let mut message = message.to_string();
    for url in providers {
        message = message.replace(url, &format!("https://{}", provider_host(url)));
        if let Ok(uri) = url.parse::<Uri>() {
            for secret in uri
                .path()
                .split('/')
                .chain(uri.query().unwrap_or_default().split(['&', '=']))
            {
                if secret.len() >= 8 {
                    message = message.replace(secret, "<redacted>");
                }
            }
        }
    }
    let mut text: String = message.chars().take(240).collect();
    if message.chars().count() > 240 {
        text.push('…');
    }
    text
}

fn excerpt(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let mut out: String = text.chars().take(ERROR_BODY_EXCERPT).collect();
    if text.chars().nth(ERROR_BODY_EXCERPT).is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    /// An [`HttpOutcall`] that replays canned responses and records the
    /// requests it was asked to make, shared by the EVM and Solana client tests.
    #[derive(Clone, Default)]
    pub struct MockHttpOutcall {
        responses: Arc<Mutex<VecDeque<Result<HttpRequestResult, String>>>>,
        requests: Arc<Mutex<Vec<HttpRequestArgs>>>,
    }

    impl MockHttpOutcall {
        pub fn new(responses: Vec<Result<HttpRequestResult, String>>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(responses.into_iter().collect())),
                requests: Arc::new(Mutex::new(Vec::new())),
            }
        }

        pub fn requests(&self) -> Vec<HttpRequestArgs> {
            self.requests.lock().unwrap().clone()
        }

        pub fn urls(&self) -> Vec<String> {
            self.requests().into_iter().map(|args| args.url).collect()
        }

        pub fn max_response_bytes(&self) -> Vec<Option<u64>> {
            self.requests()
                .into_iter()
                .map(|args| args.max_response_bytes)
                .collect()
        }

        /// The JSON-RPC methods that were called, in order.
        pub fn methods(&self) -> Vec<String> {
            self.requests()
                .into_iter()
                .map(|args| {
                    let body: Value = serde_json::from_slice(&args.body.unwrap()).unwrap();
                    body["method"].as_str().unwrap().to_string()
                })
                .collect()
        }
    }

    impl HttpOutcall for MockHttpOutcall {
        async fn request(&self, args: &HttpRequestArgs) -> Result<HttpRequestResult, String> {
            self.requests.lock().unwrap().push(args.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("no mock response".to_string()))
        }
    }

    pub fn success_response(body: serde_json::Value) -> Result<HttpRequestResult, String> {
        Ok(HttpRequestResult {
            status: 200u64.into(),
            body: serde_json::to_vec(&body).unwrap(),
            headers: vec![],
        })
    }

    #[test]
    fn aliases_of_one_provider_cannot_supply_two_votes() {
        let mock = MockHttpOutcall::new(vec![]);
        let urls = vec![
            "https://rpc.example/key-one".into(),
            "https://RPC.example:443/key-two".into(),
        ];
        assert!(call::<u64>(&mock, &urls, Agreement::Two(lower)).is_err());
        assert!(mock.urls().is_empty());
    }

    #[test]
    fn browser_endpoints_preserve_anonymous_origins_but_never_guess_private_paths() {
        let urls = vec![
            "https://public.example".into(),
            "https://private.example/v3/secret-key".into(),
            "https://other.example?key=secret-key".into(),
        ];
        assert_eq!(
            browser_providers(&urls, None),
            vec!["https://public.example".to_string()]
        );
        let public = vec!["https://anonymous.example/eth".into()];
        assert_eq!(browser_providers(&urls, Some(&public)), public);
        assert!(
            !public_error(
                "failed https://private.example/v3/secret-key; secret-key",
                &urls
            )
            .contains("secret-key")
        );
    }

    /// A successful JSON-RPC response carrying `result`.
    pub fn result(result: serde_json::Value) -> Result<HttpRequestResult, String> {
        success_response(serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    }

    fn raw_response(body: &str) -> Result<HttpRequestResult, String> {
        Ok(HttpRequestResult {
            status: 200u64.into(),
            body: body.as_bytes().to_vec(),
            headers: vec![],
        })
    }

    fn providers(n: usize) -> Vec<String> {
        (0..n)
            .map(|i| format!("https://rpc{i}.example/v1/secret-key-{i}"))
            .collect()
    }

    fn call<T>(
        mock: &MockHttpOutcall,
        providers: &[String],
        agreement: Agreement<T>,
    ) -> Result<T, String>
    where
        T: DeserializeOwned + Clone,
    {
        futures::executor::block_on(json_rpc_call(
            mock,
            providers,
            RpcCall {
                method: "eth_blockNumber",
                params: &[],
                max_response_bytes: SMALL_RESPONSE,
            },
            as_is,
            agreement,
        ))
    }

    /// Every outcall must cap the response it reserves; an uncapped one silently
    /// holds cycles for 2 MB.
    #[test]
    fn every_request_reserves_a_bounded_response_from_a_single_replica() {
        let mock = MockHttpOutcall::new(vec![result("0x1".into())]);

        let value: String = call(&mock, &providers(1), Agreement::First).unwrap();

        assert_eq!(value, "0x1");
        assert_eq!(mock.max_response_bytes(), vec![Some(SMALL_RESPONSE)]);
        let request = mock.requests().remove(0);
        assert_eq!(request.is_replicated, Some(false));
        assert_eq!(request.pricing_version, Some(2));
        assert!(request.transform.is_none());
    }

    #[test]
    fn undecodable_answers_fail_over_to_the_next_provider() {
        // A proxy's HTML error page, a `null` where a value is required, a
        // value of the wrong shape and one `interpret` rejects are all
        // answers to a different question.
        let mock = MockHttpOutcall::new(vec![
            raw_response("<html>502 Bad Gateway</html>"),
            result(Value::Null),
            result(42.into()),
            result("not hex".into()),
            result("0x2a".into()),
        ]);

        let value = futures::executor::block_on(json_rpc_call(
            &mock,
            &providers(5),
            RpcCall {
                method: "eth_blockNumber",
                params: &[],
                max_response_bytes: SMALL_RESPONSE,
            },
            |hex: String| {
                u64::from_str_radix(hex.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
            },
            Agreement::First,
        ))
        .unwrap();

        assert_eq!(value, 42);
        assert_eq!(mock.urls().len(), 5);
    }

    #[test]
    fn a_null_result_is_an_answer_when_the_result_is_optional() {
        let mock = MockHttpOutcall::new(vec![result(Value::Null)]);

        let value: Option<String> = call(&mock, &providers(2), Agreement::First).unwrap();

        assert_eq!(value, None);
        assert_eq!(mock.urls().len(), 1);
    }

    #[test]
    fn malformed_envelopes_fail_over_instead_of_becoming_absence_votes() {
        for invalid in [
            serde_json::json!({}),
            serde_json::json!(["2.0", 1, null]),
            serde_json::json!({"jsonrpc":"2.0","id":1}),
            serde_json::json!({"jsonrpc":"2.0","id":2,"result":null}),
            serde_json::json!({"jsonrpc":"1.0","id":1,"result":null}),
            serde_json::json!({"id":1,"result":null}),
            serde_json::json!({"jsonrpc":"2.0","result":null}),
            serde_json::json!({"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-1,"message":"bad"}}),
            serde_json::json!({"jsonrpc":"2.0","id":1,"error":null}),
            serde_json::json!({"jsonrpc":"2.0","id":1,"error":{"message":"missing code"}}),
        ] {
            let mock =
                MockHttpOutcall::new(vec![success_response(invalid), result("receipt".into())]);
            assert_eq!(
                call::<Option<String>>(&mock, &providers(2), Agreement::First).unwrap(),
                Some("receipt".into())
            );
            assert_eq!(mock.urls().len(), 2);
        }
    }

    #[test]
    fn unsupported_method_cache_expires_and_never_replaces_a_provider_vote() {
        clear_method_cache();
        let urls = providers(2);
        let unsupported = || {
            success_response(
                serde_json::json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unsupported"}}),
            )
        };
        let mock = MockHttpOutcall::new(vec![
            unsupported(),
            result(7.into()),
            unsupported(),
            result(7.into()),
            result(8.into()),
            result(8.into()),
            result(9.into()),
            result(9.into()),
        ]);
        let read = || {
            futures::executor::block_on(json_rpc_call_with_fallback(
                &mock,
                &urls,
                RpcCall {
                    method: "header",
                    params: &[],
                    max_response_bytes: SMALL_RESPONSE,
                },
                Some(RpcCall {
                    method: "block",
                    params: &[],
                    max_response_bytes: BLOCK_RESPONSE,
                }),
                as_is::<u64>,
                Agreement::Two(same),
            ))
        };
        assert_eq!(read(), Ok(7));
        assert_eq!(read(), Ok(8));
        assert_eq!(
            mock.methods(),
            ["header", "block", "header", "block", "block", "block"]
        );
        assert!(method_unsupported(
            &urls[0],
            "header",
            now_ms() + METHOD_CACHE_TTL_MS - 1
        ));
        assert!(!method_unsupported(
            &urls[0],
            "header",
            now_ms() + METHOD_CACHE_TTL_MS
        ));
        clear_method_cache();
        assert_eq!(read(), Ok(9));
        assert_eq!(&mock.methods()[6..], &["header", "header"]);
    }

    #[test]
    fn json_rpc_errors_fail_over_to_another_provider() {
        let mock = MockHttpOutcall::new(vec![
            success_response(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {"code": -32000, "message": "execution reverted"}
            })),
            result("0x1".into()),
        ]);

        let value = call::<String>(&mock, &providers(2), Agreement::First).unwrap();
        assert_eq!(value, "0x1");
        assert_eq!(mock.urls().len(), 2);
    }

    #[test]
    fn two_providers_have_to_answer_before_an_agreed_value_is_used() {
        let mock = MockHttpOutcall::new(vec![
            Err("timeout".to_string()),
            result("0x10".into()),
            result("0x10".into()),
        ]);

        let value: String = call(&mock, &providers(3), Agreement::Two(same)).unwrap();

        assert_eq!(value, "0x10");
        assert_eq!(mock.urls().len(), 3);

        // one answer is not enough, however good it looks
        let mock = MockHttpOutcall::new(vec![result("0x10".into()), Err("timeout".to_string())]);
        let err = call::<String>(&mock, &providers(2), Agreement::Two(same)).unwrap_err();
        assert!(err.contains("only 1 of the 2"), "{err}");

        // and a single configured provider can never reach agreement
        let err = call::<String>(&mock, &providers(1), Agreement::Two(same)).unwrap_err();
        assert!(err.contains("1 provider(s) configured"), "{err}");
    }

    #[test]
    fn disagreeing_answers_are_reconciled_or_rejected() {
        let mock = MockHttpOutcall::new(vec![result(7.into()), result(9.into())]);
        assert_eq!(
            call::<u64>(&mock, &providers(2), Agreement::Two(lower)),
            Ok(7)
        );

        let mock = MockHttpOutcall::new(vec![result(7.into()), result(9.into())]);
        let err = call::<u64>(&mock, &providers(2), Agreement::Two(same)).unwrap_err();
        assert!(err.contains("disagree"), "{err}");
    }

    #[test]
    fn errors_name_the_provider_host_only_and_quote_a_short_excerpt() {
        let long_body = "x".repeat(ERROR_BODY_EXCERPT + 50);
        let mock = MockHttpOutcall::new(vec![
            Err("timeout".to_string()),
            Ok(HttpRequestResult {
                status: 429u64.into(),
                body: long_body.into_bytes(),
                headers: vec![],
            }),
        ]);

        let err = call::<String>(&mock, &providers(2), Agreement::First).unwrap_err();

        assert!(err.contains("rpc1.example"), "{err}");
        assert!(!err.contains("secret-key"), "{err}");
        assert!(err.contains("429"), "{err}");
        assert!(err.len() < ERROR_BODY_EXCERPT + 100, "{err}");
        assert!(err.ends_with('…'), "{err}");
    }

    #[test]
    fn two_of_n_queries_third_provider_when_first_two_disagree() {
        clear_method_cache();
        let mock = MockHttpOutcall::new(vec![
            result(10.into()),
            result(11.into()),
            result(11.into()),
        ]);
        let value: u64 = call(&mock, &providers(3), Agreement::Two(same)).unwrap();
        assert_eq!(value, 11);
        assert_eq!(mock.urls().len(), 3);

        let mock = MockHttpOutcall::new(vec![
            result(Value::Null),
            result("receipt".into()),
            result("receipt".into()),
        ]);
        let value: Option<String> = call(
            &mock,
            &providers(3),
            Agreement::TwoPrefer {
                prefer: |a: &Option<String>, b: &Option<String>| (a == b).then(|| a.clone()),
                fallback: |a, b| Ok(if a == b { a } else { None }),
            },
        )
        .unwrap();
        assert_eq!(value, Some("receipt".into()));
        assert_eq!(mock.urls().len(), 3);
    }

    #[test]
    fn provider_health_cooldown_rotates_failing_provider_to_back() {
        clear_method_cache();
        let urls = providers(3);
        record_provider_fail_inner(&urls[0], 10_000);
        let ordered = order_providers(urls.clone(), 12_000);
        assert_eq!(
            ordered,
            vec![urls[1].clone(), urls[2].clone(), urls[0].clone()]
        );
        // After cooldown expires, configured order resumes.
        let recovered = order_providers(urls.clone(), 20_000);
        assert_eq!(recovered, urls);
        clear_method_cache();
    }

    #[test]
    fn batch_quorum_recovers_each_method_from_an_independent_provider() {
        let results = |a, b| {
            success_response(json!([
                {"jsonrpc":"2.0","id":1,"result":a},
                {"jsonrpc":"2.0","id":2,"result":b}
            ]))
        };
        let mock = MockHttpOutcall::new(vec![
            success_response(json!([
                {"jsonrpc":"2.0","id":1,"result":11},
                {"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"temporarily unavailable"}}
            ])),
            results(12, 22),
            results(13, 23),
        ]);
        let calls = ["first", "second"].map(|method| RpcCall {
            method,
            params: &[],
            max_response_bytes: SMALL_RESPONSE,
        });
        let urls = [
            "https://a.example",
            "https://b.example",
            "https://c.example",
        ]
        .map(String::from);
        let rows = futures::executor::block_on(json_rpc_batch_two(&mock, &urls, &calls)).unwrap();
        assert_eq!(
            rows,
            [
                vec![Ok(json!(11)), Ok(json!(22))],
                vec![Ok(json!(12)), Ok(json!(23))]
            ]
        );
        assert_eq!(mock.urls().len(), 3);
    }

    #[test]
    fn json_rpc_batch_reorders_by_id_and_falls_back_when_unsupported() {
        clear_method_cache();
        let mock = MockHttpOutcall::new(vec![success_response(json!([
            {"jsonrpc": "2.0", "id": 2, "result": "0x2"},
            {"jsonrpc": "2.0", "id": 1, "result": "0x1"}
        ]))]);
        let calls = [
            RpcCall {
                method: "eth_chainId",
                params: &[],
                max_response_bytes: SMALL_RESPONSE,
            },
            RpcCall {
                method: "eth_blockNumber",
                params: &[],
                max_response_bytes: SMALL_RESPONSE,
            },
        ];
        let out = futures::executor::block_on(json_rpc_batch_one(
            &mock,
            "https://batch-ok.example",
            &calls,
        ))
        .unwrap();
        assert_eq!(out, vec![Ok(json!("0x1")), Ok(json!("0x2"))]);
        assert_eq!(mock.urls().len(), 1);

        // Provider returning -32600 error object triggers fallback and 24h cache.
        let mock = MockHttpOutcall::new(vec![
            success_response(
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"batch disabled"}}),
            ),
            result("0xa".into()),
            result("0xb".into()),
        ]);
        let out = futures::executor::block_on(json_rpc_batch_one(
            &mock,
            "https://no-batch.example",
            &calls,
        ))
        .unwrap();
        assert_eq!(out, vec![Ok(json!("0xa")), Ok(json!("0xb"))]);
        assert!(method_unsupported(
            "https://no-batch.example",
            BATCH_CACHE_METHOD,
            now_ms()
        ));
        clear_method_cache();
    }

    #[test]
    fn transform_rpc_response_strips_headers_and_clamps_moving_slots_and_blocks() {
        let mk = |body: Value, context: Vec<u8>| {
            transform_rpc_response(TransformArgs {
                response: HttpRequestResult {
                    status: 200u64.into(),
                    headers: vec![HttpHeader {
                        name: "date".into(),
                        value: "non-deterministic".into(),
                    }],
                    body: serde_json::to_vec(&body).unwrap(),
                },
                context,
            })
        };
        // Two replicas observing different slots >= 500 produce byte-identical bodies.
        let r1 = mk(
            json!({"jsonrpc":"2.0","id":1,"result":{"context":{"slot":501},"value":[{"slot":400,"confirmations":null,"confirmationStatus":"finalized","err":null}]}}),
            transform_mode::with_u64(transform_mode::SOL_STATUSES, 500),
        );
        let r2 = mk(
            json!({"jsonrpc":"2.0","id":1,"result":{"context":{"slot":509},"value":[{"slot":400,"confirmations":null,"confirmationStatus":"finalized","err":null}]}}),
            transform_mode::with_u64(transform_mode::SOL_STATUSES, 500),
        );
        assert!(r1.headers.is_empty());
        assert_eq!(r1.body, r2.body);

        // Full EVM block header transform strips massive `transactions` list.
        let hdr = mk(
            json!({"jsonrpc":"2.0","id":1,"result":{"number":"0x64","hash":"0xAABB","transactions":["0x1","0x2","0x3"]}}),
            vec![transform_mode::EVM_BLOCK_HEADER],
        );
        let parsed: Value = serde_json::from_slice(&hdr.body).unwrap();
        assert_eq!(parsed["result"]["number"], "0x64");
        assert_eq!(parsed["result"]["hash"], "0xaabb");
        assert!(parsed["result"].get("transactions").is_none());

        // EVM min-block & min-nonce clamp identically across moving tips.
        let b1 = mk(
            json!({"jsonrpc":"2.0","id":1,"result":"0x70"}),
            transform_mode::with_u64(transform_mode::EVM_MIN_BLOCK, 100),
        );
        let b2 = mk(
            json!({"jsonrpc":"2.0","id":1,"result":"0x99"}),
            transform_mode::with_u64(transform_mode::EVM_MIN_BLOCK, 100),
        );
        assert_eq!(b1.body, b2.body);

        // SOL_PARSED_TX sorts token balances, strips volatile float uiAmount,
        // and preserves missing `meta.err` so strict parsing still rejects it.
        let s1 = mk(
            json!({"jsonrpc":"2.0","id":1,"result":{
                "slot": 100,
                "meta": {
                    "err": null,
                    "preBalances": [10, 20],
                    "preTokenBalances": [
                        {"accountIndex": 2, "mint": "M", "owner": "O2", "uiTokenAmount": {"amount": "5", "uiAmount": 0.5}},
                        {"accountIndex": 1, "mint": "M", "owner": "O1", "uiTokenAmount": {"amount": "1", "uiAmount": 0.1}}
                    ],
                    "postTokenBalances": []
                },
                "transaction": {"signatures": ["sig"], "message": {"accountKeys": [], "instructions": []}}
            }}),
            vec![transform_mode::SOL_PARSED_TX],
        );
        let s2 = mk(
            json!({"jsonrpc":"2.0","id":1,"result":{
                "slot": 100,
                "meta": {
                    "err": null,
                    "preBalances": [10, 20],
                    "preTokenBalances": [
                        {"accountIndex": 1, "mint": "M", "owner": "O1", "uiTokenAmount": {"amount": "1", "uiAmount": 0.1000000001}},
                        {"accountIndex": 2, "mint": "M", "owner": "O2", "uiTokenAmount": {"amount": "5", "uiAmount": 0.50}}
                    ],
                    "postTokenBalances": []
                },
                "transaction": {"signatures": ["sig"], "message": {"accountKeys": [], "instructions": []}}
            }}),
            vec![transform_mode::SOL_PARSED_TX],
        );
        assert_eq!(s1.body, s2.body);
        let missing_err = mk(
            json!({"jsonrpc":"2.0","id":1,"result":{"slot":100,"meta":{"preTokenBalances":[],"postTokenBalances":[]},"transaction":{"signatures":["sig"],"message":{"accountKeys":[],"instructions":[]}}}}),
            vec![transform_mode::SOL_PARSED_TX],
        );
        let parsed_missing: Value = serde_json::from_slice(&missing_err.body).unwrap();
        assert!(parsed_missing["result"]["meta"].get("err").is_none());
    }
}
