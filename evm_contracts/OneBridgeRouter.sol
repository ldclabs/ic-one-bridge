// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

/// @title OneBridgeRouter
/// @notice Minimal, immutable, non-custodial router for One Bridge Canister.
/// - `batchTransfer` executes multiple ERC-20 payouts from `msg.sender` (the
///   bridge EOA) in a single transaction, saving threshold ECDSA signatures and
///   intrinsic EVM gas. Because each leg uses `transferFrom(msg.sender, to, amount)`,
///   the token contract emits standard `Transfer(bridge, to, amount)` events
///   compatible with direct receipt verification and legacy canister versions.
/// - `deposit` moves tokens directly from a user wallet to a bridge address and
///   emits a canonical `BridgeDeposit` event binding the destination chain and
///   recipient so the canister can credit the deposit via `claim_deposit` with
///   zero deposit-side threshold signatures.
///
/// The contract holds no tokens, has no owner, and cannot be upgraded.
contract OneBridgeRouter {
    error LengthMismatch();
    error EmptyBatch();
    error ZeroAddress();
    error ZeroAmount();
    error EmptyTarget();
    error TransferFromFailed();

    /// @notice Emitted when a user deposits `amount` of `token` to `bridge`.
    /// The bridge canister also verifies the token's own `Transfer(sender, bridge, amount)`
    /// event so fee-on-transfer tokens cannot inflate credited amounts.
    event BridgeDeposit(
        address indexed token,
        address indexed sender,
        address indexed bridge,
        uint256 amount,
        string toChain,
        string recipient
    );

    /// @notice Pulls `amounts[i]` of `token` directly from `msg.sender` to `recipients[i]`.
    /// Caller must approve this contract on `token` first.
    function batchTransfer(
        address token,
        address[] calldata recipients,
        uint256[] calldata amounts
    ) external {
        uint256 len = recipients.length;
        if (len == 0) revert EmptyBatch();
        if (len != amounts.length) revert LengthMismatch();
        if (token == address(0)) revert ZeroAddress();

        for (uint256 i = 0; i < len; ) {
            address to = recipients[i];
            uint256 amount = amounts[i];
            if (to == address(0)) revert ZeroAddress();
            if (amount == 0) revert ZeroAmount();
            _safeTransferFrom(token, msg.sender, to, amount);
            unchecked {
                ++i;
            }
        }
    }

    /// @notice Transfers `amount` of `token` from `msg.sender` directly to `bridge`
    /// and binds the target chain and recipient address in `BridgeDeposit`.
    function deposit(
        address token,
        address bridge,
        uint256 amount,
        string calldata toChain,
        string calldata recipient
    ) external {
        if (token == address(0) || bridge == address(0)) revert ZeroAddress();
        if (amount == 0) revert ZeroAmount();
        if (bytes(toChain).length == 0 || bytes(recipient).length == 0) {
            revert EmptyTarget();
        }
        _safeTransferFrom(token, msg.sender, bridge, amount);
        emit BridgeDeposit(token, msg.sender, bridge, amount, toChain, recipient);
    }

    /// @dev Supports both standard bool-returning ERC-20s and USDT-style void returns.
    function _safeTransferFrom(
        address token,
        address from,
        address to,
        uint256 amount
    ) private {
        (bool ok, bytes memory data) = token.call(
            abi.encodeWithSelector(0x23b872dd, from, to, amount)
        );
        if (!ok || (data.length != 0 && !abi.decode(data, (bool)))) {
            revert TransferFromFailed();
        }
    }
}
