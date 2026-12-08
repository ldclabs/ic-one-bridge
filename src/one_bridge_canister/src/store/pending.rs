//! Pending tasks live in stable memory. A single secondary map namespaces the
//! user, incoming transaction, due-time, EVM reservation and chain-error indexes.
//! Namespaces 5 and 6 hold immutable archive identities and reconciliation
//! holds; rewriting a task's retry flags cannot erase either financial control.
use super::*;
use std::ops::Bound::{Excluded, Included, Unbounded};

thread_local! {
    static TASKS: RefCell<StableBTreeMap<u64, BridgeLogLocal, Memory>> = RefCell::new(StableBTreeMap::init(memory(mem::PENDING_TASKS)));
    static INDEX: RefCell<StableBTreeMap<Vec<u8>, u64, Memory>> = RefCell::new(StableBTreeMap::init(memory(mem::PENDING_INDEX)));
    static NEXT_ID: RefCell<StableCell<u64, Memory>> = RefCell::new(StableCell::init(memory(mem::NEXT_ID), 1));
    /// Becomes `true` once post-upgrade `wake_all` finishes re-indexing all
    /// pre-existing pending tasks into namespaces 7 (unconfirmed deposits) and
    /// 8 (all live unfinalized EVM payouts).
    static SECONDARY_INDEX_READY: Cell<bool> = const { Cell::new(true) };
}

/// Cap on deferred task rewrites inside a single `select_due_for_round` call
/// so a large same-chain backlog does not thrash stable memory.
const MAX_DEFER_REWRITES_PER_ROUND: usize = 32;

/// How long a task that would sign on an EVM chain whose nonce another task
/// holds waits before it is looked at again: about a block, after which the
/// holder's payout is usually mined and lets go of the nonce.
const NONCE_HELD_RETRY_MS: u64 = 15_000;

/// How long a second would-be signer on one EVM chain waits: the next round.
const CHAIN_BUSY_RETRY_MS: u64 = 3_000;

pub fn next_id() -> u64 {
    NEXT_ID.with_borrow_mut(|cell| {
        let id = *cell.get();
        cell.set(id.checked_add(1).expect("operation ID exhausted"));
        id
    })
}
#[cfg(test)]
pub fn id_high_water() -> u64 {
    NEXT_ID.with_borrow(|cell| *cell.get())
}

fn user_prefix(user: &Principal) -> Vec<u8> {
    let mut prefix = vec![0];
    prefix.extend_from_slice(&UserLogKey::new(user, 0).0[..UserLogKey::SIZE - 8]);
    prefix
}

fn transaction_key(tx: &BridgeTx) -> Vec<u8> {
    let mut key = vec![1];
    match tx {
        BridgeTx::Icp(_, id) => {
            key.push(0);
            key.extend_from_slice(&id.to_be_bytes());
        }
        BridgeTx::Evm(_, hash) => {
            key.push(1);
            key.extend_from_slice(hash.as_slice());
        }
        BridgeTx::Sol(_, hash) => {
            key.push(2);
            key.extend_from_slice(hash.as_slice());
        }
    }
    key
}

fn archive_key(tx: &BridgeTx) -> Vec<u8> {
    let mut key = transaction_key(tx);
    key[0] = 5;
    key
}

pub fn archived_source(tx: &BridgeTx) -> Option<u64> {
    INDEX.with_borrow(|index| index.get(&archive_key(tx)))
}

/// Marks `tx` as the source of archived log `archive_id`. A pending task that
/// still claims the same source picks up the hold on its next write; see
/// `hold_archived_duplicate`.
pub fn record_archived_source(tx: &BridgeTx, archive_id: u64) {
    INDEX.with_borrow_mut(|index| {
        let key = archive_key(tx);
        if !index.contains_key(&key) {
            index.insert(key, archive_id);
        }
    });
}

/// Applies the reconciliation hold to a pending task whose source is already
/// archived: a legacy duplicate found by the migration.
pub fn hold_archived_duplicate(tx: &BridgeTx) {
    if let Some(task) = by_tx(tx) {
        update(task.task_id, |_| ());
    }
}

pub fn set_conflict_hold(task_id: u64, operation_id: u64, unresolved: bool) {
    INDEX.with_borrow_mut(|index| {
        let key = suffix(suffix(vec![6], task_id), operation_id);
        if unresolved {
            index.insert(key, operation_id);
        } else {
            index.remove(&key);
        }
    });
    if unresolved {
        update(task_id, |_| ());
    }
}

pub fn reconciliation_error(task: &BridgeLog) -> Option<String> {
    if let Some(id) = archived_source(&task.from_tx) {
        return Some(format!(
            "incoming transaction already appears in archive {id}; reconcile and close the duplicate task without another payout"
        ));
    }
    prefix_ids(suffix(vec![6], task.task_id), 1, None)
        .first()
        .map(|id| format!("resolve legacy conflict operation {id} before resuming this task"))
}

