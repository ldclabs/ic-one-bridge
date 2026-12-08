use super::*;
use crate::outcall::tests::{MockHttpOutcall, result};
use ic_stable_structures::VectorMemory;

#[test]
fn production_payout_claim_reuses_the_first_transaction_and_fences_old_runs() {
    pending::reset();
    let mut task = log(
        principal(&[1]),
        BridgeTarget::Icp,
        evm("ETH"),
        BridgeTx::Icp(true, 900),
    );
    task.task_id = pending::next_id();
    pending::insert(&task);
    STATE.with_borrow_mut(|s| {
        s.finalize_bridging_round.1 = true;
        s.icp_collected_fees_migrated = true;
    });
    let generation = next_finalize_run_generation();
    let first = SignedTransfer::from((evm_tx(1), meta(1)));
    let second = SignedTransfer::from((evm_tx(2), meta(2)));
    assert!(matches!(
        claim_pending_payout(generation, task.task_id, &first, 10),
        PayoutClaim::Claimed
    ));
    assert!(matches!(
        claim_pending_payout(generation, task.task_id, &second, 20),
        PayoutClaim::Existing(tx, _) if tx == first.tx
    ));
    next_finalize_run_generation();
    assert!(matches!(
        claim_pending_payout(generation, task.task_id, &second, 30),
        PayoutClaim::RunSuperseded
    ));
    assert!(pending::get(task.task_id).unwrap().to_tx == Some(first.tx));
}

#[test]
fn a_bad_legacy_resolution_does_not_allocate_or_modify_an_operation() {
    pending::reset();
    let user = principal(&[1]);
    let mut task = log(
        user,
        BridgeTarget::Icp,
        evm("ETH"),
        BridgeTx::Icp(true, 901),
    );
    task.task_id = pending::next_id();
    task.to_tx = Some(evm_tx(9));
    task.stuck = true;
    pending::insert(&task);
    let watermark = pending::id_high_water();
    assert!(
        state::resolve_legacy_payout(
            task.from_tx.clone(),
            task.task_id,
            Resolution::Completed(BridgeTx::Sol(true, [1; 64].into())),
            "operator checked the wrong chain".into(),
            user
        )
        .is_err()
    );
    assert_eq!(pending::id_high_water(), watermark);
    assert!(pending::get(task.task_id).unwrap().payout_attempt.is_none());
}

#[test]
fn a_task_cannot_be_closed_while_its_payout_operation_is_unresolved() {
    pending::reset();
    STATE.with_borrow_mut(|s| {
        s.finalize_bridging_round.1 = false;
        s.finalize_bridging_started_at = 0;
    });
    let user = principal(&[31, 32, 33]);
    let mut task = log(
        user,
        BridgeTarget::Icp,
        evm("ETH"),
        BridgeTx::Icp(true, 90_001),
    );
    task.task_id = pending::next_id();
    let payout = journal::create(user, journal::Purpose::Payout(task.task_id), now_ms());
    task.payout_attempt = Some(payout.id);
    task.stuck = true;
    pending::insert(&task);

    assert!(state::can_close_task(&task, true).is_err());
    journal::failed(payout.id, "known not to have executed".into(), false, false);
    journal::handled(payout.id);
    assert!(state::can_close_task(&task, true).is_ok());
}

#[test]
fn completing_an_orphaned_payout_operation_closes_its_journal_entry() {
    STATE.with_borrow_mut(|s| {
        s.finalize_bridging_round.1 = false;
        s.finalize_bridging_started_at = 0;
    });
    let user = principal(&[34, 35, 36]);
    let mut task = log(
        user,
        BridgeTarget::Icp,
        evm("ETH"),
        BridgeTx::Icp(true, 90_002),
    );
    task.task_id = pending::next_id();
    task.to_tx = Some(BridgeTx::Evm(false, [77; 32].into()));
    let entry = journal::create(user, journal::Purpose::Payout(task.task_id), now_ms());
    journal::prepare(entry.id, journal::Request::LegacyPayout(Box::new(task))).unwrap();
    let revision = journal::get(entry.id).unwrap().revision;
    let resolution = Resolution::Completed(BridgeTx::Evm(true, [77; 32].into()));
    let resolved = journal::resolve(
        entry.id,
        revision,
        resolution.clone(),
        "verified finalized payout after the task was externally closed".into(),
        user,
    )
    .unwrap();
    let journal::Purpose::Payout(task_id) = resolved.purpose else {
        unreachable!()
    };
    state::apply_payout_resolution(entry.id, task_id, &resolution);
    assert!(journal::get(entry.id).unwrap().handled);
}

