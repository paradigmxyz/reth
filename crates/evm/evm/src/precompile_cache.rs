//! Precompile cache for payload prewarming.

use alloy_primitives::{
    map::{AddressMap, AddressSet, DefaultHashBuilder, FbBuildHasher},
    Address, Bytes,
};
use evm2::{
    evm::{
        precompile::{PrecompileOutput, PrecompileProvider},
        PrewarmSet,
    },
    interpreter::{GasTracker, Message},
    Evm, EvmTypesHost, PrecompileError,
};
use reth_concurrency::sync::dashmap::DashMap;
#[cfg(feature = "metrics")]
use reth_metrics::Metrics;
use std::{fmt, hash::Hash, sync::Arc};
use tracing::error;

/// Largest input kept in [`PrecompileCache::small`], which covers ecrecover, the BN254 additions
/// and multiplications, and short hashes.
const SMALL_INPUT_SIZE: usize = 128;

/// Number of entries of [`PrecompileCache::small`].
///
/// A full table takes at most about 12 MiB with inputs and outputs of [`SMALL_INPUT_SIZE`].
const SMALL_CACHE_ENTRIES: usize = 1 << 15;

/// Number of entries of [`PrecompileCache::large`].
///
/// A full table takes at most about 4 MiB with inputs and outputs of
/// [`MAX_PRECOMPILE_CACHE_INPUT_SIZE`].
const LARGE_CACHE_ENTRIES: usize = 1 << 10;

/// Maximum input retained by a precompile cache.
const MAX_PRECOMPILE_CACHE_INPUT_SIZE: usize = 2 * 1024;

/// Stores caches for each precompile.
pub struct PrecompileCacheMap<S>(Arc<DashMap<Address, Arc<PrecompileCache<S>>, FbBuildHasher<20>>>);

impl<S> fmt::Debug for PrecompileCacheMap<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrecompileCacheMap").finish_non_exhaustive()
    }
}

impl<S> Clone for PrecompileCacheMap<S> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<S> Default for PrecompileCacheMap<S> {
    fn default() -> Self {
        Self(Arc::new(DashMap::with_hasher(Default::default())))
    }
}

impl<S> PrecompileCacheMap<S>
where
    S: Eq + Hash + std::fmt::Debug + Send + Sync + Clone + 'static,
{
    /// Get the precompile cache for the given address.
    fn cache_for_address(&self, address: Address) -> Arc<PrecompileCache<S>> {
        if let Some(cache) = self.0.get(&address) {
            return cache.clone()
        }

        self.0.entry(address).or_default().clone()
    }
}

/// Cache for one precompile's inputs and outputs.
///
/// Lookups are a probe of a fixed-size table, where a new entry replaces the one it collides
/// with. Inputs are split by size so that many small entries fit without letting large ones
/// grow the cache past about 16 MiB.
struct PrecompileCache<S> {
    /// Entries with inputs of up to [`SMALL_INPUT_SIZE`].
    small: PrecompileCacheTable<S>,
    /// Entries with larger inputs, up to [`MAX_PRECOMPILE_CACHE_INPUT_SIZE`].
    large: PrecompileCacheTable<S>,
    #[cfg(feature = "metrics")]
    metrics: reth_concurrency::sync::OnceLock<CachedPrecompileMetrics>,
}

/// A table of [`PrecompileCache`].
type PrecompileCacheTable<S> =
    fixed_cache::Cache<Bytes, CacheEntry<S>, DefaultHashBuilder, PrecompileCacheConfig>;

/// Configuration of [`PrecompileCacheTable`].
struct PrecompileCacheConfig;

impl fixed_cache::CacheConfig for PrecompileCacheConfig {
    const STATS: bool = false;
}

impl<S> fmt::Debug for PrecompileCache<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrecompileCache").finish_non_exhaustive()
    }
}

