import type { Principal } from '@icp-sdk/core/principal';
import type { ActorMethod } from '@icp-sdk/core/agent';
import type { IDL } from '@icp-sdk/core/candid';

/**
 * [Account](https://github.com/dfinity/ICRC-1/blob/main/standards/ICRC-3/README.md#value)
 * representation of ledgers supporting the ICRC-1 standard.
 */
export interface Account {
  'owner' : Principal,
  'subaccount' : [] | [Uint8Array | number[]],
}
/**
 * Additive read-only view returned by `bridge_config()`, preserving `StateInfo`
 * schema compatibility with v0.6.1.
 */
export interface BridgeConfigInfo {
  'evm_routers' : Array<[string, EvmRouterConfig]>,
  'sol_config' : SolConfig,
  'paid_bridge_requests_per_hour' : number,
  'chain_configs' : Array<[string, ChainConfig]>,
  'paid_bridge_requests_per_user_hour' : number,
  'chain_error_rounds' : Array<[string, bigint]>,
  'security_config' : SecurityConfig,
  'wallet_transfer_policy' : WalletTransferPolicy,
}
export interface BridgeLog {
  'id' : [] | [bigint],
  'to' : BridgeTarget,
  'fee' : bigint,
  /**
   * When the payout was first attempted, in ms, or 0. The ledger dedup key
   * of an ICP payout is built from it, so every attempt shares it.
   */
  'payout_started_at' : bigint,
  'to_tx' : [] | [BridgeTx],
  'from_meta' : [] | [TxMeta],
  'to_addr' : [] | [string],
  'to_meta' : [] | [TxMeta],
  'from' : BridgeTarget,
  'user' : Principal,
  'from_tx' : BridgeTx,
  'created_at' : bigint,
  'error' : [] | [string],
  /**
   * The error is the task's own and will not clear by itself: an
   * administrator has to retry or close the task. It blocks nothing else
   * meanwhile.
   */
  'stuck' : boolean,
  'icp_amount' : bigint,
  'runtime' : [] | [LogRuntime],
  'finalized_at' : bigint,
}
export type BridgeTarget = { 'Evm' : string } |
  { 'Icp' : null } |
  { 'Sol' : null };
export type BridgeTx = { 'Evm' : [boolean, Uint8Array | number[]] } |
  { 'Icp' : [boolean, bigint] } |
  { 'Sol' : [boolean, Uint8Array | number[]] };
export type CanisterArgs = { 'Upgrade' : UpgradeArgs } |
  { 'Init' : InitArgs };
/**
 * Per-EVM-chain tuning parameters. All fields are optional overrides over
 * chain-ID-inferred defaults.
 */
export interface ChainConfig {
  'finality_poll_ms' : [] | [bigint],
  'erc20_gas_limit' : [] | [bigint],
  'nonce_window' : [] | [number],
  'block_time_ms' : [] | [bigint],
}
export interface DepositPlan {
  'to' : BridgeTarget,
  'fee' : bigint,
  'to_addr' : [] | [string],
  'from' : BridgeTarget,
  'user' : Principal,
  'ledger' : Principal,
  'amount' : bigint,
}
export interface EvmFeeLimits {
  'max_priority_fee_per_gas' : bigint,
  'max_hourly_fee' : bigint,
  'max_fee_per_gas' : bigint,
  'max_transaction_fee' : bigint,
}
/**
 * Optional immutable `OneBridgeRouter` contract per EVM chain for batched
 * payouts (`batchTransfer`) and direct deposits (`deposit` + `claim_deposit`).
 */
