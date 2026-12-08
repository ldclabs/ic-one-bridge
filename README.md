# 🌉 `One Bridge Canister`

A fully on-chain token bridge running as an Internet Computer canister. It moves a token between the
IC, Solana, and EVM networks (BNB Chain, Ethereum, Base, ...) without any off-chain relayer: the
canister reads the remote chains through HTTPS outcalls and signs remote transactions itself with
threshold ECDSA (secp256k1) and threshold Schnorr (Ed25519).

Each token gets its own canister instance, holding the whole non-IC supply and locking or releasing
against it. ICPanda's PANDA is the reference deployment; see [token_listing.md](./token_listing.md)
to have a token listed.

- Web app: https://1bridge.app/ (`ejwdq-iyaaa-aaaap-an47q-cai`)
- PANDA bridge canister: `dpjyw-raaaa-aaaar-qbxlq-cai`, controlled by the ICPanda SNS DAO
- Bridge info as JSON (or CBOR with `Accept: application/cbor`), served over HTTP without response
  certification: https://dpjyw-raaaa-aaaar-qbxlq-cai.icp0.io/

## How it works

**Every user has a deposit address on every chain.** The canister derives one address per caller
principal — an EVM address from its threshold ECDSA key and a Solana address from its threshold
Ed25519 key — and it can sign for them. Read them with `evm_address` / `svm_address`.

**Bridging in.** `bridge(from_chain, to_chain, amount, opt to)` takes the amount in the IC ledger's
decimals and converts it to the destination chain's decimals.

| `from_chain` | what the canister does |
| --- | --- |
| `"ICP"` | `icrc2_transfer_from` on the token ledger, so the caller must `icrc2_approve` the canister first |
| `"BNB"`, other EVM chains | signs an ERC-20 transfer from the caller's derived EVM address into the bridge's own address, so the caller must fund that address first (with the token, and with enough native gas) |
| `"SOL"` | the same, as an SPL transfer from the caller's derived Solana address |

**Bridging out.** The task goes on a pending queue and a finalization round (up to 24 tasks and 4
due recoveries per round, scheduled with fair per-chain round-robin) waits for the incoming
transaction to reach finality, then pays out `amount - token_bridge_fee` on the destination chain:
to `to` when given, otherwise to the caller's own principal or derived address. Payouts are
deduplicated so a retry cannot pay twice. Polling is paced per chain — e.g. ~60s for Ethereum
`finalized`, ~10s initial wait on Solana, and remaining-blocks estimate for confirmation-depth
chains — with mined EVM receipts cached until confirmation. EVM payouts pipeline local nonces up
to a configurable `nonce_window` (default 4, using the first available nonce from the on-chain count), and Solana
payouts pack up to `batch_payout_max` (default 8) instructions into one threshold-signed
transaction (falling back to single payouts on error/expiry). When an immutable
`OneBridgeRouter` contract is configured via `admin_set_evm_router` and approved once via
`admin_approve_evm_router`, EVM payouts with distinct recipients also batch through
`batchTransfer` while emitting standard ERC-20 `Transfer(bridge, to, amount)` logs.

**Direct deposits (`claim_deposit`).** Users can also send tokens directly from their own wallet
without a canister deposit signature, binding the destination on chain so claims are front-run
proof: on Solana via an SPL transfer to the bridge ATA with `Memo("1bridge:<to_chain>:<recipient>")`
(or `Memo("1bridge:<icp_principal>")`), and on EVM via `OneBridgeRouter.deposit(...)`. Anyone can
then submit `claim_deposit` once finalized; the canister verifies the finalized transfer with
independent providers and records the source transaction tombstone before enqueueing payout.

