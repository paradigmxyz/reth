//! Contains [Chain], a chain of blocks and their final state.

use crate::{BlockExecutionOutput, ChangedAccount, DecodedEvmBal, ExecutionOutcome};
use alloc::{borrow::Cow, collections::BTreeMap, sync::Arc, vec::Vec};
use alloy_consensus::{
    transaction::{Recovered, TxHashRef},
    BlockHeader, TxReceipt,
};
use alloy_eips::{eip1898::ForkBlock, eip7685::Requests, BlockNumHash};
use alloy_primitives::{map::HashSet, Address, BlockHash, BlockNumber, Log, TxHash};
use core::{fmt, ops::RangeInclusive};
use reth_primitives_traits::{
    sync::OnceLock, transaction::signed::SignedTransaction, Block, BlockBody, IndexedTx,
    NodePrimitives, RecoveredBlock, SealedHeader,
};
use reth_trie_common::{bundle_state::BundleState, LazyTrieData};
#[cfg(feature = "serde")]
use serde::ser::SerializeStruct;

/// Execution outcome backing a [`Chain`].
///
/// Multi-block and deserialized chains store an [`ExecutionOutcome`] behind an [`Arc`].
/// Single-block chains built via [`Chain::from_arc_block`] share the producer's
/// [`BlockExecutionOutput`] and lazily materialize an [`ExecutionOutcome`] only when a caller
/// accesses `&ExecutionOutcome`.
#[derive(Clone, Debug)]
enum ChainExecutionOutcome<R> {
    /// Owned (or cheaply cloned) chain-shaped execution outcome.
    Owned(Arc<ExecutionOutcome<R>>),
    /// Shared single-block execution output with a lazily materialized outcome cache.
    Shared {
        /// Shared execution output owned by the producer.
        output: Arc<BlockExecutionOutput<R>>,
        /// Lazily materialized multi-block [`ExecutionOutcome`] view.
        outcome: Arc<OnceLock<ExecutionOutcome<R>>>,
    },
}

impl<R> Default for ChainExecutionOutcome<R> {
    fn default() -> Self {
        Self::from_outcome(ExecutionOutcome::default())
    }
}

impl<R> ChainExecutionOutcome<R> {
    fn from_outcome(outcome: ExecutionOutcome<R>) -> Self {
        Self::Owned(Arc::new(outcome))
    }

    fn from_shared(output: Arc<BlockExecutionOutput<R>>) -> Self {
        Self::Shared { output, outcome: Arc::new(OnceLock::new()) }
    }

    fn as_outcome(&self, first_block: impl FnOnce() -> BlockNumber) -> &ExecutionOutcome<R>
    where
        R: Clone,
    {
        match self {
            Self::Owned(outcome) => outcome,
            Self::Shared { output, outcome } => outcome
                .get_or_init(|| ExecutionOutcome::from((output.as_ref().clone(), first_block()))),
        }
    }

    fn parts(
        &self,
        first_block: impl FnOnce() -> BlockNumber,
    ) -> (&BundleState, &[Vec<R>], BlockNumber, &[Requests]) {
        match self {
            Self::Owned(outcome) => {
                // Destructured exhaustively so that adding or renaming an `ExecutionOutcome` field
                // fails to compile here: `ExecutionOutcomeRef` must serialize exactly like it.
                let ExecutionOutcome { bundle, receipts, first_block, requests } = outcome.as_ref();
                (bundle, receipts, *first_block, requests)
            }
            Self::Shared { output, .. } => (
                &output.state,
                core::slice::from_ref(&output.receipts),
                first_block(),
                core::slice::from_ref(&output.requests),
            ),
        }
    }

    fn state(&self) -> &BundleState {
        match self {
            Self::Owned(outcome) => &outcome.bundle,
            Self::Shared { output, .. } => &output.state,
        }
    }

    fn block_receipts(&self) -> &[Vec<R>] {
        match self {
            Self::Owned(outcome) => outcome.receipts(),
            Self::Shared { output, .. } => core::slice::from_ref(&output.result.receipts),
        }
    }

    fn cloned(&self, first_block: impl FnOnce() -> BlockNumber) -> ExecutionOutcome<R>
    where
        R: Clone,
    {
        match self {
            Self::Owned(outcome) => outcome.as_ref().clone(),
            Self::Shared { output, outcome } => outcome.get().cloned().unwrap_or_else(|| {
                ExecutionOutcome::from((output.as_ref().clone(), first_block()))
            }),
        }
    }

    fn into_outcome(self, first_block: impl FnOnce() -> BlockNumber) -> ExecutionOutcome<R>
    where
        R: Clone,
    {
        match self {
            Self::Owned(outcome) => Arc::unwrap_or_clone(outcome),
            Self::Shared { output, outcome } => {
                Arc::unwrap_or_clone(outcome).into_inner().unwrap_or_else(|| {
                    ExecutionOutcome::from((Arc::unwrap_or_clone(output), first_block()))
                })
            }
        }
    }

    fn make_mut(&mut self, first_block: impl FnOnce() -> BlockNumber) -> &mut ExecutionOutcome<R>
    where
        R: Clone,
    {
        let converted = match self {
            Self::Owned(outcome) => return Arc::make_mut(outcome),
            Self::Shared { output, outcome } => {
                let materialized =
                    if let Some(taken) = Arc::get_mut(outcome).and_then(OnceLock::take) {
                        taken
                    } else if let Some(cached) = outcome.get() {
                        cached.clone()
                    } else if let Some(exclusive) = Arc::get_mut(output) {
                        ExecutionOutcome::from((core::mem::take(exclusive), first_block()))
                    } else {
                        ExecutionOutcome::from((output.as_ref().clone(), first_block()))
                    };
                Arc::new(materialized)
            }
        };
        *self = Self::Owned(converted);
        match self {
            Self::Owned(outcome) => Arc::get_mut(outcome).expect("just created exclusive Arc"),
            Self::Shared { .. } => unreachable!(),
        }
    }

    #[cfg(test)]
    const fn is_shared(&self) -> bool {
        matches!(self, Self::Shared { .. })
    }

    #[cfg(test)]
    fn is_materialized(&self) -> bool {
        match self {
            Self::Owned(_) => true,
            Self::Shared { outcome, .. } => outcome.get().is_some(),
        }
    }
}

