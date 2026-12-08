use super::*;

/// What an EVM transaction should do, before the nonce, the gas price and
/// the signature are attached.
struct EvmTxPlan {
    /// Where the transaction is sent: the token contract, or the recipient
    /// itself for a native transfer.
    to: Address,
    /// The address the funds end up at. It is the transaction destination for
    /// a native transfer and the `transfer` argument for an ERC-20 one, and
    /// paying our own address is always a mistake.
    recipient: Address,
    value: u128,
    input: Vec<u8>,
    gas_limit: u64,
    /// The token units an ERC-20 transfer moves, checked against the
    /// sender's balance when the sender is a user.
    token_transfer: Option<u128>,
}

fn signing_operation(funding: Funding) -> Result<Option<u64>, String> {
    let id = match funding {
        Funding::Verify | Funding::RouterApproval { .. } => return Ok(None),
        Funding::Deposit(id) => id,
        Funding::Payout {
            task_id,
            run_generation,
        } => {
            let mut task =
                pending::get(task_id).ok_or_else(|| "payout task disappeared".to_string())?;
            payout_operation(&mut task, run_generation)
                .map_err(|_| "payout operation unavailable".to_string())?
                .ok_or_else(|| "payout round was superseded".to_string())?
        }
    };
    let entry = journal::get(id).ok_or_else(|| "signature operation disappeared".to_string())?;
    if !matches!(entry.phase, journal::Phase::Planning) {
        return Err(format!(
            "operation {id} already has a signature attempt; reconcile or reuse it"
        ));
    }
    Ok(Some(id))
}

fn signing_run_current(funding: Funding) -> Result<(), String> {
    if let Funding::Payout { run_generation, .. } = funding
        && !finalize_run_is_current(run_generation)
    {
        return Err("payout round was superseded".into());
    }
    if let Funding::Payout { task_id, .. } = funding {
        let task = pending::get(task_id).ok_or_else(|| "payout task disappeared".to_string())?;
        ensure_task_reconciled(&task)?;
    }
    Ok(())
}

fn bump_replacement_fee(value: u128) -> Result<u128, String> {
    value
        .checked_add(value.div_ceil(5))
        .ok_or_else(|| "replacement fee overflow".to_string())
}

/// Drops raw signed bytes once two providers report the router approval nonce
/// mined (`on_chain_nonce > n`), and prunes the entry once four further nonces
/// have elapsed (finalized EVM payouts also clear it immediately).
fn prune_mined_router_approval(chain: &str, on_chain_nonce: u64) {
    STATE.with_borrow_mut(|s| {
        let Some(approval) = s.pending_router_approvals.get_mut(chain) else {
            return;
        };
        if let TxDeadline::Nonce(n) = approval.transfer.meta.deadline
            && on_chain_nonce > n
        {
            if on_chain_nonce >= n.saturating_add(4) {
                s.pending_router_approvals.remove(chain);
            } else {
                approval.transfer.meta.raw = None;
                approval.pending_signature = false;
            }
        }
    });
}

fn ensure_svm_providers_configured() -> Result<(), String> {
    STATE.with_borrow(|s| {
        if crate::outcall::unique_ordered_providers(&s.svm_providers).len() < 2 {
            return Err("2 independent HTTPS providers are required".into());
        }
        Ok(())
    })
}