#[test]
fn legacy_pending_fee_defaults_to_zero() {
    #[derive(Serialize)]
    struct BeforeFee {
        id: Option<u64>,
        user: Principal,
        from: BridgeTarget,
        to: BridgeTarget,
        icp_amount: u128,
        from_tx: BridgeTx,
        to_tx: Option<BridgeTx>,
        to_addr: Option<String>,
        created_at: u64,
        finalized_at: u64,
        error: Option<String>,
    }
    let old = BeforeFee {
        id: None,
        user: principal(&[1]),
        from: BridgeTarget::Icp,
        to: evm("ETH"),
        icp_amount: 100,
        from_tx: BridgeTx::Icp(true, 902),
        to_tx: None,
        to_addr: None,
        created_at: 1,
        finalized_at: 0,
        error: None,
    };
    let task: BridgeLog = cbor_from_slice(&cbor_into_vec(&old).unwrap()).unwrap();
    assert_eq!(task.fee, 0);
}

#[test]
fn stored_logs_leave_default_runtime_fields_out() {
    let mut task = log(
        principal(&[5]),
        BridgeTarget::Icp,
        evm("ETH"),
        BridgeTx::Icp(true, 5),
    );
    task.task_id = 42;
    let stored = |task: &BridgeLog| cbor_into_vec(&BridgeLogLocal::from(task.clone())).unwrap();
    let has = |bytes: &[u8], key: &[u8]| bytes.windows(key.len()).any(|w| w == key);
    let bytes = stored(&task);
    for key in [
        &b"next_poll_at"[..],
        b"poll_attempts",
        b"payout_mined",
        b"payout_resolution",
        b"error_chain",
    ] {
        assert!(!has(&bytes, key));
    }
    // Every reader, an older one included, defaults what is left out.
    let decoded: BridgeLogLocal = cbor_from_slice(&bytes).unwrap();
    assert_eq!((decoded.task_id, decoded.next_poll_at), (42, 0));

    task.next_poll_at = 7;
    task.payout_mined = Some(true);
    let bytes = stored(&task);
    assert!(has(&bytes, b"next_poll_at") && has(&bytes, b"payout_mined"));
    let decoded: BridgeLogLocal = cbor_from_slice(&bytes).unwrap();
    assert_eq!((decoded.next_poll_at, decoded.payout_mined), (7, true));
    let round_tripped = BridgeLog::from(decoded);
    assert_eq!(round_tripped.payout_mined, Some(true));
    assert!(round_tripped.is_payout_mined());
}