/// A chain of blocks and their final state.
///
/// The chain contains the state of accounts after execution of its blocks,
/// changesets for those blocks (and their transactions), as well as the blocks themselves.
///
/// Used inside the `BlockchainTree`.
///
/// # Warning
///
/// A chain of blocks should not be empty.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
pub struct Chain<N: NodePrimitives = reth_ethereum_primitives::EthPrimitives> {
    /// All blocks in this chain.
    blocks: BTreeMap<BlockNumber, Arc<RecoveredBlock<N::Block>>>,
    /// The outcome of block execution for this chain.
    ///
    /// This field contains the state of all accounts after the execution of all blocks in this
    /// chain, ranging from the [`Chain::first`] block to the [`Chain::tip`] block, inclusive.
    ///
    /// Additionally, it includes the individual state changes that led to the current state.
    #[cfg_attr(feature = "serde", serde(deserialize_with = "deserialize_chain_outcome"))]
    execution_outcome: ChainExecutionOutcome<N::Receipt>,
    /// Lazy trie data for each block in the chain, keyed by block number.
    ///
    /// Contains handles to lazily-initialized sorted trie updates and hashed state.
    trie_data: BTreeMap<BlockNumber, LazyTrieData>,
    /// Block access lists prepared during block validation, keyed by block number.
    ///
    /// A missing entry means the BAL was not available for that block, not that the block has
    /// none: only blocks the engine validated from a payload that carried a BAL have one, so
    /// chains built from storage or received over the wire have no entries at all. Consumers
    /// that need the BAL of an arbitrary block must read it from the BAL store. This is derived
    /// cache data and not part of the serialized representation.
    #[cfg_attr(feature = "serde", serde(skip))]
    bals: BTreeMap<BlockNumber, Arc<DecodedEvmBal>>,
}

impl<N: NodePrimitives> PartialEq for Chain<N> {
    fn eq(&self, other: &Self) -> bool {
        self.blocks == other.blocks &&
            self.execution_outcome_parts() == other.execution_outcome_parts() &&
            self.trie_data == other.trie_data &&
            self.bals == other.bals
    }
}

impl<N: NodePrimitives> Eq for Chain<N> {}

#[cfg(feature = "serde")]
fn deserialize_chain_outcome<'de, D, R>(
    deserializer: D,
) -> Result<ChainExecutionOutcome<R>, D::Error>
where
    D: serde::Deserializer<'de>,
    R: serde::Deserialize<'de>,
{
    <ExecutionOutcome<R> as serde::Deserialize>::deserialize(deserializer)
        .map(ChainExecutionOutcome::from_outcome)
}

/// Borrows the fields of an execution outcome from either chain representation.
#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
#[serde(rename = "ExecutionOutcome")]
struct ExecutionOutcomeRef<'a, R> {
    bundle: &'a BundleState,
    receipts: &'a [Vec<R>],
    first_block: BlockNumber,
    requests: &'a [Requests],
}

#[cfg(feature = "serde")]
impl<N: NodePrimitives> serde::Serialize for Chain<N> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (bundle, receipts, first_block, requests) = self.execution_outcome_parts();
        let outcome = ExecutionOutcomeRef { bundle, receipts, first_block, requests };
        let mut chain = serializer.serialize_struct("Chain", 3)?;
        chain.serialize_field("blocks", &self.blocks)?;
        chain.serialize_field("execution_outcome", &outcome)?;
        chain.serialize_field("trie_data", &self.trie_data)?;
        chain.end()
    }
}

type ChainTxReceiptMeta<'a, N> = (
    &'a Arc<RecoveredBlock<<N as NodePrimitives>::Block>>,
    IndexedTx<'a, <N as NodePrimitives>::Block>,
    &'a <N as NodePrimitives>::Receipt,
    &'a [<N as NodePrimitives>::Receipt],
);

impl<N: NodePrimitives> Default for Chain<N> {
    fn default() -> Self {
        Self {
            blocks: Default::default(),
            execution_outcome: Default::default(),
            trie_data: Default::default(),
            bals: Default::default(),
        }
    }
}

impl<N: NodePrimitives> Chain<N> {
    /// Create new Chain from blocks and state.
    ///
    /// # Warning
    ///
    /// A chain of blocks should not be empty.
    pub fn new(
        blocks: impl IntoIterator<Item: Into<Arc<RecoveredBlock<N::Block>>>>,
        execution_outcome: ExecutionOutcome<N::Receipt>,
        trie_data: BTreeMap<BlockNumber, LazyTrieData>,
    ) -> Self {
        let blocks = blocks
            .into_iter()
            .map(|b| {
                let block = b.into();
                (block.header().number(), block)
            })
            .collect::<BTreeMap<_, _>>();
        debug_assert!(!blocks.is_empty(), "Chain should have at least one block");

        Self {
            blocks,
            execution_outcome: ChainExecutionOutcome::from_outcome(execution_outcome),
            trie_data,
            bals: Default::default(),
        }
    }

    /// Create new Chain from a single block and its state.
    pub fn from_block(
        block: impl Into<Arc<RecoveredBlock<N::Block>>>,
        execution_outcome: ExecutionOutcome<N::Receipt>,
        trie_data: LazyTrieData,
    ) -> Self {
        let block = block.into();
        let block_number = block.header().number();
        Self::new([block], execution_outcome, BTreeMap::from([(block_number, trie_data)]))
    }

    /// Creates a single-block chain sharing its block, state, and receipts with the producer.
    pub fn from_arc_block(
        block: Arc<RecoveredBlock<N::Block>>,
        execution_output: Arc<BlockExecutionOutput<N::Receipt>>,
        trie_data: LazyTrieData,
    ) -> Self {
        let block_number = block.header().number();
        let blocks = BTreeMap::from([(block_number, block)]);
        let trie_data = BTreeMap::from([(block_number, trie_data)]);
        Self {
            blocks,
            execution_outcome: ChainExecutionOutcome::from_shared(execution_output),
            trie_data,
            bals: Default::default(),
        }
    }

    /// Get the blocks in this chain.
    pub const fn blocks(&self) -> &BTreeMap<BlockNumber, Arc<RecoveredBlock<N::Block>>> {
        &self.blocks
    }

    /// Consumes the type and only returns the blocks in this chain.
    pub fn into_blocks(self) -> BTreeMap<BlockNumber, Arc<RecoveredBlock<N::Block>>> {
        self.blocks
    }