/// Attaches the nonce, the gas price and the signature to a planned
/// transaction, refreshing the cached gas price when it has gone stale.
async fn sign_evm_tx(
    chain: &str,
    from: &Principal,
    plan: EvmTxPlan,
    now_ms: u64,
    funding: Funding,
) -> Result<SignedTransfer, String> {
    let operation = signing_operation(funding)?;
    let EvmTxPlan {
        to,
        recipient,
        value,
        input,
        gas_limit,
        token_transfer,
    } = plan;

    let (key_name, from_pk, mut tx, gas_updated_at) = STATE.with_borrow(|s| {
        let (_, _, chain_id) = s
            .evm_token_contracts
            .get(chain)
            .ok_or_else(|| format!("chain {chain} not found"))?;
        let from_pk = derive_public_key(&s.ecdsa_public_key, vec![from.as_slice().to_vec()])
            .map_err(|err| format!("derive_public_key failed: {err}"))?;

        let (gas_updated_at, gas_price, max_priority_fee_per_gas) =
            s.evm_latest_gas.get(chain).cloned().unwrap_or_default();
        let max_priority_fee_per_gas = bump_priority_fee(max_priority_fee_per_gas)?;
        let max_fee_per_gas = calculate_max_fee_per_gas(gas_price, max_priority_fee_per_gas)?;

        Ok::<_, String>((
            s.key_name.clone(),
            from_pk,
            TxEip1559 {
                chain_id: *chain_id,
                nonce: 0u64,
                gas_limit,
                max_fee_per_gas,
                max_priority_fee_per_gas,
                to: to.into(),
                value: value.try_into().map_err(|_| "invalid amount".to_string())?,
                input: input.into(),
                ..Default::default()
            },
            gas_updated_at,
        ))
    })?;

    let from_addr = from_pk.to_evm_address()?;
    if from_addr == recipient {
        return Err("from and to cannot be the same".to_string());
    }

    let client = evm_client(chain)?;
    if funding == Funding::Verify {
        charge_wallet_transfer(*from).await?;
    }
    let verify_funds = !matches!(funding, Funding::Payout { .. });
    let is_payout = matches!(funding, Funding::Payout { .. });
    let token_contract = token_transfer.map(|_| to);

    // Deduplicate concurrent stale gas refreshes per chain so N simultaneous
    // callers do not issue 4*N redundant gas outcalls. When an unmined router
    // approval exists, always fetch a fresh quote so governance can bump gas
    // without waiting out the 120s cache window.
    let has_pending_approval = matches!(funding, Funding::RouterApproval { .. })
        && STATE.with_borrow(|s| s.pending_router_approvals.contains_key(chain));
    let mut gas_is_fresh =
        !has_pending_approval && gas_updated_at.saturating_add(120_000) >= now_ms;
    let gas_lock = (!gas_is_fresh).then(|| evm_gas_lock(chain));
    let _gas_guard = if let Some(ref lock) = gas_lock {
        let guard = lock.lock().await;
        STATE.with_borrow(|s| {
            let (ts, gp, tip) = s.evm_latest_gas.get(chain).cloned().unwrap_or_default();
            if !has_pending_approval && ts.saturating_add(120_000) >= now_ms {
                gas_is_fresh = true;
                if let Ok(bumped) = bump_priority_fee(tip)
                    && let Ok(max_fee) = calculate_max_fee_per_gas(gp, bumped)
                {
                    tx.max_priority_fee_per_gas = bumped;
                    tx.max_fee_per_gas = max_fee;
                }
            }
        });
        if gas_is_fresh { None } else { Some(guard) }
    } else {
        None
    };

    // For bridge EVM payouts, serialize nonce read + allocation + journal
    // prepare per chain so pipelined nonces never collide and a shallow reorg
    // or lagging RPC node cannot reuse a live unfinalized payout's nonce.
    let bridge_sender = is_payout || matches!(funding, Funding::RouterApproval { .. });
    let nonce_lock = bridge_sender.then(|| evm_nonce_lock(chain));
    let nonce_lock_guard = match nonce_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };

    let preflight = client
        .batch_preflight(
            &from_addr,
            token_contract.as_ref(),
            verify_funds,
            !gas_is_fresh,
        )
        .await?;
    if bridge_sender {
        prune_mined_router_approval(chain, preflight.nonce);
    }
    if let Some((gas_price, max_priority_fee_per_gas)) = preflight.gas_quote {
        tx.max_priority_fee_per_gas = bump_priority_fee(max_priority_fee_per_gas)?;
        tx.max_fee_per_gas = calculate_max_fee_per_gas(gas_price, tx.max_priority_fee_per_gas)?;
        STATE.with_borrow_mut(|s| {
            let prev_ts = s
                .evm_latest_gas
                .get(chain)
                .map(|(ts, _, _)| *ts)
                .unwrap_or(0);
            if now_ms >= prev_ts {
                s.evm_latest_gas.insert(
                    chain.to_string(),
                    (now_ms, gas_price, max_priority_fee_per_gas),
                );
            }
        });
    }
    drop(_gas_guard);

    let exclude_task = match funding {
        Funding::Payout { task_id, .. } => Some(task_id),
        _ => None,
    };
    let mut replacing_approval_nonce = None;
    let mut prior_approval = None;
    if let Funding::RouterApproval { spender, amount } = funding {
        let previous = STATE.with_borrow(|s| s.pending_router_approvals.get(chain).cloned());
        if let Some(previous) = previous {
            if let TxDeadline::Nonce(n) = previous.transfer.meta.deadline
                && n >= preflight.nonce
            {
                let same_intent = previous.spender == spender && previous.amount == amount;
                let gas_rose = previous.max_fee_per_gas == 0
                    || tx.max_fee_per_gas > previous.max_fee_per_gas
                    || tx.max_priority_fee_per_gas > previous.max_priority_fee_per_gas;
                if !previous.pending_signature
                    && same_intent
                    && !gas_rose
                    && previous.transfer.meta.raw.is_some()
                {
                    return Ok(previous.transfer);
                }
                if (same_intent && (previous.pending_signature || gas_rose)) || amount == 0 {
                    // Safe same-nonce EIP-1559 replacement (+20% floor) to unblock a
                    // stuck, underpriced, or ambiguous approval without stalling payouts.
                    let min_tip = bump_replacement_fee(previous.max_priority_fee_per_gas)?;
                    let min_fee = bump_replacement_fee(previous.max_fee_per_gas)?;
                    tx.max_priority_fee_per_gas = tx.max_priority_fee_per_gas.max(min_tip);
                    tx.max_fee_per_gas = tx
                        .max_fee_per_gas
                        .max(min_fee)
                        .max(tx.max_priority_fee_per_gas);
                    replacing_approval_nonce = Some(n);
                    prior_approval = Some(previous);
                } else {
                    return Err(format!(
                        "{chain}: wait for the previous router approval at nonce {n} to be mined (retry with the same amount to rebroadcast or speed up, or 0 to replace)"
                    ));
                }
            } else {
                prior_approval = Some(previous);
            }
        }
    }
    tx.nonce = if let Some(n) = replacing_approval_nonce {
        n
    } else if bridge_sender {
        let window = STATE.with_borrow(|s| s.chain_nonce_window(chain));
        pending::next_evm_nonce(chain, preflight.nonce, window, exclude_task)?
    } else {
        preflight.nonce
    };

    if let Some(balance) = preflight.balance {
        check_evm_funds(
            &from_addr,
            &tx,
            balance,
            token_transfer.zip(preflight.token_balance),
        )?;
    }

    signing_run_current(funding)?;
    let fee_limits =
        STATE.with_borrow(|s| s.evm_fee_limits.get(chain).cloned().unwrap_or_default());
    let cost = fee_limits.transaction_cost(
        tx.gas_limit,
        tx.max_fee_per_gas,
        tx.max_priority_fee_per_gas,
    )?;
    let reserved_at = crate::helper::now_ms();
    if is_payout {
        budget::reserve_gas(chain, cost, reserved_at, fee_limits.max_hourly_fee)?;
    }
    let msg_hash = tx.signature_hash();
    if let Some(id) = operation
        && let Err(err) = journal::prepare(
            id,
            journal::Request::Signature {
                scheme: "ecdsa".into(),
                key_name: key_name.clone(),
                sender: *from,
                message: msg_hash.to_vec().into(),
                deadline: TxDeadline::Nonce(tx.nonce),
                validity: None,
            },
        )
        .and_then(|()| {
            journal::submit_signature(id, false, is_payout.then_some((reserved_at, cost)))
                .map(|_| ())
        })
    {
        if is_payout {
            budget::refund_gas(chain, cost, reserved_at);
        }
        return Err(err);
    }
    // Persist a placeholder reservation before crossing the ECDSA await so an
    // ambiguous signing reply or callback trap never drops a router approval nonce.
    if let Funding::RouterApproval { spender, amount } = funding {
        STATE.with_borrow_mut(|s| {
            s.pending_router_approvals.insert(
                chain.into(),
                model::PendingRouterApproval {
                    spender,
                    amount,
                    transfer: SignedTransfer {
                        tx: BridgeTx::Evm(false, [0; 32].into()),
                        meta: TxMeta {
                            deadline: TxDeadline::Nonce(tx.nonce),
                            raw: None,
                            svm_validity: None,
                        },
                    },
                    pending_signature: true,
                    max_fee_per_gas: tx.max_fee_per_gas,
                    max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
                },
            );
        });
    }
    // Payouts now own their nonce in the durable journal; approvals own their
    // nonce in `pending_router_approvals` and still hold the lock until saved.
    if is_payout {
        drop(nonce_lock_guard);
    }
    let sig = crate::ecdsa::sign_with_ecdsa_result(
        key_name,
        vec![from.as_slice().to_vec()],
        msg_hash.to_vec(),
    )
    .await
    .map_err(|e| {
        if is_payout && !e.ambiguous {
            budget::refund_gas(chain, cost, reserved_at);
        }
        if matches!(funding, Funding::RouterApproval { .. }) && !e.ambiguous {
            STATE.with_borrow_mut(|s| match prior_approval.take() {
                Some(prev) => {
                    s.pending_router_approvals.insert(chain.into(), prev);
                }
                None => {
                    s.pending_router_approvals.remove(chain);
                }
            });
        }
        if let Some(id) = operation {
            journal::failed(id, e.message.clone(), e.ambiguous, false);
        }
        e.message
    })?;
    #[cfg(feature = "test-hooks")]
    crate::test_hooks::after_signature_reply();
    if sig.len() != 64 {
        return Err(format!("invalid ECDSA signature length: {}", sig.len()));
    }
    let signature = Signature::new(
        U256::from_be_slice(&sig[0..32]),  // r
        U256::from_be_slice(&sig[32..64]), // s
        y_parity(msg_hash.as_slice(), &sig, from_pk.public_key.as_slice())?,
    );

    let signed = tx.into_signed(signature);
    let raw = signed.encoded_2718();
    let transfer = SignedTransfer {
        tx: BridgeTx::Evm(
            false,
            <[u8; 32]>::from(alloy_primitives::keccak256(&raw)).into(),
        ),
        meta: TxMeta {
            deadline: TxDeadline::Nonce(signed.tx().nonce),
            raw: Some(raw.into()),
            svm_validity: None,
        },
    };
    if let Some(id) = operation {
        journal::record_signed(id, &transfer, sig)?;
    }
    if let Funding::RouterApproval { spender, amount } = funding {
        STATE.with_borrow_mut(|s| {
            s.pending_router_approvals.insert(
                chain.into(),
                model::PendingRouterApproval {
                    spender,
                    amount,
                    transfer: transfer.clone(),
                    pending_signature: false,
                    max_fee_per_gas: signed.tx().max_fee_per_gas,
                    max_priority_fee_per_gas: signed.tx().max_priority_fee_per_gas,
                },
            );
        });
    }
    Ok(transfer)
}