#[test]
fn log_runtime_is_bidirectionally_compatible_with_v061_candid_and_cbor() {
    #[derive(Clone, CandidType, Serialize, Deserialize)]
    struct LogRuntimeV061 {
        task_id: u64,
        ledger: Option<Principal>,
        payout_attempt: Option<u64>,
        payout_resolution: Option<PayoutResolution>,
        next_poll_at: u64,
        poll_attempts: u32,
        error_chain: Option<BridgeTarget>,
    }

    #[derive(Clone, CandidType, Deserialize)]
    struct BridgeLogV061 {
        runtime: Option<LogRuntimeV061>,
        id: Option<u64>,
        user: Principal,
        from: BridgeTarget,
        to: BridgeTarget,
        icp_amount: u128,
        fee: u128,
        from_tx: BridgeTx,
        to_tx: Option<BridgeTx>,
        to_addr: Option<String>,
        created_at: u64,
        finalized_at: u64,
        error: Option<String>,
        stuck: bool,
        payout_started_at: u64,
        from_meta: Option<TxMeta>,
        to_meta: Option<TxMeta>,
    }

    let old_runtime = LogRuntimeV061 {
        task_id: 191,
        ledger: Some(principal(&[9])),
        payout_attempt: Some(192),
        payout_resolution: Some(PayoutResolution::Completed),
        next_poll_at: 123_456,
        poll_attempts: 4,
        error_chain: Some(evm("BNB")),
    };
    let old_log = BridgeLogV061 {
        runtime: Some(old_runtime.clone()),
        id: Some(168),
        user: principal(&[5]),
        from: BridgeTarget::Icp,
        to: evm("BNB"),
        icp_amount: 100,
        fee: 1,
        from_tx: BridgeTx::Icp(true, 5),
        to_tx: Some(BridgeTx::Evm(true, [2; 32].into())),
        to_addr: None,
        created_at: 1,
        finalized_at: 2,
        error: None,
        stuck: false,
        payout_started_at: 1,
        from_meta: None,
        to_meta: None,
    };

    // Candid: v0.6.1 -> current must preserve `runtime` instead of collapsing `opt LogRuntime` to None.
    let encoded_old = candid::encode_one(&old_log).unwrap();
    let decoded_new: BridgeLog = candid::decode_one(&encoded_old).unwrap();
    let rt = decoded_new
        .runtime
        .as_ref()
        .expect("v0.6.1 runtime must survive Candid decoding");
    assert_eq!(rt.task_id, 191);
    assert_eq!(rt.payout_attempt, Some(192));
    assert_eq!(rt.next_poll_at, 123_456);
    assert_eq!(rt.poll_attempts, 4);
    assert_eq!(rt.payout_mined, None);
    assert!(!decoded_new.is_payout_mined());

    // Candid: current -> v0.6.1 preserves `runtime` whether `payout_mined` is None or Some(true).
    for mined in [None, Some(true)] {
        let mut current = decoded_new.clone();
        current.payout_mined = mined;
        let encoded_new = candid::encode_one(&current).unwrap();
        let decoded_old: BridgeLogV061 = candid::decode_one(&encoded_new).unwrap();
        let old_rt = decoded_old.runtime.expect("v0.6.1 client keeps runtime");
        assert_eq!(old_rt.task_id, 191);
        assert_eq!(old_rt.next_poll_at, 123_456);
    }

    // CBOR: v0.6.1 (field absent), current (omitted when None), and bare bool (v0.6.2 tag) all decode cleanly.
    let cbor_old = cbor_into_vec(&old_runtime).unwrap();
    let rt_from_old: LogRuntime = cbor_from_slice(&cbor_old).unwrap();
    assert_eq!(rt_from_old.task_id, 191);
    assert_eq!(rt_from_old.payout_mined, None);

    let cbor_default = cbor_into_vec(&rt_from_old).unwrap();
    assert!(
        !cbor_default
            .windows(b"payout_mined".len())
            .any(|w| w == b"payout_mined")
    );
    let rt_back_old: LogRuntimeV061 = cbor_from_slice(&cbor_default).unwrap();
    assert_eq!(rt_back_old.task_id, 191);

    #[derive(Serialize)]
    struct LogRuntimeBool {
        task_id: u64,
        ledger: Option<Principal>,
        payout_attempt: Option<u64>,
        payout_resolution: Option<PayoutResolution>,
        next_poll_at: u64,
        poll_attempts: u32,
        error_chain: Option<BridgeTarget>,
        payout_mined: bool,
    }
    for flag in [false, true] {
        let bytes = cbor_into_vec(&LogRuntimeBool {
            task_id: 191,
            ledger: None,
            payout_attempt: None,
            payout_resolution: None,
            next_poll_at: 0,
            poll_attempts: 0,
            error_chain: None,
            payout_mined: flag,
        })
        .unwrap();
        let rt_from_bool: LogRuntime = cbor_from_slice(&bytes).unwrap();
        assert_eq!(rt_from_bool.payout_mined, Some(flag));
    }
}