    /// Returns an iterator over all headers in the block with increasing block numbers.
    pub fn headers(&self) -> impl Iterator<Item = SealedHeader<N::BlockHeader>> + '_ {
        self.blocks.values().map(|block| block.clone_sealed_header())
    }

    /// Get all trie data for this chain.
    pub const fn trie_data(&self) -> &BTreeMap<BlockNumber, LazyTrieData> {
        &self.trie_data
    }

    /// Get trie data for a specific block number.
    pub fn trie_data_at(&self, block_number: BlockNumber) -> Option<&LazyTrieData> {
        self.trie_data.get(&block_number)
    }

    /// Remove all trie data for this chain.
    pub fn clear_trie_data(&mut self) {
        self.trie_data.clear();
    }

    /// Get all prepared block access lists for this chain.
    ///
    /// Blocks without an available BAL have no entry; see the `bals` field for details.
    pub const fn bals(&self) -> &BTreeMap<BlockNumber, Arc<DecodedEvmBal>> {
        &self.bals
    }

    /// Get the prepared block access list for a specific block number, if one is available.
    ///
    /// `None` only means no BAL was attached for that block; see the `bals` field for details.
    pub fn bal_at(&self, block_number: BlockNumber) -> Option<&Arc<DecodedEvmBal>> {
        self.bals.get(&block_number)
    }

    /// Attach a prepared block access list to a block of this chain.
    pub fn insert_bal(&mut self, block_number: BlockNumber, bal: Arc<DecodedEvmBal>) {
        debug_assert!(
            self.blocks.contains_key(&block_number),
            "BAL must belong to a block of this chain"
        );
        self.bals.insert(block_number, bal);
    }

    /// Returns the execution outcome of this chain.
    ///
    /// # Cost
    ///
    /// For a shared single-block output, the first call deep-clones the bundle state, receipts,
    /// and requests into a cached outcome. The producer's output and the cached copy are retained
    /// until the last chain sharing them is dropped or consumes or mutates its outcome. Later
    /// calls reuse the cache. Use [`Self::state`], [`Self::changed_accounts`],
    /// [`Self::block_receipts_iter`], or [`Self::receipts_iter`] to borrow data without creating
    /// this copy.
    pub fn execution_outcome(&self) -> &ExecutionOutcome<N::Receipt> {
        self.execution_outcome.as_outcome(|| self.first().number())
    }

    // The logical ExecutionOutcome fields, borrowed from either representation.
    fn execution_outcome_parts(
        &self,
    ) -> (&BundleState, &[Vec<N::Receipt>], BlockNumber, &[Requests]) {
        self.execution_outcome.parts(|| self.first().number())
    }

    fn cloned_execution_outcome(&self) -> ExecutionOutcome<N::Receipt> {
        self.execution_outcome.cloned(|| self.first().number())
    }

    /// Returns the post-execution bundle without cloning a shared single-block output.
    pub fn state(&self) -> &BundleState {
        self.execution_outcome.state()
    }

    /// Returns changed accounts without materializing a shared execution outcome.
    pub fn changed_accounts(&self) -> impl Iterator<Item = ChangedAccount> + '_ {
        ChangedAccount::in_bundle(self.state())
    }

    /// Returns an owned mutable execution outcome, copying shared data only on mutation.
    pub fn execution_outcome_mut(&mut self) -> &mut ExecutionOutcome<N::Receipt> {
        let block_number = self.blocks.first_key_value().map_or(0, |(number, _)| *number);
        self.execution_outcome.make_mut(|| block_number)
    }

    /// Return true if chain is empty and has no blocks.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Return block number of the block hash.
    pub fn block_number(&self, block_hash: BlockHash) -> Option<BlockNumber> {
        self.blocks.iter().find_map(|(num, block)| (block.hash() == block_hash).then_some(*num))
    }

    /// Returns the block with matching hash.
    pub fn recovered_block(&self, block_hash: BlockHash) -> Option<&RecoveredBlock<N::Block>> {
        self.blocks
            .iter()
            .find_map(|(_num, block)| (block.hash() == block_hash).then_some(block.as_ref()))
    }

    /// Return execution outcome at the `block_number` or None if block is not known
    pub fn execution_outcome_at_block(
        &self,
        block_number: BlockNumber,
    ) -> Option<ExecutionOutcome<N::Receipt>> {
        if self.tip().number() == block_number {
            return Some(self.cloned_execution_outcome())
        }

        if self.blocks.contains_key(&block_number) {
            let mut execution_outcome = self.cloned_execution_outcome();
            execution_outcome.revert_to(block_number);
            return Some(execution_outcome)
        }
        None
    }

    /// Destructure the chain into its inner components:
    /// 1. The blocks contained in the chain.
    /// 2. The execution outcome representing the final state.
    /// 3. The trie data map.
    #[expect(clippy::type_complexity)]
    pub fn into_inner(
        self,
    ) -> (
        ChainBlocks<'static, N::Block>,
        ExecutionOutcome<N::Receipt>,
        BTreeMap<BlockNumber, LazyTrieData>,
    ) {
        let block_number = self.blocks.first_key_value().map_or(0, |(number, _)| *number);
        let outcome = self.execution_outcome.into_outcome(|| block_number);
        (ChainBlocks { blocks: Cow::Owned(self.blocks) }, outcome, self.trie_data)
    }

    /// Borrows the chain's blocks without materializing its execution outcome.
    pub const fn blocks_view(&self) -> ChainBlocks<'_, N::Block> {
        ChainBlocks { blocks: Cow::Borrowed(&self.blocks) }
    }

    /// Destructure the chain into its inner components:
    /// 1. A reference to the blocks contained in the chain.
    /// 2. A reference to the execution outcome representing the final state.
    ///
    /// # Cost
    ///
    /// Calls [`Self::execution_outcome`], which deep-clones and caches a shared single-block output
    /// on first access. Use [`Self::blocks_view`], [`Self::state`], [`Self::changed_accounts`],
    /// and receipt iterators for borrowed access without materializing the outcome.
    pub fn inner(&self) -> (ChainBlocks<'_, N::Block>, &ExecutionOutcome<N::Receipt>) {
        (self.blocks_view(), self.execution_outcome())
    }

    /// Returns an iterator over all the receipts of the blocks in the chain.
    pub fn block_receipts_iter(&self) -> impl Iterator<Item = &Vec<N::Receipt>> + '_ {
        self.execution_outcome.block_receipts().iter()
    }

    /// Returns an iterator over all receipts in the chain.
    pub fn receipts_iter(&self) -> impl Iterator<Item = &N::Receipt> + '_ {
        self.block_receipts_iter().flatten()
    }

    /// Returns an iterator over all logs in the chain.
    pub fn logs_iter(&self) -> impl Iterator<Item = &Log> + '_
    where
        N::Receipt: TxReceipt<Log = Log>,
    {
        self.receipts_iter().flat_map(|receipt| receipt.logs())
    }

    /// Returns an iterator over all blocks in the chain with increasing block number.
    pub fn blocks_iter(&self) -> impl Iterator<Item = &Arc<RecoveredBlock<N::Block>>> + '_ {
        self.blocks().values()
    }

    /// Returns an iterator over all transactions in the chain.
    pub fn transactions_iter(&self) -> impl Iterator<Item = &N::SignedTx> + '_ {
        self.blocks_iter().flat_map(|block| block.body().transactions())
    }

    /// Returns an iterator over all transaction hashes in the chain.
    pub fn transaction_hashes(&self) -> impl Iterator<Item = &TxHash> + '_ {
        self.transactions_iter().map(|tx| tx.tx_hash())
    }

    /// Returns an iterator over all [`Recovered`] transaction references in the chain.
    pub fn transactions_recovered_iter(
        &self,
    ) -> impl Iterator<Item = Recovered<&N::SignedTx>> + '_ {
        self.blocks_iter().flat_map(|block| block.transactions_recovered())
    }

    /// Returns an iterator over all blocks and their receipts in the chain.
    pub fn blocks_and_receipts(
        &self,
    ) -> impl Iterator<Item = (&Arc<RecoveredBlock<N::Block>>, &Vec<N::Receipt>)> + '_ {
        self.blocks_iter().zip(self.block_receipts_iter())
    }

    /// Returns an iterator over the blocks of this chain that have a prepared block access list,
    /// paired with that BAL.
    ///
    /// Blocks without an available BAL are skipped; see the `bals` field for details.
    pub fn blocks_and_bals(
        &self,
    ) -> impl Iterator<Item = (&Arc<RecoveredBlock<N::Block>>, &Arc<DecodedEvmBal>)> + '_ {
        self.bals
            .iter()
            .filter_map(|(number, bal)| self.blocks.get(number).map(|block| (block, bal)))
    }

    /// Finds a transaction by hash and returns it along with its corresponding receipt data.
    ///
    /// Returns `None` if the transaction is not found in this chain.
    pub fn find_transaction_and_receipt_by_hash(
        &self,
        tx_hash: TxHash,
    ) -> Option<ChainTxReceiptMeta<'_, N>> {
        for (block, receipts) in self.blocks_and_receipts() {
            let Some(indexed_tx) = block.find_indexed(tx_hash) else {
                continue;
            };
            let receipt = receipts.get(indexed_tx.index())?;
            return Some((block, indexed_tx, receipt, receipts.as_slice()));
        }

        None
    }

    /// Get the block at which this chain forked.
    pub fn fork_block(&self) -> ForkBlock {
        let first = self.first();
        ForkBlock {
            number: first.header().number().saturating_sub(1),
            hash: first.header().parent_hash(),
        }
    }

    /// Get the first block in this chain.
    ///
    /// # Panics
    ///
    /// If chain doesn't have any blocks.
    #[track_caller]
    pub fn first(&self) -> &RecoveredBlock<N::Block> {
        self.blocks.first_key_value().expect("Chain should have at least one block").1
    }

    /// Get the tip of the chain.
    ///
    /// # Panics
    ///
    /// If chain doesn't have any blocks.
    #[track_caller]
    pub fn tip(&self) -> &RecoveredBlock<N::Block> {
        self.blocks.last_key_value().expect("Chain should have at least one block").1
    }

    /// Returns length of the chain.
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Returns the range of block numbers in the chain.
    ///
    /// # Panics
    ///
    /// If chain doesn't have any blocks.
    pub fn range(&self) -> RangeInclusive<BlockNumber> {
        self.first().header().number()..=self.tip().header().number()
    }

    /// Get all receipts for the given block.
    pub fn receipts_by_block_hash(&self, block_hash: BlockHash) -> Option<Vec<&N::Receipt>> {
        let num = self.block_number(block_hash)?;
        match &self.execution_outcome {
            ChainExecutionOutcome::Shared { output, .. } => {
                Some(output.result.receipts.iter().collect())
            }
            ChainExecutionOutcome::Owned(outcome) => {
                Some(outcome.receipts_by_block(num).iter().collect())
            }
        }
    }

    /// Get all receipts with attachment.
    ///
    /// Attachment includes block number, block hash, transaction hash and transaction index.
    pub fn receipts_with_attachment(&self) -> Vec<BlockReceipts<N::Receipt>> {
        let mut receipt_attach = Vec::with_capacity(self.blocks().len());

        self.blocks_and_receipts().for_each(|(block, receipts)| {
            let block_num_hash = BlockNumHash::new(block.number(), block.hash());

            let tx_receipts = block
                .body()
                .transactions()
                .iter()
                .zip(receipts)
                .map(|(tx, receipt)| (*tx.tx_hash(), receipt.clone()))
                .collect();

            receipt_attach.push(BlockReceipts {
                block: block_num_hash,
                tx_receipts,
                timestamp: block.timestamp(),
            });
        });

        receipt_attach
    }

    /// Append a single block with state to the chain.
    /// This method assumes that blocks attachment to the chain has already been validated.
    pub fn append_block(
        &mut self,
        block: impl Into<Arc<RecoveredBlock<N::Block>>>,
        execution_outcome: ExecutionOutcome<N::Receipt>,
        trie_data: LazyTrieData,
    ) {
        let block = block.into();
        let block_number = block.header().number();
        self.blocks.insert(block_number, block);
        self.execution_outcome_mut().extend(execution_outcome);
        self.trie_data.insert(block_number, trie_data);
    }

    /// Merge two chains by appending the given chain into the current one.
    ///
    /// The state of accounts for this chain is set to the state of the newest chain.
    ///
    /// Returns the passed `other` chain in [`Result::Err`] variant if the chains could not be
    /// connected.
    pub fn append_chain(&mut self, other: Self) -> Result<(), Self> {
        let chain_tip = self.tip();
        let other_fork_block = other.fork_block();
        if chain_tip.hash() != other_fork_block.hash {
            return Err(other)
        }

        // Insert blocks from other chain
        let other_first_block = other.blocks.first_key_value().map_or(0, |(number, _)| *number);
        let other_outcome = other.execution_outcome.into_outcome(|| other_first_block);
        self.execution_outcome_mut().extend(other_outcome);
        self.blocks.extend(other.blocks);
        self.trie_data.extend(other.trie_data);
        self.bals.extend(other.bals);

        Ok(())
    }
}