/// Refuses to sign for an address that cannot pay for the transaction:
/// its native balance must cover the value and the gas, and for a token
/// transfer its token balance, `(amount, held)`, must cover the amount.
fn check_evm_funds(
    from: &Address,
    tx: &TxEip1559,
    balance: U256,
    token: Option<(u128, U256)>,
) -> Result<(), String> {
    let gas = U256::from(tx.gas_limit).saturating_mul(U256::from(tx.max_fee_per_gas));
    let needed = gas.saturating_add(tx.value);
    if balance < needed {
        return Err(format!(
            "address {from} holds {balance} wei, and the transaction needs {needed} for its value and gas"
        ));
    }
    if let Some((amount, held)) = token
        && held < U256::from(amount)
    {
        return Err(format!(
            "address {from} holds {held} token units, and the transfer needs {amount}"
        ));
    }
    Ok(())
}

pub async fn build_erc20_transfer_tx(
    chain: &str,
    from: &Principal,
    to_addr: &Address,
    icp_amount: u128,
    now_ms: u64,
    funding: Funding,
) -> Result<SignedTransfer, String> {
    let plan = STATE.with_borrow(|s| {
        let (contract, decimals, _) = s
            .evm_token_contracts
            .get(chain)
            .ok_or_else(|| format!("chain {chain} not found"))?;

        let value = convert_amount(icp_amount, s.token_decimals, *decimals)?;
        if value == 0 {
            return Err(format!(
                "{chain}: amount {icp_amount} is too small for target token decimals {decimals}"
            ));
        }

        Ok::<_, String>(EvmTxPlan {
            to: *contract,
            recipient: *to_addr,
            value: 0,
            input: encode_erc20_transfer(to_addr, value),
            gas_limit: s.chain_erc20_gas_limit(chain),
            token_transfer: Some(value),
        })
    })?;

    sign_evm_tx(chain, from, plan, now_ms, funding).await
}