fn chain_prefix(kind: u8, chain: &str) -> Vec<u8> {
    let mut key = vec![kind];
    key.extend_from_slice(chain.as_bytes());
    key.push(0);
    key
}

fn suffix(mut prefix: Vec<u8>, id: u64) -> Vec<u8> {
    prefix.extend_from_slice(&id.to_be_bytes());
    prefix
}

fn unconfirmed_deposit_prefix(user: &Principal, chain: &str) -> Vec<u8> {
    let mut key = vec![7];
    key.extend_from_slice(&UserLogKey::new(user, 0).0[..UserLogKey::SIZE - 8]);
    key.extend_from_slice(chain.as_bytes());
    key.push(0);
    key
}

fn keys(task: &BridgeLog) -> Vec<Vec<u8>> {
    let mut keys = vec![
        suffix(user_prefix(&task.user), task.task_id),
        transaction_key(&task.from_tx),
    ];
    if !task.stuck {
        keys.push(suffix(suffix(vec![2], task.next_poll_at), task.task_id));
    }
    if task.holds_nonce()
        && let BridgeTarget::Evm(chain) = &task.to
    {
        keys.push(suffix(chain_prefix(3, chain), task.task_id));
    }
    if task.has_transient_error()
        && let Some(chain) = &task.error_chain
    {
        keys.push(suffix(chain_prefix(4, chain.name()), task.task_id));
    }
    if !task.from_tx.is_finalized() && matches!(task.from, BridgeTarget::Evm(_)) {
        keys.push(suffix(
            unconfirmed_deposit_prefix(&task.user, task.from.name()),
            task.task_id,
        ));
    }
    if task.payout_may_execute()
        && let BridgeTarget::Evm(chain) = &task.to
    {
        keys.push(suffix(chain_prefix(8, chain), task.task_id));
    }
    keys
}

fn prefix_ids(prefix: Vec<u8>, take: usize, after: Option<u64>) -> Vec<u64> {
    let mut upper = prefix.clone();
    let at = upper
        .iter()
        .rposition(|b| *b != 255)
        .expect("index namespace");
    upper[at] += 1;
    upper.truncate(at + 1);
    let lower = after
        .map(|id| Excluded(suffix(prefix.clone(), id)))
        .unwrap_or(Included(prefix));
    INDEX.with_borrow(|index| {
        index
            .range((lower, Excluded(upper)))
            .take(take)
            .map(|e| e.value())
            .collect()
    })
}

pub fn len() -> u64 {
    TASKS.with_borrow(|tasks| tasks.len())
}
pub fn is_empty() -> bool {
    len() == 0
}
pub fn get(id: u64) -> Option<BridgeLog> {
    TASKS.with_borrow(|tasks| tasks.get(&id).map(Into::into))
}
pub fn by_tx(tx: &BridgeTx) -> Option<BridgeLog> {
    INDEX
        .with_borrow(|index| index.get(&transaction_key(tx)))
        .and_then(get)
}
pub fn known_transaction(tx: &BridgeTx) -> Option<u64> {
    INDEX.with_borrow(|index| index.get(&transaction_key(tx)))
}
pub fn remember_transaction(tx: &BridgeTx, id: u64) -> Result<(), String> {
    INDEX.with_borrow_mut(|index| {
        let key = transaction_key(tx);
        if let Some(old) = index.get(&key) {
            return if old == id {
                Ok(())
            } else {
                Err("incoming transaction already belongs to another operation".into())
            };
        }
        index.insert(key, id);
        Ok(())
    })
}

pub fn insert(task: &BridgeLog) {
    write_task(task.clone(), get(task.task_id).as_ref());
}

fn write_task(mut task: BridgeLog, old: Option<&BridgeLog>) {
    if let Some(error) = reconciliation_error(&task) {
        task.stuck = true;
        task.error = Some(error);
        task.error_chain = None;
    }
    assert_ne!(task.task_id, 0, "pending tasks require a stable ID");
    remember_transaction(&task.from_tx, task.task_id).expect("duplicate incoming transaction");
    let old_keys = old.map(keys).unwrap_or_default();
    let new_keys = keys(&task);
    TASKS.with_borrow_mut(|tasks| {
        tasks.insert(task.task_id, task.clone().into());
    });
    INDEX.with_borrow_mut(|index| {
        for key in &old_keys {
            // Source identities remain tombstones even if reconciliation
            // corrects the task's source transaction.
            if key.first() != Some(&1) && !new_keys.contains(key) {
                index.remove(key);
            }
        }
        for key in new_keys {
            // remember_transaction already installed/checked the source key.
            if key.first() != Some(&1) && !old_keys.contains(&key) {
                index.insert(key, task.task_id);
            }
        }
    });
}