/// Wrapper type for `blocks` display in `Chain`
#[derive(Debug)]
pub struct DisplayBlocksChain<'a, B: reth_primitives_traits::Block>(
    pub &'a BTreeMap<BlockNumber, Arc<RecoveredBlock<B>>>,
);

impl<B: reth_primitives_traits::Block> fmt::Display for DisplayBlocksChain<'_, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut list = f.debug_list();
        let mut values = self.0.values().map(|block| block.num_hash());
        if values.len() <= 3 {
            list.entries(values);
        } else {
            list.entry(&values.next().unwrap());
            list.entry(&format_args!("..."));
            list.entry(&values.next_back().unwrap());
        }
        list.finish()
    }
}

/// All blocks in the chain
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChainBlocks<'a, B: Block> {
    blocks: Cow<'a, BTreeMap<BlockNumber, Arc<RecoveredBlock<B>>>>,
}

impl<B: Block<Body: BlockBody<Transaction: SignedTransaction>>> ChainBlocks<'_, B> {
    /// Creates a consuming iterator over all blocks in the chain with increasing block number.
    ///
    /// Note: this always yields at least one block.
    #[inline]
    pub fn into_blocks(self) -> impl Iterator<Item = Arc<RecoveredBlock<B>>> {
        self.blocks.into_owned().into_values()
    }

    /// Creates an iterator over all blocks in the chain with increasing block number.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (&BlockNumber, &RecoveredBlock<B>)> {
        self.blocks.iter().map(|(number, block)| (number, block.as_ref()))
    }

    /// Get the tip of the chain.
    ///
    /// # Note
    ///
    /// Chains always have at least one block.
    #[inline]
    pub fn tip(&self) -> &RecoveredBlock<B> {
        self.blocks.last_key_value().expect("Chain should have at least one block").1.as_ref()
    }

    /// Get the _first_ block of the chain.
    ///
    /// # Note
    ///
    /// Chains always have at least one block.
    #[inline]
    pub fn first(&self) -> &RecoveredBlock<B> {
        self.blocks.first_key_value().expect("Chain should have at least one block").1.as_ref()
    }

    /// Returns an iterator over all transactions in the chain.
    #[inline]
    pub fn transactions(&self) -> impl Iterator<Item = &<B::Body as BlockBody>::Transaction> + '_ {
        self.blocks.values().flat_map(|block| block.body().transactions_iter())
    }

    /// Returns an iterator over all transactions and their senders.
    #[inline]
    pub fn transactions_with_sender(
        &self,
    ) -> impl Iterator<Item = (&Address, &<B::Body as BlockBody>::Transaction)> + '_ {
        self.blocks.values().flat_map(|block| block.transactions_with_sender())
    }

    /// Returns an iterator over all [`Recovered`] in the blocks
    ///
    /// Note: This clones the transactions since it is assumed this is part of a shared [Chain].
    #[inline]
    pub fn transactions_ecrecovered(
        &self,
    ) -> impl Iterator<Item = Recovered<<B::Body as BlockBody>::Transaction>> + '_ {
        self.transactions_with_sender().map(|(signer, tx)| tx.clone().with_signer(*signer))
    }

    /// Returns an iterator over all transaction hashes in the block
    #[inline]
    pub fn transaction_hashes(&self) -> impl Iterator<Item = TxHash> + '_ {
        self.blocks
            .values()
            .flat_map(|block| block.body().transactions_iter().map(|tx| *tx.tx_hash()))
    }

    /// Returns all transaction hashes in a pre-allocated vector.
    #[inline]
    pub fn transaction_hashes_vec(&self) -> Vec<TxHash> {
        let capacity = self.blocks.values().map(|block| block.body().transactions().len()).sum();

        let mut hashes = Vec::with_capacity(capacity);
        hashes.extend(self.transaction_hashes());
        hashes
    }

    /// Returns all transaction hashes in a pre-allocated set.
    #[inline]
    pub fn transaction_hashes_set(&self) -> HashSet<TxHash> {
        let capacity = self.blocks.values().map(|block| block.body().transactions().len()).sum();

        let mut hashes = HashSet::with_capacity_and_hasher(capacity, Default::default());
        hashes.extend(self.transaction_hashes());
        hashes
    }
}