fn principal(bytes: &[u8]) -> Principal {
    Principal::from_slice(bytes)
}

pub(super) fn log(
    user: Principal,
    from: BridgeTarget,
    to: BridgeTarget,
    from_tx: BridgeTx,
) -> BridgeLog {
    BridgeLog {
        runtime: Some(LogRuntime::default()),
        id: None,
        user,
        from,
        to,
        icp_amount: 100,
        fee: 1,
        from_tx,
        to_tx: None,
        to_addr: None,
        created_at: 1,
        finalized_at: 0,
        error: None,
        stuck: false,
        payout_started_at: 0,
        from_meta: None,
        to_meta: None,
    }
}

fn evm_tx(seed: u8) -> BridgeTx {
    BridgeTx::Evm(false, [seed; 32].into())
}

fn meta(nonce: u64) -> TxMeta {
    TxMeta {
        deadline: TxDeadline::Nonce(nonce),
        svm_validity: None,
        raw: Some(ByteBuf::from(vec![nonce as u8])),
    }
}

fn evm(chain: &str) -> BridgeTarget {
    BridgeTarget::Evm(chain.to_string())
}

#[test]
fn finalization_shares_block_outcalls_per_chain_and_tag() {
    let mock = MockHttpOutcall::new(vec![result("0x2a".into()), result("0x2b".into())]);
    let client = EvmClient::new(
        vec!["https://rpc0".to_string(), "https://rpc1".to_string()],
        2,
        mock.clone(),
    );
    let context = FinalizeContext::default();

    let (first, second) = futures::executor::block_on(futures::future::join(
        context.evm_block_number("BNB", BlockTag::Latest, &client),
        context.evm_block_number("BNB", BlockTag::Latest, &client),
    ));

    assert_eq!(first, Ok(42));
    assert_eq!(second, Ok(42));
    assert_eq!(mock.urls().len(), 2);
    assert_eq!(mock.methods(), vec!["eth_blockNumber"; 2]);
}

#[test]
fn finalization_shares_failed_block_outcalls_per_chain() {
    // A failed sweep is cached for the round too: tasks parked behind the
    // leader inherit its error instead of serially repeating the sweep.
    let mock = MockHttpOutcall::new(vec![
        Err("all providers down".to_string()),
        Err("all providers down".to_string()),
    ]);
    let client = EvmClient::new(
        vec!["https://rpc0".to_string(), "https://rpc1".to_string()],
        2,
        mock.clone(),
    );
    let context = FinalizeContext::default();

    let (first, second) = futures::executor::block_on(futures::future::join(
        context.evm_block_number("BNB", BlockTag::Finalized, &client),
        context.evm_block_number("BNB", BlockTag::Finalized, &client),
    ));

    assert!(first.is_err());
    assert_eq!(first, second);
    assert_eq!(mock.urls().len(), 2);
}

#[test]
fn solana_tasks_share_the_lazy_batch() {
    let tasks: Vec<_> = (1..=3)
        .map(|seed| {
            log(
                principal(&[seed]),
                BridgeTarget::Sol,
                BridgeTarget::Icp,
                BridgeTx::Sol(false, [seed; 64].into()),
            )
        })
        .collect();
    let context = FinalizeContext::new(&tasks);
    let reply = serde_json::json!({"context":{"slot":1},"value":[null,null,null]});
    let mock = MockHttpOutcall::new(vec![result(reply.clone()), result(reply)]);
    let client = SvmClient::new(vec!["https://a".into(), "https://b".into()], mock.clone());
    assert!(mock.urls().is_empty());
    let statuses = futures::executor::block_on(futures::future::join_all(
        context
            .sol_chunks
            .iter()
            .flat_map(|(sigs, _)| sigs.iter())
            .map(|signature| context.sol_status(signature, &client)),
    ));
    assert_eq!(statuses, vec![Ok(SolTxStatus::Unknown); 3]);
    assert_eq!(mock.urls().len(), 2);
}

