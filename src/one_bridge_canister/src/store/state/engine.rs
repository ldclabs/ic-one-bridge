use super::*;

struct TaskReport {
    outcome: Box<TaskOutcome>,
    baseline: (bool, bool, bool, bool),
    mined_hint: Option<(u64, u64)>,
    replicated_failure: bool,
}

pub(super) async fn finalize_bridging() {
    let started = now_ms();
    let available = STATE.with_borrow(|s| {
        finalize_lock_available(
            s.finalize_bridging_round.1,
            s.finalize_bridging_started_at,
            started,
        )
    });
    if !available {
        return;
    }
    if STATE.with_borrow(|s| !s.ledger_verified) {
        return;
    }
    if !pending::secondary_index_ready() || STATE.with_borrow(|s| !s.icp_collected_fees_migrated) {
        schedule_finalize(Duration::from_secs(3));
        return;
    }
    let operations = journal::open_ids_due(started, ROUND_RECOVERY_LIMIT);
    let tasks =
        pending::select_due_for_round(started, ROUND_TASK_LIMIT.saturating_sub(operations.len()));
    if tasks.is_empty() && operations.is_empty() {
        // A timer may have fired before a rescheduled task became due.
        STATE.with_borrow_mut(|s| {
            s.finalize_bridging_round.1 = false;
            s.finalize_bridging_started_at = 0;
        });
        next_finalize_run_generation();
        let next = match (pending::next_due(), journal::next_recovery_due(started)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(due) = next {
            schedule_finalize(Duration::from_millis(due.saturating_sub(started).max(1)));
        }
        return;
    }
    STATE.with_borrow_mut(|s| {
        s.finalize_bridging_round.1 = true;
        s.finalize_bridging_started_at = started;
    });
    let run_generation = next_finalize_run_generation();
    let _guard = RoundGuard {
        run_generation,
        task_ids: tasks.iter().map(|t| t.task_id).collect(),
    };
    // An independent watchdog exists before any external call, even with no
    // future ingress. Leases keep stalled tasks behind other ready work.
    schedule_finalize(Duration::from_millis(FINALIZE_BRIDGING_LOCK_TIMEOUT_MS));
    for task in &tasks {
        pending::update(task.task_id, |t| {
            t.next_poll_at = started.saturating_add(FINALIZE_BRIDGING_LOCK_TIMEOUT_MS)
        });
    }
    let context = FinalizeContext::new(&tasks);
    let (sol_batch_max, evm_routers) = STATE.with_borrow(|s| {
        let routers: HashMap<String, (Address, usize)> = s
            .evm_routers
            .iter()
            .filter_map(|(chain, cfg)| {
                let addr = Address::parse_checksummed(&cfg.router, None).ok()?;
                (cfg.batch_payout_max > 1)
                    .then_some((chain.clone(), (addr, usize::from(cfg.batch_payout_max))))
            })
            .collect();
        (usize::from(s.sol_config.batch_payout_max), routers)
    });

    let mut sol_batch_candidates: Vec<BridgeLog> = Vec::new();
    let mut evm_sign_by_chain: HashMap<String, Vec<BridgeLog>> = HashMap::new();
    let mut single_tasks: Vec<BridgeLog> = Vec::new();
    for task in tasks {
        let ready_fresh_payout = task.from_tx.is_finalized()
            && task.to_tx.is_none()
            && task.payout_attempt.is_none()
            && task.payout_resolution.is_none()
            && pending::reconciliation_error(&task).is_none();
        match &task.to {
            BridgeTarget::Sol
                if ready_fresh_payout && sol_batch_max > 1 && !is_batch_fallback(task.task_id) =>
            {
                sol_batch_candidates.push(task);
            }
            BridgeTarget::Evm(chain) if task.from_tx.is_finalized() && task.to_tx.is_none() => {
                evm_sign_by_chain
                    .entry(chain.clone())
                    .or_default()
                    .push(task);
            }
            _ => single_tasks.push(task),
        }
    }

    enum Job {
        Task(Box<BridgeLog>),
        SolBatch(Vec<BridgeLog>),
        EvmBatch(String, Address, Vec<BridgeLog>),
        EvmSignChain(Vec<BridgeLog>),
        Operation(u64),
    }
    enum Done {
        Tasks(Vec<TaskReport>),
        Operation(u64, Result<BridgeTx, String>),
    }

    let mut jobs: Vec<Job> = Vec::new();
    for task in single_tasks {
        jobs.push(Job::Task(Box::new(task)));
    }
    if sol_batch_candidates.len() >= 2 {
        for chunk in sol_batch_candidates.chunks(sol_batch_max) {
            if chunk.len() >= 2 {
                jobs.push(Job::SolBatch(chunk.to_vec()));
            } else {
                jobs.push(Job::Task(Box::new(chunk[0].clone())));
            }
        }
    } else {
        for task in sol_batch_candidates {
            jobs.push(Job::Task(Box::new(task)));
        }
    }
    for (chain, mut chain_tasks) in evm_sign_by_chain {
        if let Some(&(router, batch_max)) = evm_routers.get(&chain) {
            let mut batch: Vec<BridgeLog> = Vec::new();
            let mut seen_recipients: HashSet<Address> = HashSet::new();
            let mut singles: Vec<BridgeLog> = Vec::new();
            for task in chain_tasks.drain(..) {
                let eligible = task.payout_attempt.is_none()
                    && task.payout_resolution.is_none()
                    && pending::reconciliation_error(&task).is_none()
                    && !is_batch_fallback(task.task_id)
                    && batch.len() < batch_max;
                let recipient = if eligible {
                    STATE.with_borrow(|s| match &task.to_addr {
                        Some(addr) => parse_evm_address(addr).ok(),
                        None => derive_evm_address(&s.ecdsa_public_key, &task.user).ok(),
                    })
                } else {
                    None
                };
                if let Some(addr) = recipient
                    && seen_recipients.insert(addr)
                {
                    batch.push(task);
                } else {
                    singles.push(task);
                }
            }
            if batch.len() >= 2 {
                jobs.push(Job::EvmBatch(chain.clone(), router, batch));
            } else {
                singles.splice(0..0, batch);
            }
            if !singles.is_empty() {
                jobs.push(Job::EvmSignChain(singles));
            }
        } else if chain_tasks.len() == 1 {
            jobs.push(Job::Task(Box::new(chain_tasks.pop().unwrap())));
        } else if !chain_tasks.is_empty() {
            // Preserve ascending nonce broadcast order for pipelined single EVM payouts.
            jobs.push(Job::EvmSignChain(chain_tasks));
        }
    }
    for id in operations {
        jobs.push(Job::Operation(id));
    }

    use futures::StreamExt;
    let mut work = futures::stream::iter(jobs.into_iter().map(|job| {
        let context = context.clone();
        async move {
            match job {
                Job::Task(task) => {
                    let baseline = task_progress(&task);
                    let (outcome, mined_hint, replicated_failure) =
                        process_task(*task, now_ms(), context, run_generation).await;
                    Done::Tasks(vec![TaskReport {
                        outcome: Box::new(outcome),
                        baseline,
                        mined_hint,
                        replicated_failure,
                    }])
                }
                Job::EvmSignChain(chain_tasks) => {
                    let mut reports = Vec::with_capacity(chain_tasks.len());
                    for task in chain_tasks {
                        if !finalize_run_is_current(run_generation) {
                            break;
                        }
                        let baseline = task_progress(&task);
                        let (outcome, mined_hint, replicated_failure) =
                            process_task(task, now_ms(), context.clone(), run_generation).await;
                        reports.push(TaskReport {
                            outcome: Box::new(outcome),
                            baseline,
                            mined_hint,
                            replicated_failure,
                        });
                    }
                    Done::Tasks(reports)
                }
                Job::SolBatch(batch) => {
                    Done::Tasks(process_sol_batch(batch, now_ms(), context, run_generation).await)
                }
                Job::EvmBatch(chain, router, batch) => Done::Tasks(
                    process_evm_batch(&chain, router, batch, now_ms(), context, run_generation)
                        .await,
                ),
                Job::Operation(id) => Done::Operation(id, recover_operation(id).await),
            }
        }
    }))
    .buffer_unordered(ROUND_TASK_LIMIT);
    let mut has_error = false;
    let mut has_progress = false;
    let mut chain_errored: HashSet<String> = HashSet::new();
    let mut chain_progressed: HashSet<String> = HashSet::new();
    while let Some(done) = work.next().await {
        if !finalize_run_is_current(run_generation) {
            return;
        }
        match done {
            Done::Operation(id, result) => {
                let ok = result.is_ok();
                journal::record_recovery_result(id, ok, now_ms());
                has_error |= !ok;
                has_progress |= ok;
                if ok {
                    chain_progressed.insert("ICP".into());
                } else {
                    chain_errored.insert("ICP".into());
                }
            }
            Done::Tasks(reports) => {
                for TaskReport {
                    outcome,
                    baseline,
                    mined_hint,
                    replicated_failure,
                } in reports
                {
                    let abandon = matches!(outcome.as_ref(), TaskOutcome::Abandoned(_));
                    let mut task = (*outcome).into_log();
                    let Some(live) = pending::get(task.task_id) else {
                        continue;
                    };
                    task.payout_attempt = task.payout_attempt.or(live.payout_attempt);
                    task.ledger = task.ledger.or(live.ledger);
                    conclude_payout_attempt(&mut task, replicated_failure);

                    if task.has_transient_error() {
                        has_error = true;
                        if let Some(ec) = &task.error_chain {
                            chain_errored.insert(ec.name().to_string());
                        }
                    } else {
                        chain_progressed.insert(task.from.name().to_string());
                        if task.from_tx.is_finalized() {
                            chain_progressed.insert(task.to.name().to_string());
                        }
                    }
                    let current_progress = task_progress(&task);
                    let only_mined_flipped = baseline.0 == current_progress.0
                        && baseline.1 == current_progress.1
                        && !baseline.2
                        && current_progress.2
                        && baseline.3 == current_progress.3;
                    let progress = baseline != current_progress || abandon || task.stuck;
                    has_progress |= progress;
                    if abandon || task.is_finalized() {
                        clear_batch_fallback(task.task_id);
                        task.finalized_at = now_ms();
                        task.from_meta = None;
                        task.to_meta = None;
                        if !abandon {
                            task.error = None;
                            task.error_chain = None;
                            task.stuck = false;
                            task.payout_resolution = Some(PayoutResolution::Completed);
                            STATE.with_borrow_mut(|s| {
                                s.total_bridged_tokens =
                                    s.total_bridged_tokens.saturating_add(task.icp_amount);
                                s.total_collected_fees =
                                    s.total_collected_fees.saturating_add(task.fee);
                                if task.from == BridgeTarget::Icp {
                                    s.icp_collected_fees =
                                        s.icp_collected_fees.saturating_add(task.fee);
                                }
                            });
                            if let Some(id) = task.payout_attempt {
                                let _ = journal::completed(
                                    id,
                                    task.to_tx.clone().expect("finalized payout"),
                                );
                                journal::handled(id);
                            }
                            let _ = journal::completed(task.task_id, task.from_tx.clone());
                        } else {
                            journal::failed(
                                task.task_id,
                                task.error.clone().unwrap_or_default(),
                                false,
                                false,
                            );
                        }
                        journal::handled(task.task_id);
                        archive_task(&task).expect("archive task");
                    } else {
                        // Flipping `payout_mined` counts as round progress (clearing
                        // error counters) without resetting slow-finality chains back
                        // to 3-second polling!
                        task.poll_attempts = if progress && !only_mined_flipped {
                            0
                        } else {
                            task.poll_attempts.saturating_add(1)
                        };
                        let delay = if task.has_transient_error() {
                            error_backoff_secs(u64::from(task.poll_attempts).max(1))
                        } else {
                            chain_poll_delay_secs(&task, mined_hint, u64::from(task.poll_attempts))
                        };
                        task.next_poll_at = now_ms().saturating_add(delay * 1000);
                        pending::insert(&task);
                    }
                }
            }
        }
    }
    if !finalize_run_is_current(run_generation) {
        return;
    }
    let now = now_ms();
    let recovery_due = journal::next_recovery_due(now);
    let _operation_delay = STATE.with_borrow_mut(|s| {
        s.finalize_bridging_round = (s.finalize_bridging_round.0.saturating_add(1), false);
        s.finalize_bridging_started_at = 0;
        for chain in &chain_progressed {
            s.chain_error_rounds.remove(chain);
        }
        for chain in &chain_errored {
            if !chain_progressed.contains(chain) {
                let entry = s.chain_error_rounds.entry(chain.clone()).or_insert(0);
                *entry = entry.saturating_add(1);
            }
        }
        s.error_rounds = if has_error && !has_progress {
            s.error_rounds.saturating_add(1)
        } else {
            0
        };
        error_backoff_secs(s.error_rounds).max(3)
    });
    let next = match (pending::next_due(), recovery_due) {
        (Some(due), Some(rec)) => Some(due.min(rec)),
        (Some(due), None) => Some(due),
        (None, Some(rec)) => Some(rec),
        (None, None) => None,
    };
    clear_finalize_timer();
    if let Some(due) = next {
        schedule_finalize(Duration::from_millis(due.saturating_sub(now).max(1)));
    }
}

async fn process_sol_batch(
    mut batch: Vec<BridgeLog>,
    now_ms: u64,
    context: FinalizeContext,
    run_generation: u64,
) -> Vec<TaskReport> {
    if STATE.with_borrow(|s| !s.svm_mint_verified) && initialization::is_running() {
        return batch
            .into_iter()
            .map(|t| {
                let baseline = task_progress(&t);
                TaskReport {
                    outcome: Box::new(TaskOutcome::Retained(t)),
                    baseline,
                    mined_hint: None,
                    replicated_failure: false,
                }
            })
            .collect();
    }
    let baselines: Vec<_> = batch.iter().map(task_progress).collect();
    match transactions::build_spl_batch_payout_tx(&mut batch, run_generation).await {
        Ok((signed, included)) => {
            let tail = batch.split_off(included);
            let mut reports = Vec::with_capacity(included + tail.len());
            let mut any_claimed = false;
            for (mut task, baseline) in batch.into_iter().zip(baselines[..included].iter().copied())
            {
                match claim_pending_payout(run_generation, task.task_id, &signed, now_ms) {
                    PayoutClaim::Claimed => {
                        any_claimed = true;
                        record_payout(
                            &mut task,
                            signed.tx.clone(),
                            Some(signed.meta.clone()),
                            now_ms,
                        );
                        task.error = None;
                        task.error_chain = None;
                        task.stuck = false;
                    }
                    PayoutClaim::Existing(tx, meta) => {
                        record_payout(&mut task, tx, meta, now_ms);
                    }
                    PayoutClaim::RunSuperseded | PayoutClaim::TaskGone => {}
                    PayoutClaim::ReconciliationRequired(err) => {
                        let fault = payout_fault(&task, err);
                        apply_fault(&mut task, BridgeTarget::Sol, fault, now_ms);
                    }
                }
                reports.push(TaskReport {
                    outcome: Box::new(TaskOutcome::Retained(task)),
                    baseline,
                    mined_hint: None,
                    replicated_failure: false,
                });
            }
            if any_claimed && let Err(err) = broadcast_raw(&BridgeTarget::Sol, &signed.meta).await {
                let msg = format!("SOL: {err}");
                for report in &mut reports {
                    if let TaskOutcome::Retained(task) = report.outcome.as_mut()
                        && task.error.is_none()
                    {
                        let fault = payout_fault(task, msg.clone());
                        apply_fault(task, BridgeTarget::Sol, fault, now_ms);
                    }
                }
            }
            for task in tail {
                let baseline = task_progress(&task);
                let (outcome, mined_hint, replicated_failure) =
                    process_task(task, now_ms, context.clone(), run_generation).await;
                reports.push(TaskReport {
                    outcome: Box::new(outcome),
                    baseline,
                    mined_hint,
                    replicated_failure,
                });
            }
            reports
        }
        Err(err) => {
            // If no journal entries were opened (e.g. MTU / preflight), fall
            // back cleanly to individual tasks so one bad task never holds others.
            let any_started = batch.iter().any(|t| t.payout_attempt.is_some());
            if !any_started {
                let mut reports = Vec::with_capacity(batch.len());
                for task in batch {
                    mark_batch_fallback(task.task_id);
                    let baseline = task_progress(&task);
                    let (outcome, mined_hint, replicated_failure) =
                        process_task(task, now_ms, context.clone(), run_generation).await;
                    reports.push(TaskReport {
                        outcome: Box::new(outcome),
                        baseline,
                        mined_hint,
                        replicated_failure,
                    });
                }
                return reports;
            }
            let msg = format!("SOL: {err}");
            batch
                .into_iter()
                .zip(baselines)
                .map(|(mut task, baseline)| {
                    let fault = payout_fault(&task, msg.clone());
                    apply_fault(&mut task, BridgeTarget::Sol, fault, now_ms);
                    TaskReport {
                        outcome: Box::new(TaskOutcome::Retained(task)),
                        baseline,
                        mined_hint: None,
                        replicated_failure: false,
                    }
                })
                .collect()
        }
    }
}

async fn process_evm_batch(
    chain: &str,
    router: Address,
    mut batch: Vec<BridgeLog>,
    now_ms: u64,
    context: FinalizeContext,
    run_generation: u64,
) -> Vec<TaskReport> {
    let target = BridgeTarget::Evm(chain.to_string());
    let baselines: Vec<_> = batch.iter().map(task_progress).collect();
    match transactions::build_evm_batch_payout_tx(chain, router, &mut batch, now_ms, run_generation)
        .await
    {
        Ok(signed) => {
            let mut reports = Vec::with_capacity(batch.len());
            let mut any_claimed = false;
            for (mut task, baseline) in batch.into_iter().zip(baselines) {
                match claim_pending_payout(run_generation, task.task_id, &signed, now_ms) {
                    PayoutClaim::Claimed => {
                        any_claimed = true;
                        record_payout(
                            &mut task,
                            signed.tx.clone(),
                            Some(signed.meta.clone()),
                            now_ms,
                        );
                        task.error = None;
                        task.error_chain = None;
                        task.stuck = false;
                    }
                    PayoutClaim::Existing(tx, meta) => {
                        record_payout(&mut task, tx, meta, now_ms);
                    }
                    PayoutClaim::RunSuperseded | PayoutClaim::TaskGone => {}
                    PayoutClaim::ReconciliationRequired(err) => {
                        let fault = payout_fault(&task, err);
                        apply_fault(&mut task, target.clone(), fault, now_ms);
                    }
                }
                reports.push(TaskReport {
                    outcome: Box::new(TaskOutcome::Retained(task)),
                    baseline,
                    mined_hint: None,
                    replicated_failure: false,
                });
            }
            if any_claimed && let Err(err) = broadcast_raw(&target, &signed.meta).await {
                let msg = format!("{chain}: {err}");
                for report in &mut reports {
                    if let TaskOutcome::Retained(task) = report.outcome.as_mut()
                        && task.error.is_none()
                    {
                        let fault = payout_fault(task, msg.clone());
                        apply_fault(task, target.clone(), fault, now_ms);
                    }
                }
            }
            reports
        }
        Err(err) => {
            let any_started = batch.iter().any(|t| t.payout_attempt.is_some());
            if !any_started {
                let mut reports = Vec::with_capacity(batch.len());
                for task in batch {
                    let baseline = task_progress(&task);
                    let (outcome, mined_hint, replicated_failure) =
                        process_task(task, now_ms, context.clone(), run_generation).await;
                    reports.push(TaskReport {
                        outcome: Box::new(outcome),
                        baseline,
                        mined_hint,
                        replicated_failure,
                    });
                }
                return reports;
            }
            let msg = format!("{chain}: {err}");
            batch
                .into_iter()
                .zip(baselines)
                .map(|(mut task, baseline)| {
                    let fault = payout_fault(&task, msg.clone());
                    apply_fault(&mut task, target.clone(), fault, now_ms);
                    TaskReport {
                        outcome: Box::new(TaskOutcome::Retained(task)),
                        baseline,
                        mined_hint: None,
                        replicated_failure: false,
                    }
                })
                .collect()
        }
    }
}

fn apply_fault(task: &mut BridgeLog, chain: BridgeTarget, fault: TaskFault, now_ms: u64) {
    match fault {
        TaskFault::Transient(err) => {
            ic_cdk::api::debug_print(format!("finalize_tasks failed: {err}"));
            task.error = Some(crate::outcall::public_error(&err, &[]));
            task.error_chain = Some(chain);
            task.stuck = false;
        }
        TaskFault::Stuck(err) => {
            ic_cdk::api::debug_print(format!("bridging task is stuck: {err}"));
            task.error = Some(crate::outcall::public_error(&err, &[]));
            task.error_chain = Some(chain);
            task.stuck = true;
        }
        TaskFault::Abandon(err) => {
            task.error = Some(crate::outcall::public_error(&err, &[]));
            task.error_chain = Some(chain);
            task.stuck = false;
            task.finalized_at = now_ms;
        }
    }
}

/// Settles the journal of a payout attempt the round reached a verdict on.
/// An attempt that can never land, or whose signature the signer refused,
/// is closed and forgotten, and the task pays afresh.
fn conclude_payout_attempt(task: &mut BridgeLog, replicated_failure: bool) {
    let Some(id) = task.payout_attempt else {
        return;
    };
    let Some(entry) = journal::get(id) else {
        return;
    };
    if task.payout_resolution.is_none() && matches!(entry.phase, journal::Phase::Rejected(_)) {
        if journal::signature_refused(&entry) {
            // Nothing was signed, so nothing can land: close the intent,
            // and a later round signs afresh once the task's transient
            // error has backed off.
            journal::handled(id);
            task.payout_attempt = None;
            task.payout_started_at = 0;
            task.payout_mined = None;
        } else {
            task.payout_resolution = Some(PayoutResolution::Failed);
        }
    }
    match task.payout_resolution {
        Some(PayoutResolution::Expired) => {
            if let BridgeTarget::Evm(chain) = &task.to
                && let Some((at, cost)) = entry.gas_reservation
            {
                budget::refund_gas(chain, cost, at);
            }
            journal::failed(
                id,
                "transaction is provably expired or replaced".into(),
                false,
                false,
            );
            journal::handled(id);
            task.payout_attempt = None;
            task.payout_started_at = 0;
            task.payout_mined = None;
            task.payout_resolution = None;
        }
        Some(PayoutResolution::Failed) => {
            journal::failed(id, task.error.clone().unwrap_or_default(), false, false);
            journal::handled(id);
            if replicated_failure
                && entry.batch_payout
                && matches!(entry.phase, journal::Phase::Signed)
                && task.payout_in_flight()
            {
                // An on-chain revert verified via replicated subnet consensus is
                // atomic. Retire the shared transaction and retry each leg singly
                // so one invalid recipient cannot block the rest. When consensus
                // verification is disabled (`replicate_dead_payout_check = false`),
                // keep the task stuck for manual review to prevent single-replica
                // double-spend spoofing.
                mark_batch_fallback(task.task_id);
                task.to_tx = None;
                task.to_meta = None;
                task.payout_attempt = None;
                task.payout_started_at = 0;
                task.payout_mined = None;
                task.payout_resolution = None;
                task.error = None;
                task.error_chain = None;
                task.stuck = false;
            }
        }
        Some(PayoutResolution::Incomplete) => {
            journal::failed(id, task.error.clone().unwrap_or_default(), true, false);
        }
        _ => {}
    }
}

async fn recover_operation(id: u64) -> Result<BridgeTx, String> {
    let entry = journal::get(id).ok_or_else(|| "operation disappeared".to_string())?;
    run_operation(entry).await
}

async fn process_task(
    mut task: BridgeLog,
    now_ms: u64,
    context: FinalizeContext,
    run_generation: u64,
) -> (TaskOutcome, Option<(u64, u64)>, bool) {
    let mut mined_hint = None;
    let mut replicated_failure = false;
    let rt = async {
        ensure_task_reconciled(&task)
            .map_err(|error| (task.from.clone(), TaskFault::Stuck(error)))?;
        let was_deposit_final = task.from_tx.is_finalized();
        let from = task.from.clone();
        if !settle_deposit(&mut task, &context, now_ms, &mut mined_hint)
            .await
            .map_err(|e| (from, e))?
        {
            return Ok(());
        }
        if !finalize_run_is_current(run_generation) {
            return Ok(());
        }
        // If this deposit *just* finalized during a parallel poll, check
        // whether the destination EVM chain's nonce pipeline has room; if not,
        // commit the finalized deposit cleanly and send the payout next round.
        if !was_deposit_final
            && task.to_tx.is_none()
            && let BridgeTarget::Evm(chain) = &task.to
        {
            let window = STATE.with_borrow(|s| usize::from(s.chain_nonce_window(chain)));
            if pending::live_unmined_evm_count(chain, Some(task.task_id)) >= window {
                return Ok(());
            }
        }
        let to = task.to.clone();
        settle_payout(
            &mut task,
            &context,
            now_ms,
            run_generation,
            &mut mined_hint,
            &mut replicated_failure,
        )
        .await
        .map_err(|e| (to, e))
    }
    .await;

    let outcome = match rt {
        Ok(()) => {
            task.error = None;
            task.error_chain = None;
            task.stuck = false;
            TaskOutcome::Retained(task)
        }
        Err((chain, TaskFault::Transient(err))) => {
            ic_cdk::api::debug_print(format!("finalize_tasks failed: {err}"));
            task.error = Some(crate::outcall::public_error(&err, &[]));
            task.error_chain = Some(chain);
            task.stuck = false;
            TaskOutcome::Retained(task)
        }
        Err((chain, TaskFault::Stuck(err))) => {
            ic_cdk::api::debug_print(format!("bridging task is stuck: {err}"));
            task.error = Some(crate::outcall::public_error(&err, &[]));
            task.error_chain = Some(chain);
            task.stuck = true;
            TaskOutcome::Retained(task)
        }
        Err((chain, TaskFault::Abandon(err))) => {
            if task.payout_may_execute() {
                task.error = Some(format!(
                    "{}: deposit failed but a payout may still execute; reconcile both chains",
                    chain.name()
                ));
                task.error_chain = Some(chain);
                task.stuck = true;
                return (TaskOutcome::Retained(task), mined_hint, replicated_failure);
            }

            task.error = Some(crate::outcall::public_error(&err, &[]));
            task.error_chain = Some(chain);
            task.stuck = false;
            task.finalized_at = now_ms;
            task.from_meta = None;
            TaskOutcome::Abandoned(task)
        }
    };
    (outcome, mined_hint, replicated_failure)
}

/// Advances the incoming side of a task and tells whether its deposit is
/// in.
async fn settle_deposit(
    task: &mut BridgeLog,
    context: &FinalizeContext,
    now_ms: u64,
    mined_hint: &mut Option<(u64, u64)>,
) -> Result<bool, TaskFault> {
    let replicate_final =
        STATE.with_borrow(|s| s.security_config.should_replicate_deposit(task.icp_amount));
    match (task.from.clone(), task.from_tx.clone()) {
        (BridgeTarget::Evm(chain), BridgeTx::Evm(false, hash)) => {
            let tx_hash: TxHash = (*hash).into();
            let user = task.user;
            let status = check_evm_tx(
                context,
                &chain,
                &tx_hash,
                || evm_address(&user),
                task.from_meta.as_ref(),
                task.created_at,
                now_ms,
                replicate_final,
                false,
            )
            .await
            .map_err(|err| err.into_fault(&chain))?;
            match status {
                TxStatus::Confirmed(receipt) => {
                    verify_evm_deposit(&chain, task, &receipt)?;
                    task.from_tx = BridgeTx::Evm(true, hash);
                    task.from_meta = None;
                    Ok(true)
                }
                TxStatus::Mined {
                    block_number,
                    chain_height,
                } => {
                    *mined_hint = Some((block_number, chain_height));
                    Ok(false)
                }
                TxStatus::Pending { seen } => {
                    if !seen {
                        rebroadcast(&task.from, task.from_meta.as_ref(), task.created_at, now_ms)
                            .await;
                    }
                    Ok(false)
                }
                TxStatus::Failed { reason, .. } | TxStatus::Dead(reason) => {
                    Err(TaskFault::Abandon(format!(
                        "{chain}: incoming transaction {tx_hash} {reason}, nothing was received"
                    )))
                }
            }
        }
        (BridgeTarget::Sol, BridgeTx::Sol(false, signature)) => {
            let status = check_sol_tx(
                context,
                &signature,
                task.from_meta.as_ref(),
                task.created_at,
                now_ms,
                replicate_final,
                false,
            )
            .await
            .map_err(|err| err.into_fault("SOL"))?;
            match status {
                TxStatus::Confirmed(()) => {
                    task.from_tx = BridgeTx::Sol(true, signature);
                    task.from_meta = None;
                    Ok(true)
                }
                TxStatus::Mined { .. } => Ok(false),
                TxStatus::Pending { seen } => {
                    if !seen {
                        rebroadcast(&task.from, task.from_meta.as_ref(), task.created_at, now_ms)
                            .await;
                    }
                    Ok(false)
                }
                TxStatus::Failed { reason, .. } | TxStatus::Dead(reason) => {
                    Err(TaskFault::Abandon(format!(
                        "SOL: incoming transaction {reason}, nothing was received"
                    )))
                }
            }
        }
        _ => Ok(true),
    }
}

/// Checks that a confirmed deposit transaction delivered the amount the
/// task claims: a successful status only says the call did not revert,
/// and a token that returns `false` instead, or takes a fee on transfer,
/// would otherwise be credited in full.
fn verify_evm_deposit(
    chain: &str,
    task: &BridgeLog,
    receipt: &EvmReceipt,
) -> Result<(), TaskFault> {
    let (token, expected, bridge_addr, user_addr) = STATE
        .with_borrow(|s| {
            let (contract, decimals, _) = s
                .evm_token_contracts
                .get(chain)
                .ok_or_else(|| format!("chain {chain} not found"))?;
            let value = convert_amount(task.icp_amount, s.token_decimals, *decimals)?;
            let user_addr = derive_evm_address(&s.ecdsa_public_key, &task.user)?;
            Ok::<_, String>((*contract, U256::from(value), s.evm_address, user_addr))
        })
        .map_err(|err| TaskFault::Transient(format!("{chain}: {err}")))?;

    let delivered = receipt.transferred(&token, &user_addr, &bridge_addr);
    if delivered == expected {
        Ok(())
    } else {
        Err(TaskFault::Stuck(format!(
            "{chain}: incoming transaction {} delivered {delivered} token units to the bridge where {expected} were expected; an administrator must settle this task",
            receipt.transaction_hash
        )))
    }
}

fn verify_evm_payout(chain: &str, task: &BridgeLog, receipt: &EvmReceipt) -> Result<(), TaskFault> {
    let (token, expected, bridge, recipient) = STATE
        .with_borrow(|s| {
            let (token, decimals, _) = s
                .evm_token_contracts
                .get(chain)
                .ok_or_else(|| "unknown chain".to_string())?;
            let recipient = match &task.to_addr {
                Some(addr) => parse_evm_address(addr)?,
                None => derive_evm_address(&s.ecdsa_public_key, &task.user)?,
            };
            let amount = bridge_amount_after_fee(task.icp_amount, task.fee)?;
            Ok::<_, String>((
                *token,
                U256::from(convert_amount(amount, s.token_decimals, *decimals)?),
                s.evm_address,
                recipient,
            ))
        })
        .map_err(|e| TaskFault::Stuck(format!("{chain}: {e}")))?;
    let delivered = receipt.transferred(&token, &bridge, &recipient);
    if delivered != expected {
        return Err(TaskFault::Stuck(format!(
            "{chain}: payout delivered {delivered} units, expected {expected}; reconcile the remaining debt before retrying"
        )));
    }
    Ok(())
}

/// Records a payout on the task. The metadata is missing on payouts recorded
/// by a version that did not keep it.
fn record_payout(task: &mut BridgeLog, tx: BridgeTx, meta: Option<TxMeta>, now_ms: u64) {
    task.to_tx = Some(tx);
    task.to_meta = meta;
    task.payout_mined = None;
    if task.payout_started_at == 0 {
        task.payout_started_at = now_ms;
    }
}

/// Drops a payout that can never land, so the next round pays afresh.
fn drop_dead_payout(task: &mut BridgeLog) {
    task.payout_resolution = Some(PayoutResolution::Expired);
    task.payout_mined = None;
    task.to_tx = None;
    task.to_meta = None;
}

/// When the payout was first handed to a chain, for the grace period
/// before a missing payout is chased.
fn payout_since(task: &BridgeLog) -> u64 {
    if task.payout_started_at > 0 {
        task.payout_started_at
    } else {
        task.created_at
    }
}

/// Pays out a task whose deposit is in, or advances the payout it has
/// already made.
async fn settle_payout(
    task: &mut BridgeLog,
    context: &FinalizeContext,
    now_ms: u64,
    run_generation: u64,
    mined_hint: &mut Option<(u64, u64)>,
    replicated_failure: &mut bool,
) -> Result<(), TaskFault> {
    let replicate_dead = STATE.with_borrow(|s| s.security_config.replicate_dead_payout_check);
    match (task.to.clone(), task.to_tx.clone()) {
        (BridgeTarget::Icp, None) => {
            let to = match &task.to_addr {
                Some(addr) => {
                    Principal::from_text(addr).map_err(|e| TaskFault::Stuck(e.to_string()))?
                }
                None => task.user,
            };
            let amount =
                bridge_amount_after_fee(task.icp_amount, task.fee).map_err(TaskFault::Stuck)?;
            if task.payout_started_at > 0 && task.payout_attempt.is_none() {
                return Err(TaskFault::Stuck("ICP: legacy payout outcome needs ledger reconciliation before a fresh dedup key can be created".into()));
            }
            let Some(id) = payout_operation(task, run_generation)? else {
                return Ok(());
            };
            let entry = journal::get(id)
                .ok_or_else(|| TaskFault::Stuck("missing payout operation".into()))?;
            if entry.request.is_none() {
                let ledger = task
                    .ledger
                    .unwrap_or_else(|| STATE.with_borrow(|s| s.token_ledger));
                journal::prepare(
                    id,
                    journal::Request::Transfer {
                        ledger,
                        args: TransferArg {
                            from_subaccount: None,
                            to: Account {
                                owner: to,
                                subaccount: None,
                            },
                            // The ledger charges its current fee, so a fee
                            // change cannot reject the persisted request.
                            fee: None,
                            created_at_time: Some(entry.created_at.saturating_mul(1_000_000)),
                            memo: Some(journal::memo(id)),
                            amount: amount.into(),
                        },
                    },
                )?;
            }
            match journal::execute(id).await {
                Ok(tx) => {
                    task.to_tx = Some(tx);
                    task.payout_resolution = Some(PayoutResolution::Completed);
                    Ok(())
                }
                Err(error) => Err(payout_fault(task, error)),
            }
        }
        (BridgeTarget::Sol, None)
            if STATE.with_borrow(|s| !s.svm_mint_verified) && initialization::is_running() =>
        {
            // Post-upgrade mint verification is still in flight; defer without
            // marking SOL with a spurious transient error.
            Ok(())
        }
        (BridgeTarget::Evm(_) | BridgeTarget::Sol, None) => {
            send_payout(task, now_ms, run_generation).await
        }
        (BridgeTarget::Evm(chain), Some(BridgeTx::Evm(false, hash))) => {
            let tx_hash: TxHash = (*hash).into();
            let sender = STATE.with_borrow(|s| s.evm_address);
            let since = payout_since(task);
            let status = check_evm_tx(
                context,
                &chain,
                &tx_hash,
                || Ok(sender),
                task.to_meta.as_ref(),
                since,
                now_ms,
                false,
                replicate_dead,
            )
            .await
            .map_err(|err| err.into_fault(&chain))?;
            match status {
                TxStatus::Confirmed(receipt) => {
                    if let Some(TxMeta {
                        deadline: TxDeadline::Nonce(payout_nonce),
                        ..
                    }) = task.to_meta
                    {
                        // A finalized bridge payout strictly proves every earlier
                        // bridge nonce (including any prior router approval) is final.
                        STATE.with_borrow_mut(|s| {
                            if let Some(approval) = s.pending_router_approvals.get(&chain)
                                && matches!(
                                    approval.transfer.meta.deadline,
                                    TxDeadline::Nonce(n) if n < payout_nonce
                                )
                            {
                                s.pending_router_approvals.remove(&chain);
                            }
                        });
                    }
                    task.payout_resolution = Some(PayoutResolution::Incomplete);
                    task.payout_mined = None;
                    verify_evm_payout(&chain, task, &receipt)?;
                    task.payout_resolution = Some(PayoutResolution::Completed);
                    task.to_tx = Some(BridgeTx::Evm(true, hash));
                    task.to_meta = None;
                    Ok(())
                }
                // Its nonce is spent: the next payout on this chain may be
                // signed while this one waits to finalize.
                TxStatus::Mined {
                    block_number,
                    chain_height,
                } => {
                    task.payout_mined = Some(true);
                    *mined_hint = Some((block_number, chain_height));
                    Ok(())
                }
                TxStatus::Pending { seen } => {
                    // Reclaim the chain's nonce reservation if the mining block
                    // was reorged out before finality.
                    task.payout_mined = None;
                    if !seen {
                        rebroadcast(&task.to, task.to_meta.as_ref(), since, now_ms).await;
                    }
                    Ok(())
                }
                TxStatus::Failed { reason, replicated } => {
                    *replicated_failure = replicated;
                    mark_batch_fallback(task.task_id);
                    task.payout_resolution = Some(PayoutResolution::Failed);
                    task.payout_mined = None;
                    Err(TaskFault::Stuck(format!(
                        "{chain}: outgoing transaction {tx_hash} {reason}; retry or close this task"
                    )))
                }
                // It can never land, so a fresh one cannot pay twice. Retry
                // individually next round if it came from a batch.
                TxStatus::Dead(reason) => {
                    mark_batch_fallback(task.task_id);
                    ic_cdk::api::debug_print(format!(
                        "{chain}: outgoing transaction {tx_hash} {reason}; it is rebuilt next round"
                    ));
                    drop_dead_payout(task);
                    Ok(())
                }
            }
        }
        (BridgeTarget::Sol, Some(BridgeTx::Sol(false, signature))) => {
            let since = payout_since(task);
            let status = check_sol_tx(
                context,
                &signature,
                task.to_meta.as_ref(),
                since,
                now_ms,
                false,
                replicate_dead,
            )
            .await
            .map_err(|err| err.into_fault("SOL"))?;
            match status {
                TxStatus::Confirmed(()) => {
                    task.payout_resolution = Some(PayoutResolution::Completed);
                    task.to_tx = Some(BridgeTx::Sol(true, signature));
                    task.to_meta = None;
                    Ok(())
                }
                TxStatus::Mined { .. } => Ok(()),
                TxStatus::Pending { seen } => {
                    if !seen {
                        rebroadcast(&task.to, task.to_meta.as_ref(), since, now_ms).await;
                    }
                    Ok(())
                }
                TxStatus::Failed { reason, replicated } => {
                    *replicated_failure = replicated;
                    mark_batch_fallback(task.task_id);
                    task.payout_resolution = Some(PayoutResolution::Failed);
                    Err(TaskFault::Stuck(format!(
                        "SOL: outgoing transaction {reason}; retry or close this task"
                    )))
                }
                TxStatus::Dead(reason) => {
                    mark_batch_fallback(task.task_id);
                    ic_cdk::api::debug_print(format!(
                        "SOL: outgoing transaction {reason}; it is rebuilt next round"
                    ));
                    drop_dead_payout(task);
                    Ok(())
                }
            }
        }
        _ => Ok(()),
    }
}

/// Sends the payout of a task whose deposit is in.
///
/// A transfer its intent already signed is sent as it is; otherwise a fresh
/// one is signed. It is recorded on the task before it is handed to a
/// provider, so a broadcast whose outcome is unknown is never signed again.
/// A claim that finds the slot taken, the round superseded or the task gone
/// sends nothing, see [`PayoutClaim`].
async fn send_payout(
    task: &mut BridgeLog,
    now_ms: u64,
    run_generation: u64,
) -> Result<(), TaskFault> {
    let recorded = pending::get(task.task_id)
        .and_then(|live| live.payout_attempt)
        .and_then(journal::get)
        .and_then(|entry| entry.signed);
    let signed = match recorded {
        Some(signed) => SignedTransfer::from(signed),
        None => sign_payout(task, now_ms, run_generation).await?,
    };
    match claim_pending_payout(run_generation, task.task_id, &signed, now_ms) {
        PayoutClaim::Claimed => {}
        PayoutClaim::Existing(tx, meta) => {
            record_payout(task, tx, meta, now_ms);
            return Ok(());
        }
        PayoutClaim::RunSuperseded | PayoutClaim::TaskGone => return Ok(()),
        PayoutClaim::ReconciliationRequired(error) => return Err(payout_fault(task, error)),
    }
    let SignedTransfer { tx, meta } = signed;
    record_payout(task, tx, Some(meta.clone()), now_ms);
    broadcast_raw(&task.to, &meta)
        .await
        .map_err(|err| payout_fault(task, format!("{}: {err}", task.to.name())))
}

/// Signs a fresh payout transfer to the task's destination.
async fn sign_payout(
    task: &BridgeLog,
    now_ms: u64,
    run_generation: u64,
) -> Result<SignedTransfer, TaskFault> {
    let chain = task.to.name();
    let amount = bridge_amount_after_fee(task.icp_amount, task.fee).map_err(TaskFault::Stuck)?;
    let funding = Funding::Payout {
        task_id: task.task_id,
        run_generation,
    };
    let bridge = crate::helper::canister_id();
    let signed = match &task.to {
        BridgeTarget::Evm(chain) => {
            let to = match &task.to_addr {
                Some(addr) => parse_evm_address(addr)
                    .map_err(|err| TaskFault::Stuck(format!("{chain}: {err}")))?,
                None => evm_address(&task.user)
                    .map_err(|err| TaskFault::Transient(format!("{chain}: {err}")))?,
            };
            build_erc20_transfer_tx(chain, &bridge, &to, amount, now_ms, funding).await
        }
        BridgeTarget::Sol => {
            let to = match &task.to_addr {
                Some(addr) => Pubkey::from_str(addr).map_err(|_| {
                    TaskFault::Stuck(format!("SOL: invalid to_addr address: {addr}"))
                })?,
                None => svm_address(&task.user)
                    .map_err(|err| TaskFault::Transient(format!("SOL: {err}")))?,
            };
            build_spl_transfer_tx(&bridge, &to, amount, funding).await
        }
        BridgeTarget::Icp => {
            return Err(TaskFault::Stuck("ICP payouts are ledger transfers".into()));
        }
    };
    signed.map_err(|err| payout_fault(task, format!("{chain}: {err}")))
}

/// Where an EVM transaction sent by `sender` has got to.
///
/// A transaction no provider has is not necessarily still coming: once
/// the sender's nonce has moved past the one it spends, it has been
/// replaced and can never be mined. See [`EvmClient::replaced`] for how
/// that is established without mistaking a provider's lag for it. The
/// sender is only worked out for that check.
#[allow(clippy::too_many_arguments)]
async fn check_evm_tx(
    context: &FinalizeContext,
    chain: &str,
    tx_hash: &TxHash,
    sender: impl FnOnce() -> Result<Address, String>,
    meta: Option<&TxMeta>,
    since_ms: u64,
    now_ms: u64,
    replicate_final: bool,
    replicate_dead: bool,
) -> Result<TxStatus<EvmReceipt>, TxCheckError> {
    let client = evm_client(chain)?;
    let raw_hash: [u8; 32] = (*tx_hash).into();
    let cached = get_cached_mined_receipt(chain, raw_hash);
    let receipt = match cached {
        Some(receipt) => Some(receipt),
        None => context
            .evm_receipt(chain, tx_hash, &client)
            .await
            .map_err(|err| format!("failed to get transaction receipt, error: {err}"))?,
    };

    match receipt {
        Some(receipt) if receipt.transaction_hash == *tx_hash => {
            let Some(block_number) = receipt.block_number() else {
                return Ok(TxStatus::Pending { seen: true });
            };
            let (confirmed, chain_height) = if client.max_confirmations == 0 {
                let height = context
                    .evm_block_number(chain, BlockTag::Finalized, &client)
                    .await
                    .map_err(|err| format!("failed to get finalized block, error: {err}"))?;
                (height >= block_number, height)
            } else {
                let height = context
                    .evm_block_number(chain, BlockTag::Latest, &client)
                    .await
                    .map_err(|err| format!("failed to get block number, error: {err}"))?;
                (
                    height.saturating_sub(block_number) >= client.max_confirmations,
                    height,
                )
            };
            if !confirmed {
                if receipt.block_hash.is_some() {
                    cache_mined_receipt(chain, raw_hash, receipt);
                }
                return Ok(TxStatus::Mined {
                    block_number,
                    chain_height,
                });
            }
            let did_replicate = replicate_final || (replicate_dead && !receipt.succeeded());
            if did_replicate {
                let required_height = if client.max_confirmations == 0 {
                    block_number
                } else {
                    block_number.saturating_add(client.max_confirmations)
                };
                // Run the three consensus-backed finality checks concurrently and
                // skip the redundant non-replicated canonical header fetch.
                let (rep_receipt, rep_height, rep_canonical) = futures::join!(
                    client.get_transaction_receipt_replicated(tx_hash),
                    client
                        .height_at_least_replicated(required_height, client.max_confirmations == 0),
                    client.receipt_is_canonical_replicated(&receipt),
                );
                let rep_receipt =
                    rep_receipt.map_err(|err| format!("replicated receipt check failed: {err}"))?;
                if rep_receipt.as_ref() != Some(&receipt) {
                    evict_mined_receipt(chain, raw_hash);
                    return Ok(TxStatus::Pending { seen: true });
                }
                if !rep_height? {
                    return Ok(TxStatus::Mined {
                        block_number,
                        chain_height,
                    });
                }
                if !rep_canonical? {
                    evict_mined_receipt(chain, raw_hash);
                    clear_evm_caches(chain);
                    return Ok(TxStatus::Pending { seen: true });
                }
            } else if !client.receipt_is_canonical(&receipt).await? {
                evict_mined_receipt(chain, raw_hash);
                clear_evm_caches(chain);
                return Ok(TxStatus::Pending { seen: true });
            }
            evict_mined_receipt(chain, raw_hash);
            Ok(if receipt.succeeded() {
                TxStatus::Confirmed(receipt)
            } else {
                TxStatus::Failed {
                    reason: "reverted on chain".to_string(),
                    replicated: did_replicate,
                }
            })
        }
        _ => {
            evict_mined_receipt(chain, raw_hash);
            if now_ms.saturating_sub(since_ms) >= ABSENCE_PROOF_WINDOW_MS {
                return Err(TxCheckError::Reconcile("transaction history is too old for automatic absence proofs; reconcile or recheck it".into()));
            }
            if now_ms.saturating_sub(since_ms) >= UNSEEN_TX_GRACE_MS
                && let Some(TxMeta {
                    deadline: TxDeadline::Nonce(nonce),
                    ..
                }) = meta
            {
                let addr = sender()?;
                if client.replaced(&addr, *nonce, tx_hash).await?
                    && (!replicate_dead
                        || client
                            .replaced_with_replication(&addr, *nonce, tx_hash, true)
                            .await?)
                {
                    return Ok(TxStatus::Dead(format!(
                        "was replaced: nonce {nonce} was spent by another transaction"
                    )));
                }
            }
            Ok(TxStatus::Pending { seen: false })
        }
    }
}

/// Where a Solana transaction has got to.
async fn check_sol_tx(
    context: &FinalizeContext,
    signature: &[u8; 64],
    meta: Option<&TxMeta>,
    since_ms: u64,
    now_ms: u64,
    replicate_final: bool,
    replicate_dead: bool,
) -> Result<TxStatus<()>, TxCheckError> {
    let client = svm_client();
    let signature = SvmSignature::from(*signature).to_string();
    let status = context.sol_status(&signature, &client).await?;

    match status {
        SolTxStatus::Finalized => {
            if replicate_final {
                let rep = client
                    .get_signature_status_replicated(&signature, 0)
                    .await
                    .map_err(|err| format!("replicated signature check failed: {err}"))?;
                if rep != SolTxStatus::Finalized {
                    return Ok(TxStatus::Pending { seen: true });
                }
            }
            Ok(TxStatus::Confirmed(()))
        }
        SolTxStatus::Failed(err) => {
            let did_replicate = replicate_final || replicate_dead;
            if did_replicate
                && !matches!(
                    client
                        .get_signature_status_replicated(&signature, 0)
                        .await?,
                    SolTxStatus::Failed(_)
                )
            {
                return Ok(TxStatus::Pending { seen: true });
            }
            Ok(TxStatus::Failed {
                reason: format!("failed on chain: {err}"),
                replicated: did_replicate,
            })
        }
        SolTxStatus::Landed => Ok(TxStatus::Pending { seen: true }),
        SolTxStatus::Unknown => {
            if now_ms.saturating_sub(since_ms) >= ABSENCE_PROOF_WINDOW_MS {
                return Err(TxCheckError::Reconcile("transaction history is too old for automatic absence proofs; reconcile or recheck it".into()));
            }
            if now_ms.saturating_sub(since_ms) >= UNSEEN_TX_GRACE_MS
                && let Some(validity) = meta.and_then(|m| m.svm_validity.as_ref())
                && let Some(observed_slot) =
                    client.expired_observed_slot(&signature, validity).await?
                && (!replicate_dead
                    || client
                        .expired_replicated(&signature, validity, observed_slot)
                        .await?)
            {
                return Ok(TxStatus::Dead(
                    "expired: two finalized views reject its recorded blockhash".to_string(),
                ));
            }
            Ok(TxStatus::Pending { seen: false })
        }
    }
}

/// Hands a signed transaction no provider has seen to the providers again.
/// Best effort: a provider that already has it answers with an error, and
/// one that is down is tried again next round.
async fn rebroadcast(target: &BridgeTarget, meta: Option<&TxMeta>, since_ms: u64, now_ms: u64) {
    if now_ms.saturating_sub(since_ms) < UNSEEN_TX_GRACE_MS {
        return;
    }
    let Some(meta) = meta.filter(|meta| meta.raw.is_some()) else {
        return;
    };
    if let Err(err) = broadcast_raw(target, meta).await {
        ic_cdk::api::debug_print(format!("{}: re-broadcast failed: {err}", target.name()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pending ICP→ETH task with a payout attempt whose `request` the
    /// other side refused, cleanly or with an unknown outcome.
    fn attempt(seed: u64, request: journal::Request, ambiguous: bool) -> (BridgeLog, u64) {
        STATE.with_borrow_mut(|s| s.icp_collected_fees_migrated = true);
        let mut task = crate::store::tests::log(
            Principal::from_slice(&[61]),
            BridgeTarget::Icp,
            BridgeTarget::Evm("ETH".into()),
            BridgeTx::Icp(true, seed),
        );
        task.task_id = pending::next_id();
        pending::insert(&task);
        let entry = journal::create(task.user, journal::Purpose::Payout(task.task_id), now_ms());
        pending::update(task.task_id, |t| {
            t.payout_attempt = Some(entry.id);
            t.payout_started_at = entry.created_at;
        });
        let signature = matches!(request, journal::Request::Signature { .. });
        journal::prepare(entry.id, request).unwrap();
        if signature {
            journal::start_signature(entry.id).unwrap();
        }
        journal::failed(entry.id, "request refused".into(), ambiguous, false);
        (pending::get(task.task_id).unwrap(), entry.id)
    }

    fn signature() -> journal::Request {
        journal::Request::Signature {
            scheme: "ecdsa".into(),
            key_name: "test_key_1".into(),
            sender: Principal::from_slice(&[61]),
            message: vec![1; 32].into(),
            deadline: TxDeadline::Nonce(3),
            validity: None,
        }
    }

    #[test]
    fn batch_expiry_refunds_the_original_reservation_once_and_reverts_retry_singly() {
        let at = now_ms();
        budget::reserve_gas("ETH", 900, at, 1_000).unwrap();
        for (i, resolution) in [
            PayoutResolution::Expired,
            PayoutResolution::Expired,
            PayoutResolution::Failed,
        ]
        .into_iter()
        .enumerate()
        {
            let mut task = crate::store::tests::log(
                Principal::from_slice(&[42]),
                BridgeTarget::Icp,
                BridgeTarget::Evm("ETH".into()),
                BridgeTx::Icp(true, i as u64),
            );
            task.task_id = pending::next_id();
            let mut op = journal::create(task.user, journal::Purpose::Payout(task.task_id), at);
            op.phase = journal::Phase::Signed;
            op.batch_payout = true;
            op.gas_reservation = match i {
                0 => Some((at, 200)),
                2 => Some((at, 300)),
                _ => None,
            };
            journal::put(&mut op);
            task.payout_attempt = Some(op.id);
            task.payout_resolution = Some(resolution);
            if resolution == PayoutResolution::Failed {
                task.to_tx = Some(BridgeTx::Evm(false, [42; 32].into()));
                task.stuck = true;
            }
            conclude_payout_attempt(&mut task, true);
            assert!(journal::get(op.id).unwrap().handled);
            assert!(task.to_tx.is_none() && task.payout_attempt.is_none() && !task.stuck);
            if resolution == PayoutResolution::Failed {
                assert!(is_batch_fallback(task.task_id));
            }
        }
        assert!(budget::reserve_gas("ETH", 301, at, 1_000).is_err());
        assert!(budget::reserve_gas("ETH", 300, at, 1_000).is_ok());

        // Without replicated verification, a reverted batch payout MUST stay stuck
        // for administrator review instead of auto-retrying (prevents single-replica double-spend).
        let mut unverified = crate::store::tests::log(
            Principal::from_slice(&[43]),
            BridgeTarget::Icp,
            BridgeTarget::Evm("ETH".into()),
            BridgeTx::Icp(true, 99),
        );
        unverified.task_id = pending::next_id();
        let mut op = journal::create(
            unverified.user,
            journal::Purpose::Payout(unverified.task_id),
            at,
        );
        op.phase = journal::Phase::Signed;
        op.batch_payout = true;
        journal::put(&mut op);
        unverified.payout_attempt = Some(op.id);
        unverified.payout_resolution = Some(PayoutResolution::Failed);
        unverified.to_tx = Some(BridgeTx::Evm(false, [43; 32].into()));
        unverified.stuck = true;
        conclude_payout_attempt(&mut unverified, false);
        assert!(unverified.stuck);
        assert!(unverified.to_tx.is_some());
        assert_eq!(unverified.payout_attempt, Some(op.id));
    }

    #[test]
    fn a_refused_signature_is_signed_afresh_instead_of_waiting_for_governance() {
        let (mut task, id) = attempt(7_001, signature(), false);
        assert!(matches!(
            payout_fault(&task, "ETH: threshold signature failed".into()),
            TaskFault::Transient(_)
        ));
        conclude_payout_attempt(&mut task, false);
        assert_eq!(task.payout_attempt, None);
        assert_eq!(task.payout_started_at, 0);
        assert_eq!(task.payout_resolution, None);
        // It no longer holds the chain's nonce, and its intent is closed.
        assert!(!task.holds_nonce());
        assert!(journal::get(id).unwrap().handled);
    }

    #[test]
    fn an_unknown_signature_outcome_still_waits_for_reconciliation() {
        let (mut task, id) = attempt(7_002, signature(), true);
        assert!(matches!(
            payout_fault(&task, "ETH: threshold signature failed".into()),
            TaskFault::Stuck(_)
        ));
        conclude_payout_attempt(&mut task, false);
        assert_eq!(task.payout_attempt, Some(id));
        assert!(!journal::get(id).unwrap().handled);
    }

    #[test]
    fn closed_v061_and_reconciled_rejected_signatures_stay_stuck_on_recheck() {
        // v0.6.1 closed refused signatures with payout_resolution = Failed and handled = true.
        let (legacy_task, legacy_id) = attempt(7_004, signature(), false);
        journal::handled(legacy_id);
        pending::update(legacy_task.task_id, |t| {
            t.payout_resolution = Some(PayoutResolution::Failed);
            t.stuck = true;
            t.error = Some("ETH: threshold signature failed".into());
        });
        recheck_task(&legacy_task.from_tx, legacy_task.user, false).unwrap();
        let mut legacy = pending::get(legacy_task.task_id).unwrap();
        assert!(!journal::signature_refused(
            &journal::get(legacy_id).unwrap()
        ));
        assert!(matches!(
            payout_fault(&legacy, "operation already has a signature attempt".into()),
            TaskFault::Stuck(_)
        ));
        conclude_payout_attempt(&mut legacy, false);
        assert_eq!(legacy.payout_attempt, Some(legacy_id));
        assert_eq!(legacy.payout_resolution, Some(PayoutResolution::Failed));

        // Manually reconciled NotExecuted signature also must never spin as Transient.
        let (rec_task, rec_id) = attempt(7_005, signature(), true);
        let rev = journal::get(rec_id).unwrap().revision;
        journal::resolve(
            rec_id,
            rev,
            Resolution::NotExecuted,
            "verified on chain that no signature was produced".into(),
            rec_task.user,
        )
        .unwrap();
        // Even before handled/apply_payout_resolution runs, reconciliation marks it non-self-healing.
        assert!(!journal::signature_refused(&journal::get(rec_id).unwrap()));
        apply_payout_resolution(rec_id, rec_task.task_id, &Resolution::NotExecuted);
        recheck_task(&rec_task.from_tx, rec_task.user, false).unwrap();
        let mut rec = pending::get(rec_task.task_id).unwrap();
        assert!(matches!(
            payout_fault(&rec, "operation already has a signature attempt".into()),
            TaskFault::Stuck(_)
        ));
        conclude_payout_attempt(&mut rec, false);
        assert_eq!(rec.payout_attempt, Some(rec_id));
        assert_eq!(rec.payout_resolution, Some(PayoutResolution::Failed));
    }

    #[test]
    fn task_progress_tracks_mined_and_reorged_payouts() {
        let mut task = crate::store::tests::log(
            Principal::from_slice(&[61]),
            BridgeTarget::Icp,
            BridgeTarget::Evm("ETH".into()),
            BridgeTx::Icp(true, 7_006),
        );
        task.to_tx = Some(BridgeTx::Evm(false, [2; 32].into()));
        let unmined = task_progress(&task);
        task.payout_mined = Some(true);
        let mined = task_progress(&task);
        task.payout_mined = None;
        let reorged = task_progress(&task);
        assert_ne!(unmined, mined);
        assert_eq!(unmined, reorged);
    }

    #[test]
    fn a_ledger_rejection_is_still_left_for_an_administrator() {
        let transfer = journal::Request::Transfer {
            ledger: Principal::from_slice(&[62]),
            args: TransferArg {
                from_subaccount: None,
                to: Account {
                    owner: Principal::from_slice(&[61]),
                    subaccount: None,
                },
                fee: None,
                created_at_time: Some(1),
                memo: None,
                amount: 99u64.into(),
            },
        };
        let (mut task, id) = attempt(7_003, transfer, false);
        assert!(matches!(
            payout_fault(&task, "ICP: insufficient funds".into()),
            TaskFault::Stuck(_)
        ));
        conclude_payout_attempt(&mut task, false);
        assert_eq!(task.payout_resolution, Some(PayoutResolution::Failed));
        assert!(journal::get(id).unwrap().handled);
    }

    #[test]
    fn a_successful_receipt_without_the_promised_transfer_does_not_settle_a_payout() {
        let token = Address::from([1; 20]);
        let bridge = Address::from([2; 20]);
        let to = Address::from([3; 20]);
        STATE.with_borrow_mut(|s| {
            s.evm_address = bridge;
            s.evm_token_contracts.insert("ETH".into(), (token, 8, 1));
        });
        let mut task = crate::store::tests::log(
            Principal::from_slice(&[1]),
            BridgeTarget::Icp,
            BridgeTarget::Evm("ETH".into()),
            BridgeTx::Icp(true, 1000),
        );
        task.to_addr = Some(to.to_string());
        let mut value = serde_json::json!({"transactionHash":alloy_primitives::B256::ZERO,"status":"0x1","logs":[]});
        let receipt: EvmReceipt = serde_json::from_value(value.clone()).unwrap();
        assert!(verify_evm_payout("ETH", &task, &receipt).is_err());
        value["logs"] = serde_json::json!([{"address":token,"topics":[crate::evm::TRANSFER_EVENT,
            format!("0x{:0>64}",hex::encode(bridge)),format!("0x{:0>64}",hex::encode(to))],"data":format!("0x{:064x}",99)}]);
        let receipt: EvmReceipt = serde_json::from_value(value.clone()).unwrap();
        assert!(verify_evm_payout("ETH", &task, &receipt).is_ok());
        value["logs"][0]["data"] = serde_json::json!(format!("0x{:064x}", 98));
        let receipt: EvmReceipt = serde_json::from_value(value).unwrap();
        assert!(verify_evm_payout("ETH", &task, &receipt).is_err());
    }
}