impl<B: Block> IntoIterator for ChainBlocks<'_, B> {
    type Item = (BlockNumber, Arc<RecoveredBlock<B>>);
    type IntoIter = alloc::collections::btree_map::IntoIter<BlockNumber, Arc<RecoveredBlock<B>>>;

    fn into_iter(self) -> Self::IntoIter {
        self.blocks.into_owned().into_iter()
    }
}

/// Used to hold receipts and their attachment.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct BlockReceipts<T = reth_ethereum_primitives::Receipt> {
    /// Block identifier
    pub block: BlockNumHash,
    /// Transaction identifier and receipt.
    pub tx_receipts: Vec<(TxHash, T)>,
    /// Block timestamp
    pub timestamp: u64,
}

/// Bincode-compatible [`Chain`] serde implementation.
#[cfg(feature = "serde-bincode-compat")]
pub(super) mod serde_bincode_compat {
    use crate::serde_bincode_compat;
    use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
    use alloy_primitives::{Address, BlockNumber, Bytes};
    use alloy_rlp::Decodable;
    use core::marker::PhantomData;
    use reth_ethereum_primitives::EthPrimitives;
    use reth_primitives_traits::{NodePrimitives, RecoveredBlock, SealedBlock};
    use reth_trie_common::{LazyTrieData, SortedTrieData};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_with::{DeserializeAs, SerializeAs};