impl<S> Default for PrecompileCache<S>
where
    S: Eq + Hash + std::fmt::Debug + Send + Sync + Clone + 'static,
{
    fn default() -> Self {
        Self {
            small: fixed_cache::Cache::new(SMALL_CACHE_ENTRIES, Default::default()),
            large: fixed_cache::Cache::new(LARGE_CACHE_ENTRIES, Default::default()),
            #[cfg(feature = "metrics")]
            metrics: Default::default(),
        }
    }
}

impl<S> PrecompileCache<S>
where
    S: Eq + Hash + std::fmt::Debug + Send + Sync + Clone + 'static,
{
    fn get(&self, input: &[u8], spec: S) -> Option<CacheEntry<S>> {
        self.table(input.len()).get(input).filter(|entry| entry.spec == spec)
    }

    fn insert(&self, input: Bytes, value: CacheEntry<S>) {
        self.table(input.len()).insert(input, value)
    }

    const fn table(&self, input_len: usize) -> &PrecompileCacheTable<S> {
        if input_len <= SMALL_INPUT_SIZE {
            &self.small
        } else {
            &self.large
        }
    }
}

/// Cache entry for a successful precompile output.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheEntry<S> {
    output: PrecompileOutput,
    regular_gas_used: u64,
    spec: S,
}

/// A caching EVM precompile provider.
pub struct CachedPrecompileProvider<T, S>
where
    T: EvmTypesHost,
    S: Eq + Hash + std::fmt::Debug + Send + Sync + Clone + 'static,
{
    inner: evm2::Precompiles<T>,
    cache_map: PrecompileCacheMap<S>,
    /// Caches already resolved from `cache_map`, so repeated calls skip the shared map lookup.
    caches: AddressMap<Arc<PrecompileCache<S>>>,
    spec_id: S,
    policy: PrecompileCachePolicy,
    #[cfg_attr(not(feature = "metrics"), allow(dead_code))]
    metrics_enabled: bool,
}

impl<T, S> fmt::Debug for CachedPrecompileProvider<T, S>
where
    T: EvmTypesHost,
    S: Eq + Hash + std::fmt::Debug + Send + Sync + Clone + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedPrecompileProvider").finish_non_exhaustive()
    }
}

impl<T, S> CachedPrecompileProvider<T, S>
where
    T: EvmTypesHost,
    S: Eq + Hash + std::fmt::Debug + Send + Sync + Clone + 'static,
{
    /// Creates a new cached precompile provider.
    ///
    /// Metrics are labelled by address and shared with the cache. Disable them for prewarming
    /// so speculative work does not count towards execution cache statistics.
    pub fn new(
        inner: evm2::Precompiles<T>,
        cache_map: PrecompileCacheMap<S>,
        spec_id: S,
        policy: PrecompileCachePolicy,
        metrics_enabled: bool,
    ) -> Self {
        Self { inner, cache_map, caches: Default::default(), spec_id, policy, metrics_enabled }
    }
}