pub fn update<R>(id: u64, f: impl FnOnce(&mut BridgeLog) -> R) -> Option<R> {
    let old = get(id)?;
    let mut task = old.clone();
    let result = f(&mut task);
    write_task(task, Some(&old));
    Some(result)
}

pub fn remove(id: u64) {
    if let Some(task) = get(id) {
        INDEX.with_borrow_mut(|index| {
            for key in keys(&task) {
                if key.first() != Some(&1) {
                    index.remove(&key);
                }
            }
        });
        TASKS.with_borrow_mut(|tasks| {
            tasks.remove(&id);
        });
    }
}

pub fn page(user: Option<Principal>, take: usize, after: Option<u64>) -> Vec<BridgeLog> {
    let take = take.min(PENDING_LOGS_LIMIT);
    let ids = match user {
        Some(user) => prefix_ids(user_prefix(&user), take, after),
        None => TASKS.with_borrow(|tasks| {
            tasks
                .keys_range((after.map(Excluded).unwrap_or(Unbounded), Unbounded))
                .take(take)
                .collect()
        }),
    };
    ids.into_iter()
        .filter_map(get)
        .map(BridgeLog::public_view)
        .collect()
}

pub fn user_count(user: Principal, cap: usize) -> usize {
    prefix_ids(user_prefix(&user), cap, None).len()
}
pub fn unconfirmed_deposit(user: Principal, chain: &BridgeTarget) -> bool {
    if matches!(chain, BridgeTarget::Evm(_)) && SECONDARY_INDEX_READY.get() {
        return prefix_ids(unconfirmed_deposit_prefix(&user, chain.name()), 16, None)
            .into_iter()
            .filter_map(get)
            .any(|task| task.from == *chain && !task.from_tx.is_finalized());
    }
    prefix_ids(user_prefix(&user), 1001, None)
        .into_iter()
        .filter_map(get)
        .any(|task| task.from == *chain && !task.from_tx.is_finalized())
}
#[cfg(test)]
pub fn chain_error(chain: &BridgeTarget) -> Option<String> {
    chain_error_at_least(chain, 1)
}

/// Returns a sample transient error for `chain` only when at least `min_tasks`
/// distinct pending tasks currently report one, preventing a single user's
/// front-run broadcast failure or one-off RPC blip from gating the whole chain.
pub fn chain_error_at_least(chain: &BridgeTarget, min_tasks: usize) -> Option<String> {
    let ids = prefix_ids(chain_prefix(4, chain.name()), min_tasks.max(1), None);
    if ids.len() < min_tasks.max(1) {
        return None;
    }
    ids.into_iter().find_map(get).and_then(|t| t.error)
}

#[cfg(test)]
pub fn chain_reserved_by_other(chain: &str, id: u64) -> bool {
    prefix_ids(chain_prefix(3, chain), 2, None)
        .into_iter()
        .any(|owner| owner != id)
}

/// Instruction-safe upper bound on scanning live unfinalized EVM payouts on one
/// chain during nonce allocation. Failing closed past this bound avoids both
/// nonce reuse and per-message instruction-limit traps when `max_pending` is
/// raised very high.
const MAX_LIVE_EVM_PAYOUT_SCAN: usize = 4_096;

/// Number of distinct unmined EVM payouts (plus any active unmined router
/// approval) currently holding a nonce on `chain`, excluding `exclude_id` and
/// deduplicating tasks that share one batch tx.
pub fn live_unmined_evm_count(chain: &str, exclude_id: Option<u64>) -> usize {
    let mut seen_nonces = BTreeSet::new();
    let mut unnumbered = 0usize;
    let ids = prefix_ids(chain_prefix(3, chain), MAX_LIVE_EVM_PAYOUT_SCAN + 1, None);
    if ids.len() > MAX_LIVE_EVM_PAYOUT_SCAN {
        return usize::MAX;
    }
    for id in ids {
        if Some(id) == exclude_id {
            continue;
        }
        let Some(task) = get(id) else { continue };
        match task_evm_nonce(&task) {
            Ok(Some(nonce)) => {
                seen_nonces.insert(nonce);
            }
            Ok(None) => {}
            Err(_) => unnumbered += 1,
        }
    }
    STATE.with_borrow(|s| {
        if let Some(approval) = s.pending_router_approvals.get(chain)
            && (approval.pending_signature || approval.transfer.meta.raw.is_some())
            && let TxDeadline::Nonce(nonce) = approval.transfer.meta.deadline
        {
            seen_nonces.insert(nonce);
        }
    });
    seen_nonces.len().saturating_add(unnumbered)
}

