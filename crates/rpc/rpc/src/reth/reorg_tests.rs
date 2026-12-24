use super::*;
use alloy_consensus::{
    constants::ETH_TO_WEI, transaction::TransactionMeta, Block, EthereumTxEnvelope, Header,
    TxEip4844,
};
use alloy_eips::{BlockHashOrNumber, BlockNumHash, BlockNumberOrTag};
use alloy_primitives::{map::B256Map, Address, BlockHash, BlockNumber, TxHash, TxNumber, B256};
use reth_chain_state::{CanonStateNotifications, ExecutedBlock};
use reth_chainspec::ChainInfo;
use reth_db_api::models::{AccountBeforeTx, StoredBlockBodyIndices};
use reth_errors::ProviderError;
use reth_evm_ethereum::EthEvmConfig;
use reth_execution_types::RecoveredBlockAndExecutionOutput;
use reth_primitives_traits::{Account, Block as _, RecoveredBlock};
use reth_provider::{
    test_utils::{ExtendedAccount, MockEthProvider},
    ProviderResult,
};
use reth_storage_api::{
    BlockBodyIndicesProvider, BlockHashReader, BlockIdReader, BlockNumReader, BlockSource,
    HeaderProvider, ReceiptProvider, ReceiptProviderIdExt, StateProviderBox, TransactionsProvider,
};
use std::{
    collections::BTreeMap,
    ops::{RangeBounds, RangeInclusive},
};

type TestBlock = Block<EthereumTxEnvelope<TxEip4844>>;
type ReorgHook = Box<dyn FnOnce(&mut ReorgProviderState) + Send>;

#[derive(Default)]
struct ReorgProviderState {
    canonical: BTreeMap<BlockNumber, B256>,
    blocks: B256Map<TestBlock>,
    states: B256Map<MockEthProvider>,
    changesets: B256Map<Vec<AccountBeforeTx>>,
    on_sealed_header: Option<ReorgHook>,
    on_history_by_hash: Option<ReorgHook>,
    on_sealed_block: Option<ReorgHook>,
}

#[derive(Clone, Default)]
struct ReorgProvider {
    inner: MockEthProvider,
    state: Arc<parking_lot::Mutex<ReorgProviderState>>,
}

impl ReorgProvider {
    fn insert_block(
        &self,
        header: Header,
        state: MockEthProvider,
        changeset: Vec<AccountBeforeTx>,
        canonical: bool,
    ) -> B256 {
        let block = Block { header, body: Default::default() };
        let hash = block.header.hash_slow();
        let number = block.header.number;
        let mut guard = self.state.lock();
        if canonical {
            guard.canonical.insert(number, hash);
        }
        guard.blocks.insert(hash, block);
        guard.states.insert(hash, state);
        guard.changesets.insert(hash, changeset);
        hash
    }

    fn state_with_balance(address: Address, balance: u64) -> MockEthProvider {
        let state = MockEthProvider::default();
        state.add_account(address, ExtendedAccount::new(0, U256::from(balance)));
        state
    }

    fn account_before(address: Address, balance: u64) -> AccountBeforeTx {
        AccountBeforeTx {
            address,
            info: Some(Account { balance: U256::from(balance), ..Default::default() }),
        }
    }
}

impl BlockHashReader for ReorgProvider {
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        Ok(self.state.lock().canonical.get(&number).copied())
    }

    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        Ok(self.state.lock().canonical.range(start..end).map(|(_, hash)| *hash).collect())
    }
}

impl BlockNumReader for ReorgProvider {
    fn chain_info(&self) -> ProviderResult<ChainInfo> {
        let guard = self.state.lock();
        let (&best_number, &best_hash) =
            guard.canonical.iter().next_back().ok_or(ProviderError::BestBlockNotFound)?;
        Ok(ChainInfo { best_hash, best_number })
    }

    fn best_block_number(&self) -> ProviderResult<BlockNumber> {
        self.chain_info().map(|info| info.best_number)
    }

    fn last_block_number(&self) -> ProviderResult<BlockNumber> {
        self.best_block_number()
    }

    fn block_number(&self, hash: B256) -> ProviderResult<Option<BlockNumber>> {
        Ok(self.state.lock().blocks.get(&hash).map(|b| b.header.number))
    }
}