impl<T, S> PrecompileProvider<T> for CachedPrecompileProvider<T, S>
where
    T: EvmTypesHost,
    S: Eq + Hash + std::fmt::Debug + Send + Sync + Clone + 'static,
{
    fn addresses(&self) -> Vec<Address> {
        self.inner.addresses()
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.inner.warm_addresses(warm);
    }

    fn precompile_ids(&self) -> Vec<(Address, evm2::precompiles::PrecompileId)> {
        self.inner.precompile_ids()
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), evm2::precompiles::MovePrecompileError> {
        self.inner.move_precompiles(moves)?;
        if moves.iter().any(|(source, dest)| source != dest) {
            if let PrecompileCachePolicy::Addresses(addresses) = &mut self.policy {
                let mut sources = AddressSet::default();
                let moved = moves
                    .iter()
                    .filter(|(source, dest)| source != dest && sources.insert(*source))
                    .map(|(source, dest)| (*source, *dest, addresses.contains(source)))
                    .collect::<Vec<_>>();
                let addresses = Arc::make_mut(addresses);
                for (source, _, _) in &moved {
                    addresses.remove(source);
                }
                for (_, dest, cacheable) in moved {
                    if cacheable {
                        addresses.insert(dest);
                    } else {
                        addresses.remove(&dest);
                    }
                }
            }
            // The shared cache still belongs to the unmodified table used by other EVMs.
            // Relocated entries need a private cache because address alone no longer identifies
            // the same precompile implementation.
            self.cache_map = PrecompileCacheMap::default();
            self.caches.clear();
        }
        Ok(())
    }

    fn contains(&self, address: &Address) -> bool {
        self.inner.contains(address)
    }

    fn execute(
        &mut self,
        evm: &mut Evm<'_, T>,
        message: &Message<T>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        let address = message.call_target;
        if !self.policy.allows(&address) {
            return self.inner.execute(evm, message, gas);
        }
        let cache =
            self.caches.entry(address).or_insert_with(|| self.cache_map.cache_for_address(address));
        #[cfg(feature = "metrics")]
        let metrics = self.metrics_enabled.then(|| {
            cache.metrics.get_or_init(|| CachedPrecompileMetrics::new_with_address(address))
        });

        let cacheable_input = message.input.len() <= MAX_PRECOMPILE_CACHE_INPUT_SIZE;
        if cacheable_input &&
            let Some(entry) = cache.get(evm.message_input(message), self.spec_id.clone())
        {
            return Some(match gas.spend(entry.regular_gas_used).map_err(PrecompileError::from) {
                Ok(()) => {
                    #[cfg(feature = "metrics")]
                    if let Some(metrics) = metrics {
                        metrics.precompile_cache_hits.increment(1);
                    }
                    Ok(entry.output)
                }
                Err(err) => {
                    #[cfg(feature = "metrics")]
                    if let Some(metrics) = metrics {
                        metrics.precompile_errors.increment(1);
                    }
                    Err(err)
                }
            })
        }

        // Copy the input before running the precompile: it may be a range of the caller's memory.
        let input = cacheable_input.then(|| Bytes::copy_from_slice(evm.message_input(message)));
        let before = GasSnapshot::new(gas);
        let result = self.inner.execute(evm, message, gas)?;
        let after = GasSnapshot::new(gas);

        match &result {
            Ok(output) if let Some(input) = input => {
                if before.reservoir != after.reservoir {
                    error!(
                        target: "evm::precompile_cache",
                        %address,
                        "cacheable precompile decremented reservoir, skipping cache insertion"
                    );
                } else if before.state_gas_spent != after.state_gas_spent {
                    error!(
                        target: "evm::precompile_cache",
                        %address,
                        "cacheable precompile used state gas, skipping cache insertion"
                    );
                } else if before.refunded != after.refunded {
                    error!(
                        target: "evm::precompile_cache",
                        %address,
                        "cacheable precompile changed refund gas, skipping cache insertion"
                    );
                } else if let Some(regular_gas_used) = after.spent.checked_sub(before.spent) {
                    cache.insert(
                        input,
                        CacheEntry {
                            output: output.clone(),
                            regular_gas_used,
                            spec: self.spec_id.clone(),
                        },
                    );
                    #[cfg(feature = "metrics")]
                    if let Some(metrics) = metrics {
                        metrics.precompile_cache_misses.increment(1);
                    }
                } else {
                    error!(
                        target: "evm::precompile_cache",
                        %address,
                        "cacheable precompile returned regular gas, skipping cache insertion"
                    );
                }
            }
            Ok(_) => {}
            Err(_) =>
            {
                #[cfg(feature = "metrics")]
                if let Some(metrics) = metrics {
                    metrics.precompile_errors.increment(1);
                }
            }
        }

        Some(result)
    }
}