/// Planning entries do not yet own a nonce. A legacy payment with an unknown
/// nonce, on the other hand, must settle before another payment can be signed.
fn task_evm_nonce(task: &BridgeLog) -> Result<Option<u64>, String> {
    if let Some(TxMeta {
        deadline: TxDeadline::Nonce(n),
        ..
    }) = &task.to_meta
    {
        return Ok(Some(*n));
    }
    if let Some(entry) = task.payout_attempt.and_then(journal::get) {
        if task.to_tx.is_none()
            && (matches!(entry.phase, journal::Phase::Planning)
                || journal::signature_refused(&entry))
        {
            return Ok(None);
        }
        if let Some((_, meta)) = entry.signed
            && let TxDeadline::Nonce(n) = meta.deadline
        {
            return Ok(Some(n));
        }
        if let Some(journal::Request::Signature {
            deadline: TxDeadline::Nonce(n),
            ..
        }) = entry.request
        {
            return Ok(Some(n));
        }
    }
    Err(format!(
        "waiting for payout {} with no recorded EVM nonce",
        task.task_id
    ))
}

pub fn secondary_index_ready() -> bool {
    SECONDARY_INDEX_READY.get()
}

/// Choose the first unoccupied nonce in the configured window. This also fills
/// gaps left when a lower nonce was refused while a later payment was pending.
pub fn next_evm_nonce(
    chain: &str,
    first: u64,
    window: u8,
    exclude_id: Option<u64>,
) -> Result<u64, String> {
    if !secondary_index_ready() {
        return Err("pending payout indexes are being rebuilt".into());
    }
    let mut occupied = BTreeSet::new();
    let mut min_nonce = first;
    let ids = prefix_ids(chain_prefix(8, chain), MAX_LIVE_EVM_PAYOUT_SCAN + 1, None);
    if ids.len() > MAX_LIVE_EVM_PAYOUT_SCAN {
        return Err(format!(
            "{chain}: more than {MAX_LIVE_EVM_PAYOUT_SCAN} live unfinalized EVM payouts; wait for finality"
        ));
    }
    for id in ids {
        if Some(id) != exclude_id
            && let Some(task) = get(id)
            && let Some(nonce) = task_evm_nonce(&task)?
        {
            if task.is_payout_mined() {
                min_nonce = min_nonce.max(nonce.saturating_add(1));
            }
            occupied.insert(nonce);
        }
    }
    STATE.with_borrow(|s| {
        if let Some(approval) = s.pending_router_approvals.get(chain)
            && let TxDeadline::Nonce(nonce) = approval.transfer.meta.deadline
        {
            occupied.insert(nonce);
        }
    });
    (0..u64::from(window))
        .filter_map(|offset| first.checked_add(offset))
        .find(|n| *n >= min_nonce && !occupied.contains(n))
        .ok_or_else(|| {
            format!(
                "{chain}: EVM nonce pipeline window ({window}) is full at on-chain nonce {first}"
            )
        })
}

pub fn next_due() -> Option<u64> {
    INDEX.with_borrow(|index| {
        index
            .range(vec![2]..vec![3])
            .next()
            .map(|e| u64::from_be_bytes(e.key()[1..9].try_into().expect("due key")))
    })
}

/// Administrative restarts and upgrades wake existing backoffs and repair
/// namespaces 7 & 8 in bounded batches (backfilling tasks written by v0.6.1
/// and pruning stale keys left behind after a rollback to v0.6.1).
pub fn wake_all() {
    SECONDARY_INDEX_READY.set(false);
    prune_secondary_after(None);
}

fn prune_secondary_after(after: Option<Vec<u8>>) {
    let start = after.map(Excluded).unwrap_or_else(|| Included(vec![7]));
    let batch: Vec<(Vec<u8>, u64)> = INDEX.with_borrow(|index| {
        index
            .range((start, Excluded(vec![9])))
            .take(128)
            .map(|e| (e.key().clone(), e.value()))
            .collect()
    });
    let stale: Vec<Vec<u8>> = batch
        .iter()
        .filter(|(key, id)| get(*id).is_none_or(|task| !keys(&task).contains(key)))
        .map(|(key, _)| key.clone())
        .collect();
    if !stale.is_empty() {
        INDEX.with_borrow_mut(|index| {
            for key in stale {
                index.remove(&key);
            }
        });
    }
    if batch.len() == 128 {
        let last = batch.last().expect("batch").0.clone();
        #[cfg(not(test))]
        {
            ic_cdk_timers::set_timer(Duration::ZERO, async move {
                prune_secondary_after(Some(last));
            });
            return;
        }
        #[cfg(test)]
        {
            prune_secondary_after(Some(last));
            return;
        }
    }
    wake_after(None);
}

