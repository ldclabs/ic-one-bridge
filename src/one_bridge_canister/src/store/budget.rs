//! Admission and gas budgets are charged before external work and survive an
//! upgrade. Public work cannot spend the reserve used by outstanding payments.
use super::*;

const HOUR_MS: u64 = 3_600_000;

/// Headroom held for each subsidized request that may still issue HTTPS
/// outcalls and one threshold signature. Admission counts the current request
/// as well as every request already suspended at an await, so their remaining
/// work cannot consume `min_cycles_reserve`.
const PUBLIC_REQUEST_CYCLES_HEADROOM: u128 = 100_000_000_000;

#[derive(Clone, Debug, CandidType, Serialize, Deserialize)]
pub struct ResourceLimits {
    pub requests_per_hour: u32,
    pub requests_per_user_hour: u32,
    pub max_active_requests: u32,
    pub max_pending: u32,
    pub max_pending_per_user: u32,
    pub min_cycles_reserve: u128,
}
impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            requests_per_hour: 120,
            requests_per_user_hour: 12,
            max_active_requests: 16,
            max_pending: 512,
            max_pending_per_user: 32,
            min_cycles_reserve: 2_000_000_000_000,
        }
    }
}
impl ResourceLimits {
    pub fn validate(&self) -> Result<(), String> {
        if self.requests_per_hour == 0
            || self.requests_per_hour > 10_000
            || self.requests_per_user_hour == 0
            || self.requests_per_user_hour > self.requests_per_hour
            || self.max_active_requests == 0
            || self.max_active_requests > 128
            || self.max_pending == 0
            || self.max_pending > 100_000
            || self.max_pending_per_user == 0
            || self.max_pending_per_user > 1000
            || self.max_pending_per_user > self.max_pending
            || self.min_cycles_reserve < 100_000_000_000
        {
            return Err(
                "invalid resource limits: nonzero bounded quotas and a cycles reserve are required"
                    .into(),
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, CandidType, Serialize, Deserialize)]
pub struct EvmFeeLimits {
    pub max_fee_per_gas: u128,
    pub max_priority_fee_per_gas: u128,
    pub max_transaction_fee: u128,
    pub max_hourly_fee: u128,
}
impl Default for EvmFeeLimits {
    fn default() -> Self {
        Self {
            max_fee_per_gas: 500_000_000_000,
            max_priority_fee_per_gas: 25_000_000_000,
            max_transaction_fee: 50_000_000_000_000_000,
            max_hourly_fee: 500_000_000_000_000_000,
        }
    }
}
impl EvmFeeLimits {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_fee_per_gas == 0
            || self.max_priority_fee_per_gas > self.max_fee_per_gas
            || self.max_transaction_fee == 0
            || self.max_transaction_fee > self.max_hourly_fee
        {
            return Err("invalid EVM fee limits".into());
        }
        Ok(())
    }
    pub fn transaction_cost(&self, gas: u64, max_fee: u128, tip: u128) -> Result<u128, String> {
        let cost = u128::from(gas)
            .checked_mul(max_fee)
            .ok_or_else(|| "gas cost overflow".to_string())?;
        if max_fee > self.max_fee_per_gas
            || tip > self.max_priority_fee_per_gas
            || tip > max_fee
            || cost > self.max_transaction_fee
        {
            return Err("gas quote exceeds configured transaction or priority fee limits".into());
        }
        Ok(cost)
    }
}

/// Request quota category. Separating fee-paying ICP-origin bridges from
/// subsidized external RPC calls and ad-hoc wallet transfer helpers stops
/// zero-cost spam from locking out legitimate bridge traffic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaKind {
    /// `bridge("ICP", ...)` — pulls user tokens via local ledger before any
    /// external RPC or signing runs; receives a higher quota and skips the
    /// 100B-cycle in-flight outcall headroom on admission.
    PaidBridge,
    /// Subsidized external reads/signing (`bridge("EVM/SOL", ...)`,
    /// `claim_deposit`, `resume_operation`, `recheck_task`).
    Subsidized,
    /// Ad-hoc wallet helpers (`erc20_transfer*`, `evm_transfer_tx`,
    /// `spl_transfer_tx`, `sol_transfer_tx`).
    WalletTransfer,
}