/// Builds and signs a one-time ERC-20 `approve(router, amount)` transaction
/// from the bridge EOA so `OneBridgeRouter.batchTransfer` can pull payouts.
pub async fn build_erc20_approve_tx(
    chain: &str,
    spender: &Address,
    amount: u128,
    now_ms: u64,
) -> Result<SignedTransfer, String> {
    let bridge = crate::helper::canister_id();
    let (contract, gas_limit) = STATE.with_borrow(|s| {
        let (contract, _, _) = s
            .evm_token_contracts
            .get(chain)
            .ok_or_else(|| format!("chain {chain} not found"))?;
        Ok::<_, String>((*contract, s.chain_erc20_gas_limit(chain)))
    })?;
    let plan = EvmTxPlan {
        to: contract,
        recipient: *spender,
        value: 0,
        input: crate::evm::encode_erc20_approve(spender, amount),
        gas_limit,
        token_transfer: None,
    };
    sign_evm_tx(
        chain,
        &bridge,
        plan,
        now_ms,
        Funding::RouterApproval {
            spender: *spender,
            amount,
        },
    )
    .await
}

/// Signs a single `OneBridgeRouter.batchTransfer` transaction paying out
/// multiple distinct-recipient EVM tasks with ONE threshold ECDSA signature.
pub async fn build_evm_batch_payout_tx(
    chain: &str,
    router: Address,
    tasks: &mut [BridgeLog],
    now_ms: u64,
    run_generation: u64,
) -> Result<SignedTransfer, String> {
    if tasks.len() < 2 {
        return Err("batch payout requires at least 2 tasks".into());
    }
    let bridge = crate::helper::canister_id();
    let (key_name, from_pk, mut tx, gas_updated_at) = STATE.with_borrow(|s| {
        let (token, decimals, chain_id) = s
            .evm_token_contracts
            .get(chain)
            .ok_or_else(|| format!("chain {chain} not found"))?;
        let from_pk = derive_public_key(&s.ecdsa_public_key, vec![bridge.as_slice().to_vec()])
            .map_err(|err| format!("derive_public_key failed: {err}"))?;
        let (gas_updated_at, gas_price, max_priority_fee_per_gas) =
            s.evm_latest_gas.get(chain).cloned().unwrap_or_default();
        let max_priority_fee_per_gas = bump_priority_fee(max_priority_fee_per_gas)?;
        let max_fee_per_gas = calculate_max_fee_per_gas(gas_price, max_priority_fee_per_gas)?;
        let mut recipients = Vec::with_capacity(tasks.len());
        let mut amounts = Vec::with_capacity(tasks.len());
        let mut seen = HashSet::with_capacity(tasks.len());
        for task in tasks.iter() {
            let to = match &task.to_addr {
                Some(addr) => parse_evm_address(addr)?,
                None => derive_evm_address(&s.ecdsa_public_key, &task.user)?,
            };
            if to == s.evm_address || to == Address::ZERO || !seen.insert(to) {
                return Err("batch payout recipients must be valid and distinct".into());
            }
            let net = bridge_amount_after_fee(task.icp_amount, task.fee)?;
            let value = convert_amount(net, s.token_decimals, *decimals)?;
            if value == 0 {
                return Err("batch payout amount rounds to zero".into());
            }
            recipients.push(to);
            amounts.push(value);
        }
        let per_leg = s
            .chain_erc20_gas_limit(chain)
            .saturating_sub(15_000)
            .max(35_000);
        let gas_limit = 35_000u64
            .saturating_add(per_leg.saturating_mul(tasks.len() as u64))
            .min(3_000_000);
        let input = crate::evm::encode_batch_transfer(token, &recipients, &amounts)?;
        Ok::<_, String>((
            s.key_name.clone(),
            from_pk,
            TxEip1559 {
                chain_id: *chain_id,
                nonce: 0,
                gas_limit,
                max_fee_per_gas,
                max_priority_fee_per_gas,
                to: router.into(),
                value: U256::ZERO,
                input: input.into(),
                ..Default::default()
            },
            gas_updated_at,
        ))
    })?;
    let from_addr = from_pk.to_evm_address()?;
    let client = evm_client(chain)?;

    let mut gas_is_fresh = gas_updated_at.saturating_add(120_000) >= now_ms;
    let gas_lock = (!gas_is_fresh).then(|| evm_gas_lock(chain));
    let _gas_guard = if let Some(ref lock) = gas_lock {
        let guard = lock.lock().await;
        STATE.with_borrow(|s| {
            let (ts, gp, tip) = s.evm_latest_gas.get(chain).cloned().unwrap_or_default();
            if ts.saturating_add(120_000) >= now_ms {
                gas_is_fresh = true;
                if let Ok(bumped) = bump_priority_fee(tip)
                    && let Ok(max_fee) = calculate_max_fee_per_gas(gp, bumped)
                {
                    tx.max_priority_fee_per_gas = bumped;
                    tx.max_fee_per_gas = max_fee;
                }
            }
        });
        if gas_is_fresh { None } else { Some(guard) }
    } else {
        None
    };

    let nonce_lock = evm_nonce_lock(chain);
    let nonce_guard = nonce_lock.lock().await;
    let preflight = client
        .batch_preflight(&from_addr, None, false, !gas_is_fresh)
        .await?;
    prune_mined_router_approval(chain, preflight.nonce);
    let window = STATE.with_borrow(|s| s.chain_nonce_window(chain));
    tx.nonce = pending::next_evm_nonce(chain, preflight.nonce, window, None)?;

    if let Some((gas_price, tip)) = preflight.gas_quote {
        tx.max_priority_fee_per_gas = bump_priority_fee(tip)?;
        tx.max_fee_per_gas = calculate_max_fee_per_gas(gas_price, tx.max_priority_fee_per_gas)?;
        STATE.with_borrow_mut(|s| {
            let prev_ts = s
                .evm_latest_gas
                .get(chain)
                .map(|(ts, _, _)| *ts)
                .unwrap_or(0);
            if now_ms >= prev_ts {
                s.evm_latest_gas
                    .insert(chain.to_string(), (now_ms, gas_price, tip));
            }
        });
    }
    drop(_gas_guard);

    if !finalize_run_is_current(run_generation) {
        return Err("payout round was superseded".into());
    }
    for task in tasks.iter() {
        let live =
            pending::get(task.task_id).ok_or_else(|| "payout task disappeared".to_string())?;
        ensure_task_reconciled(&live)?;
        if live.to_tx.is_some() || live.payout_attempt.is_some() {
            return Err("batch payout task already claimed".into());
        }
    }
    let fee_limits =
        STATE.with_borrow(|s| s.evm_fee_limits.get(chain).cloned().unwrap_or_default());
    let cost = fee_limits.transaction_cost(
        tx.gas_limit,
        tx.max_fee_per_gas,
        tx.max_priority_fee_per_gas,
    )?;
    let reserved_at = crate::helper::now_ms();
    budget::reserve_gas(chain, cost, reserved_at, fee_limits.max_hourly_fee)?;

    let msg_hash = tx.signature_hash();
    let mut op_ids = Vec::with_capacity(tasks.len());
    for task in tasks.iter_mut() {
        let op_id = payout_operation(task, run_generation)
            .map_err(|_| "payout operation unavailable".to_string())?
            .ok_or_else(|| "payout round was superseded".to_string())?;
        journal::prepare(
            op_id,
            journal::Request::Signature {
                scheme: "ecdsa".into(),
                key_name: key_name.clone(),
                sender: bridge,
                message: msg_hash.to_vec().into(),
                deadline: TxDeadline::Nonce(tx.nonce),
                validity: None,
            },
        )?;
        journal::submit_signature(
            op_id,
            true,
            op_ids.is_empty().then_some((reserved_at, cost)),
        )?;
        op_ids.push(op_id);
    }

    drop(nonce_guard);
    let sig = crate::ecdsa::sign_with_ecdsa_result(
        key_name,
        vec![bridge.as_slice().to_vec()],
        msg_hash.to_vec(),
    )
    .await
    .map_err(|e| {
        if !e.ambiguous {
            budget::refund_gas(chain, cost, reserved_at);
        }
        for &op_id in &op_ids {
            journal::failed(op_id, e.message.clone(), e.ambiguous, false);
        }
        e.message
    })?;
    #[cfg(feature = "test-hooks")]
    crate::test_hooks::after_signature_reply();
    if sig.len() != 64 {
        return Err(format!("invalid ECDSA signature length: {}", sig.len()));
    }
    let signature = Signature::new(
        U256::from_be_slice(&sig[0..32]),
        U256::from_be_slice(&sig[32..64]),
        y_parity(msg_hash.as_slice(), &sig, from_pk.public_key.as_slice())?,
    );
    let signed = tx.into_signed(signature);
    let raw = signed.encoded_2718();
    let transfer = SignedTransfer {
        tx: BridgeTx::Evm(
            false,
            <[u8; 32]>::from(alloy_primitives::keccak256(&raw)).into(),
        ),
        meta: TxMeta {
            deadline: TxDeadline::Nonce(signed.tx().nonce),
            raw: Some(raw.into()),
            svm_validity: None,
        },
    };
    for &op_id in &op_ids {
        journal::record_signed(op_id, &transfer, sig.clone())?;
    }
    Ok(transfer)
}

