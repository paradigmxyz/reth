//! A memory budget shared by the RPC requests that can hold a lot of memory.
//!
//! Tracing, proof, simulation and multi-call requests take units of the budget, the MiB their
//! parameters allow them to hold at most, until their work is done. A request that needs more than
//! the whole budget takes all of it and runs alone. A request waits at most [`MEMORY_BUDGET_WAIT`]
//! for its units and then fails with [`EthApiError::MemoryBudgetExhausted`], so that the caller can
//! retry elsewhere instead of queueing behind the work the node is doing.
//!
//! Requests wait for units in order, so a large request is not starved by smaller ones. A request
//! that also needs a permit to run, such as a tracing permit, takes both with [`admit`] or, after
//! looking up what it runs on under the permit, [`admit_holding`]; neither waits for one while
//! holding the other.

use crate::EthApiError;
use alloy_rpc_types_eth::{state::StateOverride, TransactionRequest};
use std::{num::NonZeroU32, sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

/// How long a request waits for its share of the memory budget before it fails.
pub const MEMORY_BUDGET_WAIT: Duration = Duration::from_millis(200);

const MIB: u64 = 1024 * 1024;

/// Memory, in bytes, the first traced call of a request may hold besides what its tracer records:
/// its execution state and the response built from the trace.
const TRACE_CALL_BYTES: u64 = 16 * MIB;

/// Memory, in bytes, every further traced call of a request may hold besides what its tracer
/// records. The calls of a request run one after another and build one response, so only the first
/// needs [`TRACE_CALL_BYTES`].
const TRACE_NEXT_CALL_BYTES: u64 = 4 * MIB;

/// Memory, in bytes, every simulated block holds besides what its calls' gas pays for.
const SIMULATED_BLOCK_BYTES: u64 = MIB;

/// Memory, in bytes, every executed call holds besides what its gas pays for.
const CALL_BYTES: u64 = 64 * 1024;

/// Memory, in bytes, an overridden account holds besides its code and storage: its parsed override
/// and the cached account it becomes.
const ACCOUNT_OVERRIDE_BYTES: u64 = 1024;

/// Memory, in bytes, an overridden storage slot holds in the request and in the state it is
/// applied to.
const SLOT_OVERRIDE_BYTES: u64 = 128;

/// The memory, in MiB, that the heavy RPC requests of a node may hold at once.
///
/// Clones share the same budget.
#[derive(Debug, Clone)]
pub struct RpcMemoryBudget {
    units: Arc<Semaphore>,
    total_mib: u32,
}

impl RpcMemoryBudget {
    /// Creates a budget of `total_mib` MiB.
    pub fn new(total_mib: NonZeroU32) -> Self {
        let total_mib = total_mib.get();
        Self { units: Arc::new(Semaphore::new(total_mib as usize)), total_mib }
    }

    /// Returns the size of the budget in MiB.
    pub const fn total_mib(&self) -> u32 {
        self.total_mib
    }

    /// Returns the MiB of the budget not taken by any request.
    pub fn available_mib(&self) -> usize {
        self.units.available_permits()
    }

    /// Takes `weight_mib` MiB of the budget, or all of it if the weight exceeds the budget.
    ///
    /// The permit holds the units until it is dropped. Returns
    /// [`EthApiError::MemoryBudgetExhausted`] if the units are not available within
    /// [`MEMORY_BUDGET_WAIT`].
    pub async fn acquire(&self, weight_mib: u64) -> Result<MemoryPermit, EthApiError> {
        self.acquire_until(weight_mib, Instant::now() + MEMORY_BUDGET_WAIT).await
    }

    /// Takes a permit of `permits` and `weight_mib` MiB of the budget together.
    ///
    /// The request waits for the permit without holding any of the budget, and for the budget
    /// without holding the permit, so that requests queued for one hold none of the other. Returns
    /// [`EthApiError::MemoryBudgetExhausted`] once it has waited [`MEMORY_BUDGET_WAIT`] in total
    /// for the budget, however long it queued for the permit.
    pub async fn acquire_with(
        &self,
        permits: &Arc<Semaphore>,
        weight_mib: u64,
    ) -> Result<Admission, EthApiError> {
        let permit = acquire_permit(permits).await?;
        self.acquire_holding(permit, permits, weight_mib).await
    }

    /// Takes `weight_mib` MiB of the budget for a request that already holds `permit` of
    /// `permits`, such as one that looked up what it runs on under the permit.
    ///
    /// If the budget is not free now, the request gives the permit back while it waits for the
    /// budget, see [`Self::acquire_with`].
    pub async fn acquire_holding(
        &self,
        permit: OwnedSemaphorePermit,
        permits: &Arc<Semaphore>,
        weight_mib: u64,
    ) -> Result<Admission, EthApiError> {
        if let Some(memory) = self.try_acquire(weight_mib) {
            return Ok(Admission { _permit: permit, _memory: Some(memory) })
        }
        drop(permit);
        // Only the time spent waiting for the budget counts against its wait.
        let mut wait = MEMORY_BUDGET_WAIT;
        loop {
            let start = Instant::now();
            let memory = self.acquire_until(weight_mib, start + wait).await?;
            wait = wait.saturating_sub(start.elapsed());
            if let Ok(permit) = permits.clone().try_acquire_owned() {
                return Ok(Admission { _permit: permit, _memory: Some(memory) })
            }
            drop(memory);
            let permit = acquire_permit(permits).await?;
            if let Some(memory) = self.try_acquire(weight_mib) {
                return Ok(Admission { _permit: permit, _memory: Some(memory) })
            }
        }
    }

    /// Returns the units a request of `weight_mib` MiB takes: at least one, at most all.
    fn units(&self, weight_mib: u64) -> u32 {
        u32::try_from(weight_mib).unwrap_or(u32::MAX).clamp(1, self.total_mib)
    }

    /// Takes `weight_mib` MiB of the budget if they are free now.
    fn try_acquire(&self, weight_mib: u64) -> Option<MemoryPermit> {
        self.units
            .clone()
            .try_acquire_many_owned(self.units(weight_mib))
            .ok()
            .map(|units| MemoryPermit { _units: units })
    }

    /// Takes `weight_mib` MiB of the budget, waiting for it in order until `deadline`.
    ///
    /// The first waiting request collects units as they free up and later ones queue behind it,
    /// so that a request as large as the whole budget gets it once the requests before it end.
    /// The wait is short, which bounds how long its partial units sit unused.
    async fn acquire_until(
        &self,
        weight_mib: u64,
        deadline: Instant,
    ) -> Result<MemoryPermit, EthApiError> {
        match tokio::time::timeout_at(
            deadline,
            self.units.clone().acquire_many_owned(self.units(weight_mib)),
        )
        .await
        {
            Ok(Ok(units)) => Ok(MemoryPermit { _units: units }),
            Ok(Err(_)) => Err(EthApiError::InternalEthError),
            Err(_) => Err(EthApiError::MemoryBudgetExhausted { weight_mib }),
        }
    }
}

/// Units of the memory budget a request holds until it is dropped.
#[derive(Debug)]
pub struct MemoryPermit {
    _units: OwnedSemaphorePermit,
}

/// A request's permit to run and the memory budget it took, both held until it is dropped.
#[derive(Debug)]
pub struct Admission {
    _permit: OwnedSemaphorePermit,
    _memory: Option<MemoryPermit>,
}

/// Takes a permit of `permits` and, if memory is budgeted, `weight_mib` MiB of `budget`, see
/// [`RpcMemoryBudget::acquire_with`].
pub async fn admit(
    budget: Option<&RpcMemoryBudget>,
    permits: &Arc<Semaphore>,
    weight_mib: u64,
) -> Result<Admission, EthApiError> {
    let permit = acquire_permit(permits).await?;
    admit_holding(budget, permit, permits, weight_mib).await
}

/// Admits a request that already holds `permit` of `permits`, taking `weight_mib` MiB of
/// `budget` if memory is budgeted, see [`RpcMemoryBudget::acquire_holding`].
pub async fn admit_holding(
    budget: Option<&RpcMemoryBudget>,
    permit: OwnedSemaphorePermit,
    permits: &Arc<Semaphore>,
    weight_mib: u64,
) -> Result<Admission, EthApiError> {
    match budget {
        Some(budget) => budget.acquire_holding(permit, permits, weight_mib).await,
        None => Ok(Admission { _permit: permit, _memory: None }),
    }
}

/// Waits for a permit of `permits`.
async fn acquire_permit(permits: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, EthApiError> {
    permits.clone().acquire_owned().await.map_err(|_| EthApiError::InternalEthError)
}

/// Returns `bytes` in MiB, rounded up.
pub const fn bytes_to_mib(bytes: u64) -> u64 {
    bytes.div_ceil(MIB)
}

/// Returns the memory, in bytes, that `calls` traced calls of one request may hold besides what
/// their tracers record.
pub const fn traced_calls_bytes(calls: u64) -> u64 {
    if calls == 0 {
        return 0
    }
    TRACE_CALL_BYTES.saturating_add((calls - 1).saturating_mul(TRACE_NEXT_CALL_BYTES))
}

/// Returns the most memory, in MiB, that executing `calls` calls with `gas` gas in total across
/// `blocks` simulated blocks may hold.
///
/// The state a call touches and the data it returns grow with its gas, which the calls share, so
/// the number of calls and blocks adds only what each keeps without gas: a block's header and
/// receipts, a call's result.
pub const fn execution_weight_mib(calls: u64, gas: u64, blocks: u64) -> u64 {
    bytes_to_mib(
        blocks
            .saturating_mul(SIMULATED_BLOCK_BYTES)
            .saturating_add(calls.saturating_mul(CALL_BYTES))
            .saturating_add(gas / 8),
    )
}

/// Returns the memory, in MiB, that applying `overrides` may hold: the parsed overrides and the
/// state they are copied into.
pub fn state_override_weight_mib(overrides: Option<&StateOverride>) -> u64 {
    overrides.map_or(0, |overrides| bytes_to_mib(state_override_bytes(overrides).saturating_mul(2)))
}

/// Returns the memory, in bytes, that `overrides` hold: every overridden account, its code and its
/// storage slots.
fn state_override_bytes(overrides: &StateOverride) -> u64 {
    overrides.values().fold(0, |bytes, account| {
        let slots = account.state.as_ref().map_or(0, |state| state.len()) +
            account.state_diff.as_ref().map_or(0, |state| state.len());
        bytes
            .saturating_add(ACCOUNT_OVERRIDE_BYTES)
            .saturating_add(account.code.as_ref().map_or(0, |code| code.len() as u64))
            .saturating_add((slots as u64).saturating_mul(SLOT_OVERRIDE_BYTES))
    })
}

/// Returns the most memory, in MiB, that a proof of `slots` storage slots across `targets` accounts
/// may hold.
///
/// Each proven account or slot keeps the trie nodes on its path.
pub const fn proof_weight_mib(targets: u64, slots: u64) -> u64 {
    bytes_to_mib(4 * MIB + targets.saturating_add(slots).saturating_mul(8 * 1024))
}

/// Returns the gas `calls` may use in total: their own gas, or the RPC gas cap for those that
/// name none, at most the RPC gas cap the calls share. A `gas_cap` of 0 is no cap.
pub fn calls_gas<'a, T>(gas_cap: u64, calls: impl IntoIterator<Item = &'a T>) -> u64
where
    T: AsRef<TransactionRequest> + 'a,
{
    let cap = if gas_cap == 0 { u64::MAX } else { gas_cap };
    calls
        .into_iter()
        .map(|call| call.as_ref().gas.unwrap_or(cap))
        .fold(0u64, u64::saturating_add)
        .min(cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, B256};
    use alloy_rpc_types_eth::state::AccountOverride;

    fn budget(total_mib: u32) -> RpcMemoryBudget {
        RpcMemoryBudget::new(NonZeroU32::new(total_mib).unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn units_return_when_permit_drops() {
        let budget = budget(100);
        let permit = budget.acquire(60).await.unwrap();
        assert_eq!(budget.available_mib(), 40);
        drop(permit);
        assert_eq!(budget.available_mib(), 100);
    }

    #[tokio::test(start_paused = true)]
    async fn fails_when_units_stay_taken() {
        let budget = budget(100);
        let _permit = budget.acquire(60).await.unwrap();
        let err = budget.acquire(50).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "request needs 50 MiB of the RPC memory budget, which is in use"
        );
        // The failed request takes nothing.
        assert_eq!(budget.available_mib(), 40);
        assert!(budget.acquire(40).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_units_within_the_wait() {
        let budget = budget(100);
        let permit = budget.acquire(100).await.unwrap();
        let waiting = tokio::spawn({
            let budget = budget.clone();
            async move { budget.acquire(10).await.map(drop) }
        });
        tokio::time::sleep(MEMORY_BUDGET_WAIT / 2).await;
        drop(permit);
        waiting.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_request_takes_whole_budget() {
        let budget = budget(100);
        let permit = budget.acquire(u64::MAX).await.unwrap();
        assert_eq!(budget.available_mib(), 0);
        assert_eq!(
            budget.acquire(1).await.unwrap_err().to_string(),
            "request needs 1 MiB of the RPC memory budget, which is in use"
        );
        drop(permit);
        assert_eq!(budget.available_mib(), 100);
    }

    #[tokio::test(start_paused = true)]
    async fn admission_holds_no_budget_while_queued_for_permit() {
        let budget = budget(100);
        let permits = Arc::new(Semaphore::new(1));
        let running = budget.acquire_with(&permits, 10).await.unwrap();
        let queued = tokio::spawn({
            let (budget, permits) = (budget.clone(), permits.clone());
            async move { budget.acquire_with(&permits, 50).await.map(drop) }
        });
        tokio::time::sleep(MEMORY_BUDGET_WAIT * 2).await;
        // Queued past the budget's wait, it holds none of the budget and has not failed.
        assert_eq!(budget.available_mib(), 90);
        assert!(!queued.is_finished());
        drop(running);
        queued.await.unwrap().unwrap();
        assert_eq!(budget.available_mib(), 100);
    }

    #[tokio::test(start_paused = true)]
    async fn holding_request_gives_permit_back_while_waiting() {
        let budget = budget(100);
        let permits = Arc::new(Semaphore::new(1));
        let held = budget.acquire(100).await.unwrap();
        let permit = permits.clone().acquire_owned().await.unwrap();
        let waiting = tokio::spawn({
            let (budget, permits) = (budget.clone(), permits.clone());
            async move { budget.acquire_holding(permit, &permits, 10).await.map(drop) }
        });
        tokio::time::sleep(MEMORY_BUDGET_WAIT / 2).await;
        assert_eq!(permits.available_permits(), 1);
        drop(held);
        waiting.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn whole_budget_request_is_not_starved() {
        let budget = budget(100);
        let held = budget.acquire(60).await.unwrap();
        let whole = tokio::spawn({
            let budget = budget.clone();
            async move { budget.acquire(u64::MAX).await.map(drop) }
        });
        tokio::time::sleep(MEMORY_BUDGET_WAIT / 4).await;
        // A smaller request that arrives later queues behind it instead of taking the free units.
        let later = tokio::spawn({
            let budget = budget.clone();
            async move { budget.acquire(10).await.map(drop) }
        });
        tokio::time::sleep(MEMORY_BUDGET_WAIT / 4).await;
        assert!(!later.is_finished());
        drop(held);
        whole.await.unwrap().unwrap();
        later.await.unwrap().unwrap();
        assert_eq!(budget.available_mib(), 100);
    }

    #[tokio::test(start_paused = true)]
    async fn permit_queue_time_does_not_count_against_budget_wait() {
        let budget = budget(100);
        let permits = Arc::new(Semaphore::new(1));
        let running = budget.acquire_with(&permits, 10).await.unwrap();
        let held = budget.acquire(90).await.unwrap();
        let queued = tokio::spawn({
            let (budget, permits) = (budget.clone(), permits.clone());
            async move { budget.acquire_with(&permits, 10).await.map(drop) }
        });
        tokio::time::sleep(MEMORY_BUDGET_WAIT * 2).await;
        drop(running);
        // Its memory frees up within the budget's wait after it got the permit.
        tokio::time::sleep(MEMORY_BUDGET_WAIT / 2).await;
        drop(held);
        queued.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn admission_holds_no_permit_while_waiting_for_budget() {
        let budget = budget(100);
        let permits = Arc::new(Semaphore::new(1));
        let held = budget.acquire(100).await.unwrap();
        let waiting = tokio::spawn({
            let (budget, permits) = (budget.clone(), permits.clone());
            async move { budget.acquire_with(&permits, 10).await.map(drop) }
        });
        tokio::time::sleep(MEMORY_BUDGET_WAIT / 2).await;
        assert_eq!(permits.available_permits(), 1);
        drop(held);
        waiting.await.unwrap().unwrap();

        let _held = budget.acquire(100).await.unwrap();
        let err = budget.acquire_with(&permits, 10).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "request needs 10 MiB of the RPC memory budget, which is in use"
        );
        assert_eq!(permits.available_permits(), 1);
    }

    #[test]
    fn calls_share_gas_cap() {
        let call = |gas: Option<u64>| TransactionRequest { gas, ..Default::default() };
        assert_eq!(calls_gas(100, &[call(Some(30)), call(Some(40))]), 70);
        assert_eq!(calls_gas(100, &[call(Some(30)), call(None)]), 100);
        assert_eq!(calls_gas(0, &[call(Some(30)), call(Some(40))]), 70);
        assert_eq!(calls_gas(0, &[call(None)]), u64::MAX);
    }

    #[test]
    fn weights() {
        assert_eq!(execution_weight_mib(1, 0, 0), 1);
        assert_eq!(execution_weight_mib(1, 80 * MIB, 0), 11);
        assert_eq!(execution_weight_mib(4, 0, 2), 3);
        // Many calls or blocks without gas stay well below a typical budget.
        assert_eq!(execution_weight_mib(1024, 0, 0), 64);
        assert_eq!(execution_weight_mib(1, 0, 256), 257);
        let account = AccountOverride {
            code: Some(vec![0; 1024].into()),
            state_diff: Some(
                (0..8u64).map(|i| (B256::with_last_byte(i as u8), B256::ZERO)).collect(),
            ),
            ..Default::default()
        };
        let overrides = StateOverride::from_iter([(Address::ZERO, account)]);
        assert_eq!(state_override_bytes(&overrides), 1024 + 1024 + 8 * 128);
        assert_eq!(proof_weight_mib(1, 1024), 13);
        assert_eq!(traced_calls_bytes(0), 0);
        assert_eq!(traced_calls_bytes(1), 16 * MIB);
        assert_eq!(traced_calls_bytes(64), 268 * MIB);
        assert_eq!(execution_weight_mib(u64::MAX, u64::MAX, u64::MAX), bytes_to_mib(u64::MAX));
    }
}