**What a round trusts.** Routine polling uses single-replica HTTPS outcalls (with JSON-RPC batching,
automatic single-call fallback, pay-as-you-go pricing v2 estimates with automatic v1 retry, and
lightweight provider health cooldowns) to minimize cycle cost. By default (`SecurityConfig`), final
deposit confirmations (`replicated_deposit_threshold = opt 0`) and dead-payout `replaced`/`expired`
verdicts (`replicate_dead_payout_check = true`) re-verify using full subnet consensus
(`is_replicated = true`) with deterministic response transforms that strip headers, canonicalize
receipts/headers, and clamp moving heights/slots. Controllers configure independent official
providers, and financial evidence needs a 2-of-N agreeing pair (continuing to the 3rd+ provider if
the first two disagree or lag).
A Solana blockhash candidate is independently validated by a second provider (cached for 15s), and
expiry checks that `context.slot` is monotonic and finalized, never trusting an advertised
last-valid height. EVM receipts carry their block hash, are checked against the canonical chain,
and must prove the exact non-removed 3-topic ERC-20 `Transfer` log.
Canonical and finalized block reads prefer `eth_getHeaderByNumber`, keeping response size
independent of the transaction list. A provider that explicitly reports this method unsupported
can fall back to `eth_getBlockByNumber` with a 2,000,000-byte response budget. Use independent
providers supporting the compact header method for chains whose full blocks can exceed that limit;
an oversized or disagreeing response never bypasses confirmation checks.
Unsupported compact-header and JSON-RPC batch methods are cached per provider for 24 hours (and
cleared when RPC configuration changes), so compatibility reads do not repeatedly pay for a known
unsupported call.
JSON-RPC replies must identify the request and contain exactly one result or error; an explicit null
receipt remains valid, while a missing result is a provider failure.

**Recovering payments.** Every ledger transfer and bridge signature has a durable operation record
before the external call. An unknown ledger result retains its original request and reservation;
retries use the same timestamp and memo. Use `bridge_with_id` with a stable request ID for retries
across lost replies, `my_operations` to inspect the operation, and `resume_operation` to recover it.
The original `bridge` API can also resume a matching unresolved deposit. Never reset a payout merely
because an RPC cannot currently find it: ordinary retry refuses unresolved attempts, while explicit
governance reconciliation records the evidence and exact operation revision. A threshold signature
the signer refuses outright (a full signing queue, or too few cycles) produced nothing, so its payout
is signed afresh after the task's backoff; an unknown signature outcome still needs reconciliation.
An externally confirmed deposit without a pending task is queued automatically after governance
reconciliation, including EVM and Solana deposits. Upgrade backfills that recovery index in bounded batches.
Legacy duplicate sources remain under a durable reconciliation hold: neither user/admin rechecks
nor an ordinary retry can clear it. Resolve every associated legacy-conflict operation through
governance before resuming a source not yet archived. A source already in the archive must be
externally reconciled and its duplicate task closed, without another payout. Upgrade backfills these
indexes in bounded batches and waits for financial-history migration before admitting or paying
new bridge tasks; existing memory IDs and public Candid types are preserved.

**Guards.** `bridge` rejects amounts below `min_threshold_to_bridge` or with more precision than
the source chain carries, refuses the bridge's own addresses, the token contracts and the anonymous
principal as destinations, refuses a second unconfirmed EVM deposit from the same user on the same
chain, and refuses new tasks on a chain whose providers are failing. Before signing for a user's
derived address it checks that the address can pay for the transaction. A task that fails on its
own account — a payout refused on chain, a deposit that delivered less than it claimed — is marked
stuck for an administrator and blocks nothing else. After too many consecutive rounds with
provider errors, new tasks are paused and the rounds slow to an hourly cooldown; a clean round or
`admin_restart_bridging` lifts the pause.

Track a task with `my_bridge_log(from_tx)`, `my_pending_logs()` and `my_finalized_logs(take, prev)`.
Pending results are bounded; use `my_pending_logs_page(take, after_task_id)` or
`pending_logs_page(take, after_task_id)` for later pages. New optional `runtime` fields carry task IDs,
readiness, resource limits and fee-withdrawal availability without requiring older bridge instances to
return those fields.
Missing keys and metadata are initialized independently. Temporary initialization failures retry
after 5 seconds with backoff capped at 5 minutes; explicit ledger/mint metadata mismatches require
configuration correction. Within a finalization round, Solana status batches only delay the tasks
that need them, and ICP payouts leave the ledger fee unset instead of reading it.

Public requests are gated by sliding-window hourly quotas split across three isolated lanes, and
charged **only after** argument, authorization, and tombstone validation succeed:
- **Paid ICP-origin bridges** (`from = "ICP"`): `10×` `ResourceLimits` (120/user/h, 1,200/h default)
  and require only `min_cycles_reserve`.