impl BlockIdReader for ReorgProvider {
    fn pending_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(None)
    }

    fn safe_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(None)
    }

    fn finalized_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(None)
    }
}

impl HeaderProvider for ReorgProvider {
    type Header = Header;

    fn header(&self, hash: BlockHash) -> ProviderResult<Option<Header>> {
        Ok(self.state.lock().blocks.get(&hash).map(|b| b.header.clone()))
    }

    fn header_by_number(&self, num: u64) -> ProviderResult<Option<Header>> {
        let guard = self.state.lock();
        Ok(guard
            .canonical
            .get(&num)
            .and_then(|hash| guard.blocks.get(hash))
            .map(|b| b.header.clone()))
    }

    fn headers_range(&self, range: impl RangeBounds<BlockNumber>) -> ProviderResult<Vec<Header>> {
        let guard = self.state.lock();
        Ok(guard
            .canonical
            .range(range)
            .filter_map(|(_, hash)| guard.blocks.get(hash).map(|b| b.header.clone()))
            .collect())
    }

    fn sealed_header(&self, num: BlockNumber) -> ProviderResult<Option<SealedHeader<Header>>> {
        Ok(self.header_by_number(num)?.map(SealedHeader::seal_slow))
    }

    fn sealed_headers_while(
        &self,
        range: impl RangeBounds<BlockNumber>,
        mut predicate: impl FnMut(&SealedHeader<Header>) -> bool,
    ) -> ProviderResult<Vec<SealedHeader<Header>>> {
        Ok(self
            .headers_range(range)?
            .into_iter()
            .map(SealedHeader::seal_slow)
            .take_while(|h| predicate(h))
            .collect())
    }
}

impl BlockBodyIndicesProvider for ReorgProvider {
    fn block_body_indices(&self, num: u64) -> ProviderResult<Option<StoredBlockBodyIndices>> {
        self.inner.block_body_indices(num)
    }

    fn block_body_indices_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<StoredBlockBodyIndices>> {
        self.inner.block_body_indices_range(range)
    }
}

impl TransactionsProvider for ReorgProvider {
    type Transaction = <MockEthProvider as TransactionsProvider>::Transaction;

    fn transaction_id(&self, hash: TxHash) -> ProviderResult<Option<TxNumber>> {
        self.inner.transaction_id(hash)
    }

    fn transaction_by_id(&self, id: TxNumber) -> ProviderResult<Option<Self::Transaction>> {
        self.inner.transaction_by_id(id)
    }

    fn transaction_by_id_unhashed(
        &self,
        id: TxNumber,
    ) -> ProviderResult<Option<Self::Transaction>> {
        self.inner.transaction_by_id_unhashed(id)
    }

    fn transaction_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Transaction>> {
        self.inner.transaction_by_hash(hash)
    }

    fn transaction_by_hash_with_meta(
        &self,
        hash: TxHash,
    ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta)>> {
        self.inner.transaction_by_hash_with_meta(hash)
    }

    fn transactions_by_block(
        &self,
        id: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<Self::Transaction>>> {
        self.inner.transactions_by_block(id)
    }

    fn transactions_by_block_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<Self::Transaction>>> {
        self.inner.transactions_by_block_range(range)
    }

    fn transactions_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Self::Transaction>> {
        self.inner.transactions_by_tx_range(range)
    }

    fn senders_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Address>> {
        self.inner.senders_by_tx_range(range)
    }

    fn transaction_sender(&self, id: TxNumber) -> ProviderResult<Option<Address>> {
        self.inner.transaction_sender(id)
    }
}

impl ReceiptProvider for ReorgProvider {
    type Receipt = <MockEthProvider as ReceiptProvider>::Receipt;

    fn receipt(&self, id: TxNumber) -> ProviderResult<Option<Self::Receipt>> {
        self.inner.receipt(id)
    }

    fn receipt_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Receipt>> {
        self.inner.receipt_by_hash(hash)
    }