pub async fn build_evm_transfer_tx(
    chain: &str,
    from: &Principal,
    to_addr: &Address,
    amount: u128,
    now_ms: u64,
    funding: Funding,
) -> Result<SignedTransfer, String> {
    if amount == 0 {
        return Err("amount must be greater than 0".to_string());
    }

    let plan = EvmTxPlan {
        to: *to_addr,
        recipient: *to_addr,
        value: amount,
        input: Vec::new(),
        gas_limit: NATIVE_TRANSFER_GAS_LIMIT,
        token_transfer: None,
    };

    sign_evm_tx(chain, from, plan, now_ms, funding).await
}

pub async fn build_spl_transfer_tx(
    from: &Principal,
    to_addr: &Pubkey,
    icp_amount: u128,
    funding: Funding,
) -> Result<SignedTransfer, String> {
    let (from_addr, from_ata, to_ata, amount, ixs) = STATE.with_borrow(|s| {
        if !s.svm_mint_verified && !matches!(funding, Funding::Verify) {
            return Err("SOL mint has not passed the supported-token checks".to_string());
        }
        let (mint_pubkey, decimals, token_program_id) = s.svm_token_address;
        if mint_pubkey == Pubkey::default()
            || ![crate::svm::TOKEN_PROGRAM, crate::svm::TOKEN_2022_PROGRAM]
                .contains(&token_program_id.to_string().as_str())
        {
            return Err("unsupported SOL token program".into());
        }

        let amount = convert_amount(icp_amount, s.token_decimals, decimals)?;
        if amount == 0 {
            return Err(format!(
                "amount {icp_amount} is too small for target token decimals {decimals}"
            ));
        }
        let amount: u64 = amount
            .try_into()
            .map_err(|_| format!("amount is too large: {}", amount))?;
        let from_addr = derive_svm_address(&s.ed25519_public_key, from)?;
        if &from_addr == to_addr {
            return Err("from and to cannot be the same".to_string());
        }

        let from_ata = get_associated_token_address(&from_addr, &mint_pubkey, &token_program_id);
        let to_ata = get_associated_token_address(to_addr, &mint_pubkey, &token_program_id);
        let ix0 = create_associated_token_account_idempotent(
            &from_addr,
            to_addr,
            &to_ata,
            &mint_pubkey,
            &token_program_id,
        );
        let ix = transfer_checked_instruction(
            &token_program_id,
            &from_ata,
            &mint_pubkey,
            &to_ata,
            &from_addr,
            &[],
            amount,
            decimals,
        );

        Ok::<_, String>((from_addr, from_ata, to_ata, amount, vec![ix0, ix]))
    })?;

    let client = svm_client();
    if funding == Funding::Verify {
        ensure_svm_providers_configured()?;
        charge_wallet_transfer(*from).await?;
    }
    if !matches!(funding, Funding::Payout { .. }) {
        let is_deposit_to_bridge = matches!(funding, Funding::Deposit(_));
        let skip_ata_check = is_deposit_to_bridge && BRIDGE_SOL_ATA_EXISTS.get();
        let to_ata_str = to_ata.to_string();
        let (lamports, tokens, to_ata_exists) = client
            .batch_spl_preflight(
                &from_addr.to_string(),
                &from_ata.to_string(),
                (!skip_ata_check).then_some(to_ata_str.as_str()),
            )
            .await
            .map_err(|err| format!("failed to read the balances of {from_addr}: {err}"))?;
        if is_deposit_to_bridge && to_ata_exists {
            BRIDGE_SOL_ATA_EXISTS.set(true);
        }
        if tokens < amount {
            return Err(format!(
                "address {from_addr} holds {tokens} token units, and the transfer needs {amount}"
            ));
        }
        let priority_fee = STATE.with_borrow(|s| s.sol_config.priority_fee_lamports());
        let base_fee = SOL_TX_FEE_LAMPORTS.saturating_add(priority_fee);
        let needed = if to_ata_exists {
            base_fee
        } else {
            let size = STATE.with_borrow(|s| s.svm_token_account_size);
            if size == 0 {
                return Err("create the recipient's token account before withdrawing a legacy mint with unsupported extensions".into());
            }
            base_fee.saturating_add(cached_sol_rent(&client, size).await?)
        };
        if lamports < needed {
            return Err(format!(
                "address {from_addr} holds {lamports} lamports, and the transaction needs {needed} for its fee{}",
                if to_ata_exists {
                    ""
                } else {
                    " and the recipient's new token account"
                }
            ));
        }
    }

    sign_svm_tx(client, from, from_addr, &ixs, funding).await
}