    /// Bincode-compatible [`super::Chain`] serde implementation.
    ///
    /// Intended to use with the [`serde_with::serde_as`] macro in the following way:
    /// ```rust
    /// use reth_execution_types::{serde_bincode_compat, Chain};
    /// use serde::{Deserialize, Serialize};
    /// use serde_with::serde_as;
    ///
    /// #[serde_as]
    /// #[derive(Serialize, Deserialize)]
    /// struct Data {
    ///     #[serde_as(as = "serde_bincode_compat::Chain")]
    ///     chain: Chain,
    /// }
    /// ```
    #[derive(Debug, Serialize, Deserialize)]
    #[serde(bound = "")]
    pub struct Chain<'a, N = EthPrimitives>
    where
        N: NodePrimitives,
    {
        #[serde(skip)]
        _phantom: PhantomData<N>,
        blocks: BTreeMap<BlockNumber, RecoveredBlockRepr>,
        execution_outcome: serde_bincode_compat::ExecutionOutcome<'a>,
        #[serde(default)]
        trie_updates: BTreeMap<
            BlockNumber,
            reth_trie_common::serde_bincode_compat::updates::TrieUpdatesSorted<'a>,
        >,
        #[serde(default)]
        hashed_state: BTreeMap<
            BlockNumber,
            reth_trie_common::serde_bincode_compat::hashed_state::HashedPostStateSorted<'a>,
        >,
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct RecoveredBlockRepr {
        rlp: Bytes,
        senders: Vec<Address>,
    }

    impl<'a, N> From<&'a super::Chain<N>> for Chain<'a, N>
    where
        N: NodePrimitives,
    {
        fn from(value: &'a super::Chain<N>) -> Self {
            let (bundle, receipts, first_block, requests) = value.execution_outcome_parts();
            Self {
                _phantom: PhantomData,
                blocks: value
                    .blocks
                    .iter()
                    .map(|(num, recovered)| {
                        let senders = recovered.senders().to_vec();
                        let rlp = Bytes::from(alloy_rlp::encode(recovered.sealed_block()));
                        (*num, RecoveredBlockRepr { rlp, senders })
                    })
                    .collect(),
                execution_outcome: serde_bincode_compat::ExecutionOutcome::from_parts(
                    bundle,
                    receipts,
                    first_block,
                    requests,
                ),
                trie_updates: value
                    .trie_data
                    .iter()
                    .map(|(k, v)| (*k, v.get().trie_updates.as_ref().into()))
                    .collect(),
                hashed_state: value
                    .trie_data
                    .iter()
                    .map(|(k, v)| (*k, v.get().hashed_state.as_ref().into()))
                    .collect(),
            }
        }
    }

    impl<'a, N> From<Chain<'a, N>> for super::Chain<N>
    where
        N: NodePrimitives,
    {
        fn from(value: Chain<'a, N>) -> Self {
            let hashed_state_map: BTreeMap<_, _> =
                value.hashed_state.into_iter().map(|(k, v)| (k, Arc::new(v.into()))).collect();

            let trie_data: BTreeMap<BlockNumber, LazyTrieData> = value
                .trie_updates
                .into_iter()
                .map(|(k, v)| {
                    let hashed_state = hashed_state_map.get(&k).cloned().unwrap_or_default();
                    (k, LazyTrieData::ready(SortedTrieData::new(hashed_state, Arc::new(v.into()))))
                })
                .collect();

            let blocks = value
                .blocks
                .into_iter()
                .map(|(num, repr)| {
                    let block = N::Block::decode(&mut repr.rlp.as_ref())
                        .expect("invalid RLP for block in serde_bincode_compat");
                    let sealed = SealedBlock::new_unhashed(block);
                    (num, Arc::new(RecoveredBlock::new_sealed(sealed, repr.senders)))
                })
                .collect();

            // BALs are transient cache data recovered from the BAL store, not carried over the
            // wire.
            Self {
                blocks,
                execution_outcome: super::ChainExecutionOutcome::from_outcome(
                    crate::ExecutionOutcome::<N::Receipt>::from(value.execution_outcome),
                ),
                trie_data,
                bals: BTreeMap::new(),
            }
        }
    }

    impl<N> SerializeAs<super::Chain<N>> for Chain<'_, N>
    where
        N: NodePrimitives,
    {
        fn serialize_as<S>(source: &super::Chain<N>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Chain::from(source).serialize(serializer)
        }
    }

    impl<'de, N> DeserializeAs<'de, super::Chain<N>> for Chain<'de, N>
    where
        N: NodePrimitives,
    {
        fn deserialize_as<D>(deserializer: D) -> Result<super::Chain<N>, D::Error>
        where
            D: Deserializer<'de>,
        {
            Chain::deserialize(deserializer).map(Into::into)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::{serde_bincode_compat, Chain};
        use alloc::collections::BTreeMap;
        use arbitrary::Arbitrary;
        use rand::Rng;
        use reth_primitives_traits::RecoveredBlock;
        use serde::{Deserialize, Serialize};
        use serde_with::serde_as;

        #[test]
        fn test_chain_bincode_roundtrip() {
            #[serde_as]
            #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
            struct Data {
                #[serde_as(as = "serde_bincode_compat::Chain")]
                chain: Chain,
            }

            let mut bytes = [0u8; 1024];
            rand::rng().fill(bytes.as_mut_slice());
            let data = Data {
                chain: Chain::new(
                    vec![RecoveredBlock::arbitrary(&mut arbitrary::Unstructured::new(&bytes))
                        .unwrap()],
                    Default::default(),
                    BTreeMap::new(),
                ),
            };

            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            let block = alloc::sync::Arc::clone(data.chain.blocks().values().next().unwrap());
            let mut output =
                crate::BlockExecutionOutput::<reth_ethereum_primitives::Receipt>::default();
            output.receipts.push(Default::default());
            output.requests =
                alloy_eips::eip7685::Requests::new(vec![alloy_primitives::bytes!("0102")]);
            output.state =
                reth_trie_common::bundle_state::BundleState::builder(block.number..=block.number)
                    .state_address(alloy_primitives::Address::repeat_byte(1))
                    .build();
            let output = alloc::sync::Arc::new(output);
            let shared = Data {
                chain: Chain::from_arc_block(
                    block.clone(),
                    output.clone(),
                    reth_trie_common::LazyTrieData::ready(Default::default()),
                ),
            };
            let owned = Data {
                chain: Chain::from_block(
                    block.clone(),
                    crate::ExecutionOutcome::from((output.as_ref().clone(), block.number)),
                    reth_trie_common::LazyTrieData::ready(Default::default()),
                ),
            };
            let encoded_shared = bincode::serialize(&shared).unwrap();
            assert!(!shared.chain.execution_outcome.is_materialized());
            assert!(core::ptr::eq(shared.chain.state(), core::ptr::from_ref(&output.state)));
            assert_eq!(encoded_shared, bincode::serialize(&owned).unwrap());
            assert_eq!(bincode::deserialize::<Data>(&encoded_shared).unwrap(), shared);
            assert!(!shared.chain.execution_outcome.is_materialized());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::TxType;
    use alloy_primitives::{map::HashMap, Address, B256};
    use evm2::evm::AccountInfo;
    use reth_ethereum_primitives::Receipt;
    use reth_trie_common::{bundle_state::BundleState, SortedTrieData};

    #[test]
    fn single_block_equality_borrows_output_and_compares_all_outcome_fields() {
        let mut block: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        block.set_block_number(9);
        let block = Arc::new(block);
        let mut output = BlockExecutionOutput::<Receipt>::default();
        output.receipts.push(Receipt { cumulative_gas_used: 42, ..Default::default() });
        output.requests =
            alloy_eips::eip7685::Requests::new(vec![alloy_primitives::bytes!("0102")]);
        output.state = BundleState::builder(9..=9)
            .state_present_account_info(Address::repeat_byte(1), AccountInfo::default())
            .build();
        let expected = ExecutionOutcome::from((output.clone(), 9));
        let output = Arc::new(output);
        let trie_data = LazyTrieData::ready(SortedTrieData::default());
        let chain: Chain = Chain::from_arc_block(block.clone(), output.clone(), trie_data.clone());
        let separate: Chain = Chain::from_arc_block(
            block.clone(),
            Arc::new(output.as_ref().clone()),
            trie_data.clone(),
        );
        let owned: Chain = Chain::from_block(block.clone(), expected.clone(), trie_data.clone());
        for equal in [chain.clone(), separate, owned] {
            assert_eq!(chain, equal);
            assert_eq!(equal, chain);
            if equal.execution_outcome.is_shared() {
                assert!(!equal.execution_outcome.is_materialized());
            }
        }
        assert!(!chain.execution_outcome.is_materialized());
        assert!(core::ptr::eq(chain.state(), core::ptr::from_ref(&output.state)));
        assert_eq!(chain.block_receipts_iter().next().unwrap().as_ptr(), output.receipts.as_ptr());

        for field in 0..4 {
            let mut different = expected.clone();
            match field {
                0 => different.bundle.state.clear(),
                1 => different.receipts[0].clear(),
                2 => different.first_block += 1,
                3 => different.requests.clear(),
                _ => unreachable!(),
            }
            let other: Chain = Chain::from_block(block.clone(), different, trie_data.clone());
            assert_ne!(chain, other);
            assert_ne!(other, chain);
        }
        assert!(!chain.execution_outcome.is_materialized());
    }

    #[test]
    fn single_block_mutation_and_consumption_move_exclusive_receipts() {
        for warm in [false, true] {
            for shared in [false, true] {
                for mutate in [false, true] {
                    let mut block: RecoveredBlock<reth_ethereum_primitives::Block> =
                        Default::default();
                    block.set_block_number(9);
                    let mut output = BlockExecutionOutput::<Receipt>::default();
                    output.receipts.push(Receipt { cumulative_gas_used: 7, ..Default::default() });
                    let mut chain: Chain = Chain::from_arc_block(
                        Arc::new(block),
                        Arc::new(output),
                        LazyTrieData::ready(SortedTrieData::default()),
                    );
                    let receipts_ptr = if warm {
                        chain.execution_outcome().receipts[0].as_ptr()
                    } else {
                        chain.block_receipts_iter().next().unwrap().as_ptr()
                    };
                    let peer = shared.then(|| chain.clone());
                    if mutate {
                        chain.execution_outcome_mut().receipts[0][0].cumulative_gas_used = 8;
                        let ptr = chain.execution_outcome().receipts[0].as_ptr();
                        chain.execution_outcome_mut().receipts[0][0].cumulative_gas_used = 10;
                        assert_eq!(ptr, chain.execution_outcome().receipts[0].as_ptr());
                    }
                    let (_, outcome, _) = chain.into_inner();
                    assert_eq!(
                        outcome.receipts[0][0].cumulative_gas_used,
                        if mutate { 10 } else { 7 }
                    );
                    assert_eq!(outcome.receipts[0].as_ptr() == receipts_ptr, !shared);
                    if let Some(peer) = peer {
                        assert_eq!(peer.receipts_iter().next().unwrap().cumulative_gas_used, 7);
                        assert_eq!(peer.execution_outcome.is_materialized(), warm);
                    }
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn single_block_serialization_borrows_output_without_ownership_tags() {
        let mut block: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        block.set_block_number(9);
        let block = Arc::new(block);
        let mut output = BlockExecutionOutput::<Receipt>::default();
        output.receipts.push(Receipt { cumulative_gas_used: 42, ..Default::default() });
        output.requests = Requests::new(vec![alloy_primitives::bytes!("0102")]);
        output.state = BundleState::builder(9..=9)
            .state_present_account_info(Address::repeat_byte(1), AccountInfo::default())
            .build();
        let expected = ExecutionOutcome::from((output.clone(), 9));
        let output = Arc::new(output);
        let trie_data = LazyTrieData::ready(SortedTrieData::default());
        let chain: Chain = Chain::from_arc_block(block.clone(), output.clone(), trie_data.clone());
        let owned: Chain = Chain::from_block(block, expected.clone(), trie_data);

        let encoded = bincode::serialize(&chain).unwrap();
        assert_eq!(encoded, bincode::serialize(&owned).unwrap());
        assert_eq!(
            encoded,
            bincode::serialize(&(chain.blocks(), &expected, chain.trie_data())).unwrap(),
        );
        assert!(!chain.execution_outcome.is_materialized());
        assert!(core::ptr::eq(chain.state(), core::ptr::from_ref(&output.state)));
    }

    #[test]
    fn shared_block_reads_borrow_output_and_mutation_is_isolated() {
        let mut block: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        block.set_block_number(7);
        block.set_hash(B256::repeat_byte(7));
        let block = Arc::new(block);
        let mut output = BlockExecutionOutput::<Receipt>::default();
        output.result.receipts.push(Receipt {
            success: true,
            cumulative_gas_used: 21_000,
            ..Default::default()
        });
        let changed_address = Address::repeat_byte(1);
        output.state = BundleState::builder(7..=7)
            .state_present_account_info(
                changed_address,
                AccountInfo { nonce: 3, ..Default::default() },
            )
            .state_address(Address::repeat_byte(2))
            .build();
        let output = Arc::new(output);
        let chain: Chain = Chain::from_arc_block(
            block.clone(),
            output.clone(),
            LazyTrieData::ready(SortedTrieData::default()),
        );
        let mut copy = chain.clone();

        assert!(core::ptr::eq(chain.state(), core::ptr::from_ref(&output.state)));
        assert!(core::ptr::eq(
            chain.receipts_iter().next().unwrap(),
            core::ptr::from_ref(&output.receipts[0])
        ));
        assert!(core::ptr::eq(
            chain.receipts_by_block_hash(block.hash()).unwrap()[0],
            core::ptr::from_ref(&output.receipts[0]),
        ));
        assert!(core::ptr::eq(copy.state(), core::ptr::from_ref(&output.state)));
        assert!(core::ptr::eq(chain.blocks_view().tip(), block.as_ref()));
        assert_eq!(
            chain.changed_accounts().collect::<Vec<_>>(),
            vec![ChangedAccount {
                address: changed_address,
                nonce: 3,
                balance: Default::default(),
            }]
        );
        assert!(
            !chain.execution_outcome.is_materialized(),
            "read APIs must not materialize an outcome"
        );

        copy.execution_outcome_mut().receipts[0].clear();
        copy.execution_outcome_mut().bundle.state.clear();
        assert!(copy.state().state().is_empty());
        assert_eq!(chain.state().state().len(), 2);
        assert_eq!(output.state.state().len(), 2);
        assert_eq!(copy.receipts_iter().count(), 0);
        assert_eq!(chain.receipts_iter().count(), 1);
        assert_eq!(output.receipts.len(), 1);
        assert!(
            !chain.execution_outcome.is_materialized(),
            "mutating a clone must not materialize its source"
        );
        assert_eq!(chain.execution_outcome().first_block, 7);
        assert_eq!(chain.execution_outcome().receipts, vec![output.receipts.clone()]);
        let mut warm_copy = chain.clone();
        warm_copy.execution_outcome_mut().bundle.state.clear();
        assert!(warm_copy.state().state().is_empty());
        assert_eq!(chain.execution_outcome().bundle.state.len(), 2);
        assert_eq!(output.state.state().len(), 2);
    }

    #[test]
    fn shared_block_append_preserves_receipt_order_and_source() {
        let mut first: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        first.set_block_number(7);
        let mut output = BlockExecutionOutput::<Receipt>::default();
        output.result.receipts.push(Receipt { cumulative_gas_used: 1, ..Default::default() });
        let output = Arc::new(output);
        let mut chain: Chain = Chain::from_arc_block(
            Arc::new(first),
            output.clone(),
            LazyTrieData::ready(SortedTrieData::default()),
        );
        let mut next: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        next.set_block_number(8);
        let next_receipt = Receipt { cumulative_gas_used: 2, ..Default::default() };
        chain.append_block(
            Arc::new(next),
            ExecutionOutcome::new(
                Default::default(),
                vec![vec![next_receipt]],
                8,
                vec![Default::default()],
            ),
            LazyTrieData::ready(SortedTrieData::default()),
        );
        assert_eq!(
            chain.receipts_iter().map(|r| r.cumulative_gas_used).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(chain.execution_outcome().first_block, 7);
        assert_eq!(output.receipts.len(), 1);
    }

    #[test]
    fn chain_append() {
        let block: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        let block1_hash = B256::repeat_byte(0x01);
        let block2_hash = B256::repeat_byte(0x02);
        let block3_hash = B256::repeat_byte(0x03);
        let block4_hash = B256::repeat_byte(0x04);

        let mut block1 = block.clone();
        let mut block2 = block.clone();
        let mut block3 = block.clone();
        let mut block4 = block;

        block1.set_hash(block1_hash);
        block2.set_hash(block2_hash);
        block3.set_hash(block3_hash);
        block4.set_hash(block4_hash);

        block3.set_parent_hash(block2_hash);

        let mut chain1: Chain = Chain {
            blocks: BTreeMap::from([(1, Arc::new(block1)), (2, Arc::new(block2))]),
            ..Default::default()
        };

        let chain2 = Chain {
            blocks: BTreeMap::from([(3, Arc::new(block3)), (4, Arc::new(block4))]),
            ..Default::default()
        };

        assert!(chain1.append_chain(chain2.clone()).is_ok());

        // chain1 got changed so this will fail
        assert!(chain1.append_chain(chain2).is_err());
    }

    #[test]
    fn test_number_split() {
        let execution_outcome1: ExecutionOutcome = ExecutionOutcome::new(
            BundleState::new(
                vec![(
                    Address::repeat_byte(2),
                    None,
                    Some(AccountInfo::default()),
                    HashMap::default(),
                )],
                vec![vec![(Address::repeat_byte(2), None, vec![])]],
                vec![],
            ),
            vec![vec![]],
            1,
            vec![],
        );

        let execution_outcome2 = ExecutionOutcome::new(
            BundleState::new(
                vec![(
                    Address::repeat_byte(3),
                    None,
                    Some(AccountInfo::default()),
                    HashMap::default(),
                )],
                vec![vec![(Address::repeat_byte(3), None, vec![])]],
                vec![],
            ),
            vec![vec![]],
            2,
            vec![],
        );

        let mut block1: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        let block1_hash = B256::repeat_byte(15);
        block1.set_block_number(1);
        block1.set_hash(block1_hash);
        block1.push_sender(Address::repeat_byte(4));

        let mut block2: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        let block2_hash = B256::repeat_byte(16);
        block2.set_block_number(2);
        block2.set_hash(block2_hash);
        block2.push_sender(Address::repeat_byte(4));

        let mut block_state_extended = execution_outcome1;
        block_state_extended.extend(execution_outcome2);

        let chain: Chain =
            Chain::new(vec![block1.clone(), block2.clone()], block_state_extended, BTreeMap::new());

        // return tip state
        assert_eq!(
            chain.execution_outcome_at_block(block2.number),
            Some(chain.cloned_execution_outcome())
        );
        // state at unknown block
        assert_eq!(chain.execution_outcome_at_block(100), None);
    }

    #[test]
    fn receipts_by_block_hash() {
        // Create a default RecoveredBlock object
        let block: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();

        // Define block hashes for block1 and block2
        let block1_hash = B256::repeat_byte(0x01);
        let block2_hash = B256::repeat_byte(0x02);

        // Clone the default block into block1 and block2
        let mut block1 = block.clone();
        let mut block2 = block;

        // Set the hashes of block1 and block2
        block1.set_hash(block1_hash);
        block2.set_hash(block2_hash);

        // Create a random receipt object, receipt1
        let receipt1 = Receipt {
            tx_type: TxType::Legacy,
            cumulative_gas_used: 46913,
            logs: vec![],
            success: true,
        };

        // Create another random receipt object, receipt2
        let receipt2 = Receipt {
            tx_type: TxType::Legacy,
            cumulative_gas_used: 1325345,
            logs: vec![],
            success: true,
        };

        // Create a Receipts object with a vector of receipt vectors
        let receipts = vec![vec![receipt1.clone()], vec![receipt2]];

        // Create an ExecutionOutcome object with the created bundle, receipts, an empty requests
        // vector, and first_block set to 10
        let execution_outcome = ExecutionOutcome {
            bundle: Default::default(),
            receipts,
            requests: vec![],
            first_block: 10,
        };

        // Create a Chain object with a BTreeMap of blocks mapped to their block numbers,
        // including block1_hash and block2_hash, and the execution_outcome
        let chain: Chain = Chain {
            blocks: BTreeMap::from([(10, Arc::new(block1)), (11, Arc::new(block2))]),
            execution_outcome: ChainExecutionOutcome::from_outcome(execution_outcome.clone()),
            ..Default::default()
        };

        // Assert that the proper receipt vector is returned for block1_hash
        assert_eq!(chain.receipts_by_block_hash(block1_hash), Some(vec![&receipt1]));

        // Create an ExecutionOutcome object with a single receipt vector containing receipt1
        let execution_outcome1 = ExecutionOutcome {
            bundle: Default::default(),
            receipts: vec![vec![receipt1]],
            requests: vec![],
            first_block: 10,
        };

        // Assert that the execution outcome at the first block contains only the first receipt
        assert_eq!(chain.execution_outcome_at_block(10), Some(execution_outcome1));

        // Assert that the execution outcome at the tip block contains the whole execution outcome
        assert_eq!(chain.execution_outcome_at_block(11), Some(execution_outcome));
    }
}