    fn receipts_by_block(
        &self,
        block: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<Self::Receipt>>> {
        self.inner.receipts_by_block(block)
    }

    fn receipts_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Self::Receipt>> {
        self.inner.receipts_by_tx_range(range)
    }

    fn receipts_by_block_range(
        &self,
        block_range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<Self::Receipt>>> {
        self.inner.receipts_by_block_range(block_range)
    }
}

impl ReceiptProviderIdExt for ReorgProvider {}

impl BlockReader for ReorgProvider {
    type Block = TestBlock;

    fn find_block_by_hash(&self, hash: B256, _: BlockSource) -> ProviderResult<Option<TestBlock>> {
        Ok(self.state.lock().blocks.get(&hash).cloned())
    }

    fn block(&self, id: BlockHashOrNumber) -> ProviderResult<Option<TestBlock>> {
        let guard = self.state.lock();
        let hash = match id {
            BlockHashOrNumber::Hash(hash) => Some(hash),
            BlockHashOrNumber::Number(num) => guard.canonical.get(&num).copied(),
        };
        Ok(hash.and_then(|hash| guard.blocks.get(&hash).cloned()))
    }

    fn pending_block(&self) -> ProviderResult<Option<Arc<RecoveredBlock<TestBlock>>>> {
        Ok(None)
    }

    fn pending_block_and_receipts(
        &self,
    ) -> ProviderResult<Option<RecoveredBlockAndExecutionOutput<TestBlock, Self::Receipt>>> {
        Ok(None)
    }

    fn recovered_block(
        &self,
        id: BlockHashOrNumber,
        _: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<TestBlock>>> {
        self.block(id)?
            .map(|block| block.try_into_recovered().map_err(ProviderError::other))
            .transpose()
    }

    fn sealed_block_with_senders(
        &self,
        id: BlockHashOrNumber,
        kind: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<TestBlock>>> {
        let block = self.recovered_block(id, kind)?;
        let mut guard = self.state.lock();
        if let Some(hook) = guard.on_sealed_block.take() {
            hook(&mut guard);
        }
        Ok(block)
    }

    fn block_range(&self, _: RangeInclusive<BlockNumber>) -> ProviderResult<Vec<TestBlock>> {
        Ok(vec![])
    }

    fn block_with_senders_range(
        &self,
        _: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<TestBlock>>> {
        Ok(vec![])
    }

    fn recovered_block_range(
        &self,
        _: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<TestBlock>>> {
        Ok(vec![])
    }

    fn block_by_transaction_id(&self, _: TxNumber) -> ProviderResult<Option<BlockNumber>> {
        Ok(None)
    }
}

impl BlockReaderIdExt for ReorgProvider {
    fn block_by_id(&self, id: BlockId) -> ProviderResult<Option<TestBlock>> {
        match id {
            BlockId::Hash(hash) => self.block(hash.block_hash.into()),
            BlockId::Number(num) => self.block_by_number_or_tag(num),
        }
    }

    fn sealed_header_by_id(&self, id: BlockId) -> ProviderResult<Option<SealedHeader<Header>>> {
        let header = self.header_by_id(id)?.map(SealedHeader::seal_slow);
        let mut guard = self.state.lock();
        if let Some(hook) = guard.on_sealed_header.take() {
            hook(&mut guard);
        }
        Ok(header)
    }

    fn header_by_id(&self, id: BlockId) -> ProviderResult<Option<Header>> {
        Ok(self.block_by_id(id)?.map(|block| block.header))
    }
}

impl StateProviderFactory for ReorgProvider {
    type Primitives = <MockEthProvider as StateProviderFactory>::Primitives;

    fn latest(&self) -> ProviderResult<StateProviderBox> {
        self.history_by_block_hash(self.chain_info()?.best_hash)
    }

    fn state_with_block_appended(
        &self,
        parent_hash: BlockHash,
        _: ExecutedBlock<Self::Primitives>,
    ) -> ProviderResult<StateProviderBox> {
        self.history_by_block_hash(parent_hash)
    }

    fn state_by_block_number_or_tag(
        &self,
        tag: BlockNumberOrTag,
    ) -> ProviderResult<StateProviderBox> {
        let hash = self.block_hash_for_id(tag.into())?.ok_or_else(|| match tag {
            BlockNumberOrTag::Number(n) => ProviderError::HeaderNotFound(n.into()),
            _ => ProviderError::BestBlockNotFound,
        })?;
        self.history_by_block_hash(hash)
    }

    fn history_by_block_number(&self, _: BlockNumber) -> ProviderResult<StateProviderBox> {
        panic!("history_by_block_number must not be called; lookups must be hash-pinned")
    }

    fn history_by_block_hash(&self, block: BlockHash) -> ProviderResult<StateProviderBox> {
        let mut guard = self.state.lock();
        let state =
            guard.states.get(&block).cloned().ok_or(ProviderError::BlockHashNotFound(block))?;
        if let Some(hook) = guard.on_history_by_hash.take() {
            hook(&mut guard);
        }
        Ok(Box::new(state))
    }

    fn state_by_block_hash(&self, block: BlockHash) -> ProviderResult<StateProviderBox> {
        self.history_by_block_hash(block)
    }

    fn pending(&self) -> ProviderResult<StateProviderBox> {
        self.latest()
    }

    fn pending_state_by_hash(&self, _: B256) -> ProviderResult<Option<StateProviderBox>> {
        Ok(None)
    }

    fn maybe_pending(&self) -> ProviderResult<Option<StateProviderBox>> {
        Ok(None)
    }
}

impl ChangeSetReader for ReorgProvider {
    fn account_block_changeset(&self, num: BlockNumber) -> ProviderResult<Vec<AccountBeforeTx>> {
        let guard = self.state.lock();
        Ok(guard
            .canonical
            .get(&num)
            .and_then(|hash| guard.changesets.get(hash))
            .cloned()
            .unwrap_or_default())
    }

    fn get_account_before_block(
        &self,
        num: BlockNumber,
        address: Address,
    ) -> ProviderResult<Option<AccountBeforeTx>> {
        Ok(self.account_block_changeset(num)?.into_iter().find(|e| e.address == address))
    }

    fn account_changesets_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<(BlockNumber, AccountBeforeTx)>> {
        let guard = self.state.lock();
        Ok(guard
            .canonical
            .range(range)
            .flat_map(|(&num, hash)| {
                guard.changesets.get(hash).into_iter().flatten().cloned().map(move |e| (num, e))
            })
            .collect())
    }
}

impl CanonStateSubscriptions for ReorgProvider {
    type Primitives = <MockEthProvider as CanonStateSubscriptions>::Primitives;

    fn subscribe_to_canonical_state(&self) -> CanonStateNotifications<Self::Primitives> {
        self.inner.subscribe_to_canonical_state()
    }
}

#[reth_concurrency::test]
fn block_execution_outcome_pins_hash_and_checks_parent_chain() {
    let provider = ReorgProvider::default();
    let beneficiary_a = Address::with_last_byte(0xaa);
    let beneficiary_b = Address::with_last_byte(0xbb);

    // Fork A: parent_a (block 1) -> block_a (block 2)
    let parent_a = provider.insert_block(
        Header { number: 1, extra_data: b"fork-a".into(), ..Default::default() },
        ReorgProvider::state_with_balance(beneficiary_a, 100),
        vec![],
        false,
    );
    let hash_a = provider.insert_block(
        Header {
            number: 2,
            parent_hash: parent_a,
            beneficiary: beneficiary_a,
            ..Default::default()
        },
        MockEthProvider::default(),
        vec![],
        false,
    );

    // Canonical fork B: parent_b (block 1) -> block_b (block 2) -> block_b3 (block 3)
    let parent_b = provider.insert_block(
        Header { number: 1, extra_data: b"fork-b".into(), ..Default::default() },
        ReorgProvider::state_with_balance(beneficiary_a, 999),
        vec![],
        true,
    );
    let hash_b = provider.insert_block(
        Header {
            number: 2,
            parent_hash: parent_b,
            beneficiary: beneficiary_b,
            ..Default::default()
        },
        MockEthProvider::default(),
        vec![],
        true,
    );
    let _hash_b3 = provider.insert_block(
        Header { number: 3, parent_hash: hash_b, beneficiary: beneficiary_b, ..Default::default() },
        MockEthProvider::default(),
        vec![],
        true,
    );

    let api = RethApi::new(
        provider.clone(),
        EthEvmConfig::mainnet(),
        BlockingTaskGuard::new(1),
        Runtime::test(),
    );
    let cancel = CancelOnDrop::default();

    // Requesting non-canonical `hash_a` executes `block_a` on `parent_a`'s state, never
    // dropping the hash to canonical block 2 (`hash_b`) or `parent_b`'s state.
    let outcome = api.try_block_execution_outcome(hash_a.into(), 1, &cancel).unwrap().unwrap();
    assert_eq!(outcome.first_block(), 2);
    assert_eq!(outcome.len(), 1);
    assert_eq!(
        outcome.account(&beneficiary_a).unwrap().unwrap().balance,
        U256::from(100) + U256::from(5 * ETH_TO_WEI)
    );
    assert!(outcome.account(&beneficiary_b).is_none());

    // For `count > 1`, block 3's parent is `hash_b != hash_a`, so the mismatch is rejected.
    let err = api.try_block_execution_outcome(hash_a.into(), 2, &cancel).unwrap_err();
    assert!(matches!(err, EthApiError::HeaderNotFound(id) if id == BlockId::from(hash_a)));

    // A 2-block reorg dropping `parent_a` between block and parent state lookup fails rather
    // than reading `parent_b`'s state by number.
    provider.state.lock().on_sealed_block = Some(Box::new(move |state| {
        state.states.remove(&parent_a);
    }));
    let err = api.try_block_execution_outcome(hash_a.into(), 1, &cancel).unwrap_err();
    assert!(matches!(err, EthApiError::HeaderNotFound(id) if id == BlockId::from(parent_a)));
}

#[reth_concurrency::test]
fn balance_changes_pins_latest_across_tip_advance() {
    let provider = ReorgProvider::default();
    let account = Address::with_last_byte(0x11);

    let hash_1 = provider.insert_block(
        Header { number: 1, ..Default::default() },
        ReorgProvider::state_with_balance(account, 20),
        vec![ReorgProvider::account_before(account, 10)],
        true,
    );
    let block_2 = Block {
        header: Header { number: 2, parent_hash: hash_1, ..Default::default() },
        body: Default::default(),
    };
    let hash_2 = block_2.header.hash_slow();

    // Advance `latest` to block 2 right after `sealed_header_by_id(Latest)` resolves block 1.
    provider.state.lock().on_sealed_header = Some(Box::new(move |state| {
        state.canonical.insert(2, hash_2);
        state.blocks.insert(hash_2, block_2);
        state.states.insert(hash_2, ReorgProvider::state_with_balance(account, 30));
        state.changesets.insert(hash_2, vec![ReorgProvider::account_before(account, 20)]);
    }));

    let api = RethApi::new(provider, (), BlockingTaskGuard::new(1), Runtime::test());
    assert_eq!(
        api.try_balance_changes_in_block(BlockId::latest(), &CancelOnDrop::default()).unwrap(),
        AddressMap::from_iter([(account, U256::from(20))])
    );
}

#[reth_concurrency::test]
fn balance_changes_rejects_reorg_and_non_canonical_hash() {
    let provider = ReorgProvider::default();
    let account = Address::with_last_byte(0x22);

    let hash_a = provider.insert_block(
        Header { number: 1, extra_data: b"fork-a".into(), ..Default::default() },
        ReorgProvider::state_with_balance(account, 20),
        vec![ReorgProvider::account_before(account, 10)],
        true,
    );
    let hash_b = provider.insert_block(
        Header { number: 1, extra_data: b"fork-b".into(), ..Default::default() },
        ReorgProvider::state_with_balance(account, 99),
        vec![ReorgProvider::account_before(account, 5)],
        false,
    );

    // Reorg canonical block 1 from `hash_a` to `hash_b` between `history_by_block_hash` and
    // `account_block_changeset`.
    provider.state.lock().on_history_by_hash = Some(Box::new(move |state| {
        state.canonical.insert(1, hash_b);
    }));

    let api = RethApi::new(provider, (), BlockingTaskGuard::new(1), Runtime::test());
    let cancel = CancelOnDrop::default();

    let err = api.try_balance_changes_in_block(hash_a.into(), &cancel).unwrap_err();
    assert!(matches!(err, EthApiError::HeaderNotFound(id) if id == BlockId::from(hash_a)));

    // Subsequent requests for non-canonical `hash_a` are also rejected.
    let err = api.try_balance_changes_in_block(hash_a.into(), &cancel).unwrap_err();
    assert!(matches!(err, EthApiError::HeaderNotFound(id) if id == BlockId::from(hash_a)));
}