export interface EvmRouterConfig {
  'batch_payout_max' : number,
  'router' : string,
}
export interface InitArgs {
  'resource_limits' : [] | [ResourceLimits],
  'min_threshold_to_bridge' : bigint,
  'token_symbol' : string,
  'governance_canister' : [] | [Principal],
  /**
   * Gas limit of the token's ERC-20 `transfer`; omitted, a limit that fits
   * a plain OpenZeppelin token is used.
   */
  'erc20_gas_limit' : [] | [bigint],
  'token_bridge_fee' : bigint,
  'key_name' : string,
  'token_decimals' : number,
  'token_ledger' : Principal,
  'token_logo' : string,
  'token_name' : string,
}
export interface LogRuntime {
  'next_poll_at' : bigint,
  'task_id' : bigint,
  'poll_attempts' : number,
  'payout_attempt' : [] | [bigint],
  'payout_resolution' : [] | [PayoutResolution],
  'ledger' : [] | [Principal],
  /**
   * EVM: the payout is in a block. Its nonce is spent, so it no longer
   * holds the chain's reservation while it waits to finalize.
   */
  'payout_mined' : [] | [boolean],
  'error_chain' : [] | [BridgeTarget],
}
export interface OperationInfo {
  'id' : bigint,
  'owner' : Principal,
  'request' : [] | [RequestInfo],
  'kind' : string,
  'signed_tx' : [] | [BridgeTx],
  'deposit' : [] | [DepositPlan],
  'created_at' : bigint,
  'error' : [] | [string],
  'related_task' : [] | [BridgeLog],
  'phase' : Phase,
  'revision' : bigint,
  'reconciliation' : [] | [Reconciliation],
}
export type PayoutResolution = { 'Failed' : null } |
  { 'Completed' : null } |
  { 'Expired' : null } |
  { 'Incomplete' : null };
export type Phase = { 'Prepared' : null } |
  { 'Rejected' : string } |
  { 'NeedsReview' : string } |
  { 'Submitted' : null } |
  { 'Planning' : null } |
  { 'Signed' : null } |
  { 'Completed' : BridgeTx };
export interface Reconciliation {
  'controller' : Principal,
  'resolution' : Resolution,
  'evidence' : string,
}
export type RequestInfo = { 'LegacyPayout' : BridgeLog } |
  { 'Transfer' : [Principal, TransferArg] } |
  {
    'Signature' : {
      'validity' : [] | [SolValidity],
      'scheme' : string,
      'deadline' : TxDeadline,
      'sender' : Principal,
      'message_hash' : Uint8Array | number[],
    }
  } |
  { 'TransferFrom' : [Principal, TransferFromArgs] };
export type Resolution = { 'NotExecuted' : null } |
  { 'Completed' : BridgeTx };
export interface ResourceLimits {
  'max_pending' : number,
  'requests_per_user_hour' : number,
  'max_pending_per_user' : number,
  'min_cycles_reserve' : bigint,
  'requests_per_hour' : number,
  'max_active_requests' : number,
}
export type Result = { 'Ok' : null } |
  { 'Err' : string };
export type Result_1 = { 'Ok' : string } |
  { 'Err' : string };
export type Result_2 = { 'Ok' : BridgeLog } |
  { 'Err' : string };
export type Result_3 = { 'Ok' : BridgeTx } |
  { 'Err' : string };
export type Result_4 = { 'Ok' : [string, string] } |
  { 'Err' : string };
export type Result_5 = { 'Ok' : bigint } |
  { 'Err' : string };
export type Result_6 = { 'Ok' : Uint8Array | number[] } |
  { 'Err' : string };
export type Result_7 = { 'Ok' : Array<BridgeLog> } |
  { 'Err' : string };
export type Result_8 = { 'Ok' : StateInfo } |
  { 'Err' : string };
export type Result_9 = { 'Ok' : Array<OperationInfo> } |
  { 'Err' : string };
/**
 * Hybrid replicated HTTPS outcall policy: routine polling stays single-replica
 * for low cost, while final deposit confirmations (at or above threshold) and
 * dead-payout proofs run with full subnet consensus (`is_replicated = true`).
 */
