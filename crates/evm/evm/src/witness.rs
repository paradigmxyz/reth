use alloc::vec::Vec;
use alloy_primitives::{keccak256, Bytes, B256};
use alloy_rpc_types_debug::ExecutionWitness;
use evm2::evm::CacheDB;
use reth_execution_types::BundleSource;
use reth_primitives_traits::Account as PrimitiveAccount;
use reth_storage_api::{
    AccountReader, HashedPostStateProvider, HeaderProvider, StateProofProvider,
};
use reth_storage_errors::provider::ProviderResult;
use reth_trie_common::{bundle_state::BundleState, ExecutionWitnessMode, HashedPostState};

/// Borrows finalized execution state for witness generation.
#[derive(Debug, Clone)]
pub struct ExecutionWitnessRecord<'a, DB> {
    /// State after execution.
    state: &'a CacheDB<DB>,
    /// Additional hashed state to include in the witness.
    additional_state: Option<HashedPostState>,
    /// Code read from parent state, before execution output was committed.
    canonical_codes: Option<Vec<Bytes>>,
}

impl<'a, DB> ExecutionWitnessRecord<'a, DB> {
    /// Creates a new record from the state after execution.
    pub const fn new(state: &'a CacheDB<DB>) -> Self {
        Self { state, additional_state: None, canonical_codes: None }
    }

    /// Adds hashed state that should be included when generating the witness.
    ///
    /// State recorded during execution takes precedence over additional state for overlapping
    /// accounts and storage slots.
    pub fn with_additional_state(mut self, additional_state: HashedPostState) -> Self {
        self.additional_state.get_or_insert_default().extend(additional_state);
        self
    }