/// Precompiles whose output and gas usage depend only on input and specification.
///
/// Eligible precompiles must not read execution context or state, mutate state, or emit logs.
/// Custom factories are uncached unless they explicitly select a policy.
#[derive(Debug, Clone, Default)]
pub enum PrecompileCachePolicy {
    /// No precompiles are eligible for caching.
    #[default]
    Disabled,
    /// Every installed precompile is pure and eligible for caching.
    All,
    /// Only these precompile implementations are eligible for caching.
    Addresses(Arc<AddressSet>),
}

impl PrecompileCachePolicy {
    fn allows(&self, address: &Address) -> bool {
        match self {
            Self::Disabled => false,
            Self::All => true,
            Self::Addresses(addresses) => addresses.contains(address),
        }
    }
}

#[derive(Debug)]
struct GasSnapshot {
    spent: u64,
    reservoir: u64,
    state_gas_spent: i64,
    refunded: i64,
}

impl GasSnapshot {
    const fn new(gas: &GasTracker) -> Self {
        Self {
            spent: gas.spent(),
            reservoir: gas.reservoir(),
            state_gas_spent: gas.state_gas_spent(),
            refunded: gas.refunded(),
        }
    }
}

/// Metrics for the cached precompile.
#[cfg(feature = "metrics")]
#[derive(Metrics, Clone)]
#[metrics(scope = "sync.caching")]
pub struct CachedPrecompileMetrics {
    /// Precompile cache hits.
    pub precompile_cache_hits: metrics::Counter,

    /// Precompile cache misses.
    pub precompile_cache_misses: metrics::Counter,

    /// Precompile execution errors.
    pub precompile_errors: metrics::Counter,
}

#[cfg(feature = "metrics")]
impl CachedPrecompileMetrics {
    /// Registers cache metrics labelled by the precompile address.
    pub fn new_with_address(address: Address) -> Self {
        Self::new_with_labels(&[("address", format!("0x{address:02x}"))])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, B256, U256};
    use evm2::{
        env::BlockEnv,
        evm::{precompile::NoPrecompiles, InMemoryDB},
        interpreter::{Message, MessageKind},
        registry::TxRegistry,
        BaseEvmTypes, SpecId,
    };

    #[reth_concurrency::test]
    fn code_filters_preserve_custom_provider_cache_and_metadata() {
        let spec = SpecId::OSAKA;
        let hidden = Address::with_last_byte(2);
        let custom = Address::repeat_byte(0x40);
        let input = Bytes::from_static(b"input");
        let shared = PrecompileCacheMap::default();
        shared.cache_for_address(custom).insert(
            input.clone(),
            CacheEntry {
                output: PrecompileOutput::new(Bytes::from_static(b"cached custom output")),
                regular_gas_used: 60,
                spec,
            },
        );
        let make_provider = || {
            let mut precompiles = evm2::Precompiles::<BaseEvmTypes>::base(spec);
            let entry = precompiles.as_map_mut().remove(Address::with_last_byte(4)).unwrap();
            precompiles.as_map_mut().insert(entry.with_address(custom));
            CachedPrecompileProvider::new(
                precompiles,
                shared.clone(),
                spec,
                PrecompileCachePolicy::All,
                false,
            )
        };
        let mut evm = Evm::<BaseEvmTypes>::new(
            spec,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            make_provider(),
        );
        let expected_ids = evm
            .precompiles()
            .precompile_ids()
            .into_iter()
            .filter(|(address, _)| *address != hidden)
            .collect::<Vec<_>>();
        crate::Evm::disable_precompiles(&mut evm, [hidden]);
        assert_eq!(evm.precompiles().precompile_ids(), expected_ids);
        assert!(!evm.precompiles().contains(&hidden));
        assert!(evm.precompiles().contains(&custom));
        assert!(!evm.precompiles().addresses().contains(&hidden));
        assert!(evm.precompiles().addresses().contains(&custom));
        let mut warm = evm2::evm::PrewarmSet::new();
        evm.precompiles().warm_addresses(&mut warm);
        assert!(warm.is_warm(&hidden));
        assert!(warm.is_warm(&custom));
        let mut filtered = evm.take_precompiles();
        let mut message = Message::<BaseEvmTypes> {
            call_target: hidden,
            input: input.into(),
            ..Default::default()
        };
        assert!(filtered.execute(&mut evm, &message, &mut GasTracker::new(30_000)).is_none());
        message.call_target = custom;
        for _ in 0..2 {
            let output = filtered
                .execute(&mut evm, &message, &mut GasTracker::new(30_000))
                .unwrap()
                .unwrap();
            assert_eq!(output.bytes(), b"cached custom output");
        }
        assert_eq!(
            filtered.move_precompiles(&[(hidden, custom)]),
            Err(evm2::precompiles::MovePrecompileError::NotAPrecompile(hidden))
        );
        assert_eq!(filtered.precompile_ids(), expected_ids);
        // A new EVM sharing the cache retains its independent native dispatch table.
        let other = make_provider();
        assert!(other.contains(&hidden));
        assert!(other.contains(&custom));
        // A later move can install a native implementation at a filtered destination.
        filtered.move_precompiles(&[(custom, hidden)]).unwrap();
        assert!(filtered.contains(&hidden));
        assert!(!filtered.contains(&custom));
        // Moves keep the pre-move warm set, so the vacated source stays warm.
        let mut warm = evm2::evm::PrewarmSet::new();
        filtered.warm_addresses(&mut warm);
        assert!(warm.is_warm(&hidden));
        assert!(warm.is_warm(&custom));
    }