fn wake_after(after: Option<u64>) {
    let ids = TASKS.with_borrow(|tasks| {
        tasks
            .keys_range((after.map(Excluded).unwrap_or(Unbounded), Unbounded))
            .take(128)
            .collect::<Vec<_>>()
    });
    for id in &ids {
        update(*id, |task| {
            if !task.stuck {
                task.next_poll_at = now_ms();
                task.poll_attempts = 0;
            }
        });
        // `write_task` diffs `old_keys` vs `new_keys`, so tasks written under
        // v0.6.1 (before namespaces 7 & 8 existed) need explicit backfill here.
        if let Some(task) = get(*id) {
            INDEX.with_borrow_mut(|index| {
                for key in keys(&task) {
                    if matches!(key.first(), Some(7 | 8)) {
                        index.insert(key, *id);
                    }
                }
            });
        }
    }
    if ids.len() < 128 {
        SECONDARY_INDEX_READY.set(true);
    }
    #[cfg(not(test))]
    if ids.len() == 128 {
        let last = *ids.last().expect("batch");
        ic_cdk_timers::set_timer(Duration::ZERO, async move {
            wake_after(Some(last));
        });
    }
    #[cfg(test)]
    if ids.len() == 128 {
        let last = *ids.last().expect("batch");
        wake_after(Some(last));
    }
}