#[test]
fn superseded_finalize_run_cannot_merge() {
    assert!(finalize_run_matches(2, 2, true));
    assert!(!finalize_run_matches(1, 2, true));
    assert!(!finalize_run_matches(2, 2, false));
}

#[test]
fn payout_destinations_are_canonical_and_never_the_bridge_itself() {
    let bridge_evm = Address::from([0x11; 20]);
    let contract = Address::from([0x22; 20]);
    let bridge_sol = Pubkey::new_from_array([3; 32]);
    let mint = Pubkey::new_from_array([4; 32]);
    let bridge = principal(&[5; 10]);
    let forbidden = ForbiddenDestinations {
        evm: vec![Address::ZERO, bridge_evm, contract],
        sol: vec![Pubkey::default(), bridge_sol, mint],
        icp: vec![Principal::anonymous(), bridge],
    };

    assert_eq!(check_destination(&evm("BNB"), None, &forbidden), Ok(None));

    let ok = "0xe74583edAFF618D88463554b84Bc675196b36990";
    assert_eq!(
        check_destination(&evm("BNB"), Some(&ok.to_lowercase()), &forbidden),
        Ok(Some(ok.to_string()))
    );
    assert!(check_destination(&evm("BNB"), Some(&ok.replace("AFF", "Aff")), &forbidden).is_err());
    assert!(check_destination(&evm("BNB"), Some(&Address::ZERO.to_string()), &forbidden).is_err());
    assert!(check_destination(&evm("BNB"), Some(&bridge_evm.to_string()), &forbidden).is_err());
    assert!(check_destination(&evm("BNB"), Some(&contract.to_string()), &forbidden).is_err());

    let wallet = Pubkey::new_from_array([9; 32]);
    assert_eq!(
        check_destination(&BridgeTarget::Sol, Some(&wallet.to_string()), &forbidden),
        Ok(Some(wallet.to_string()))
    );
    assert!(
        check_destination(
            &BridgeTarget::Sol,
            Some(&bridge_sol.to_string()),
            &forbidden
        )
        .is_err()
    );
    assert!(check_destination(&BridgeTarget::Sol, Some(&mint.to_string()), &forbidden).is_err());
    assert!(check_destination(&BridgeTarget::Sol, Some("not a pubkey"), &forbidden).is_err());

    let user = principal(&[6; 29]);
    assert_eq!(
        check_destination(&BridgeTarget::Icp, Some(&user.to_text()), &forbidden),
        Ok(Some(user.to_text()))
    );
    assert!(check_destination(&BridgeTarget::Icp, Some("2vxsx-fae"), &forbidden).is_err());
    assert!(check_destination(&BridgeTarget::Icp, Some(&bridge.to_text()), &forbidden).is_err());
    assert!(check_destination(&BridgeTarget::Icp, Some("nope"), &forbidden).is_err());
}

#[test]
fn a_deposit_must_be_exact_in_the_source_chains_decimals() {
    assert!(check_source_precision(123_456_789, 8, 18).is_ok());
    assert!(check_source_precision(123_456_789, 8, 8).is_ok());
    assert!(check_source_precision(123_456_700, 8, 6).is_ok());
    assert!(check_source_precision(123_456_789, 8, 6).is_err());
    assert!(check_source_precision(100_000_000, 8, 0).is_ok());
    assert!(check_source_precision(100_000_001, 8, 0).is_err());
}