/// Packs up to `sol_config.batch_payout_max` finalized Solana payouts into ONE
/// multi-instruction Solana transaction (1 threshold Ed25519 signature, zero
/// custom Solana program). Dynamically enforces the 1,232-byte wire MTU.
pub async fn build_spl_batch_payout_tx(
    tasks: &mut [BridgeLog],
    run_generation: u64,
) -> Result<(SignedTransfer, usize), String> {
    if tasks.len() < 2 {
        return Err("Solana batch payout requires at least 2 tasks".into());
    }
    let bridge = crate::helper::canister_id();
    let (key_name, from_addr, from_ata, mint_pubkey, decimals, token_program_id, sol_config) =
        STATE.with_borrow(|s| {
            if !s.svm_mint_verified {
                return Err("SOL mint has not passed the supported-token checks".to_string());
            }
            let (mint_pubkey, decimals, token_program_id) = s.svm_token_address;
            if mint_pubkey == Pubkey::default()
                || ![crate::svm::TOKEN_PROGRAM, crate::svm::TOKEN_2022_PROGRAM]
                    .contains(&token_program_id.to_string().as_str())
            {
                return Err("unsupported SOL token program".into());
            }
            let from_addr = derive_svm_address(&s.ed25519_public_key, &bridge)?;
            let from_ata =
                get_associated_token_address(&from_addr, &mint_pubkey, &token_program_id);
            Ok::<_, String>((
                s.key_name.clone(),
                from_addr,
                from_ata,
                mint_pubkey,
                decimals,
                token_program_id,
                s.sol_config.clone(),
            ))
        })?;

    let client = svm_client();
    let blockhash = cached_sol_blockhash(&client)
        .await
        .map_err(|err| format!("failed to get latest blockhash, error: {err}"))?;
    let bh_hash = blockhash.to_hash()?;

    let mut legs: Vec<(Pubkey, Pubkey, u64)> = Vec::with_capacity(tasks.len());
    STATE.with_borrow(|s| {
        for task in tasks.iter() {
            let to_addr = match &task.to_addr {
                Some(addr) => {
                    Pubkey::from_str(addr).map_err(|_| format!("invalid SOL to_addr: {addr}"))?
                }
                None => derive_svm_address(&s.ed25519_public_key, &task.user)?,
            };
            if to_addr == from_addr {
                return Err("from and to cannot be the same".into());
            }
            let net = bridge_amount_after_fee(task.icp_amount, task.fee)?;
            let amt = convert_amount(net, s.token_decimals, decimals)?;
            if amt == 0 {
                return Err("SOL batch payout amount rounds to zero".into());
            }
            let amt: u64 = amt
                .try_into()
                .map_err(|_| format!("amount is too large: {amt}"))?;
            let to_ata = get_associated_token_address(&to_addr, &mint_pubkey, &token_program_id);
            legs.push((to_addr, to_ata, amt));
        }
        Ok::<_, String>(())
    })?;

    let build_message = |count: usize| -> Result<(Message, Vec<u8>), String> {
        let mut instructions = Vec::new();
        if sol_config.priority_fee_micro_lamports > 0 {
            let scaled_cu = sol_config
                .compute_unit_limit
                .saturating_mul(count as u32)
                .min(1_400_000);
            instructions.push(crate::svm::set_compute_unit_limit_instruction(scaled_cu));
            instructions.push(crate::svm::set_compute_unit_price_instruction(
                sol_config.priority_fee_micro_lamports,
            ));
        }
        let mut created_atas = BTreeSet::new();
        for &(to_addr, to_ata, amt) in &legs[..count] {
            if created_atas.insert(to_ata) {
                instructions.push(create_associated_token_account_idempotent(
                    &from_addr,
                    &to_addr,
                    &to_ata,
                    &mint_pubkey,
                    &token_program_id,
                ));
            }
            instructions.push(transfer_checked_instruction(
                &token_program_id,
                &from_ata,
                &mint_pubkey,
                &to_ata,
                &from_addr,
                &[],
                amt,
                decimals,
            ));
        }
        let leader_id = tasks[0].task_id;
        instructions.push(Instruction {
            program_id: crate::svm::MEMO_PROGRAM_ID,
            accounts: vec![],
            data: format!("1bridge:batch:{leader_id}:{count}").into_bytes(),
        });
        let message = Message::new_with_blockhash(&instructions, Some(&from_addr), &bh_hash);
        let msg = bincode::serialize(&message).map_err(|err| err.to_string())?;
        Ok((message, msg))
    };

    let mut chosen = tasks.len().min(usize::from(sol_config.batch_payout_max));
    let (message, msg) = loop {
        if chosen < 2 {
            return Err("Solana batch instructions exceed packet MTU".into());
        }
        let (message, msg) = build_message(chosen)?;
        if msg.len() + 65 <= 1_200 {
            break (message, msg);
        }
        chosen -= 1;
    };

    if !finalize_run_is_current(run_generation) {
        return Err("payout round was superseded".into());
    }
    for task in tasks[..chosen].iter() {
        let live =
            pending::get(task.task_id).ok_or_else(|| "payout task disappeared".to_string())?;
        ensure_task_reconciled(&live)?;
        if live.to_tx.is_some() || live.payout_attempt.is_some() {
            return Err("Solana batch task already claimed".into());
        }
    }
    let mut op_ids = Vec::with_capacity(chosen);
    for task in tasks[..chosen].iter_mut() {
        let op_id = payout_operation(task, run_generation)
            .map_err(|_| "payout operation unavailable".to_string())?
            .ok_or_else(|| "payout round was superseded".to_string())?;
        journal::prepare(
            op_id,
            journal::Request::Signature {
                scheme: "ed25519".into(),
                key_name: key_name.clone(),
                sender: bridge,
                message: msg.clone().into(),
                deadline: TxDeadline::BlockHeight(blockhash.last_valid_block_height),
                validity: Some(blockhash.clone().into()),
            },
        )?;
        journal::submit_signature(op_id, true, None)?;
        op_ids.push(op_id);
    }

    let sig =
        crate::schnorr::sign_with_schnorr_result(key_name, vec![bridge.as_slice().to_vec()], msg)
            .await
            .map_err(|e| {
                for &op_id in &op_ids {
                    journal::failed(op_id, e.message.clone(), e.ambiguous, false);
                }
                e.message
            })?;
    #[cfg(feature = "test-hooks")]
    crate::test_hooks::after_signature_reply();
    let signature: [u8; 64] = sig
        .try_into()
        .map_err(|_| "invalid signature length".to_string())?;
    let transaction = Transaction {
        message,
        signatures: vec![signature.into()],
    };
    let validity: SolValidity = blockhash.into();
    let transfer = SignedTransfer {
        tx: BridgeTx::Sol(false, signature.into()),
        meta: TxMeta {
            deadline: TxDeadline::BlockHeight(validity.last_valid_block_height),
            raw: Some(
                bincode::serialize(&transaction)
                    .map_err(|e| e.to_string())?
                    .into(),
            ),
            svm_validity: Some(validity),
        },
    };
    for &op_id in &op_ids {
        journal::record_signed(op_id, &transfer, signature.to_vec())?;
    }
    Ok((transfer, chosen))
}