- **Subsidized external calls** (`bridge` from EVM/SOL, `claim_deposit`, `resume_operation`,
  `recheck_task` with 60s per-task user cooldown): 12/user/h and 120/h globally by default, with a
  2T-cycle reserve plus 100B cycles of headroom per active request.
- **Wallet transfer helpers** (`erc20_transfer*`, `evm_transfer_tx`, `spl_transfer_tx`,
  `sol_transfer_tx`): separate `WalletTransferPolicy` (4/user/h, 30/h globally by default, plus
  optional cooldown, cycles fee, and token fee). After an unknown ledger response, the caller's
  next helper call retries the original fee payment with the same memo and timestamp, including
  across an upgrade.
Authorized `sub_bridges` calling `evm_sign` supply their own cycles (checked via
`msg_cycles_available` before acceptance) and do not consume public quota.

Governance can tune quotas through `admin_set_resource_limits` and
`admin_set_wallet_transfer_policy`, per-chain EVM fee caps through `admin_set_evm_fee_limits`,
per-chain gas/polling/nonce-window through `admin_set_chain_config`, Solana priority fees and batch
size through `admin_set_sol_config`, router batching through `admin_set_evm_router` /
`admin_approve_evm_router`, and hybrid replicated verification through `admin_set_security_config`.
Transient error circuit breaking is tracked per chain (`chain_error_rounds` in `bridge_config()`),
so an outage on one chain does not halt healthy chains.


## Repository layout

| Path | What |
| --- | --- |
| [src/one_bridge_canister](./src/one_bridge_canister) | the bridge canister (Rust) |
| [src/one_bridge_app](./src/one_bridge_app) | the web app (SvelteKit), deployed as an asset canister |
| [evm_contracts](./evm_contracts) | flattened ERC-20 source and immutable `OneBridgeRouter.sol` (batch payouts & direct deposits) |
| [proposals](./proposals) | `quill` scripts for the SNS proposals that operate the canister |
| [sns_functions.md](./sns_functions.md) | SNS generic function ids for the admin methods |

## Development

```bash
make lint   # cargo fmt + clippy
make test   # cargo test --workspace
make integration-test  # local PocketIC ledger/RPC, callback traps, watchdog and upgrades

make build-wasm  # cargo build --release --target wasm32-unknown-unknown
make build-did   # regenerate the .did from the wasm, then dfx generate
```

The integration suite verifies the v0.6.1 release Wasm against the SHA-256 in proposal 505
and upgrades it with payments in flight. Set `BRIDGE_V061_WASM` to use a local copy.

Releases are built by [.github/workflows/release.yml](./.github/workflows/release.yml) on a `v*`
tag, in a digest-pinned Rust build container, with a pinned Rust toolchain, `ic-wasm` and `wasm-opt`,
and gzip timestamps disabled for reproducible artifacts. Each release
publishes `one_bridge_canister.wasm.gz` next to a file naming its SHA-256, which is what upgrade
proposals reference.

## Quick Start

### Local Deployment

```bash
dfx canister create --specified-id dpjyw-raaaa-aaaar-qbxlq-cai one_bridge_canister
# deploy with default settings (key_name = "dfx_test_key")
dfx deploy one_bridge_canister
```

### Mainnet Deployment

#### 1. Deploy the canister to subnet `pzp6e`:
```bash
dfx deploy one_bridge_canister --argument "(opt variant {Init =
  record {
    key_name = \"key_1\";
    token_name = \"ICPanda\";
    token_symbol = \"PANDA\";
    token_decimals = 8;
    token_logo = \"https://532er-faaaa-aaaaj-qncpa-cai.icp0.io/f/374?inline&filename=1734188626561.webp\";
    token_ledger = principal \"druyg-tyaaa-aaaaq-aactq-cai\";
    token_bridge_fee = 10_000_000_000;
    min_threshold_to_bridge = 1_000_000_000_000;
    governance_canister = opt principal \"dwv6s-6aaaa-aaaaq-aacta-cai\";
  }
})" --ic --subnet pzp6e-ekpqk-3c5x7-2h6so-njoeq-mt45d-h3h6c-q3mxf-vpeq5-fk5o7-yae
```