    /// Converts this record into a complete [`ExecutionWitness`] by generating state proofs and
    /// fetching ancestor block headers.
    ///
    /// The `block_number` is the number of the block being witnessed. Ancestor headers are
    /// included based on the lowest block number referenced by BLOCKHASH opcodes during
    /// execution, or just the parent header if BLOCKHASH was not called.
    pub fn into_execution_witness<SP, HP>(
        self,
        state_provider: &SP,
        headers_provider: &HP,
        block_number: u64,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<ExecutionWitness>
    where
        SP: StateProofProvider + HashedPostStateProvider + AccountReader + ?Sized,
        HP: HeaderProvider + ?Sized,
        HP::Header: alloy_rlp::Encodable,
    {
        let lowest_block_number =
            self.state.cache.block_hashes.keys().map(|number| number.saturating_to::<u64>()).min();
        let mut exec_witness = self.into_execution_witness_without_headers(state_provider, mode)?;

        let smallest = lowest_block_number.unwrap_or_else(|| block_number.saturating_sub(1));
        exec_witness.headers = headers_provider
            .headers_range(smallest..block_number)?
            .into_iter()
            .map(|header| {
                let mut buf = Vec::new();
                alloy_rlp::Encodable::encode(&header, &mut buf);
                buf.into()
            })
            .collect();

        Ok(exec_witness)
    }

    /// Generates state proofs and codes without fetching ancestor headers.
    ///
    /// Callers witnessing non-canonical blocks can supply headers by following parent hashes.
    #[inline]
    pub fn into_execution_witness_without_headers<SP>(
        self,
        state_provider: &SP,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<ExecutionWitness>
    where
        SP: StateProofProvider + HashedPostStateProvider + AccountReader + ?Sized,
    {
        self.into_execution_witness_without_headers_inner::<SP, true>(state_provider, mode)
    }

    /// Generates state proofs and codes without fetching ancestor headers or collecting unhashed
    /// account/storage preimage `keys`.
    ///
    /// Intended for callers such as Engine API canonical witness endpoints that discard
    /// `ExecutionWitness::keys`.
    #[inline]
    pub fn into_execution_witness_without_headers_and_keys<SP>(
        self,
        state_provider: &SP,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<ExecutionWitness>
    where
        SP: StateProofProvider + HashedPostStateProvider + AccountReader + ?Sized,
    {
        self.into_execution_witness_without_headers_inner::<SP, false>(state_provider, mode)
    }

    #[inline]
    fn into_execution_witness_without_headers_inner<SP, const COLLECT_KEYS: bool>(
        mut self,
        state_provider: &SP,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<ExecutionWitness>
    where
        SP: StateProofProvider + HashedPostStateProvider + AccountReader + ?Sized,
    {
        let codes = if mode.is_canonical() {
            self.canonical_codes.take().unwrap_or_else(|| Self::capture_codes(self.state))
        } else {
            self.state
                .cache
                .contracts
                .iter()
                .filter(|(hash, _)| !hash.is_zero())
                .map(|(_, code)| code.original_bytes())
                .collect()
        };

        if self.state.cache.storage.values().any(|storage| storage.wiped) {
            self.extend_wiped_state(state_provider)?;
        }
        let (hashed_state, keys) = self.hashed_post_state_inner::<COLLECT_KEYS>();
        let state = state_provider.witness(hashed_state, mode)?;
        Ok(ExecutionWitness { state, codes, keys, ..Default::default() })
    }

    #[cold]
    #[inline(never)]
    fn extend_wiped_state<SP>(&mut self, state_provider: &SP) -> ProviderResult<()>
    where
        SP: HashedPostStateProvider + AccountReader + ?Sized,
    {
        let mut wiped_state = reth_trie_common::bundle_state::BundleState::default();
        for (address, storage) in &self.state.cache.storage {
            if storage.wiped {
                let info =
                    self.state.cache.accounts.get(address).and_then(|info| info.as_ref()).cloned();
                wiped_state.state.insert(
                    *address,
                    reth_trie_common::bundle_state::BundleAccount::new(
                        // Original existence determines whether parent storage proofs are needed.
                        state_provider.basic_account(address)?.map(Into::into),
                        info.clone(),
                        Default::default(),
                        if info.is_some() {
                            reth_trie_common::bundle_state::AccountStatus::DestroyedChanged
                        } else {
                            reth_trie_common::bundle_state::AccountStatus::Destroyed
                        },
                    ),
                );
            }
        }
        if !wiped_state.is_empty() {
            self.additional_state
                .get_or_insert_default()
                .extend(state_provider.hashed_post_state(&wiped_state)?);
        }
        Ok(())
    }

    /// Captures canonical witness bytecode after execution, before committing its output.
    ///
    /// The cache must contain only parent-state reads, excluding code produced by execution.
    pub fn capture_codes(state: &CacheDB<DB>) -> Vec<Bytes> {
        let mut codes = state
            .cache
            .contracts
            .iter()
            .filter(|(hash, code)| !hash.is_zero() && !code.is_empty())
            .map(|(_, code)| code.original_bytes())
            .collect::<Vec<_>>();
        codes.sort_unstable();
        codes
    }

    /// Captures the parent-state bytecode read during execution, then commits the execution
    /// `output` to `state`, and returns the captured codes for [`Self::with_canonical_codes`].
    ///
    /// The codes are captured before the commit, so code deployed by execution is excluded from
    /// canonical witnesses.
    pub fn commit_execution(state: &mut CacheDB<DB>, output: &BundleState) -> Vec<Bytes> {
        let codes = Self::capture_codes(state);
        state.commit_source(&BundleSource(output));
        codes
    }

    /// Uses captured parent-state bytecode for canonical witnesses, retaining all code in legacy
    /// mode.
    pub fn with_canonical_codes(mut self, codes: Vec<Bytes>) -> Self {
        self.canonical_codes = Some(codes);
        self
    }

    #[cfg(test)]
    fn hashed_post_state(self) -> (HashedPostState, Vec<Bytes>) {
        self.hashed_post_state_inner::<true>()
    }

    #[inline]
    fn hashed_post_state_inner<const COLLECT_KEYS: bool>(self) -> (HashedPostState, Vec<Bytes>) {
        let mut hashed_state = self.additional_state.unwrap_or_default();
        let mut keys = Vec::new();
        for (address, account) in &self.state.cache.accounts {
            let hashed_address = keccak256(address);
            hashed_state.accounts.insert(
                hashed_address,
                account.as_ref().map(|account| PrimitiveAccount {
                    nonce: account.nonce,
                    balance: account.balance,
                    bytecode_hash: (!account.code_hash.is_zero() && !account.is_empty_code_hash())
                        .then_some(account.code_hash),
                    #[cfg(feature = "account-ext")]
                    extension: reth_primitives_traits::AccountExtension::from_shared(
                        account.extension.clone().into_shared(),
                    ),
                }),
            );
            if COLLECT_KEYS {
                // Absent accounts are still proof targets, so the witness needs their preimages.
                keys.push(address.to_vec().into());
            }

            if let Some(storage) = self.state.cache.storage.get(address) {
                let hashed_storage = hashed_state.storages.entry(hashed_address).or_default();
                for (slot, value) in &storage.slots {
                    let slot = B256::from(*slot);
                    hashed_storage.storage.insert(keccak256(slot), *value);
                    if COLLECT_KEYS {
                        keys.push(slot.into());
                    }
                }
            }
        }
        (hashed_state, if COLLECT_KEYS { keys } else { Vec::new() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, U256};
    use evm2::evm::{AccountInfo, EmptyDB};
    use reth_trie_common::HashedStorage;

    #[test]
    fn destroyed_account_is_recorded_for_witness() {
        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);

        let mut state = CacheDB::<EmptyDB>::default();
        state.cache.accounts.insert(address, None);
        state.cache.storage.entry(address).or_default().wipe();

        let (hashed_state, keys) = ExecutionWitnessRecord::new(&state).hashed_post_state();
        assert_eq!(hashed_state.accounts[&hashed_address], None);
        assert!(hashed_state.storages[&hashed_address].storage.is_empty());
        assert_eq!(keys, vec![Bytes::copy_from_slice(address.as_slice())]);
    }

    #[cfg(feature = "account-ext")]
    #[test]
    fn witness_preserves_account_extension() {
        let address = Address::with_last_byte(1);
        let mut state = CacheDB::<EmptyDB>::default();
        state.insert_account_info(
            &address,
            AccountInfo {
                extension: evm2::evm::AccountExtension::copy_from_slice(b"account extension"),
                ..Default::default()
            },
        );
        let (hashed, _) = ExecutionWitnessRecord::new(&state).hashed_post_state();
        assert_eq!(
            hashed.accounts[&keccak256(address)].as_ref().unwrap().extension.as_ref(),
            b"account extension"
        );
    }

    #[test]
    fn additional_state_is_merged_with_executed_state() {
        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);
        let slot = U256::from(1);
        let additional_slot = B256::with_last_byte(2);

        let mut state = CacheDB::<EmptyDB>::default();
        state.insert_account_info(&address, AccountInfo::default());
        state.insert_account_storage(&address, &slot, &U256::from(2));

        let additional_state = HashedPostState::default().with_storages([(
            hashed_address,
            HashedStorage::from_iter([
                (keccak256(B256::from(slot)), U256::from(1)),
                (additional_slot, U256::from(3)),
            ]),
        )]);

        let (hashed_state, _) = ExecutionWitnessRecord::new(&state)
            .with_additional_state(additional_state)
            .hashed_post_state();
        let storage = &hashed_state.storages[&hashed_address].storage;
        assert_eq!(storage[&keccak256(B256::from(slot))], U256::from(2));
        assert_eq!(storage[&additional_slot], U256::from(3));
    }

    #[test]
    fn without_keys_omits_preimages_preserving_hashed_state() {
        let addr_present = Address::with_last_byte(7);
        let addr_absent = Address::with_last_byte(8);
        let slot_a = U256::from(42);
        let slot_b = U256::from(99);
        let extra_slot = B256::with_last_byte(3);

        let mut state = CacheDB::<EmptyDB>::default();
        state.insert_account_info(&addr_present, AccountInfo::default());
        state.insert_account_storage(&addr_present, &slot_a, &U256::from(100));
        state.insert_account_storage(&addr_present, &slot_b, &U256::ZERO);
        state.cache.accounts.insert(addr_absent, None);

        let additional = HashedPostState::default().with_storages([(
            keccak256(addr_present),
            HashedStorage::from_iter([(extra_slot, U256::from(5))]),
        )]);

        let (hashed_with, keys_with) = ExecutionWitnessRecord::new(&state)
            .with_additional_state(additional.clone())
            .hashed_post_state();
        let (hashed_without, keys_without) = ExecutionWitnessRecord::new(&state)
            .with_additional_state(additional.clone())
            .hashed_post_state_inner::<false>();

        assert_eq!(hashed_with, hashed_without);
        assert_eq!(keys_with.len(), 4);
        assert!(keys_without.is_empty());

        // Empty CacheDB (both bare and with additional_state) preserves exact equivalence.
        let empty = CacheDB::<EmptyDB>::default();
        let (ew_h, ew_k) = ExecutionWitnessRecord::new(&empty).hashed_post_state();
        let (eo_h, eo_k) = ExecutionWitnessRecord::new(&empty).hashed_post_state_inner::<false>();
        assert_eq!(ew_h, eo_h);
        assert!(ew_k.is_empty() && eo_k.is_empty());

        let (ea_w_h, ea_w_k) = ExecutionWitnessRecord::new(&empty)
            .with_additional_state(additional.clone())
            .hashed_post_state();
        let (ea_o_h, ea_o_k) = ExecutionWitnessRecord::new(&empty)
            .with_additional_state(additional)
            .hashed_post_state_inner::<false>();
        assert_eq!(ea_w_h, ea_o_h);
        assert!(ea_w_k.is_empty() && ea_o_k.is_empty());
    }

    #[test]
    fn into_execution_witness_without_headers_and_keys_preserves_state_and_codes() {
        use alloc::{collections::BTreeMap, vec};
        use core::cell::RefCell;
        use reth_trie_common::{
            AccountProof, DecodedMultiProofV2, KeccakKeyHasher, MultiProofTargetsV2,
        };

        #[derive(Default)]
        struct CaptureProvider {
            parent_accounts: BTreeMap<Address, PrimitiveAccount>,
            captured: RefCell<Option<(HashedPostState, ExecutionWitnessMode)>>,
        }

        impl AccountReader for CaptureProvider {
            fn basic_account(&self, address: &Address) -> ProviderResult<Option<PrimitiveAccount>> {
                #[cfg(feature = "account-ext")]
                {
                    Ok(self.parent_accounts.get(address).cloned())
                }
                #[cfg(not(feature = "account-ext"))]
                {
                    Ok(self.parent_accounts.get(address).copied())
                }
            }
        }

        impl HashedPostStateProvider for CaptureProvider {
            fn hashed_post_state(
                &self,
                bundle_state: &BundleState,
            ) -> ProviderResult<HashedPostState> {
                Ok(HashedPostState::from_bundle_state::<KeccakKeyHasher>(&bundle_state.state))
            }
        }

        impl StateProofProvider for CaptureProvider {
            fn proof(&self, _address: Address, _slots: &[B256]) -> ProviderResult<AccountProof> {
                unreachable!("unused in witness unit test")
            }

            fn multiproof_v2(
                &self,
                _targets: MultiProofTargetsV2,
                _requires_masks: bool,
            ) -> ProviderResult<DecodedMultiProofV2> {
                unreachable!("unused in witness unit test")
            }

            fn witness(
                &self,
                target: HashedPostState,
                mode: ExecutionWitnessMode,
            ) -> ProviderResult<Vec<Bytes>> {
                self.captured.replace(Some((target, mode)));
                Ok(vec![Bytes::from_static(b"state-node")])
            }
        }

        let addr_active = Address::with_last_byte(11);
        let addr_wiped = Address::with_last_byte(12);
        let addr_absent = Address::with_last_byte(13);

        let mut state = CacheDB::<EmptyDB>::default();
        state.insert_account_info(
            &addr_active,
            AccountInfo { nonce: 3, balance: U256::from(500), ..Default::default() },
        );
        state.insert_account_storage(&addr_active, &U256::from(7), &U256::from(77));
        state.cache.accounts.insert(addr_wiped, None);
        state.cache.storage.entry(addr_wiped).or_default().wipe();
        state.cache.accounts.insert(addr_absent, None);

        let canonical_codes = vec![Bytes::from_static(b"parent-code")];
        let additional = HashedPostState::default().with_storages([(
            keccak256(addr_active),
            HashedStorage::from_iter([(B256::with_last_byte(9), U256::from(99))]),
        )]);

        let mut provider = CaptureProvider::default();
        provider.parent_accounts.insert(
            addr_wiped,
            PrimitiveAccount { nonce: 1, balance: U256::from(10), ..Default::default() },
        );

        for mode in [ExecutionWitnessMode::Canonical, ExecutionWitnessMode::Legacy] {
            let full = ExecutionWitnessRecord::new(&state)
                .with_additional_state(additional.clone())
                .with_canonical_codes(canonical_codes.clone())
                .into_execution_witness_without_headers(&provider, mode)
                .expect("full witness succeeds");
            let full_captured = provider.captured.borrow_mut().take().expect("captured full");

            let no_keys = ExecutionWitnessRecord::new(&state)
                .with_additional_state(additional.clone())
                .with_canonical_codes(canonical_codes.clone())
                .into_execution_witness_without_headers_and_keys(&provider, mode)
                .expect("no-keys witness succeeds");
            let no_keys_captured = provider.captured.borrow_mut().take().expect("captured no-keys");

            assert_eq!(full_captured, no_keys_captured);
            assert_eq!(full.state, no_keys.state);
            assert_eq!(full.codes, no_keys.codes);
            assert_eq!(full.headers, no_keys.headers);
            assert_eq!(full.keys.len(), 4);
            assert!(no_keys.keys.is_empty());
        }
    }
}