pub async fn build_sol_transfer_tx(
    from: &Principal,
    to_addr: &Pubkey,
    sol_amount: u64,
    funding: Funding,
) -> Result<SignedTransfer, String> {
    if sol_amount == 0 {
        return Err("amount must be greater than 0".to_string());
    }

    let (from_addr, ixs) = STATE.with_borrow(|s| {
        let from_addr = derive_svm_address(&s.ed25519_public_key, from)?;
        if &from_addr == to_addr {
            return Err("from and to cannot be the same".to_string());
        }

        let ix = system_transfer_instruction(&from_addr, to_addr, sol_amount);
        Ok::<_, String>((from_addr, vec![ix]))
    })?;

    let client = svm_client();
    if funding == Funding::Verify {
        ensure_svm_providers_configured()?;
        charge_wallet_transfer(*from).await?;
    }
    if !matches!(funding, Funding::Payout { .. }) {
        let lamports = client.get_balance(&from_addr.to_string()).await?;
        let priority_fee = STATE.with_borrow(|s| s.sol_config.priority_fee_lamports());
        let needed = sol_amount
            .saturating_add(SOL_TX_FEE_LAMPORTS)
            .saturating_add(priority_fee);
        if lamports < needed {
            return Err(format!(
                "address {from_addr} holds {lamports} lamports, and the transfer needs {needed} with its fee"
            ));
        }
    }

    sign_svm_tx(client, from, from_addr, &ixs, funding).await
}