`token_bridge_fee` and `min_threshold_to_bridge` are in the ledger's decimals — the values above are
100 PANDA and 10,000 PANDA. Neither has a setter: changing them later means an upgrade that passes
new `UpgradeArgs`, and an omitted field keeps its stored value.

`erc20_gas_limit` is the gas limit of the token's ERC-20 `transfer` on every EVM chain. It is
optional and defaults to 84,000, which fits a plain OpenZeppelin token; a token with more logic in
its transfer needs a higher one, set the same way, at init or through `UpgradeArgs`.

#### 2. Check info:
```bash
dfx canister call one_bridge_canister info '()' --ic
dfx canister call one_bridge_canister evm_address '(null)' --ic
dfx canister call one_bridge_canister svm_address '(null)' --ic
```

#### 3. Set EVM providers (e.g. BNB Chain Mainnet):
```bash
# chain_name = "BNB", max_confirmations = 3 (must be >= 2)
dfx canister call one_bridge_canister admin_set_evm_providers '("BNB", 3, vec { "https://bsc-dataseed.bnbchain.org"; "https://bsc.nodereal.io"; "https://bsc-dataseed.nariox.org" })' --ic
```

The reads a payout depends on need two agreeing providers, so at least two are required and
three keep the bridge working while one is down; only `https` URLs are accepted. `max_confirmations`
is how many blocks a transaction has to be behind the tip, or `0` to rely on the chain's own
`finalized` block tag, which is the safer choice on every chain that supports it.

#### 4. Add the EVM contract (e.g. BNB Chain PANDA token):
```bash
# chain_name = "BNB" (uppercase, at most 8 chars), chain_id = 56
# contract_address must be EIP-55 checksummed
dfx canister call one_bridge_canister admin_add_evm_contract '("BNB", 56, "0xe74583edAFF618D88463554b84Bc675196b36990")' --ic
```

The canister verifies the chain id against the providers and reads the contract's `decimals()`
itself. **Other EVM chains (Ethereum, Base, Avalanche...) are added the same way.**

#### 5. Add the Solana side (optional):
```bash
dfx canister call one_bridge_canister admin_set_svm_providers '(vec { "https://api.mainnet-beta.solana.com"; "https://solana-rpc.publicnode.com" })' --ic
# the SPL mint address; the canister reads its decimals and token program
dfx canister call one_bridge_canister admin_add_svm_contract '("<SPL mint address>")' --ic
```

#### Ledger transfers and browser RPCs

`info().evm_providers` and `info().svm_providers` expose only public browser endpoints. Anonymous
origin URLs continue to work automatically. If internal URLs contain paths or credentials, publish
separate anonymous endpoints with `admin_set_public_providers(chain, urls)`; do not publish API keys.
Core canister RPC configuration remains separate and still requires two independent providers.

Solana bridging supports the classic Token program and Token-2022 mints without mint extensions.
Transfer-fee/hook and other extension semantics must not enter nominal-amount bridge accounting.
Previously configured mints are revalidated during upgrade. Users can still withdraw a legacy
extension mint to an already-created recipient ATA where the existing transfer instruction supports it.

The token ledger charges transfer fees directly to the bridge's existing ledger account when it
pays a recipient or withdraws bridge fees. Payouts need no separate operating credit, sponsorship
or historical-fee recognition, including the first payout after an upgrade. Transfers leave `fee`
unset, so the ledger charges its current fee and a fee change cannot reject a recorded transfer.
The account must hold enough tokens for the payout and its ledger fee. Governance withdrawals retain the existing
`icp_collected_fees - total_withdrawn_fees` ceiling; unresolved withdrawals stay counted until their
outcome is known. This ceiling does not gate user payouts.

`/config` (JSON) and `/config.cbor` provide cached, certified configuration and funds addresses.
The legacy HTTP `/` endpoint remains an uncertified operational view. Check initialization flags
before using an address, and use exact integer/CBOR handling for token quantities.

#### 6. Bridge 10,000 PANDA from ICP to BNB Chain:
- 6.1. The whole PANDA supply on BNB Chain should be held by the bridge canister's EVM address at
  initialization.