    #[test]
    fn cached_precompile_metadata_matches_inner() {
        let precompiles = evm2::Precompiles::<BaseEvmTypes>::base(SpecId::OSAKA);
        let expected = precompiles.precompile_ids();
        assert!(!expected.is_empty());
        let cached = CachedPrecompileProvider::new(
            precompiles,
            PrecompileCacheMap::default(),
            SpecId::OSAKA,
            PrecompileCachePolicy::All,
            false,
        );
        assert_eq!(cached.precompile_ids(), expected);
    }

    #[test]
    fn moves_preserve_custom_precompiles_with_borrowed_database() {
        let spec = SpecId::OSAKA;
        let identity = Address::with_last_byte(4);
        let custom = Address::with_last_byte(0x40);
        let moved = Address::with_last_byte(0x41);
        let mut precompiles = evm2::Precompiles::<BaseEvmTypes>::base(spec);
        let custom_entry = precompiles.as_map_mut().remove(identity).unwrap().with_address(custom);
        precompiles.as_map_mut().insert(custom_entry);
        let provider = CachedPrecompileProvider::new(
            precompiles,
            PrecompileCacheMap::default(),
            spec,
            PrecompileCachePolicy::All,
            false,
        );
        let mut database = InMemoryDB::default();
        let mut evm = Evm::<BaseEvmTypes>::new(
            spec,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            &mut database,
            provider,
        );
        let standard = Address::with_last_byte(2);
        crate::Evm::move_precompiles(&mut evm, [(standard, moved)]).unwrap();
        assert!(evm.precompiles().contains(&custom));
        assert!(!evm.precompiles().contains(&identity));
        assert!(!evm.precompiles().contains(&standard));
        // The cache forwards the inner warm set, which keeps the addresses from before the move.
        let mut warm = PrewarmSet::new();
        evm.precompiles().warm_addresses(&mut warm);
        assert!(warm.is_warm(&standard));
        assert!(!warm.is_warm(&moved));
        crate::Evm::move_precompiles(&mut evm, [(custom, identity)]).unwrap();
        assert!(!evm.precompiles().contains(&custom));
        assert!(evm.precompiles().contains(&identity));
        assert!(evm.precompiles().contains(&moved));
        let before = evm.precompiles().precompile_ids();
        assert!(crate::Evm::move_precompiles(&mut evm, [(custom, standard)]).is_err());
        assert_eq!(evm.precompiles().precompile_ids(), before);
    }