export interface SecurityConfig {
  'replicate_dead_payout_check' : boolean,
  'replicated_deposit_threshold' : [] | [bigint],
}
/**
 * Solana compute-budget priority fee & multi-instruction batch payout config.
 */
export interface SolConfig {
  'priority_fee_micro_lamports' : bigint,
  'batch_payout_max' : number,
  'compute_unit_limit' : number,
}
export interface SolValidity {
  'blockhash' : string,
  /**
   * Diagnostic only. Expiry is established for the actual blockhash.
   */
  'last_valid_block_height' : bigint,
  'context_slot' : bigint,
}
export interface StateInfo {
  'total_withdrawn_fees' : bigint,
  'error_rounds' : bigint,
  'evm_address' : string,
  'evm_latest_gas' : Array<[string, [bigint, bigint, bigint]]>,
  'svm_address' : string,
  'finalize_bridging_round' : [bigint, boolean],
  'total_collected_fees' : bigint,
  'min_threshold_to_bridge' : bigint,
  'token_symbol' : string,
  'governance_canister' : [] | [Principal],
  'icp_address' : Principal,
  'total_bridge_count' : bigint,
  'evm_token_contracts' : Array<[string, [string, number, bigint]]>,
  'erc20_gas_limit' : bigint,
  'svm_providers' : Array<string>,
  'svm_token_address' : [string, number, string],
  'token_bridge_fee' : bigint,
  'key_name' : string,
  'total_bridged_tokens' : bigint,
  'evm_providers' : Array<[string, [bigint, Array<string>]]>,
  'token_decimals' : number,
  'token_ledger' : Principal,
  'token_logo' : string,
  'token_name' : string,
  'runtime' : [] | [StateRuntimeInfo],
  'icp_collected_fees' : bigint,
  'sub_bridges' : Array<Principal>,
}
export interface StateRuntimeInfo {
  'resource_limits' : ResourceLimits,
  'pending_count' : bigint,
  'ledger_verified' : boolean,
  'keys_ready' : [boolean, boolean],
  'migration_remaining' : bigint,
  'evm_provider_hosts' : Array<[string, Array<string>]>,
  'svm_provider_hosts' : Array<string>,
  'available_icp_fees' : bigint,
  'evm_fee_limits' : Array<[string, EvmFeeLimits]>,
  'unresolved_operations' : bigint,
  'svm_mint_verified' : boolean,
}
/**
 * The arguments for the [ICRC-1 `transfer`](https://github.com/dfinity/ICRC-1/blob/main/standards/ICRC-1/README.md#icrc1_transfer-) endpoint.
 */
export interface TransferArg {
  'to' : Account,
  'fee' : [] | [bigint],
  'memo' : [] | [Uint8Array | number[]],
  'from_subaccount' : [] | [Uint8Array | number[]],
  'created_at_time' : [] | [bigint],
  'amount' : bigint,
}
/**
 * The arguments for the
 * [ICRC-2 `transfer_from`](https://github.com/dfinity/ICRC-1/blob/main/standards/ICRC-2/README.md#icrc2_transfer_from)
 * endpoint.
 */
export interface TransferFromArgs {
  'to' : Account,
  'fee' : [] | [bigint],
  'spender_subaccount' : [] | [Uint8Array | number[]],
  'from' : Account,
  'memo' : [] | [Uint8Array | number[]],
  'created_at_time' : [] | [bigint],
  'amount' : bigint,
}
/**
 * The point past which a transaction can never be included any more.
 */
export type TxDeadline = {
    /**
     * EVM: the nonce it spends. Once the sender's nonce has moved past it
     * without it being mined, another transaction took its place.
     */
    'Nonce' : bigint
  } |
  {
    /**
     * Solana: the last block height its blockhash is valid at.
     */
    'BlockHeight' : bigint
  };
/**
 * What a round needs to know about a transaction besides its hash: how to
 * tell that it is dead, and how to broadcast it again while it is not.
 */