#[test]
fn a_payout_must_be_exact_in_the_destination_chains_decimals() {
    // a destination at least as precise as the ledger loses nothing
    assert!(check_payout_precision(123_456_789, 8, 18).is_ok());
    assert!(check_payout_precision(123_456_789, 8, 8).is_ok());

    // a coarser one floors, and the remainder would stay with the bridge
    assert!(check_payout_precision(123_456_700, 8, 6).is_ok());
    assert!(check_payout_precision(123_456_789, 8, 6).is_err());

    // the amount checked is the one after the fee, not the one deposited
    let fee = 1u128;
    assert!(
        check_payout_precision(bridge_amount_after_fee(123_456_700, fee).unwrap(), 8, 6).is_err()
    );
    assert!(
        check_payout_precision(bridge_amount_after_fee(123_456_701, fee).unwrap(), 8, 6).is_ok()
    );
}

#[test]
fn the_circuit_breaker_backs_off_then_cools_down_instead_of_stopping() {
    assert_eq!(error_backoff_secs(1), 5);
    assert_eq!(
        error_backoff_secs(MAX_ERROR_ROUNDS - 1),
        5 * (MAX_ERROR_ROUNDS - 1)
    );
    assert_eq!(error_backoff_secs(MAX_ERROR_ROUNDS), ERROR_COOLDOWN_SECS);
    assert_eq!(error_backoff_secs(u64::MAX), ERROR_COOLDOWN_SECS);
}

#[test]
fn finalize_poll_backs_off_once_nothing_advances() {
    // healthy bridging: normal finality resolves inside the tight tier
    assert_eq!(finalize_poll_delay_secs(0), 3);
    assert_eq!(finalize_poll_delay_secs(19), 3);

    // a task that stopped advancing is polled progressively less often
    assert_eq!(finalize_poll_delay_secs(20), 15);
    assert_eq!(finalize_poll_delay_secs(40), 60);
    assert_eq!(finalize_poll_delay_secs(100), 300);
    assert_eq!(finalize_poll_delay_secs(u64::MAX), 300);

    // the tight tier has to outlast the slowest finality bridged against:
    // ~25s for two Ethereum confirmations, ~15s for Solana
    let tight_tier: u64 = (0..20).map(finalize_poll_delay_secs).sum();
    assert!(tight_tier >= 60);

    // an abandoned task must not cost more than a few hundred rounds a day
    assert!(86_400 / finalize_poll_delay_secs(u64::MAX) < 500);
}

#[test]
fn finalize_lock_is_taken_over_only_once_it_looks_abandoned() {
    // free lock
    assert!(finalize_lock_available(false, 0, 1_000));

    // a round that is still plausibly running keeps the lock
    assert!(!finalize_lock_available(true, 1_000, 1_000));
    assert!(!finalize_lock_available(
        true,
        1_000,
        1_000 + FINALIZE_BRIDGING_LOCK_TIMEOUT_MS - 1
    ));

    // a round that trapped can never release it, so it is taken over
    assert!(finalize_lock_available(
        true,
        1_000,
        1_000 + FINALIZE_BRIDGING_LOCK_TIMEOUT_MS
    ));

    // state upgraded from a version without the timestamp
    assert!(finalize_lock_available(true, 0, 1_700_000_000_000));
}

#[test]
fn finalization_timer_waits_for_a_running_round_or_uses_the_requested_delay() {
    assert_eq!(
        finalize_timer_deadline_ms(1_000, Duration::from_secs(3), false, 0),
        4_000
    );
    assert_eq!(
        finalize_timer_deadline_ms(2_000, Duration::from_secs(3), true, 1_000),
        1_000 + FINALIZE_BRIDGING_LOCK_TIMEOUT_MS
    );
    assert_eq!(
        finalize_timer_deadline_ms(
            1_000 + FINALIZE_BRIDGING_LOCK_TIMEOUT_MS,
            Duration::from_secs(3),
            true,
            1_000,
        ),
        1_000 + FINALIZE_BRIDGING_LOCK_TIMEOUT_MS + 3_000
    );
}