    #[reth_concurrency::test]
    fn moves_isolate_cached_outputs_without_disabling_caching() {
        let spec = SpecId::OSAKA;
        let identity = Address::with_last_byte(4);
        let destination = Address::with_last_byte(2);
        let input = Bytes::from_static(b"input");
        let shared = PrecompileCacheMap::default();
        shared.cache_for_address(destination).insert(
            input.clone(),
            CacheEntry {
                output: PrecompileOutput::new(Bytes::from_static(b"old implementation")),
                regular_gas_used: 60,
                spec,
            },
        );
        let mut provider = CachedPrecompileProvider::new(
            evm2::Precompiles::<BaseEvmTypes>::base(spec),
            shared.clone(),
            spec,
            PrecompileCachePolicy::Addresses(Arc::new(AddressSet::from_iter([identity]))),
            false,
        );
        provider.move_precompiles(&[(identity, destination)]).unwrap();
        let mut evm = Evm::<BaseEvmTypes>::new(
            spec,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            NoPrecompiles::default(),
        );
        let message = Message::<BaseEvmTypes> {
            kind: MessageKind::Call,
            gas_limit: 30_000,
            destination,
            code_address: destination,
            call_target: destination,
            input: input.clone().into(),
            ..Default::default()
        };
        for _ in 0..2 {
            let output = provider
                .execute(&mut evm, &message, &mut GasTracker::new(30_000))
                .unwrap()
                .unwrap();
            assert_eq!(output.bytes(), input.as_ref());
        }
        assert_eq!(
            provider
                .cache_map
                .cache_for_address(destination)
                .get(&input, spec)
                .unwrap()
                .output
                .bytes(),
            input.as_ref()
        );
        assert_eq!(
            shared.cache_for_address(destination).get(&input, spec).unwrap().output.bytes(),
            b"old implementation"
        );
    }

    #[reth_concurrency::test]
    fn caches_successful_precompile_output() {
        let cache_map = PrecompileCacheMap::default();
        let mut provider = CachedPrecompileProvider::new(
            evm2::Precompiles::base(SpecId::OSAKA),
            cache_map.clone(),
            SpecId::OSAKA,
            PrecompileCachePolicy::All,
            false,
        );
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            NoPrecompiles::default(),
        );
        let address = Address::with_last_byte(4);
        let message = Message::<BaseEvmTypes> {
            kind: MessageKind::Call,
            gas_limit: 30_000,
            destination: address,
            caller: Address::ZERO,
            input: Bytes::copy_from_slice(b"cached-input").into(),
            value: U256::ZERO,
            code_address: address,
            call_target: address,
            salt: B256::ZERO,
            ..Default::default()
        };

        let mut gas = GasTracker::new(30_000);
        let output = provider
            .execute(&mut evm, &message, &mut gas)
            .expect("identity precompile exists")
            .expect("identity precompile succeeds");
        assert_eq!(output.bytes(), b"cached-input");

        let cache = cache_map.cache_for_address(address);
        let entry =
            cache.get(evm.message_input(&message), SpecId::OSAKA).expect("cache entry exists");
        assert_eq!(entry.output.bytes(), b"cached-input");
        assert_eq!(entry.regular_gas_used, 18);