/// Paid ICP-origin bridge hourly ceiling scaled from `ResourceLimits`.
pub fn paid_bridge_limits(limits: &ResourceLimits) -> (u32, u32) {
    (
        limits.requests_per_hour.saturating_mul(10).min(100_000),
        limits.requests_per_user_hour.saturating_mul(10).min(10_000),
    )
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct UsageWindow {
    hour: u64,
    calls: u32,
    users: HashMap<Principal, u32>,
    #[serde(default)]
    prev_hour: u64,
    #[serde(default)]
    prev_calls: u32,
    #[serde(default)]
    prev_users: HashMap<Principal, u32>,
}

impl UsageWindow {
    fn rotate(&mut self, hour: u64) {
        if self.hour == hour {
            return;
        }
        if self.hour.saturating_add(1) == hour {
            self.prev_hour = self.hour;
            self.prev_calls = self.calls;
            self.prev_users = std::mem::take(&mut self.users);
        } else {
            self.prev_hour = 0;
            self.prev_calls = 0;
            self.prev_users.clear();
            self.users.clear();
        }
        self.hour = hour;
        self.calls = 0;
    }

    fn effective(&self, user: &Principal, now: u64) -> (u32, u32) {
        let hour = now / HOUR_MS;
        let elapsed = now % HOUR_MS;
        let weight = HOUR_MS.saturating_sub(elapsed);
        let (cur_calls, cur_user, prev_calls, prev_user) = if self.hour == hour {
            (
                self.calls,
                self.users.get(user).copied().unwrap_or(0),
                if self.prev_hour.saturating_add(1) == hour {
                    self.prev_calls
                } else {
                    0
                },
                if self.prev_hour.saturating_add(1) == hour {
                    self.prev_users.get(user).copied().unwrap_or(0)
                } else {
                    0
                },
            )
        } else if self.hour.saturating_add(1) == hour {
            (0, 0, self.calls, self.users.get(user).copied().unwrap_or(0))
        } else {
            (0, 0, 0, 0)
        };
        let decay = |v: u32| -> u32 { ((u64::from(v).saturating_mul(weight)) / HOUR_MS) as u32 };
        (
            cur_calls.saturating_add(decay(prev_calls)),
            cur_user.saturating_add(decay(prev_user)),
        )
    }

    fn check(
        &self,
        user: &Principal,
        now: u64,
        global_limit: u32,
        user_limit: u32,
    ) -> Result<(), String> {
        let (eff_global, eff_user) = self.effective(user, now);
        if eff_global >= global_limit || eff_user >= user_limit {
            return Err("hourly request budget exhausted; retry in the next hour".into());
        }
        Ok(())
    }

    fn record(&mut self, user: Principal, now: u64) {
        let hour = now / HOUR_MS;
        self.rotate(hour);
        self.calls = self.calls.saturating_add(1);
        *self.users.entry(user).or_insert(0) += 1;
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Usage {
    hour: u64,
    calls: u32,
    users: HashMap<Principal, u32>,
    gas: HashMap<String, (u64, u128)>,
    #[serde(default)]
    prev_hour: u64,
    #[serde(default)]
    prev_calls: u32,
    #[serde(default)]
    prev_users: HashMap<Principal, u32>,
    #[serde(default)]
    paid: UsageWindow,
    #[serde(default)]
    wallet: UsageWindow,
    #[serde(default)]
    wallet_last_at: HashMap<Principal, u64>,
}

impl Usage {
    fn subsidized_effective(&self, user: &Principal, now: u64) -> (u32, u32) {
        let hour = now / HOUR_MS;
        let elapsed = now % HOUR_MS;
        let weight = HOUR_MS.saturating_sub(elapsed);
        let (cur_calls, cur_user, prev_calls, prev_user) = if self.hour == hour {
            (
                self.calls,
                self.users.get(user).copied().unwrap_or(0),
                if self.prev_hour.saturating_add(1) == hour {
                    self.prev_calls
                } else {
                    0
                },
                if self.prev_hour.saturating_add(1) == hour {
                    self.prev_users.get(user).copied().unwrap_or(0)
                } else {
                    0
                },
            )
        } else if self.hour.saturating_add(1) == hour {
            (0, 0, self.calls, self.users.get(user).copied().unwrap_or(0))
        } else {
            (0, 0, 0, 0)
        };
        let decay = |v: u32| -> u32 { ((u64::from(v).saturating_mul(weight)) / HOUR_MS) as u32 };
        (
            cur_calls.saturating_add(decay(prev_calls)),
            cur_user.saturating_add(decay(prev_user)),
        )
    }

    fn rotate_subsidized(&mut self, hour: u64) {
        if self.hour == hour {
            return;
        }
        if self.hour.saturating_add(1) == hour {
            self.prev_hour = self.hour;
            self.prev_calls = self.calls;
            self.prev_users = std::mem::take(&mut self.users);
        } else {
            self.prev_hour = 0;
            self.prev_calls = 0;
            self.prev_users.clear();
            self.users.clear();
        }
        self.hour = hour;
        self.calls = 0;
    }
}

thread_local! {
    static USAGE_STORE: RefCell<StableCell<Cbor<Usage>, Memory>> = RefCell::new(StableCell::init(memory(mem::USAGE), Cbor(Usage::default())));
    /// The working copy, loaded on first use and written back by `save`
    /// before an upgrade, so a request does not re-encode every caller's
    /// count. A trap rolls it back like any other state.
    static USAGE: RefCell<Option<Usage>> = const { RefCell::new(None) };
    /// Per-task cooldown timestamps for non-controller `recheck_task` calls.
    static RECHECK_COOLDOWN: RefCell<HashMap<u64, u64>> = RefCell::new(HashMap::new());
}

const RECHECK_COOLDOWN_MS: u64 = 60_000;

pub fn check_and_record_recheck(task_id: u64, now: u64) -> Result<(), String> {
    RECHECK_COOLDOWN.with_borrow_mut(|map| {
        if let Some(&last) = map.get(&task_id)
            && now.saturating_sub(last) < RECHECK_COOLDOWN_MS
        {
            return Err("task was rechecked recently; please wait a minute before retrying".into());
        }
        if map.len() >= 4096 {
            map.retain(|_, last| now.saturating_sub(*last) < RECHECK_COOLDOWN_MS);
        }
        map.insert(task_id, now);
        Ok(())
    })
}

fn with_usage<R>(f: impl FnOnce(&mut Usage) -> R) -> R {
    USAGE.with_borrow_mut(|usage| {
        f(usage.get_or_insert_with(|| USAGE_STORE.with_borrow(|cell| cell.get().0.clone())))
    })
}

fn with_usage_ref<R>(f: impl FnOnce(&Usage) -> R) -> R {
    USAGE.with_borrow_mut(|usage| {
        let u = usage.get_or_insert_with(|| USAGE_STORE.with_borrow(|cell| cell.get().0.clone()));
        f(u)
    })
}

/// Persists the budgets so that an upgrade does not reset them.
pub fn save() {
    if let Some(usage) = USAGE.with_borrow(Clone::clone) {
        USAGE_STORE.with_borrow_mut(|cell| {
            cell.set(Cbor(usage));
        });
    }
}

fn check_cycles_and_active(
    limits: &ResourceLimits,
    cycles: u128,
    active: usize,
    kind: QuotaKind,
) -> Result<(), String> {
    let required_cycles = match kind {
        QuotaKind::PaidBridge => limits.min_cycles_reserve,
        QuotaKind::Subsidized | QuotaKind::WalletTransfer => {
            let active_with_current = (active as u128)
                .checked_add(1)
                .ok_or_else(|| "active request count overflow".to_string())?;
            active_with_current
                .checked_mul(PUBLIC_REQUEST_CYCLES_HEADROOM)
                .and_then(|headroom| limits.min_cycles_reserve.checked_add(headroom))
                .ok_or_else(|| "cycles reserve calculation overflow".to_string())?
        }
    };
    if cycles < required_cycles {
        return Err("public work is paused to preserve cycles for pending payments".into());
    }
    let active_cap = match kind {
        QuotaKind::PaidBridge => (limits.max_active_requests as usize).saturating_mul(2),
        QuotaKind::Subsidized | QuotaKind::WalletTransfer => limits.max_active_requests as usize,
    };
    if active >= active_cap {
        return Err("too many active requests; retry later".into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_quota(
    usage: &Usage,
    limits: &ResourceLimits,
    wallet_policy: &WalletTransferPolicy,
    user: &Principal,
    now: u64,
    cycles: u128,
    active: usize,
    kind: QuotaKind,
) -> Result<(), String> {
    check_cycles_and_active(limits, cycles, active, kind)?;
    match kind {
        QuotaKind::PaidBridge => {
            let (global_limit, user_limit) = paid_bridge_limits(limits);
            usage.paid.check(user, now, global_limit, user_limit)
        }
        QuotaKind::Subsidized => {
            let (eff_global, eff_user) = usage.subsidized_effective(user, now);
            if eff_global >= limits.requests_per_hour || eff_user >= limits.requests_per_user_hour {
                return Err("hourly request budget exhausted; retry in the next hour".into());
            }
            Ok(())
        }
        QuotaKind::WalletTransfer => {
            if wallet_policy.cooldown_secs > 0
                && let Some(&last) = usage.wallet_last_at.get(user)
                && now.saturating_sub(last) < wallet_policy.cooldown_secs.saturating_mul(1_000)
            {
                return Err("wallet transfer helper is cooling down; retry shortly".into());
            }
            // Also respect the operator's per-user ceiling in `ResourceLimits`
            // so lowering `requests_per_user_hour` immediately throttles helpers.
            let (_, sub_user) = usage.subsidized_effective(user, now);
            if sub_user >= limits.requests_per_user_hour {
                return Err("hourly request budget exhausted; retry in the next hour".into());
            }
            let effective_user_cap = wallet_policy
                .requests_per_user_hour
                .min(limits.requests_per_user_hour);
            usage.wallet.check(
                user,
                now,
                wallet_policy.requests_per_hour,
                effective_user_cap,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn charge_inner(
    usage: &mut Usage,
    limits: &ResourceLimits,
    wallet_policy: &WalletTransferPolicy,
    user: Principal,
    now: u64,
    cycles: u128,
    active: usize,
    kind: QuotaKind,
) -> Result<(), String> {
    check_quota(
        usage,
        limits,
        wallet_policy,
        &user,
        now,
        cycles,
        active,
        kind,
    )?;
    match kind {
        QuotaKind::PaidBridge => {
            usage.paid.record(user, now);
        }
        QuotaKind::Subsidized => {
            usage.rotate_subsidized(now / HOUR_MS);
            usage.calls = usage.calls.saturating_add(1);
            *usage.users.entry(user).or_insert(0) += 1;
        }
        QuotaKind::WalletTransfer => {
            usage.wallet.record(user, now);
            if wallet_policy.cooldown_secs > 0 {
                if usage.wallet_last_at.len() >= 4096 {
                    let window_ms = wallet_policy.cooldown_secs.saturating_mul(1_000);
                    usage
                        .wallet_last_at
                        .retain(|_, last| now.saturating_sub(*last) < window_ms);
                }
                usage.wallet_last_at.insert(user, now);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn charge(
    usage: &mut Usage,
    limits: &ResourceLimits,
    user: Principal,
    now: u64,
    cycles: u128,
    active: usize,
) -> Result<(), String> {
    charge_inner(
        usage,
        limits,
        &WalletTransferPolicy::default(),
        user,
        now,
        cycles,
        active,
        QuotaKind::Subsidized,
    )
}

fn is_privileged(user: &Principal) -> bool {
    #[cfg(test)]
    {
        let _ = user;
        false
    }
    #[cfg(not(test))]
    {
        ic_cdk::api::is_controller(user)
            || STATE.with_borrow(|s| s.governance_canister == Some(*user))
    }
}

fn current_cycles() -> u128 {
    #[cfg(test)]
    {
        u128::MAX
    }
    #[cfg(not(test))]
    {
        ic_cdk::api::canister_cycle_balance()
    }
}

fn other_active_users(user: &Principal) -> usize {
    ACTIVE_BRIDGE_USERS.with_borrow(|users| users.len() - usize::from(users.contains(user)))
}

/// Read-only admission guard: rejects callers that are already over quota
/// without mutating usage counters, so invalid/unauthorized calls cannot drain
/// the global hourly budget.
pub fn check_admit(user: Principal, kind: QuotaKind) -> Result<(), String> {
    if is_privileged(&user) {
        return Ok(());
    }
    let (limits, wallet_policy) =
        STATE.with_borrow(|s| (s.resource_limits.clone(), s.wallet_transfer_policy.clone()));
    let active = other_active_users(&user);
    let cycles = current_cycles();
    with_usage_ref(|usage| {
        check_quota(
            usage,
            &limits,
            &wallet_policy,
            &user,
            now_ms(),
            cycles,
            active,
            kind,
        )
    })
}

/// Commits one request against `kind`'s sliding-window quota. Called only
/// *after* argument, auth, and local state validation pass.
pub fn admit_kind(user: Principal, kind: QuotaKind) -> Result<(), String> {
    if is_privileged(&user) {
        return Ok(());
    }
    let (limits, wallet_policy) =
        STATE.with_borrow(|s| (s.resource_limits.clone(), s.wallet_transfer_policy.clone()));
    let active = other_active_users(&user);
    let cycles = current_cycles();
    with_usage(|usage| {
        charge_inner(
            usage,
            &limits,
            &wallet_policy,
            user,
            now_ms(),
            cycles,
            active,
            kind,
        )
    })
}

pub fn reserve_gas(chain: &str, cost: u128, now: u64, limit: u128) -> Result<(), String> {
    with_usage(|usage| {
        let bucket = usage.gas.entry(chain.into()).or_insert((now / HOUR_MS, 0));
        if bucket.0 != now / HOUR_MS {
            *bucket = (now / HOUR_MS, 0);
        }
        let total = bucket
            .1
            .checked_add(cost)
            .ok_or_else(|| "gas budget overflow".to_string())?;
        if total > limit {
            return Err("hourly bridge gas budget exhausted".into());
        }
        bucket.1 = total;
        Ok(())
    })
}

/// Releases reserved gas when a threshold signature is cleanly refused or a
/// payout expires without executing in the same hour bucket.
pub fn refund_gas(chain: &str, cost: u128, now: u64) {
    with_usage(|usage| {
        if let Some(bucket) = usage.gas.get_mut(chain)
            && bucket.0 == now / HOUR_MS
        {
            bucket.1 = bucket.1.saturating_sub(cost);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_active_slot_admits_its_owner_and_refuses_another_caller() {
        STATE.with_borrow_mut(|s| s.resource_limits.max_active_requests = 1);
        let alice = Principal::from_slice(&[1]);
        let bob = Principal::from_slice(&[2]);
        let guard = acquire_active_bridge_user(alice).unwrap();
        assert!(admit_kind(alice, QuotaKind::WalletTransfer).is_ok());
        assert!(check_admit(bob, QuotaKind::WalletTransfer).is_err());
        drop(guard);
        assert!(check_admit(bob, QuotaKind::WalletTransfer).is_ok());
    }

    #[test]
    fn funded_repeated_requests_and_sybil_requests_are_bounded() {
        let limits = ResourceLimits {
            requests_per_hour: 3,
            requests_per_user_hour: 2,
            ..Default::default()
        };
        let mut usage = Usage::default();
        let alice = Principal::from_slice(&[1]);
        let bob = Principal::from_slice(&[2]);
        assert!(charge(&mut usage, &limits, alice, 0, u128::MAX, 0).is_ok());
        assert!(charge(&mut usage, &limits, alice, 1, u128::MAX, 0).is_ok());
        assert!(charge(&mut usage, &limits, alice, 2, u128::MAX, 0).is_err());
        assert!(charge(&mut usage, &limits, bob, 3, u128::MAX, 0).is_ok());
        assert!(
            charge(
                &mut usage,
                &limits,
                Principal::from_slice(&[3]),
                4,
                u128::MAX,
                0
            )
            .is_err()
        );
        // Sliding window holds full weight right at the hour boundary (preventing
        // a 2x burst across xx:59:59 -> xx+1:00:00), decays linearly through the
        // next hour, and clears completely by 2 * HOUR_MS.
        assert!(charge(&mut usage, &limits, alice, HOUR_MS, u128::MAX, 0).is_err());
        assert!(
            charge(
                &mut usage,
                &limits,
                alice,
                HOUR_MS + HOUR_MS / 2,
                u128::MAX,
                0
            )
            .is_ok()
        );
        assert!(charge(&mut usage, &limits, alice, 2 * HOUR_MS, u128::MAX, 0).is_ok());
        assert!(charge(&mut usage, &limits, alice, 2 * HOUR_MS, 0, 0).is_err());
    }

    #[test]
    fn paid_bridge_and_wallet_transfer_quotas_are_isolated_from_subsidized_spam() {
        let limits = ResourceLimits {
            requests_per_hour: 2,
            requests_per_user_hour: 2,
            ..Default::default()
        };
        let wallet = WalletTransferPolicy {
            requests_per_hour: 2,
            requests_per_user_hour: 1,
            cooldown_secs: 60,
            cycles_fee: 0,
            token_fee: 0,
        };
        let mut usage = Usage::default();
        let spammer = Principal::from_slice(&[9]);
        let alice = Principal::from_slice(&[10]);

        // Exhaust subsidized global quota completely.
        assert!(
            charge_inner(
                &mut usage,
                &limits,
                &wallet,
                spammer,
                1_000,
                u128::MAX,
                0,
                QuotaKind::Subsidized
            )
            .is_ok()
        );
        assert!(
            charge_inner(
                &mut usage,
                &limits,
                &wallet,
                spammer,
                1_001,
                u128::MAX,
                0,
                QuotaKind::Subsidized
            )
            .is_ok()
        );
        assert!(
            check_quota(
                &usage,
                &limits,
                &wallet,
                &alice,
                1_002,
                u128::MAX,
                0,
                QuotaKind::Subsidized
            )
            .is_err()
        );
        // Paid ICP-origin bridge still admits Alice (and only requires min_cycles_reserve).
        assert!(
            charge_inner(
                &mut usage,
                &limits,
                &wallet,
                alice,
                1_003,
                limits.min_cycles_reserve,
                0,
                QuotaKind::PaidBridge
            )
            .is_ok()
        );
        // Read-only check never mutates usage.
        let calls_before = usage.calls;
        assert!(
            check_quota(
                &usage,
                &limits,
                &wallet,
                &alice,
                1_004,
                u128::MAX,
                0,
                QuotaKind::WalletTransfer
            )
            .is_ok()
        );
        assert_eq!(usage.calls, calls_before);
        // Wallet transfer helper enforces its own stricter cooldown & per-user limit.
        assert!(
            charge_inner(
                &mut usage,
                &limits,
                &wallet,
                alice,
                1_004,
                u128::MAX,
                0,
                QuotaKind::WalletTransfer
            )
            .is_ok()
        );
        assert!(
            charge_inner(
                &mut usage,
                &limits,
                &wallet,
                alice,
                2_000,
                u128::MAX,
                0,
                QuotaKind::WalletTransfer
            )
            .is_err()
        );
    }

    #[test]
    fn refund_gas_restores_hourly_budget_in_same_hour() {
        let chain = "TESTGAS";
        reserve_gas(chain, 100, 10_000, 150).unwrap();
        assert!(reserve_gas(chain, 60, 10_001, 150).is_err());
        refund_gas(chain, 100, 10_002);
        assert!(reserve_gas(chain, 120, 10_003, 150).is_ok());
    }
    #[test]
    fn an_affordable_extreme_tip_is_still_rejected() {
        let limits = EvmFeeLimits::default();
        assert!(
            limits
                .transaction_cost(84_000, 1_200_000_002_000_000, 1_200_000_000_000_000)
                .is_err()
        );
        assert!(
            limits
                .transaction_cost(84_000, 3_000_000_000, 1_000_000_000)
                .is_ok()
        );
    }

    #[test]
    fn admission_reserves_headroom_for_current_and_suspended_requests() {
        let limits = ResourceLimits::default();
        let user = Principal::from_slice(&[11]);
        let mut usage = Usage::default();
        assert!(charge(&mut usage, &limits, user, 0, limits.min_cycles_reserve, 0).is_err());

        let mut usage = Usage::default();
        assert!(
            charge(
                &mut usage,
                &limits,
                user,
                0,
                limits.min_cycles_reserve + PUBLIC_REQUEST_CYCLES_HEADROOM,
                0
            )
            .is_ok()
        );

        let mut usage = Usage::default();
        assert!(
            charge(
                &mut usage,
                &limits,
                user,
                0,
                limits.min_cycles_reserve + PUBLIC_REQUEST_CYCLES_HEADROOM,
                1
            )
            .is_err()
        );
    }
}