#[test]
fn user_log_index_keeps_each_users_ids_contiguous_and_ordered() {
    let mut index: StableBTreeMap<UserLogKey, (), VectorMemory> =
        StableBTreeMap::new(VectorMemory::default());

    // principals of different lengths, one a byte-prefix of another: the
    // length-first encoding must keep their ranges apart
    let short = principal(&[1, 2, 3]);
    let long = principal(&[1, 2, 3, 4, 5]);
    let longest = principal(&[0xff; Principal::MAX_LENGTH_IN_BYTES]);
    for (user, ids) in [
        (&short, vec![1, 5, 9]),
        (&long, vec![2, 3, 8]),
        (&longest, vec![4, 6, 7]),
    ] {
        for id in ids {
            index.insert(UserLogKey::new(user, id), ());
        }
    }

    assert_eq!(user_log_ids(&index, &short, u64::MAX, 10), vec![9, 5, 1]);
    assert_eq!(user_log_ids(&index, &long, u64::MAX, 10), vec![8, 3, 2]);
    assert_eq!(user_log_ids(&index, &longest, u64::MAX, 10), vec![7, 6, 4]);

    // `before` is exclusive and `take` is a page size, as `my_finalized_logs` needs
    assert_eq!(user_log_ids(&index, &short, 9, 10), vec![5, 1]);
    assert_eq!(user_log_ids(&index, &short, u64::MAX, 2), vec![9, 5]);
    assert_eq!(user_log_ids(&index, &short, 0, 10), Vec::<u64>::new());
    assert_eq!(
        user_log_ids(&index, &Principal::anonymous(), u64::MAX, 10),
        Vec::<u64>::new()
    );

    let key = UserLogKey::new(&longest, u64::MAX - 1);
    assert_eq!(key.log_id(), u64::MAX - 1);
    assert_eq!(UserLogKey::from_bytes(key.to_bytes()), key);
}

#[test]
fn erc20_gas_limit_must_be_plausible() {
    assert!(validate_erc20_gas_limit(21_000).is_ok());
    assert!(validate_erc20_gas_limit(DEFAULT_ERC20_GAS_LIMIT).is_ok());
    assert!(validate_erc20_gas_limit(1_000_000).is_ok());
    assert!(validate_erc20_gas_limit(20_999).is_err());
    assert!(validate_erc20_gas_limit(1_000_001).is_err());
    assert!(validate_erc20_gas_limit(0).is_err());
}

#[test]
fn bridge_log_records_survive_a_round_trip_with_their_metadata() {
    let mut task = log(
        principal(&[7; 29]),
        evm("BNB"),
        BridgeTarget::Icp,
        evm_tx(1),
    );
    task.from_meta = Some(meta(9));
    task.stuck = true;
    task.payout_started_at = 42;

    let local: BridgeLogLocal = task.clone().into();
    let decoded: BridgeLog = BridgeLogLocal::from_bytes(local.to_bytes()).into();
    assert_eq!(decoded.from_meta, task.from_meta);
    assert!(decoded.stuck);
    assert_eq!(decoded.payout_started_at, 42);

    // a record written before the fields existed decodes with defaults
    #[derive(Serialize)]
    struct RecordBeforeMetadata {
        u: Principal,
        f: BridgeTarget,
        t: BridgeTarget,
        a: u128,
        ft: BridgeTx,
        tt: Option<BridgeTx>,
        ca: u64,
        fa: u64,
    }
    let before = RecordBeforeMetadata {
        u: task.user,
        f: task.from.clone(),
        t: task.to.clone(),
        a: task.icp_amount,
        ft: task.from_tx.clone(),
        tt: None,
        ca: 1,
        fa: 0,
    };
    let legacy = BridgeLogLocal::from_bytes(Cow::Owned(cbor_into_vec(&before).unwrap()));
    assert_eq!(legacy.user, task.user);
    assert!(legacy.from_tx == task.from_tx);
    assert!(!legacy.stuck);
    assert_eq!(legacy.payout_started_at, 0);
    assert!(legacy.from_meta.is_none());
    assert_eq!(legacy.fee, 0);
}
