#!/usr/bin/env bash
set -euo pipefail

# Load the environment variables
source "$(pwd)"/proposals/env.sh

CANISTERS_PATH="$(pwd)/debug"
export CANISTERS_PATH

# Verify the release workflow artifact against the published SHA-256.
#   gh release download v0.6.3 --repo ldclabs/ic-one-bridge \
#     --pattern 'one_bridge_canister.wasm.gz' --dir debug --clobber
#   shasum -a 256 "$CANISTERS_PATH/one_bridge_canister.wasm.gz"
#   # expect ee609644fc5d5675317875920b9655d384593f30c0212f6dd88d75fee9b0831a
#
# The live module matched v0.6.1 on 2026-12-12. Recheck before sending.
#   curl -fsSL https://ic-api.internetcomputer.org/api/v3/canisters/dpjyw-raaaa-aaaar-qbxlq-cai | jq -r .module_hash
#   # expect e1dd9e33b76630db219d50a514931eefd4bd1eef6772f40ca7e07c32a72d3923
#
# Omit upgrade arguments to retain the current configuration. After execution,
# check info().runtime for readiness and bridge_config() for the new policies.

# Refuse a stale or locally rebuilt artifact before generating the proposal.
printf '%s  %s\n' \
  'ee609644fc5d5675317875920b9655d384593f30c0212f6dd88d75fee9b0831a' \
  "$CANISTERS_PATH/one_bridge_canister.wasm.gz" | shasum -a 256 --check

quill sns make-upgrade-canister-proposal "$PROPOSAL_NEURON_ID" --canister-ids-file ./sns_canister_ids.json --pem-file "$PROPOSAL_PEM_FILE" --target-canister-id "dpjyw-raaaa-aaaar-qbxlq-cai" --wasm-path "$CANISTERS_PATH/one_bridge_canister.wasm.gz" --mode upgrade --title "Upgrade one_bridge_canister canister to v0.6.3" --summary "This proposal upgrades the PANDA bridge canister dpjyw-raaaa-aaaar-qbxlq-cai directly from v0.6.1 to v0.6.3. It improves how the bridge verifies deposits, recovers interrupted payments and processes concurrent transfers.

The live module hash on 2026-12-12 was e1dd9e33b76630db219d50a514931eefd4bd1eef6772f40ca7e07c32a72d3923. The v0.6.3 release artifact one_bridge_canister.wasm.gz has SHA-256 ee609644fc5d5675317875920b9655d384593f30c0212f6dd88d75fee9b0831a.

Upgrade and recovery

- No upgrade argument is supplied. The bridge retains its fees, minimum amount, gas limits, providers, signing keys and payment history. It rechecks ledger and Solana mint metadata after the upgrade.
- A PocketIC test upgraded the v0.6.1 release with a deposit and a signed payout pending. Both settled without creating another EVM transaction, and the archived payment remained readable.
- The bridge can retry a payout after a definitive signing refusal. An unknown signing outcome still requires reconciliation. Recovery skips operations that are waiting for their next retry.

Verification and settlement

- By default, the bridge uses replicated HTTPS outcalls to verify final EVM and Solana deposits and to confirm that a payout was replaced or expired. It can consult additional independent RPC providers when the first two disagree.
- Routine polling uses batching, caching and chain-specific timing to reduce RPC calls. Repeated provider failures can pause an affected chain while healthy routes remain available.
- By default, each EVM chain can have up to four unmined payouts in flight, and one Solana transaction can carry up to eight payouts.

User-facing changes

- Hourly quotas now use a sliding window. The default limits per user and across all users are 120 and 1,200 for ICP-origin bridges, 12 and 120 for subsidized requests, and 4 and 30 for wallet transfer helpers. The optional wallet service fees default to zero. Network fees still apply.
- Users can request a confirmation recheck for the same task once per minute. Public logs retain transaction identifiers but omit raw signed transactions.
- Existing Candid clients remain compatible. The new bridge_config query exposes chain status and policies. The new claim_deposit method supports finalized Solana deposits with a destination memo and EVM deposits through a configured OneBridgeRouter.

This proposal upgrades only the bridge canister. It does not deploy or approve an EVM router, enable EVM batch payouts, or update the web app." --url "https://github.com/ldclabs/ic-one-bridge/releases/tag/v0.6.3" > proposal-message.json

# quill send proposal-message.json