/// Attaches a recent blockhash and the signature of `from` to the planned
/// instructions, with `from_addr` — the address `from` derives to — as
/// the fee payer.
async fn sign_svm_tx(
    client: SvmClient<DefaultHttpOutcall>,
    from: &Principal,
    from_addr: Pubkey,
    ixs: &[Instruction],
    funding: Funding,
) -> Result<SignedTransfer, String> {
    let operation = signing_operation(funding)?;
    let (key_name, sol_config) = STATE.with_borrow(|s| (s.key_name.clone(), s.sol_config.clone()));
    let blockhash = cached_sol_blockhash(&client)
        .await
        .map_err(|err| format!("failed to get latest blockhash, error: {err}"))?;

    let message_id = operation.unwrap_or_else(pending::next_id);
    let mut instructions = Vec::with_capacity(ixs.len() + 3);
    if sol_config.priority_fee_micro_lamports > 0 {
        instructions.push(crate::svm::set_compute_unit_limit_instruction(
            sol_config.compute_unit_limit,
        ));
        instructions.push(crate::svm::set_compute_unit_price_instruction(
            sol_config.priority_fee_micro_lamports,
        ));
    }
    instructions.extend_from_slice(ixs);
    instructions.push(Instruction {
        program_id: crate::svm::MEMO_PROGRAM_ID,
        accounts: vec![],
        data: format!("1bridge:{message_id}").into_bytes(),
    });
    let message =
        Message::new_with_blockhash(&instructions, Some(&from_addr), &blockhash.to_hash()?);
    let msg = bincode::serialize(&message).map_err(|err| err.to_string())?;
    signing_run_current(funding)?;
    if let Some(id) = operation {
        journal::prepare(
            id,
            journal::Request::Signature {
                scheme: "ed25519".into(),
                key_name: key_name.clone(),
                sender: *from,
                message: msg.clone().into(),
                deadline: TxDeadline::BlockHeight(blockhash.last_valid_block_height),
                validity: Some(blockhash.clone().into()),
            },
        )?;
        journal::start_signature(id)?;
    }
    let sig =
        crate::schnorr::sign_with_schnorr_result(key_name, vec![from.as_slice().to_vec()], msg)
            .await
            .map_err(|e| {
                if let Some(id) = operation {
                    journal::failed(id, e.message.clone(), e.ambiguous, false);
                }
                e.message
            })?;
    #[cfg(feature = "test-hooks")]
    crate::test_hooks::after_signature_reply();
    let signature: [u8; 64] = sig
        .try_into()
        .map_err(|_| "invalid signature length".to_string())?;
    let transaction = Transaction {
        message,
        signatures: vec![signature.into()],
    };

    let validity: SolValidity = blockhash.into();
    let transfer = SignedTransfer {
        tx: BridgeTx::Sol(false, signature.into()),
        meta: TxMeta {
            deadline: TxDeadline::BlockHeight(validity.last_valid_block_height),
            raw: Some(
                bincode::serialize(&transaction)
                    .map_err(|e| e.to_string())?
                    .into(),
            ),
            svm_validity: Some(validity),
        },
    };
    if let Some(id) = operation {
        journal::record_signed(id, &transfer, signature.to_vec())?;
    }
    Ok(transfer)
}