        let mut hit_gas = GasTracker::new(30_000);
        let output = provider
            .execute(&mut evm, &message, &mut hit_gas)
            .expect("identity precompile exists")
            .expect("cached identity precompile succeeds");
        assert_eq!(output.bytes(), b"cached-input");
        assert_eq!(hit_gas.spent(), 18);
    }
    #[reth_concurrency::test]
    fn identity_cache_obeys_input_size_boundary() {
        let cache = PrecompileCacheMap::default();
        let mut provider = CachedPrecompileProvider::new(
            evm2::Precompiles::base(SpecId::OSAKA),
            cache.clone(),
            SpecId::OSAKA,
            PrecompileCachePolicy::All,
            false,
        );
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            NoPrecompiles::default(),
        );
        let address = Address::with_last_byte(4);
        for len in [2048, 2049] {
            let message = Message::<BaseEvmTypes> {
                kind: MessageKind::Call,
                gas_limit: 30_000,
                destination: address,
                code_address: address,
                call_target: address,
                input: Bytes::from(vec![1; len]).into(),
                ..Default::default()
            };
            let output = provider
                .execute(&mut evm, &message, &mut GasTracker::new(30_000))
                .unwrap()
                .unwrap();
            assert_eq!(output.bytes(), evm.message_input(&message));
            assert_eq!(
                cache
                    .cache_for_address(address)
                    .get(evm.message_input(&message), SpecId::OSAKA)
                    .is_some(),
                len == 2048
            );
        }
    }

    #[reth_concurrency::test]
    fn caller_dependent_precompiles_are_not_cached() {
        let spec = SpecId::OSAKA;
        let custom = Address::with_last_byte(0x40);
        let identity = Address::with_last_byte(4);
        for policy in [
            PrecompileCachePolicy::Disabled,
            PrecompileCachePolicy::Addresses(Arc::new(AddressSet::from_iter([identity]))),
        ] {
            let cache = PrecompileCacheMap::default();
            let mut precompiles = evm2::Precompiles::<BaseEvmTypes>::base(spec);
            precompiles.as_map_mut().insert(evm2::precompiles::Precompile::new(
                custom,
                evm2::precompiles::PrecompileId::custom("caller"),
                |_, message, gas| {
                    gas.spend(10)?;
                    Ok(PrecompileOutput::new(Bytes::copy_from_slice(message.caller.as_slice())))
                },
            ));
            let mut provider =
                CachedPrecompileProvider::new(precompiles, cache.clone(), spec, policy, false);
            // Move the stateful implementation onto a formerly cacheable address.
            provider.move_precompiles(&[(identity, custom), (custom, identity)]).unwrap();
            let mut evm = Evm::<BaseEvmTypes>::new(
                spec,
                BlockEnv::<BaseEvmTypes>::default(),
                TxRegistry::new(),
                InMemoryDB::default(),
                NoPrecompiles::default(),
            );
            for caller in [Address::repeat_byte(0xaa), Address::repeat_byte(0xbb)] {
                let message = Message::<BaseEvmTypes> {
                    caller,
                    destination: identity,
                    code_address: identity,
                    call_target: identity,
                    gas_limit: 30_000,
                    ..Default::default()
                };
                let output = provider
                    .execute(&mut evm, &message, &mut GasTracker::new(30_000))
                    .unwrap()
                    .unwrap();
                assert_eq!(output.bytes(), caller.as_slice());
            }
            assert!(!cache.0.contains_key(&identity));
            assert!(!provider.cache_map.0.contains_key(&identity));
        }
    }

    #[test]
    fn splits_entries_by_input_size() {
        let spec = SpecId::OSAKA;
        let cache = PrecompileCache::default();
        for len in [SMALL_INPUT_SIZE, SMALL_INPUT_SIZE + 1, MAX_PRECOMPILE_CACHE_INPUT_SIZE] {
            let input = Bytes::from(vec![1; len]);
            cache.insert(
                input.clone(),
                CacheEntry {
                    output: PrecompileOutput::new(input.clone()),
                    regular_gas_used: 15,
                    spec,
                },
            );
            assert_eq!(cache.get(&input, spec).unwrap().output.bytes(), &input);
            let (holds, other) = if len <= SMALL_INPUT_SIZE {
                (&cache.small, &cache.large)
            } else {
                (&cache.large, &cache.small)
            };
            assert!(holds.get(input.as_ref()).is_some());
            assert!(other.get(input.as_ref()).is_none());
        }
    }
}