export interface TxMeta {
  /**
   * The signed transaction, kept while it is unconfirmed.
   */
  'raw' : [] | [Uint8Array | number[]],
  'svm_validity' : [] | [SolValidity],
  'deadline' : TxDeadline,
}
export interface UpgradeArgs {
  'resource_limits' : [] | [ResourceLimits],
  'min_threshold_to_bridge' : [] | [bigint],
  'token_symbol' : [] | [string],
  'governance_canister' : [] | [Principal],
  'erc20_gas_limit' : [] | [bigint],
  'token_bridge_fee' : [] | [bigint],
  'token_ledger' : [] | [Principal],
  'token_logo' : [] | [string],
  'token_name' : [] | [string],
  'clear_governance_canister' : [] | [boolean],
}
/**
 * Separate quota & optional fee policy for ad-hoc user wallet transfer helpers
 * (`erc20_transfer*`, `evm_transfer_tx`, `spl_transfer_tx`, `sol_transfer_tx`).
 */
export interface WalletTransferPolicy {
  'requests_per_user_hour' : number,
  'cycles_fee' : bigint,
  'requests_per_hour' : number,
  'token_fee' : bigint,
  'cooldown_secs' : bigint,
}
export interface _SERVICE {
  'admin_add_bridges' : ActorMethod<[Array<Principal>], Result>,
  'admin_add_evm_contract' : ActorMethod<[string, bigint, string], Result>,
  'admin_add_svm_contract' : ActorMethod<[string], Result>,
  /**
   * Signs and broadcasts an ERC-20 `approve(router, amount)` transaction from
   * the bridge EOA for the chain's configured `OneBridgeRouter` (required once
   * before batched `batchTransfer` payouts can execute).
   */
  'admin_approve_evm_router' : ActorMethod<[string, bigint], Result_1>,
  /**
   * Removes a stuck bridging task from the pending queue and archives it with its
   * error preserved, unblocking the chains it references.
   * 
   * The task is recorded as not bridged: the amount and the fee are left out of
   * the totals, and settling with the user is up to the administrator — prefer
   * `admin_retry_bridging_task` with a refund target. A task whose payout is
   * broadcast but not confirmed is refused unless `force` is set.
   */
  'admin_close_bridging_task' : ActorMethod<
    [BridgeTx, [] | [boolean]],
    Result_2
  >,
  /**
   * Withdraws collected fees under the existing ICP-origin income ceiling.
   * Ledger transfer fees are paid directly by the bridge account.
   */
  'admin_collect_fees' : ActorMethod<[Principal, bigint], Result_3>,
  /**
   * Fetches whichever of the subnet master keys the canister is still
   * missing, and returns the bridge's EVM and Solana addresses. Bridging that
   * needs a missing key is refused until it is there.
   */
  'admin_init_public_keys' : ActorMethod<[], Result_4>,
  'admin_operations' : ActorMethod<
    [Principal, number, [] | [bigint]],
    Array<OperationInfo>
  >,
  'admin_recheck_task' : ActorMethod<[BridgeTx], Result>,
  'admin_remove_bridges' : ActorMethod<[Array<Principal>], Result>,
  'admin_resolve_legacy_payout' : ActorMethod<
    [BridgeTx, bigint, Resolution, string],
    Result
  >,
  /**
   * Explicit governance attestation after external accounting. This is not an
   * automatic proof that an unknown payment failed. The current revision and the
   * evidence must identify the exact intent; ordinary retry never performs this.
   */
  'admin_resolve_operation' : ActorMethod<
    [bigint, bigint, Resolution, string],
    Result
  >,
  /**
   * Resets the error circuit breaker and re-arms the finalization timer chain.
   * 
   * Once `error_rounds` reaches its limit, new tasks are refused and the rounds
   * slow to an hourly cooldown that lifts the pause by itself after a clean
   * round. Use this to lift it right away once the cause has been dealt with.
   */
  'admin_restart_bridging' : ActorMethod<[], Result_5>,
  /**
   * Drops the outgoing transaction and the error of a stuck bridging task so
   * the next finalization round pays it out afresh, optionally somewhere else.
   * 
   * `to` and `to_addr` replace the task's target: a corrected address, the
   * user's own address on the same chain (`to_addr = null`), or the chain the
   * deposit came from — a refund. They are vetted like a `bridge()` call's.
   * 
   * Only use this after verifying on chain that the recorded outgoing
   * transaction moved no funds (an EVM transaction that reverted, or a Solana
   * transaction whose blockhash expired without landing). Retrying a payout that
   * did go through pays the recipient twice.
   */
  'admin_retry_bridging_task' : ActorMethod<
    [BridgeTx, [] | [BridgeTarget], [] | [string]],
    Result_2
  >,
  'admin_set_chain_config' : ActorMethod<[string, ChainConfig], Result>,
  'admin_set_evm_fee_limits' : ActorMethod<[string, EvmFeeLimits], Result>,
  /**
   * Sets the RPC providers of an EVM chain and when a transaction on it counts
   * as final: after `max_confirmations` blocks, or, when it is `0`, once the
   * chain's own `finalized` block tag has passed it. The tag is the safer
   * choice on every chain that supports it.
   */
  'admin_set_evm_providers' : ActorMethod<
    [string, bigint, Array<string>],
    Result
  >,
  'admin_set_evm_router' : ActorMethod<
    [string, [] | [EvmRouterConfig]],
    Result
  >,
  /**
   * These URLs are intentionally published for browser balance reads. Use only
   * anonymous official endpoints; private core RPC URLs remain separate.
   */
  'admin_set_public_providers' : ActorMethod<[string, Array<string>], Result>,
  'admin_set_resource_limits' : ActorMethod<[ResourceLimits], Result>,
  'admin_set_security_config' : ActorMethod<[SecurityConfig], Result>,
  'admin_set_sol_config' : ActorMethod<[SolConfig], Result>,
  'admin_set_svm_providers' : ActorMethod<[Array<string>], Result>,
  'admin_set_wallet_transfer_policy' : ActorMethod<
    [WalletTransferPolicy],
    Result
  >,
  'bridge' : ActorMethod<[string, string, bigint, [] | [string]], Result_3>,
  'bridge_config' : ActorMethod<[], BridgeConfigInfo>,
  'bridge_with_id' : ActorMethod<
    [string, string, bigint, [] | [string], Uint8Array | number[]],
    Result_3
  >,
  'cancel_operation' : ActorMethod<[bigint], Result>,
  /**
   * Claims a finalized direct deposit sent straight to the bridge address
   * (`OneBridgeRouter.deposit` on EVM, or SPL transfer + `1bridge:` Memo on
   * Solana) with zero deposit-side threshold signatures.
   */
  'claim_deposit' : ActorMethod<
    [string, string, [] | [string], [] | [string]],
    Result_3
  >,
  'erc20_transfer' : ActorMethod<[string, string, bigint], Result_1>,
  'erc20_transfer_tx' : ActorMethod<[string, string, bigint], Result_1>,
  'evm_address' : ActorMethod<[[] | [Principal]], Result_1>,
  /**
   * Authorized `sub_bridges` supply their own threshold-signing cycles, so this
   * endpoint is isolated from the public subsidized rate limit.
   */
  'evm_sign' : ActorMethod<[Uint8Array | number[]], Result_6>,
  'evm_transfer_tx' : ActorMethod<[string, string, bigint], Result_1>,
  'finalized_logs' : ActorMethod<[number, [] | [bigint]], Result_7>,
  'info' : ActorMethod<[], Result_8>,
  'my_bridge_log' : ActorMethod<[BridgeTx], Result_2>,
  'my_finalized_logs' : ActorMethod<[number, [] | [bigint]], Result_7>,
  'my_operations' : ActorMethod<[number, [] | [bigint]], Result_9>,
  'my_pending_logs' : ActorMethod<[], Result_7>,
  'my_pending_logs_page' : ActorMethod<[number, [] | [bigint]], Result_7>,
  /**
   * The oldest pending tasks, at most `PENDING_LOGS_LIMIT` of them.
   */
  'pending_logs' : ActorMethod<[], Result_7>,
  'pending_logs_page' : ActorMethod<[number, [] | [bigint]], Result_7>,
  'recheck_task' : ActorMethod<[BridgeTx], Result>,
  /**
   * Deprecated: the same as `resume_operation`, kept for older clients.
   */
  'resume_deposit' : ActorMethod<[bigint], Result_3>,
  'resume_operation' : ActorMethod<[bigint], Result_3>,
  'sol_transfer_tx' : ActorMethod<[string, bigint], Result_1>,
  'spl_transfer_tx' : ActorMethod<[string, bigint], Result_1>,
  'svm_address' : ActorMethod<[[] | [Principal]], Result_1>,
  'validate_admin_add_bridges' : ActorMethod<[Array<Principal>], Result_1>,
  'validate_admin_add_evm_contract' : ActorMethod<
    [string, bigint, string],
    Result_1
  >,
  'validate_admin_add_svm_contract' : ActorMethod<[string], Result_1>,
  'validate_admin_approve_evm_router' : ActorMethod<[string, bigint], Result_1>,
  'validate_admin_close_bridging_task' : ActorMethod<
    [BridgeTx, [] | [boolean]],
    Result_1
  >,
  'validate_admin_collect_fees' : ActorMethod<[Principal, bigint], Result_1>,
  'validate_admin_init_public_keys' : ActorMethod<[], Result_1>,
  'validate_admin_recheck_task' : ActorMethod<[BridgeTx], Result_1>,
  'validate_admin_remove_bridges' : ActorMethod<[Array<Principal>], Result_1>,
  'validate_admin_resolve_legacy_payout' : ActorMethod<
    [BridgeTx, bigint, Resolution, string],
    Result_1
  >,
  'validate_admin_resolve_operation' : ActorMethod<
    [bigint, bigint, Resolution, string],
    Result_1
  >,
  'validate_admin_restart_bridging' : ActorMethod<[], Result_1>,
  'validate_admin_retry_bridging_task' : ActorMethod<
    [BridgeTx, [] | [BridgeTarget], [] | [string]],
    Result_1
  >,
  'validate_admin_set_chain_config' : ActorMethod<
    [string, ChainConfig],
    Result_1
  >,
  'validate_admin_set_evm_fee_limits' : ActorMethod<
    [string, EvmFeeLimits],
    Result_1
  >,
  'validate_admin_set_evm_providers' : ActorMethod<
    [string, bigint, Array<string>],
    Result_1
  >,
  'validate_admin_set_evm_router' : ActorMethod<
    [string, [] | [EvmRouterConfig]],
    Result_1
  >,
  'validate_admin_set_public_providers' : ActorMethod<
    [string, Array<string>],
    Result_1
  >,
  'validate_admin_set_resource_limits' : ActorMethod<
    [ResourceLimits],
    Result_1
  >,
  'validate_admin_set_security_config' : ActorMethod<
    [SecurityConfig],
    Result_1
  >,
  'validate_admin_set_sol_config' : ActorMethod<[SolConfig], Result_1>,
  'validate_admin_set_svm_providers' : ActorMethod<[Array<string>], Result_1>,
  'validate_admin_set_wallet_transfer_policy' : ActorMethod<
    [WalletTransferPolicy],
    Result_1
  >,
}
export declare const idlFactory: IDL.InterfaceFactory;
export declare const init: (args: { IDL: typeof IDL }) => IDL.Type[];