/// Fair round-robin selection across chains with EVM nonce-window and batch
/// awareness:
/// - Unfinalized deposit polls are never blocked by the destination EVM chain's
///   nonce reservation (`settle_deposit` can finish concurrently).
/// - Fast ICP payouts and Solana tasks cannot be starved behind a backlog on
///   one busy EVM chain.
/// - Deferred stable-memory rewrites are capped per round.
pub fn select_due_for_round(now: u64, limit: usize) -> Vec<BridgeLog> {
    if limit == 0 {
        return Vec::new();
    }
    let due: Vec<u64> = INDEX.with_borrow(|index| {
        index
            .range(vec![2]..vec![3])
            .take(512)
            .take_while(|e| u64::from_be_bytes(e.key()[1..9].try_into().expect("due key")) <= now)
            .map(|e| e.value())
            .collect()
    });
    let mut buckets: std::collections::BTreeMap<String, VecDeque<BridgeLog>> =
        std::collections::BTreeMap::new();
    let mut evm_sign_count: HashMap<String, usize> = HashMap::new();
    let mut evm_unmined_cache: HashMap<String, usize> = HashMap::new();
    let mut deferred = 0usize;

    for id in due {
        let Some(task) = get(id) else { continue };
        let needs_evm_sign = task.from_tx.is_finalized()
            && task.to_tx.is_none()
            && matches!(task.to, BridgeTarget::Evm(_));
        if needs_evm_sign && let BridgeTarget::Evm(chain) = &task.to {
            let (window, batch_max, block_time_ms) = STATE.with_borrow(|s| {
                let window = usize::from(s.chain_nonce_window(chain));
                let batch_max = s
                    .evm_routers
                    .get(chain)
                    .map(|r| usize::from(r.batch_payout_max.max(1)))
                    .unwrap_or(1);
                (window, batch_max, s.chain_block_time_ms(chain))
            });
            let unmined = *evm_unmined_cache
                .entry(chain.clone())
                .or_insert_with(|| live_unmined_evm_count(chain, None));
            let free_slots = window.saturating_sub(unmined);
            let max_pick = if task.holds_nonce() {
                free_slots.saturating_add(1).saturating_mul(batch_max)
            } else {
                free_slots.saturating_mul(batch_max)
            };
            let used = evm_sign_count.get(chain).copied().unwrap_or(0);
            if used >= max_pick {
                if deferred < MAX_DEFER_REWRITES_PER_ROUND {
                    let wait = if free_slots == 0 {
                        block_time_ms.clamp(2_000, NONCE_HELD_RETRY_MS)
                    } else {
                        CHAIN_BUSY_RETRY_MS
                    };
                    update(id, |t| t.next_poll_at = now.saturating_add(wait));
                    deferred += 1;
                }
                continue;
            }
            *evm_sign_count.entry(chain.clone()).or_insert(0) = used + 1;
        }
        let lane = if !task.from_tx.is_finalized() {
            format!("in:{}", task.from.name())
        } else {
            format!("out:{}", task.to.name())
        };
        buckets.entry(lane).or_default().push_back(task);
    }

    // Prioritize fast local ICP payouts first (0 external RPCs), then drain
    // remaining lanes round-robin so no single chain monopolizes the round.
    let mut picked = Vec::with_capacity(limit);
    if let Some(icp_out) = buckets.get_mut("out:ICP") {
        let icp_quota = (limit / 2).max(1);
        while picked.len() < icp_quota
            && let Some(task) = icp_out.pop_front()
        {
            picked.push(task);
        }
    }
    let lane_keys: Vec<String> = buckets.keys().cloned().collect();
    while picked.len() < limit {
        let mut added = false;
        for key in &lane_keys {
            if picked.len() == limit {
                break;
            }
            if let Some(queue) = buckets.get_mut(key)
                && let Some(task) = queue.pop_front()
            {
                picked.push(task);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    picked
}

/// Bounded work and fair due-time ordering; reservations do not confer global
/// priority. Blocked tasks move behind other ready tasks while their chain waits.
#[cfg(test)]
pub fn select_due(now: u64, limit: usize) -> Vec<BridgeLog> {
    let due: Vec<u64> = INDEX.with_borrow(|index| {
        index
            .range(vec![2]..vec![3])
            .take(128)
            .take_while(|e| u64::from_be_bytes(e.key()[1..9].try_into().expect("due key")) <= now)
            .map(|e| e.value())
            .collect()
    });
    let mut chains = HashSet::new();
    let mut picked = Vec::new();
    for id in due {
        let Some(task) = get(id) else { continue };
        // Only a task that may sign a payout this round competes for its
        // chain's nonce; one polling a payout it has sent signs nothing.
        if let BridgeTarget::Evm(chain) = &task.to
            && task.to_tx.is_none()
        {
            let wait = if !task.holds_nonce() && chain_reserved_by_other(chain, id) {
                Some(NONCE_HELD_RETRY_MS)
            } else if !chains.insert(chain.clone()) {
                Some(CHAIN_BUSY_RETRY_MS)
            } else {
                None
            };
            if let Some(wait) = wait {
                update(id, |t| t.next_poll_at = now.saturating_add(wait));
                continue;
            }
        }
        picked.push(task);
        if picked.len() == limit {
            break;
        }
    }
    picked
}

#[cfg(test)]
pub fn reset() {
    let ids = TASKS.with_borrow(|tasks| tasks.keys().collect::<Vec<_>>());
    for id in ids {
        remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn task(chain: &str) -> BridgeLog {
        let id = next_id();
        let mut task = super::super::tests::log(
            Principal::from_slice(&[1]),
            BridgeTarget::Icp,
            if chain == "SOL" {
                BridgeTarget::Sol
            } else {
                BridgeTarget::Evm(chain.into())
            },
            BridgeTx::Icp(true, id),
        );
        task.task_id = id;
        task
    }

    #[test]
    fn partial_updates_preserve_identity_and_move_only_changed_indexes() {
        reset();
        let original = task("ETH");
        let id = original.task_id;
        insert(&original);
        let source = transaction_key(&original.from_tx);
        let user = suffix(user_prefix(&original.user), id);
        update(id, |task| task.next_poll_at = 10_000);
        INDEX.with_borrow(|index| {
            assert_eq!(index.get(&source), Some(id));
            assert_eq!(index.get(&user), Some(id));
            assert!(index.get(&suffix(suffix(vec![2], 0), id)).is_none());
            assert_eq!(index.get(&suffix(suffix(vec![2], 10_000), id)), Some(id));
        });
        update(id, |task| {
            task.to_tx = Some(BridgeTx::Evm(false, [9; 32].into()));
            task.error = Some("ETH: temporarily unavailable".into());
            task.error_chain = Some(BridgeTarget::Evm("ETH".into()));
        });
        assert!(chain_reserved_by_other("ETH", id + 1));
        assert!(chain_error(&BridgeTarget::Evm("ETH".into())).is_some());
        update(id, |task| {
            task.stuck = true;
            task.payout_resolution = Some(PayoutResolution::Failed);
        });
        assert!(next_due().is_none());
        assert!(!chain_reserved_by_other("ETH", id + 1));
        assert!(chain_error(&BridgeTarget::Evm("ETH".into())).is_none());
        set_conflict_hold(id, 77, true);
        update(id, |task| {
            task.stuck = false;
            task.next_poll_at = 0;
        });
        assert!(get(id).unwrap().stuck);
        assert!(next_due().is_none());
        remove(id);
        assert_eq!(known_transaction(&original.from_tx), Some(id));
        assert!(by_tx(&original.from_tx).is_none());
    }
    #[test]
    fn three_in_flight_evm_tasks_do_not_starve_solana() {
        reset();
        for chain in ["ETH", "BNB", "BASE"] {
            let mut t = task(chain);
            t.to_tx = Some(BridgeTx::Evm(false, [t.task_id as u8; 32].into()));
            insert(&t);
        }
        let healthy = task("SOL");
        insert(&healthy);
        let first = select_due(0, 3);
        assert_eq!(first.len(), 3);
        for t in first {
            update(t.task_id, |t| t.next_poll_at = 3_000);
        }
        let next = select_due(1_000, 3);
        assert!(next.iter().any(|t| t.task_id == healthy.task_id));
    }
    #[test]
    fn reservations_block_only_the_same_chain_and_errors_use_identity() {
        reset();
        let mut old = task("ETH");
        old.to_tx = Some(BridgeTx::Evm(false, [1; 32].into()));
        old.next_poll_at = 30_000;
        insert(&old);
        let blocked = task("ETH");
        insert(&blocked);
        let mut other = task("SOL");
        other.error = Some("provider unavailable".into());
        other.error_chain = Some(BridgeTarget::Evm("ETHW".into()));
        insert(&other);
        assert!(chain_error(&BridgeTarget::Evm("ETH".into())).is_none());
        assert!(chain_error(&BridgeTarget::Evm("ETHW".into())).is_some());
        let selected = select_due(0, 3);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].task_id, other.task_id);
    }

    fn ids(tasks: Vec<BridgeLog>) -> Vec<u64> {
        let mut ids: Vec<u64> = tasks.into_iter().map(|t| t.task_id).collect();
        ids.sort();
        ids
    }

    #[test]
    fn a_mined_payout_lets_the_next_signer_on_its_chain_go() {
        reset();
        let mut holder = task("ETH");
        holder.to_tx = Some(BridgeTx::Evm(false, [5; 32].into()));
        insert(&holder);
        let signer = task("ETH");
        insert(&signer);

        // The unmined payout holds the nonce: the would-be signer waits a
        // block, and the holder is still polled.
        assert_eq!(ids(select_due(0, 3)), vec![holder.task_id]);
        assert_eq!(
            get(signer.task_id).unwrap().next_poll_at,
            NONCE_HELD_RETRY_MS
        );

        // Once it is mined its nonce is spent, and both are worked on.
        update(holder.task_id, |t| t.payout_mined = Some(true));
        assert!(!chain_reserved_by_other("ETH", signer.task_id));
        assert_eq!(
            ids(select_due(NONCE_HELD_RETRY_MS, 3)),
            vec![holder.task_id, signer.task_id]
        );

        // If a reorg moves it back to pending, it reclaims the chain's nonce.
        update(holder.task_id, |t| t.payout_mined = None);
        assert!(chain_reserved_by_other("ETH", signer.task_id));
        assert_eq!(
            ids(select_due(NONCE_HELD_RETRY_MS, 3)),
            vec![holder.task_id]
        );
    }

    #[test]
    fn would_be_signers_on_one_chain_take_turns() {
        reset();
        let first = task("ETH");
        insert(&first);
        let second = task("ETH");
        insert(&second);
        assert_eq!(ids(select_due(0, 3)), vec![first.task_id]);
        assert_eq!(
            get(second.task_id).unwrap().next_poll_at,
            CHAIN_BUSY_RETRY_MS
        );
    }

    #[test]
    fn pages_are_bounded_and_do_not_expose_signed_bytes() {
        reset();
        let mut t = task("SOL");
        t.from_meta = Some(TxMeta {
            deadline: TxDeadline::Nonce(1),
            raw: Some(vec![7; 10].into()),
            svm_validity: None,
        });
        insert(&t);
        let page = page(Some(t.user), 1, None);
        assert_eq!(page.len(), 1);
        assert!(page[0].from_meta.as_ref().unwrap().raw.is_none());
        assert!(get(t.task_id).unwrap().from_meta.unwrap().raw.is_some());
        assert!(self::super::page(Some(t.user), 1, Some(t.task_id)).is_empty());
    }

    #[test]
    fn nonce_allocation_fills_gaps_but_waits_for_unidentified_legacy_payouts() {
        let mut queued = task("ETH");
        queued.to_tx = Some(BridgeTx::Evm(false, [12; 32].into()));
        insert(&queued);
        assert!(next_evm_nonce("ETH", 10, 4, None).is_err());
        update(queued.task_id, |t| {
            t.to_meta = Some(TxMeta {
                deadline: TxDeadline::Nonce(11),
                raw: None,
                svm_validity: None,
            })
        });
        assert_eq!(next_evm_nonce("ETH", 10, 4, None), Ok(10));
        assert_eq!(next_evm_nonce("ETH", 11, 4, None), Ok(12));
        update(queued.task_id, |t| t.payout_mined = Some(true));
        assert_eq!(next_evm_nonce("ETH", 10, 4, None), Ok(12));
    }

    #[test]
    fn select_due_for_round_allows_unfinalized_deposits_and_tracks_live_nonces() {
        reset();
        STATE.with_borrow_mut(|s| {
            s.chain_configs.insert(
                "ETH".into(),
                ChainConfig {
                    nonce_window: Some(1),
                    ..Default::default()
                },
            );
        });
        let mut holder = task("ETH");
        holder.to_tx = Some(BridgeTx::Evm(false, [5; 32].into()));
        holder.to_meta = Some(TxMeta {
            deadline: TxDeadline::Nonce(10),
            raw: None,
            svm_validity: None,
        });
        insert(&holder);
        // An unfinalized deposit targeting ETH must NOT be blocked by ETH's payout nonce!
        let mut incoming = task("ETH");
        incoming.from = BridgeTarget::Sol;
        incoming.from_tx = BridgeTx::Sol(false, [6; 64].into());
        insert(&incoming);
        let picked = ids(select_due_for_round(0, 8));
        assert!(picked.contains(&holder.task_id));
        assert!(picked.contains(&incoming.task_id));

        // Even once mined, the allocator still reserves nonce 10 until finality!
        update(holder.task_id, |t| t.payout_mined = Some(true));
        assert_eq!(next_evm_nonce("ETH", 10, 4, None), Ok(11));
        assert_eq!(next_evm_nonce("ETH", 10, 4, Some(holder.task_id)), Ok(10));

        // Single transient error does not hit threshold 3.
        update(holder.task_id, |t| {
            t.error = Some("blip".into());
            t.error_chain = Some(BridgeTarget::Evm("ETH".into()));
        });
        assert!(chain_error_at_least(&BridgeTarget::Evm("ETH".into()), 1).is_some());
        assert!(chain_error_at_least(&BridgeTarget::Evm("ETH".into()), 3).is_none());
        STATE.with_borrow_mut(|s| s.chain_configs.remove("ETH"));
    }

    #[test]
    fn wake_all_backfills_v061_tasks_and_prunes_rollback_orphans() {
        reset();
        // 1. Simulate tasks written by v0.6.1 (no namespace 7 or 8 keys in INDEX).
        let mut deposit = task("ICP");
        deposit.from = BridgeTarget::Evm("ETH".into());
        deposit.from_tx = BridgeTx::Evm(false, [0x11; 32].into());
        insert(&deposit);
        let mut payout = task("ETH");
        payout.to_tx = Some(BridgeTx::Evm(false, [0x22; 32].into()));
        payout.to_meta = Some(TxMeta {
            deadline: TxDeadline::Nonce(42),
            raw: None,
            svm_validity: None,
        });
        insert(&payout);
        INDEX.with_borrow_mut(|index| {
            let legacy_strip: Vec<Vec<u8>> = index
                .range((Included(vec![7]), Excluded(vec![9])))
                .map(|e| e.key().clone())
                .collect();
            for k in legacy_strip {
                index.remove(&k);
            }
        });
        wake_all();
        assert!(SECONDARY_INDEX_READY.get());
        assert!(unconfirmed_deposit(
            deposit.user,
            &BridgeTarget::Evm("ETH".into())
        ));
        assert_eq!(next_evm_nonce("ETH", 42, 4, None), Ok(43));

        // 2. Simulate rollback to v0.6.1 deleting TASKS without clearing namespaces 7 & 8.
        TASKS.with_borrow_mut(|tasks| {
            tasks.remove(&deposit.task_id);
            tasks.remove(&payout.task_id);
        });
        wake_all();
        assert!(!unconfirmed_deposit(
            deposit.user,
            &BridgeTarget::Evm("ETH".into())
        ));
        assert_eq!(next_evm_nonce("ETH", 42, 4, None), Ok(42));
        let remaining_7_8 =
            INDEX.with_borrow(|index| index.range((Included(vec![7]), Excluded(vec![9]))).count());
        assert_eq!(remaining_7_8, 0);
    }

    #[test]
    fn live_unmined_evm_count_tracks_active_and_pending_signature_router_approvals() {
        reset();
        STATE.with_borrow_mut(|s| {
            s.pending_router_approvals.insert(
                "ETH".into(),
                model::PendingRouterApproval {
                    spender: Address::from([0xaa; 20]),
                    amount: 100,
                    transfer: SignedTransfer {
                        tx: BridgeTx::Evm(false, [0; 32].into()),
                        meta: TxMeta {
                            deadline: TxDeadline::Nonce(7),
                            raw: None,
                            svm_validity: None,
                        },
                    },
                    pending_signature: true,
                    max_fee_per_gas: 10,
                    max_priority_fee_per_gas: 2,
                },
            );
        });
        assert_eq!(live_unmined_evm_count("ETH", None), 1);
        assert_eq!(next_evm_nonce("ETH", 7, 4, None), Ok(8));

        // Once mined and raw bytes stripped (still retained briefly for shallow reorg safety),
        // it no longer consumes an unmined slot, while still reserving nonce 7 if `first` reorgs back.
        STATE.with_borrow_mut(|s| {
            s.pending_router_approvals
                .get_mut("ETH")
                .unwrap()
                .pending_signature = false;
        });
        assert_eq!(live_unmined_evm_count("ETH", None), 0);
        assert_eq!(next_evm_nonce("ETH", 7, 4, None), Ok(8));
        STATE.with_borrow_mut(|s| s.pending_router_approvals.remove("ETH"));
    }
}