- 6.2. That address needs enough native gas (BNB) to pay for the payout transactions.
- 6.3. The user must approve the canister to spend PANDA on their behalf (`icrc2_approve`).

```bash
# from_chain = "ICP", to_chain = "BNB"
# amount = 1_000_000_000_000 (10,000 PANDA with 8 decimals)
# to = null pays out to the caller's own derived EVM address
dfx canister call one_bridge_canister bridge '("ICP", "BNB", 1_000_000_000_000, null)' --ic

# check pending transfers
dfx canister call one_bridge_canister my_pending_logs '()' --ic

# after some time, check finalized transfers (take, prev)
dfx canister call one_bridge_canister my_finalized_logs '(10, null)' --ic
```

Bridging back is the mirror image: send the tokens to the address `evm_address '(null)'` returns,
leave enough BNB there for one transfer, then call
`bridge '("BNB", "ICP", 1_000_000_000_000, null)'`.

## Operating the bridge

The admin methods are guarded by `is_controller`, so on mainnet the SNS DAO calls them through
proposals. Each one has a `validate_*` twin that renders the arguments for voters, and the generic
function ids are listed in [sns_functions.md](./sns_functions.md). The scripts under
[proposals/](./proposals) are the working examples, including canister upgrades.

| Method | When |
| --- | --- |
| `admin_restart_bridging` | bridging is paused after too many failing rounds; clears the counter and re-arms the timer right away instead of waiting for the cooldown |
| `admin_retry_bridging_task` | a task is stuck: its payout demonstrably moved no funds and must be rebuilt, optionally to another target — a corrected address, or the chain the deposit came from as a refund |
| `admin_close_bridging_task` | a task cannot be retried and is archived as not bridged; refused while its payout may still land unless forced |
| `admin_init_public_keys` | a master key could not be fetched at install or upgrade; bridging that needs it is refused until it is there |
| `admin_collect_fees` | withdraw the fees held on the ICP ledger to a principal |
| `admin_add_bridges` / `admin_remove_bridges` | manage the canisters allowed to call `evm_sign` |

## API Reference

The generated Candid file is the authoritative interface:
[one_bridge_canister.did](./src/one_bridge_canister/one_bridge_canister.did).

- Read state and addresses: `info`, `bridge_config`, `evm_address`, `svm_address`.
- Bridge and recover: `bridge`, `bridge_with_id`, `claim_deposit`, `my_operations`,
  `resume_operation` (`resume_deposit` is its deprecated alias), `cancel_operation`, `recheck_task`.
- Read history: `my_bridge_log`, `my_pending_logs`, `my_pending_logs_page`, `pending_logs`,
  `pending_logs_page`, `my_finalized_logs`, `finalized_logs` (raw signed bytes stripped).
- Withdraw from a user's derived wallet: `erc20_transfer`, `erc20_transfer_tx`,
  `evm_transfer_tx`, `spl_transfer_tx`, `sol_transfer_tx`.
- Governance configuration and recovery: the existing admin methods plus
  `admin_set_resource_limits`, `admin_set_evm_fee_limits`, `admin_set_public_providers`,
  `admin_set_chain_config`, `admin_set_sol_config`, `admin_set_evm_router`,
  `admin_approve_evm_router`, `admin_set_security_config`, `admin_set_wallet_transfer_policy`,
  `admin_recheck_task`, `admin_resolve_operation`, `admin_resolve_legacy_payout`,
  and their `validate_*` counterparts.

After upgrading, wait for `info().runtime.migration_remaining` to reach zero and for ledger/key
verification to complete. Preserve the canister ID, ledger and keys. Do not downgrade to a version
that cannot read the stable pending/journal tables while payment intents remain outstanding.
Unknown payouts require ledger/chain reconciliation before governance can reset them.

Full Candid API definition: [one_bridge_canister.did](./src/one_bridge_canister/one_bridge_canister.did)

## License
Copyright © 2024-2026 [LDC Labs](https://github.com/ldclabs).

`ldclabs/ic-one-bridge` is licensed under the MIT License. See [LICENSE](./LICENSE) for the full
license text.
