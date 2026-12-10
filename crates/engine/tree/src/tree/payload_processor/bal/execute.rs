//! BAL executor.
//!
//! Read `execute_block` as two execution paths over the same parent state.
//!
//! Worker states run transactions speculatively. Each worker gets one fresh cache-filling database
//! from `make_db(true)`, installs the received BAL, sets the transaction BAL index for each
//! streamed transaction, and returns uncommitted results. Execution errors rebuild the State,
//! EVM, and executor while retaining the worker's database.
//!
//! The canonical state owns block effects. It runs the normal pre/post block hooks, commits
//! worker results in transaction order, tracks block gas admission, and builds the BAL that this
//! execution actually produced.
//!
//! Recovery and speculative execution failures are deferred to their transaction slot and
//! adjudicated in block order: block-gas admission at an earlier slot takes precedence, otherwise
//! the first failure decides the block's verdict. Workers trust the received BAL before its hash is
//! validated against the rebuilt BAL. An undeclared access therefore short-circuits execution
//! at that slot, and its error may differ from serial execution against canonical state (which
//! can instead fail nonce, balance, or later block checks). Failed transactions are not replayed.
//!
//! The rebuilt BAL is returned to the outer payload validator for consensus post-execution
//! validation. This module only logs the first divergence between the received BAL and the BAL
//! rebuilt from canonical execution.

use super::{
    ordered_outputs::{ordered_worker_outputs, OrderedWorkerOutputError},
    worker, BalExecutionError,
};
use alloy_eip7928::{
    bal::{Bal, DecodedBal},
    compute_block_access_list_hash, BlockAccessList,
};
use alloy_primitives::Address;
use evm2::evm::Bal as EvmBal;
use reth_concurrency::sync::{
    channel,
    channel::{Receiver, Sender},
    rayon::Scope,
};
use reth_engine_primitives::BlockAccessListDecodeError;
use reth_evm::{
    BlockExecutionOutput, BlockExecutor, BlockExecutorFactory, BlockExecutorFor, ConfigureEvm,
    Database, EvmEnvFor, ExecutableTxFor, ExecutionCtxFor,
};
use reth_primitives_traits::ReceiptTy;
use reth_tasks::Runtime;
use std::sync::Arc;

use crate::tree::payload_processor::receipt_root_task::IndexedReceipt;

/// Executes one block on the BAL path using the runtime's persistent BAL worker pool.
///
/// Returns the execution output, the recovered senders, the BAL rebuilt from this execution, and
/// the received BAL in the evm2 representation the workers consumed.
#[expect(clippy::too_many_arguments, clippy::type_complexity)]
pub fn execute_block<'a, Evm, Tx, Err, DB, MakeDb>(
    runtime: &Runtime,
    evm_config: &'a Evm,
    make_db: &'a MakeDb,
    input_bal: Arc<DecodedBal>,
    evm_env: EvmEnvFor<Evm>,
    ctx: ExecutionCtxFor<'a, Evm>,
    transaction_count: usize,
    txs: Receiver<(usize, Result<Tx, Err>)>,
    receipt_tx: Sender<IndexedReceipt<ReceiptTy<Evm::Primitives>>>,
) -> Result<
    (BlockExecutionOutput<ReceiptTy<Evm::Primitives>>, Vec<Address>, BlockAccessList, Arc<EvmBal>),
    BalExecutionError,
>
where
    Evm: ConfigureEvm + 'static,
    Tx: ExecutableTxFor<Evm> + Send + 'a,
    Err: core::error::Error + Send + Sync + 'static,
    DB: Database + Send + 'a,
    MakeDb: Fn(bool) -> Result<DB, BalExecutionError> + Sync + 'a,
{
    let worker_pool = runtime.bal_streaming_pool();
    let worker_count = worker_pool.current_num_threads().max(1).min(transaction_count);

    worker_pool.in_place_scope(|scope| {
        execute_block_inner(
            scope,
            evm_config,
            make_db,
            input_bal,
            evm_env,
            ctx,
            transaction_count,
            txs,
            receipt_tx,
            worker_count,
        )
    })
}

#[expect(clippy::too_many_arguments, clippy::type_complexity)]
fn execute_block_inner<'scope, Evm, Tx, Err, DB, MakeDb>(
    scope: &Scope<'scope>,
    evm_config: &'scope Evm,
    make_db: &'scope MakeDb,
    input_bal: Arc<DecodedBal>,
    evm_env: EvmEnvFor<Evm>,
    ctx: ExecutionCtxFor<'scope, Evm>,
    transaction_count: usize,
    txs: Receiver<(usize, Result<Tx, Err>)>,
    receipt_tx: Sender<IndexedReceipt<ReceiptTy<Evm::Primitives>>>,
    worker_count: usize,
) -> Result<
    (BlockExecutionOutput<ReceiptTy<Evm::Primitives>>, Vec<Address>, BlockAccessList, Arc<EvmBal>),
    BalExecutionError,
>
where
    Evm: ConfigureEvm + 'scope,
    Tx: ExecutableTxFor<Evm> + Send + 'scope,
    Err: core::error::Error + Send + Sync + 'static,
    DB: Database + Send + 'scope,
    MakeDb: Fn(bool) -> Result<DB, BalExecutionError> + Sync + 'scope,
{
    // Convert the BAL from alloy to a BAL that can be consumed by evm2, that is more amenable
    // for state lookups.
    //
    // This is failable.
    //
    // This is due to bytecodes. A transaction can attempt to deploy illegal bytecodes, e.g. due to
    // EIP-3541 or more specifically due to EIP-7702.
    //
    // During serial execution this check happens before the bytecode is deployed and if the check
    // is triggered then the execution is reverted, and as such no actual code change event takes
    // place. Therefore, if we do observe such a bytecode in a BAL then that means the BAL is
    // invalid as no legal execution should've led to this bytecode deployment.
    let received_bal = Arc::new(
        <BlockExecutorFor<'scope, Evm> as BlockExecutor>::convert_block_access_list(
            input_bal.as_bal().as_vec(),
        )
        .map_err(BlockAccessListDecodeError::new)?,
    );
    let (result_tx, result_rx) = channel::unbounded();
    let (abort_guard, abort_rx) = AbortGuard::new();

    for _ in 0..worker_count {
        worker::spawn_worker(
            scope,
            txs.clone(),
            abort_rx.clone(),
            result_tx.clone(),
            evm_config,
            make_db,
            Arc::clone(&received_bal),
            evm_env.clone(),
            ctx.clone(),
        );
    }
    drop(result_tx);

    let evm = evm_config.evm_with_env(make_db(false)?, evm_env);
    let mut canonical_executor =
        evm_config.block_executor_factory().create_executor(evm, ctx.clone());
    canonical_executor.enable_block_access_list_builder();
    canonical_executor.apply_pre_execution_changes()?;

    let mut senders = Vec::with_capacity(transaction_count);
    let mut last_sent_len = 0;
    for output in ordered_worker_outputs(&result_rx, transaction_count) {
        let output = match output {
            Ok(output) => output,
            Err(OrderedWorkerOutputError::Worker(worker::BalWorkerError::Execution {
                transaction,
                source,
                ..
            })) => {
                // Block-gas admission is adjudicated in transaction order and takes
                // precedence over the failure at this slot.
                canonical_executor.validate_transaction_gas(&transaction)?;

                // The transaction is admitted, so its execution failure is the block's
                // verdict: a BAL miss proves the received BAL diverges from this execution.
                return Err(source.into());
            }
            Err(error) => return Err(error.into()),
        };
        canonical_executor.validate_transaction_gas(&output.transaction)?;
        canonical_executor.commit_transaction(output.result)?;
        senders.push(output.signer);

        let current_len = canonical_executor.receipts().len();
        if current_len > last_sent_len {
            last_sent_len = current_len;
            if let Some(receipt) = canonical_executor.receipts().last() {
                let _ = receipt_tx.send(IndexedReceipt::new(current_len - 1, receipt.clone()));
            }
        }
    }
    drop(abort_guard);

    let (output, built_bal) = canonical_executor.finish_with_block_access_list()?;
    let built_bal = built_bal.expect("BAL builder was enabled for parallel execution");
    log_bal_divergence(&built_bal, input_bal.as_bal());
    Ok((output, senders, built_bal, received_bal))
}

fn log_bal_divergence(built_bal: &BlockAccessList, received_bal: &Bal) {
    if tracing::enabled!(target: "engine::tree::payload_processor::bal", tracing::Level::DEBUG) &&
        built_bal.as_slice() != received_bal.as_slice()
    {
        let rebuilt = compute_block_access_list_hash(built_bal);
        let expected = compute_block_access_list_hash(received_bal.as_slice());
        let div = received_bal.diff(built_bal.as_slice());
        tracing::debug!(
            target: "engine::tree::payload_processor::bal",
            %rebuilt,
            %expected,
            %div,
            "first BAL divergence",
        );
    }
}

/// Closes the abort channel on drop, waking scoped workers before the scope exits.
struct AbortGuard {
    _tx: Sender<()>,
}

impl AbortGuard {
    fn new() -> (Self, Receiver<()>) {
        let (tx, rx) = channel::bounded(0);
        (Self { _tx: tx }, rx)
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use alloy_consensus::{BlockHeader, Header, Transaction as _, TxEip8141, TxLegacy};
    use alloy_eip7928::{
        bal::Bal as AlloyBal, AccountChanges, BlockAccessIndex, BlockAccessList, CodeChange,
    };
    use alloy_eips::{
        eip2935::{HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE},
        eip4788::{BEACON_ROOTS_ADDRESS, BEACON_ROOTS_CODE},
        eip7002::{WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_CODE},
        eip7251::{CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_CODE},
        eip8141::{Frame, FrameLimits, FrameMode, TransactionFees, ATOMIC_BATCH_FLAG},
    };
    use alloy_primitives::{Bytes, Sealable, B256, U256};
    use evm2::{
        ethereum::eip8141::FrameGas,
        evm::{
            CacheDB, EmptyDB, BUILDER_DEPOSIT_REQUEST_ADDRESS, BUILDER_EXIT_REQUEST_ADDRESS,
            BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS, VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS,
        },
    };
    use reth_chainspec::{ChainSpecBuilder, MAINNET};
    use reth_concurrency::sync::atomic::{AtomicUsize, Ordering};
    use reth_engine_primitives::{InsertBlockErrorKind, InsertBlockValidationError};
    use reth_ethereum_primitives::{Block, BlockBody, Receipt, Transaction, TransactionSigned};
    use reth_evm::{
        cached::{AccountInfo, Bytecode},
        BlockExecutionOutput, BlockValidationError,
    };
    use reth_evm_ethereum::EthEvmConfig;
    use reth_primitives_traits::{Block as _, Recovered, SealedBlock};
    use reth_testing_utils::generators::{generate_key, rng, sign_tx_with_key_pair};
    use std::{convert::Infallible, io};

    fn test_evm_config() -> EthEvmConfig {
        EthEvmConfig::new(Arc::new(ChainSpecBuilder::mainnet().amsterdam_activated().build()))
    }

    fn non_amsterdam_evm_config() -> EthEvmConfig {
        EthEvmConfig::new(Arc::new(ChainSpecBuilder::mainnet().osaka_activated().build()))
    }

    /// Wraps a `BlockAccessList` into an `Arc<DecodedBal>` by RLP-encoding the BAL.
    fn to_arc_decoded(bal: BlockAccessList) -> Arc<DecodedBal> {
        let alloy_bal: AlloyBal = bal.into();
        let raw = alloy_rlp::encode(&alloy_bal).into();
        Arc::new(DecodedBal::new(alloy_bal, raw))
    }

    /// Builds an in-memory canonical DB pre-populated with the system contracts that block
    /// execution calls: beacon roots (EIP-4788), historical block hashes (EIP-2935), the
    /// withdrawal (EIP-7002) and consolidation (EIP-7251) request contracts, and no-op builder
    /// request contracts (EIP-8282).
    fn system_contracts_db() -> CacheDB<EmptyDB> {
        let mut db = CacheDB::<EmptyDB>::default();
        db.insert_account_info(
            &BEACON_ROOTS_ADDRESS,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_raw(BEACON_ROOTS_CODE.clone())),
        );
        db.insert_account_info(
            &WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_raw(WITHDRAWAL_REQUEST_PREDEPLOY_CODE.clone())),
        );
        db.insert_account_info(
            &CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_raw(CONSOLIDATION_REQUEST_PREDEPLOY_CODE.clone())),
        );
        for address in [
            BUILDER_DEPOSIT_REQUEST_ADDRESS,
            BUILDER_EXIT_REQUEST_ADDRESS,
            BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS,
            VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS,
        ] {
            db.insert_account_info(
                &address,
                AccountInfo::default()
                    .with_nonce(1)
                    .with_code(Bytecode::new_legacy(Bytes::from_static(&[0x00]))),
            );
        }
        db.insert_account_info(
            &HISTORY_STORAGE_ADDRESS,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_raw(HISTORY_STORAGE_CODE.clone())),
        );
        db
    }

    /// Builds a minimal sealed block (empty body, Amsterdam-ready header) for tests.
    fn empty_amsterdam_block(header_bal_hash: B256) -> SealedBlock<Block> {
        empty_amsterdam_block_with_gas_limit(header_bal_hash, 30_000_000)
    }

    fn empty_amsterdam_block_with_gas_limit(
        header_bal_hash: B256,
        gas_limit: u64,
    ) -> SealedBlock<Block> {
        let header = Header {
            timestamp: 1,
            number: 1,
            gas_limit,
            parent_beacon_block_root: Some(B256::ZERO),
            withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
            requests_hash: Some(alloy_eips::eip7685::EMPTY_REQUESTS_HASH),
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            block_access_list_hash: Some(header_bal_hash),
            slot_number: Some(0),
            ..Header::default()
        };
        Block {
            header,
            body: BlockBody {
                transactions: vec![],
                ommers: vec![],
                withdrawals: Some(vec![].into()),
            },
        }
        .seal_slow()
    }

    fn db_factory(
        db: CacheDB<EmptyDB>,
    ) -> impl Fn(bool) -> Result<CacheDB<EmptyDB>, BalExecutionError> + Sync {
        move |_| Ok(db.clone())
    }

    fn tx_stream<Tx>(txs: Vec<Tx>) -> Receiver<(usize, Result<Tx, Infallible>)> {
        let (tx, rx) = channel::unbounded();
        for (index, transaction) in txs.into_iter().enumerate() {
            tx.send((index, Ok(transaction))).unwrap();
        }
        rx
    }

    fn run_execute_block<Tx, DB, MakeDb>(
        runtime: &Runtime,
        evm_config: EthEvmConfig,
        make_db: MakeDb,
        input_bal: Arc<DecodedBal>,
        block: &SealedBlock<Block>,
        txs: Vec<Tx>,
    ) -> Result<BlockExecutionOutput<Receipt>, BalExecutionError>
    where
        Tx: ExecutableTxFor<EthEvmConfig> + Send,
        DB: Database + Send,
        MakeDb: Fn(bool) -> Result<DB, BalExecutionError> + Sync,
    {
        run_execute_block_full(runtime, evm_config, make_db, input_bal, block, txs)
            .map(|(output, _)| output)
    }

    fn run_execute_block_full<Tx, DB, MakeDb>(
        runtime: &Runtime,
        evm_config: EthEvmConfig,
        make_db: MakeDb,
        input_bal: Arc<DecodedBal>,
        block: &SealedBlock<Block>,
        txs: Vec<Tx>,
    ) -> Result<(BlockExecutionOutput<Receipt>, BlockAccessList), BalExecutionError>
    where
        Tx: ExecutableTxFor<EthEvmConfig> + Send,
        DB: Database + Send,
        MakeDb: Fn(bool) -> Result<DB, BalExecutionError> + Sync,
    {
        let transaction_count = txs.len();
        let (receipt_tx, _receipt_rx) = channel::unbounded();
        let evm_env = evm_config.evm_env(block.header()).unwrap();
        let execution_ctx = evm_config.context_for_block(block).unwrap();
        execute_block(
            runtime,
            &evm_config,
            &make_db,
            input_bal,
            evm_env,
            execution_ctx,
            transaction_count,
            tx_stream(txs),
            receipt_tx,
        )
        .map(|(output, _, built_bal, _)| (output, built_bal))
    }

    /// Inserts `AccountInfo { nonce: 0, balance }` for `addr` into the canonical DB.
    fn insert_funded(db: &mut CacheDB<EmptyDB>, address: Address, balance: U256) {
        db.insert_account_info(&address, AccountInfo::default().with_balance(balance));
    }

    /// Runs the block through the serial executor and captures its full output together with the
    /// composed BAL it built, which is the input of the BAL path.
    fn run_serial_path(
        evm_config: &EthEvmConfig,
        canonical_db: CacheDB<EmptyDB>,
        block: &SealedBlock<Block>,
        txs: &[Recovered<TransactionSigned>],
    ) -> (BlockExecutionOutput<Receipt>, BlockAccessList) {
        let mut executor =
            evm_config.executor_for_block(canonical_db, block).expect("build serial executor");
        executor.enable_block_access_list_builder();
        executor.apply_pre_execution_changes().expect("serial pre-exec");
        for (index, tx) in txs.iter().cloned().enumerate() {
            executor
                .execute_transaction(tx)
                .unwrap_or_else(|err| panic!("serial tx {index} failed: {err:?}"));
        }
        let (output, bal) = executor.finish_with_block_access_list().expect("serial post-exec");
        (output, bal.expect("BAL builder was enabled"))
    }

    /// Runs only the canonical phases (pre-exec → post-exec, no txs) against a fresh
    /// `system_contracts_db()` to compute the composed BAL a block produces. Used to build
    /// the "reference" received BAL for the happy-path test below.
    ///
    /// This intentionally mirrors what `execute_block` does internally,
    /// but without any hash check — the output is the BAL itself, not a pass/fail signal.
    fn reference_bal_for_empty_block(evm_config: &EthEvmConfig) -> BlockAccessList {
        run_serial_path(evm_config, system_contracts_db(), &empty_amsterdam_block(B256::ZERO), &[])
            .1
    }

    /// Runs the canonical path on a block with real txs (no hash check) and returns the
    /// composed BAL. Used to build the reference BAL for happy-path multi-tx tests.
    fn reference_bal_for_block(
        evm_config: &EthEvmConfig,
        db: CacheDB<EmptyDB>,
        block: &SealedBlock<Block>,
        txs: &[Recovered<TransactionSigned>],
    ) -> BlockAccessList {
        run_serial_path(evm_config, db, block, txs).1
    }

    fn transfer(to: Address, value: u64, nonce: u64, gas_limit: u64) -> Transaction {
        Transaction::Legacy(TxLegacy {
            chain_id: Some(MAINNET.chain.id()),
            nonce,
            gas_price: 1,
            gas_limit,
            to: alloy_primitives::TxKind::Call(to),
            value: U256::from(value),
            input: Default::default(),
        })
    }

    macro_rules! signed_transfer {
        ($key:expr, $signer:expr, $to:expr, $value:expr, $nonce:expr, $gas_limit:expr) => {
            Recovered::new_unchecked(
                sign_tx_with_key_pair($key, transfer($to, $value, $nonce, $gas_limit)),
                $signer,
            )
        };
    }

    // ============================================================================
    // Shadow-mode harness — runs a block through the serial block executor
    // and the BAL path, asserts byte-equal outputs.
    // ============================================================================

    /// Shadow harness. Runs the block through both paths; asserts byte-equal outputs.
    fn assert_shadow_equal(
        evm_config: EthEvmConfig,
        canonical_db_template: CacheDB<EmptyDB>,
        block_header_only: SealedBlock<Block>,
        txs: Vec<Recovered<TransactionSigned>>,
    ) {
        // Serial run: also produces the reference BAL we'll feed to the BAL path.
        let (mut serial, reference_bal) =
            run_serial_path(&evm_config, canonical_db_template.clone(), &block_header_only, &txs);
        // BAL path: stamp the hash of the reference BAL onto the header.
        let block = empty_amsterdam_block_with_gas_limit(
            compute_block_access_list_hash(&reference_bal),
            block_header_only.header().gas_limit(),
        );
        let (mut bal_out, built_bal) = run_execute_block_full(
            &Runtime::test(),
            evm_config,
            db_factory(canonical_db_template),
            to_arc_decoded(reference_bal.clone()),
            &block,
            txs,
        )
        .unwrap_or_else(|e| panic!("BAL path failed: {e:?}"));

        // Byte-equal assertions. Any divergence surfaces the specific field that broke.
        assert_eq!(reference_bal, built_bal, "rebuilt BAL diverged");
        assert_eq!(serial.receipts, bal_out.receipts, "receipts diverged");
        assert_eq!(serial.gas_used, bal_out.gas_used, "gas used diverged");
        assert_eq!(serial.requests, bal_out.requests, "requests diverged");
        serial.state.reverts.sort();
        bal_out.state.reverts.sort();
        assert_eq!(serial.state, bal_out.state, "execution state diverged");
    }

    #[test]
    fn invalid_bal_bytecode_is_validation_error() {
        let bal = vec![AccountChanges {
            address: Address::ZERO,
            code_changes: vec![CodeChange::new(
                BlockAccessIndex::new(1),
                vec![0xef, 0x01, 0xde].into(),
            )],
            ..Default::default()
        }];
        let error =
            <BlockExecutorFor<'_, EthEvmConfig> as BlockExecutor>::convert_block_access_list(&bal)
                .unwrap_err();
        let error = BalExecutionError::from(BlockAccessListDecodeError::new(error));
        let error = InsertBlockErrorKind::from(error);
        assert!(matches!(
            error.ensure_validation_error(),
            Ok(InsertBlockValidationError::BlockAccessListDecode(_))
        ));
    }

    #[reth_concurrency::test]
    fn empty_block_happy_path_round_trip() {
        // Two-pass end-to-end:
        //   1. Build the canonical BAL an empty Amsterdam block produces (via
        //      `reference_bal_for_empty_block`).
        //   2. Hash it, stamp the header, and run `execute_block` with that BAL. Every check must
        //      pass.
        let evm_config = test_evm_config();
        let input_bal = reference_bal_for_empty_block(&evm_config);
        // Sanity: reference BAL is non-empty (system calls populated it).
        assert!(!input_bal.is_empty(), "system calls should populate the BAL");
        let block = empty_amsterdam_block(compute_block_access_list_hash(&input_bal));

        let output = run_execute_block(
            &Runtime::test(),
            evm_config,
            db_factory(system_contracts_db()),
            to_arc_decoded(input_bal),
            &block,
            Vec::<Recovered<TransactionSigned>>::new(),
        )
        .expect("empty BAL block should execute");
        assert!(output.receipts.is_empty());
    }

    #[reth_concurrency::test]
    fn multi_tx_happy_path_round_trip() {
        // End-to-end with two value transfers from distinct senders to the same recipient.
        //
        // 1. Fund alice and bob in a fresh canonical DB.
        // 2. Sign tx1 (alice → carol, 100 wei) and tx2 (bob → carol, 200 wei).
        // 3. Build the reference BAL by running the block through a canonical executor with the BAL
        //    builder enabled.
        // 4. Feed that BAL into `execute_block` and assert 2 receipts + no rejections.
        let evm_config = test_evm_config();
        let carol = Address::repeat_byte(0xca);
        let sender_balance = U256::from(alloy_consensus::constants::ETH_TO_WEI);

        // Generate keypairs + derive sender addresses.
        let alice_kp = generate_key(&mut rng());
        let alice =
            Address::from_raw_public_key(&alice_kp.public_key().serialize_uncompressed()[1..]);
        let bob_kp = generate_key(&mut rng());
        let bob = Address::from_raw_public_key(&bob_kp.public_key().serialize_uncompressed()[1..]);

        // Sign txs.
        let txs = vec![
            signed_transfer!(alice_kp, alice, carol, 100, 0, 21_000),
            signed_transfer!(bob_kp, bob, carol, 200, 0, 21_000),
        ];

        // Pre-block DB: system contracts + funded senders.
        let mut db = system_contracts_db();
        insert_funded(&mut db, alice, sender_balance);
        insert_funded(&mut db, bob, sender_balance);

        // Reference BAL: run the block through a separate canonical executor.
        let reference_bal = reference_bal_for_block(
            &evm_config,
            db.clone(),
            &empty_amsterdam_block(B256::ZERO),
            &txs,
        );
        let block = empty_amsterdam_block(compute_block_access_list_hash(&reference_bal));

        let output = run_execute_block(
            &Runtime::test(),
            evm_config,
            db_factory(db),
            to_arc_decoded(reference_bal),
            &block,
            txs,
        )
        .expect("multi-transaction BAL block should execute");
        assert_eq!(output.receipts.len(), 2);
        assert!(output.gas_used >= 42_000);
    }

    #[reth_concurrency::test]
    fn shadow_empty_block() {
        // System calls only — no txs. Both paths should produce identical system-call
        // side effects in their execution state (beacon roots storage, history storage, etc.).
        assert_shadow_equal(
            test_evm_config(),
            system_contracts_db(),
            empty_amsterdam_block(B256::ZERO),
            Vec::new(),
        );
    }

    #[reth_concurrency::test]
    fn shadow_multi_value_transfer() {
        // Two senders → same recipient. Byte-equal across paths means: worker-produced
        // diffs commit identically to a directly-executed serial path.
        let evm_config = test_evm_config();
        let carol = Address::repeat_byte(0xca);
        let sender_balance = U256::from(alloy_consensus::constants::ETH_TO_WEI);
        let alice_kp = generate_key(&mut rng());
        let alice =
            Address::from_raw_public_key(&alice_kp.public_key().serialize_uncompressed()[1..]);
        let bob_kp = generate_key(&mut rng());
        let bob = Address::from_raw_public_key(&bob_kp.public_key().serialize_uncompressed()[1..]);
        let mut db = system_contracts_db();
        insert_funded(&mut db, alice, sender_balance);
        insert_funded(&mut db, bob, sender_balance);
        let txs = vec![
            signed_transfer!(alice_kp, alice, carol, 100, 0, 21_000),
            signed_transfer!(bob_kp, bob, carol, 200, 0, 21_000),
        ];
        assert_shadow_equal(evm_config, db, empty_amsterdam_block(B256::ZERO), txs);
    }

    #[reth_concurrency::test]
    fn rejects_tx_gas_limit_that_exceeds_remaining_block_gas() {
        // Each worker sees an empty block, so both transactions fit individually. The ordered
        // commit loop must still reject tx2 because tx1's committed gas leaves too little
        // block gas for tx2's gas limit.
        let evm_config = test_evm_config();
        let carol = Address::repeat_byte(0xca);
        let sender_balance = U256::from(alloy_consensus::constants::ETH_TO_WEI);
        let alice_kp = generate_key(&mut rng());
        let alice =
            Address::from_raw_public_key(&alice_kp.public_key().serialize_uncompressed()[1..]);
        let bob_kp = generate_key(&mut rng());
        let bob = Address::from_raw_public_key(&bob_kp.public_key().serialize_uncompressed()[1..]);
        let txs = vec![
            signed_transfer!(alice_kp, alice, carol, 100, 0, 990_000),
            signed_transfer!(bob_kp, bob, carol, 200, 0, 990_000),
        ];
        let mut pre_block_db = system_contracts_db();
        insert_funded(&mut pre_block_db, alice, sender_balance);
        insert_funded(&mut pre_block_db, bob, sender_balance);
        // Build the reference BAL under a generous gas limit so both workers can execute.
        // Replaying the same BAL under the low block gas limit below should reject in the
        // ordered commit loop before tx2 is committed.
        let reference_bal = reference_bal_for_block(
            &evm_config,
            pre_block_db.clone(),
            &empty_amsterdam_block(B256::ZERO),
            &txs,
        );
        let block = empty_amsterdam_block_with_gas_limit(
            compute_block_access_list_hash(&reference_bal),
            1_000_000,
        );

        let result = run_execute_block(
            &Runtime::test(),
            evm_config,
            db_factory(pre_block_db),
            to_arc_decoded(reference_bal),
            &block,
            txs,
        );
        match result {
            Err(BalExecutionError::Execution(err)) => assert!(matches!(
                err.as_validation(),
                Some(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas { .. })
            )),
            other => panic!("expected block gas validation error, got {other:?}"),
        }
    }

    #[reth_concurrency::test]
    fn shadow_tx_with_revert() {
        // A tx that reverts in a deployed contract. Both paths must produce identical receipts
        // (success = false, gas charged, state rolled back except for gas payment + nonce bump).
        //
        // Deploys `0x60006000fd` (PUSH1 0 PUSH1 0 REVERT) at `contract`. Sender calls it; the call
        // reverts; fees + nonce still apply.
        let evm_config = test_evm_config();
        let contract = Address::repeat_byte(0xde);
        let key = generate_key(&mut rng());
        let signer = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
        let mut db = system_contracts_db();
        insert_funded(&mut db, signer, U256::from(alloy_consensus::constants::ETH_TO_WEI));
        db.insert_account_info(
            &contract,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xfd]))),
        );
        let tx = signed_transfer!(key, signer, contract, 0, 0, 50_000);
        assert_shadow_equal(evm_config, db, empty_amsterdam_block(B256::ZERO), vec![tx]);
    }

    #[reth_concurrency::test]
    fn shadow_tx_with_sstore() {
        // Tx calls a deployed contract that does `SSTORE(0, 0x42)`. The storage write must
        // commit identically across serial and BAL paths even though the canonical state applies
        // a diff produced by a worker EVM.
        //
        // Bytecode: PUSH1 0x42, PUSH1 0x00, SSTORE, STOP → `0x60 0x42 0x60 0x00 0x55 0x00`.
        let evm_config = test_evm_config();
        let contract = Address::repeat_byte(0x55);
        let key = generate_key(&mut rng());
        let signer = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
        let mut db = system_contracts_db();
        insert_funded(&mut db, signer, U256::from(alloy_consensus::constants::ETH_TO_WEI));
        db.insert_account_info(
            &contract,
            AccountInfo::default().with_nonce(1).with_code(Bytecode::new_raw(Bytes::from_static(
                &[0x60, 0x42, 0x60, 0x00, 0x55, 0x00],
            ))),
        );
        let tx = signed_transfer!(key, signer, contract, 0, 0, 100_000);
        assert_shadow_equal(evm_config, db, empty_amsterdam_block(B256::ZERO), vec![tx]);
    }

    #[reth_concurrency::test]
    fn returns_built_bal_for_final_hash_mismatch() {
        // Build the BAL an empty block actually produces, then append a phantom address
        // that execution never touches. The rebuilt BAL omits it, and the outer consensus
        // validator is responsible for comparing that rebuilt hash to the header commitment.

        let evm_config = test_evm_config();

        // Real BAL the block would produce.
        let real_bal = reference_bal_for_empty_block(&evm_config);

        // Tamper: append a phantom address not accessed during execution.
        let mut tampered_entries: Vec<AccountChanges> = real_bal;
        tampered_entries.push(AccountChanges::new(Address::repeat_byte(0xff)));
        let tampered_bal = AlloyBal::new(tampered_entries);

        // Stamp the tampered BAL's hash on the block header.
        let tampered_access_list: BlockAccessList = tampered_bal.clone().into();
        let tampered_hash = compute_block_access_list_hash(&tampered_access_list);
        let block = empty_amsterdam_block(tampered_hash);
        let received = Arc::new(DecodedBal::new(
            tampered_bal.clone(),
            alloy_rlp::encode(&tampered_bal).into(),
        ));

        let (_, built_bal) = run_execute_block_full(
            &Runtime::test(),
            evm_config,
            db_factory(system_contracts_db()),
            received,
            &block,
            Vec::<Recovered<TransactionSigned>>::new(),
        )
        .expect("BAL execution should return the rebuilt list");
        assert_ne!(compute_block_access_list_hash(&built_bal), tampered_hash);
    }

    #[reth_concurrency::test]
    fn canonical_make_db_failure() {
        // A make_db that always fails must surface as Provider.
        let block = empty_amsterdam_block(B256::ZERO);
        let failing_make_db = |_: bool| -> Result<CacheDB<EmptyDB>, BalExecutionError> {
            Err(reth_provider::ProviderError::BestBlockNotFound.into())
        };
        let result = run_execute_block(
            &Runtime::test(),
            test_evm_config(),
            failing_make_db,
            to_arc_decoded(BlockAccessList::default()),
            &block,
            Vec::<Recovered<TransactionSigned>>::new(),
        );
        assert!(matches!(result, Err(BalExecutionError::Provider(_))));
    }

    #[reth_concurrency::test]
    fn worker_tx_recovery_error_becomes_validation_error() {
        // A tx recovery failure fed into the worker channel must surface as
        // a block validation error. Uses execute_block directly since tx_stream hardcodes
        // Infallible and cannot inject errors.
        let evm_config = test_evm_config();
        let block = empty_amsterdam_block(B256::ZERO);
        let (tx_tx, tx_rx) =
            channel::unbounded::<(usize, Result<Recovered<TransactionSigned>, io::Error>)>();
        tx_tx.send((0, Err(io::Error::other("sig fail")))).unwrap();
        drop(tx_tx);
        let (receipt_tx, _receipt_rx) = channel::unbounded();
        let evm_env = evm_config.evm_env(block.header()).unwrap();
        let execution_ctx = evm_config.context_for_block(&block).unwrap();

        let result = execute_block(
            &Runtime::test(),
            &evm_config,
            &db_factory(system_contracts_db()),
            to_arc_decoded(BlockAccessList::default()),
            evm_env,
            execution_ctx,
            1, // transaction_count = 1 → exactly one worker spawned
            tx_rx,
            receipt_tx,
        );
        assert!(matches!(
            result,
            Err(BalExecutionError::Execution(reth_evm::BlockExecutionError::Validation(_)))
        ));
    }

    #[reth_concurrency::test]
    fn gas_tracker_non_amsterdam_uses_cumulative_gas() {
        // tx2's gas limit fits the block gas limit on its own but not the gas left after tx1, so
        // non-Amsterdam admission, which budgets by cumulative gas, must reject it.
        let evm_config = non_amsterdam_evm_config();
        let recipient = Address::repeat_byte(0xca);
        let balance = U256::from(alloy_consensus::constants::ETH_TO_WEI);
        let alice_key = generate_key(&mut rng());
        let alice =
            Address::from_raw_public_key(&alice_key.public_key().serialize_uncompressed()[1..]);
        let bob_key = generate_key(&mut rng());
        let bob = Address::from_raw_public_key(&bob_key.public_key().serialize_uncompressed()[1..]);
        let txs = vec![
            signed_transfer!(alice_key, alice, recipient, 1, 0, 21_000),
            signed_transfer!(bob_key, bob, recipient, 1, 0, 980_000),
        ];
        let mut db = system_contracts_db();
        insert_funded(&mut db, alice, balance);
        insert_funded(&mut db, bob, balance);
        let reference_bal = reference_bal_for_block(
            &evm_config,
            db.clone(),
            &empty_amsterdam_block(B256::ZERO),
            &txs,
        );
        let block = empty_amsterdam_block_with_gas_limit(
            compute_block_access_list_hash(&reference_bal),
            1_000_000,
        );

        let result = run_execute_block(
            &Runtime::test(),
            evm_config,
            db_factory(db),
            to_arc_decoded(reference_bal),
            &block,
            txs,
        );
        assert!(matches!(result, Err(BalExecutionError::Execution(_))));
    }

    #[reth_concurrency::test]
    fn gas_tracker_caps_oversized_tx_gas_limit_at_tx_gas_limit_cap() {
        // A tx with gas_limit above the tx gas limit cap (EIP-7825) is admitted when the
        // capped value fits in the remaining block gas.
        const TX_GAS_LIMIT_CAP: u64 = 1 << 24;

        let evm_config = test_evm_config();
        let loop_contract = Address::repeat_byte(0x44);
        let recipient = Address::repeat_byte(0xca);
        let key = generate_key(&mut rng());
        let signer = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
        let mut db = system_contracts_db();
        insert_funded(&mut db, signer, U256::from(alloy_consensus::constants::ETH_TO_WEI));
        db.insert_account_info(
            &loop_contract,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_raw(Bytes::from_static(&[0x5b, 0x60, 0x00, 0x56]))),
        );
        let txs = vec![
            signed_transfer!(key, signer, loop_contract, 0, 0, 13_100_000),
            signed_transfer!(key, signer, recipient, 1, 1, TX_GAS_LIMIT_CAP + 1_000_000),
        ];
        let reference_block = empty_amsterdam_block(B256::ZERO);
        let reference_bal =
            reference_bal_for_block(&evm_config, db.clone(), &reference_block, &txs);
        let block = empty_amsterdam_block(compute_block_access_list_hash(&reference_bal));

        let output = run_execute_block(
            &Runtime::test(),
            evm_config,
            db_factory(db),
            to_arc_decoded(reference_bal),
            &block,
            txs,
        )
        .expect("the capped regular gas limit should fit the remaining block gas");
        assert_eq!(output.receipts.len(), 2);
    }

    /// Two funded senders each transferring to the same recipient, which is funded only if
    /// `fund_recipient` is set.
    fn two_transfers(
        tx1_gas_limit: u64,
        tx2_gas_limit: u64,
        fund_recipient: bool,
    ) -> (CacheDB<EmptyDB>, Recovered<TransactionSigned>, Recovered<TransactionSigned>) {
        let recipient = Address::repeat_byte(0xca);
        let balance = U256::from(alloy_consensus::constants::ETH_TO_WEI);

        let alice_kp = generate_key(&mut rng());
        let alice =
            Address::from_raw_public_key(&alice_kp.public_key().serialize_uncompressed()[1..]);
        let bob_kp = generate_key(&mut rng());
        let bob = Address::from_raw_public_key(&bob_kp.public_key().serialize_uncompressed()[1..]);

        let mut pre_block_db = system_contracts_db();
        insert_funded(&mut pre_block_db, alice, balance);
        insert_funded(&mut pre_block_db, bob, balance);
        if fund_recipient {
            insert_funded(&mut pre_block_db, recipient, balance);
        }

        let chain_id = MAINNET.chain.id();
        let make_tx = |kp, gas_limit, value| {
            sign_tx_with_key_pair(
                kp,
                Transaction::Legacy(TxLegacy {
                    chain_id: Some(chain_id),
                    nonce: 0,
                    gas_price: 1,
                    gas_limit,
                    to: alloy_primitives::TxKind::Call(recipient),
                    value: U256::from(value),
                    input: Default::default(),
                }),
            )
        };
        let tx1 = Recovered::new_unchecked(make_tx(alice_kp, tx1_gas_limit, 100u64), alice);
        let tx2 = Recovered::new_unchecked(make_tx(bob_kp, tx2_gas_limit, 200u64), bob);
        (pre_block_db, tx1, tx2)
    }

    /// [`two_transfers`] to a fresh recipient, plus the reference BAL of a block containing only
    /// the covered subset of those transfers.
    fn two_transfers_with_reference_bal(
        evm_config: &EthEvmConfig,
        tx_gas_limit: u64,
        bal_covers_first: bool,
    ) -> (
        CacheDB<EmptyDB>,
        BlockAccessList,
        Recovered<reth_ethereum_primitives::TransactionSigned>,
        Recovered<reth_ethereum_primitives::TransactionSigned>,
    ) {
        let (pre_block_db, tx1, tx2) = two_transfers(tx_gas_limit, tx_gas_limit, false);
        let reference_block = empty_amsterdam_block(B256::ZERO);
        let covered = if bal_covers_first { vec![tx1.clone()] } else { vec![] };
        let reference_bal =
            reference_bal_for_block(evm_config, pre_block_db.clone(), &reference_block, &covered);
        (pre_block_db, reference_bal, tx1, tx2)
    }

    #[reth_concurrency::test]
    fn default_tx_gas_limit_cap_matches_serial_execution() {
        let evm_config = test_evm_config();
        let block_gas_limit = 20_000_000;
        // The uncapped second limit exceeds the remaining regular budget. EIP-7825's
        // default cap makes its regular part fit; the funded recipient consumes no state gas.
        let (db, tx1, tx2) = two_transfers(100_000, 19_990_000, true);
        let txs = vec![tx1, tx2];
        let (serial, bal) = run_serial_path(
            &evm_config,
            db.clone(),
            &empty_amsterdam_block_with_gas_limit(B256::ZERO, block_gas_limit),
            &txs,
        );
        let block = empty_amsterdam_block_with_gas_limit(
            compute_block_access_list_hash(&bal),
            block_gas_limit,
        );
        let parallel = run_execute_block(
            &Runtime::test(),
            evm_config,
            db_factory(db),
            to_arc_decoded(bal),
            &block,
            txs,
        )
        .expect("the default regular cap must match serial execution");
        assert_eq!(parallel.receipts, serial.receipts);
    }

    #[reth_concurrency::test]
    fn propagates_bal_miss_of_admitted_transaction_as_block_verdict() {
        // The BAL covers neither transaction: the first slot's speculative failure is
        // adjudicated in block order and becomes the block's verdict.
        let (pre_block_db, reference_bal, tx1, tx2) =
            two_transfers_with_reference_bal(&test_evm_config(), 100_000, false);
        let bal_hash = alloy_eip7928::compute_block_access_list_hash(&reference_bal);
        let block = empty_amsterdam_block(bal_hash);

        let result = run_execute_block(
            &Runtime::test(),
            test_evm_config(),
            db_factory(pre_block_db),
            to_arc_decoded(reference_bal),
            &block,
            vec![tx1, tx2],
        );

        match result {
            Err(BalExecutionError::Execution(err)) => {
                let Some(BlockValidationError::EVM { error, .. }) = err.as_validation() else {
                    panic!("expected EVM validation error, got {err:?}");
                };
                let Some(evm2::registry::HandlerError::Database(database_error)) =
                    error.downcast_ref::<evm2::registry::HandlerError>()
                else {
                    panic!("expected owned database error, got {error:?}");
                };
                assert!(!database_error.is_fatal());
                assert!(database_error.downcast_ref::<evm2::evm::bal::BalError>().is_some());
            }
            Err(err) => panic!("expected BAL execution error, got {err:?}"),
            Ok(_) => panic!("expected BAL execution error, got Ok"),
        }
    }

    #[reth_concurrency::test]
    fn admission_rejects_before_speculative_worker_failure_surfaces() {
        // tx2 exceeds the remaining block gas AND misses the BAL; block-gas admission is
        // adjudicated first, so the verdict is the gas error, not tx2's BAL failure.
        let (pre_block_db, reference_bal, tx1, tx2) =
            two_transfers_with_reference_bal(&test_evm_config(), 990_000, true);
        let bal_hash = alloy_eip7928::compute_block_access_list_hash(&reference_bal);
        let low_gas_block = empty_amsterdam_block_with_gas_limit(bal_hash, 1_000_000);

        let result = run_execute_block(
            &Runtime::test(),
            test_evm_config(),
            db_factory(pre_block_db),
            to_arc_decoded(reference_bal),
            &low_gas_block,
            vec![tx1, tx2],
        );

        match result {
            Err(BalExecutionError::Execution(err)) => assert!(
                matches!(
                    err.as_validation(),
                    Some(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas { .. })
                ),
                "expected block gas validation error, got {err:?}"
            ),
            Err(err) => panic!("expected block gas validation error, got {err:?}"),
            Ok(_) => panic!("expected block gas validation error, got Ok"),
        }
    }

    #[reth_concurrency::test]
    fn worker_reuses_provider_after_failure_and_finishes_earlier_transactions() {
        let evm_config =
            EthEvmConfig::new(Arc::new(ChainSpecBuilder::mainnet().bogota_activated().build()));
        let (pre_block_db, reference_bal, tx1, tx2) =
            two_transfers_with_reference_bal(&evm_config, 100_000, true);
        let block = empty_amsterdam_block(B256::ZERO);
        let received_bal = Arc::new(
            <BlockExecutorFor<'_, EthEvmConfig> as BlockExecutor>::convert_block_access_list(
                &reference_bal,
            )
            .unwrap(),
        );
        let setups = AtomicUsize::new(0);
        let make_db = |_: bool| {
            // Reopening the provider after a speculative error must not introduce an
            // unindexed setup failure that overtakes the remaining transaction slots.
            if setups.fetch_add(1, Ordering::Relaxed) != 0 {
                return Err(BalExecutionError::Provider(
                    reth_errors::ProviderError::HeaderNotFound(B256::ZERO.into()),
                ));
            }
            Ok(pre_block_db.clone())
        };
        let (tx_tx, tx_rx) = channel::unbounded();
        // Recovery can finish out of order. A single worker must continue after both kinds
        // of error to execute slot 0, without reusing the failed slot 1 executor.
        tx_tx.send((2, Err(io::Error::other("sig fail")))).unwrap();
        tx_tx.send((1, Ok(tx2))).unwrap();
        let overflow = TxEip8141 {
            chain_id: 1,
            frames: vec![Frame {
                limits: FrameLimits { execution: u64::MAX, state: 0 },
                ..Default::default()
            }],
            ..Default::default()
        };
        let overflow = Recovered::new_unchecked(
            TransactionSigned::Eip8141(overflow.seal_slow()),
            Address::ZERO,
        );
        tx_tx.send((3, Ok(overflow.clone()))).unwrap();
        tx_tx.send((0, Ok(tx1.clone()))).unwrap();
        drop(tx_tx);
        let (_abort_guard, abort_rx) = AbortGuard::new();
        let (result_tx, result_rx) = channel::unbounded();
        let runtime = Runtime::test();
        runtime.bal_streaming_pool().in_place_scope(|scope| {
            worker::spawn_worker(
                scope,
                tx_rx,
                abort_rx,
                result_tx,
                &evm_config,
                &make_db,
                received_bal,
                evm_config.evm_env(block.header()).unwrap(),
                evm_config.context_for_block(&block).unwrap(),
            );
        });
        let mut outputs = ordered_worker_outputs(&result_rx, 4);
        let output = outputs.next().unwrap().unwrap();
        assert_eq!(output.index, 0);
        assert_eq!(output.signer, tx1.signer());
        let mut serial = evm_config.executor_for_block(pre_block_db, &block).unwrap();
        serial.apply_pre_execution_changes().unwrap();
        let expected = serial.execute_transaction_without_commit(tx1).unwrap();
        assert_eq!(output.result.result(), expected.result());
        assert!(matches!(
            outputs.next().unwrap(),
            Err(OrderedWorkerOutputError::Worker(worker::BalWorkerError::Execution {
                tx_index: 1,
                ..
            }))
        ));
        let error = outputs.next().unwrap().err().unwrap();
        assert!(matches!(
            error,
            OrderedWorkerOutputError::Worker(worker::BalWorkerError::Transaction {
                tx_index: 2,
                ..
            })
        ));
        assert!(matches!(
            BalExecutionError::from(error),
            BalExecutionError::Execution(reth_evm::BlockExecutionError::Validation(_))
        ));
        let error = outputs.next().unwrap().err().unwrap();
        let OrderedWorkerOutputError::Worker(worker::BalWorkerError::Execution {
            tx_index: 3,
            source,
            ..
        }) = error
        else {
            panic!("expected ordered gas reservation failure");
        };
        assert_eq!(
            source.to_string(),
            serial.execute_transaction_without_commit(overflow).err().unwrap().to_string()
        );
        assert!(outputs.next().is_none());
        assert_eq!(setups.load(Ordering::Relaxed), 1);
    }

    #[reth_concurrency::test]
    fn amsterdam_state_gas_admission_matches_serial_execution() {
        let evm_config = EthEvmConfig::new(Arc::new(
            reth_chainspec::ChainSpecBuilder::mainnet().amsterdam_activated().build(),
        ));
        for (tx_gas_limit, complete_bal) in [(500_000, true), (990_000, true), (990_000, false)] {
            let (pre_block_db, partial_bal, tx1, tx2) =
                two_transfers_with_reference_bal(&evm_config, tx_gas_limit, true);
            let reference_block = empty_amsterdam_block(B256::ZERO);
            let reference_bal = if complete_bal {
                reference_bal_for_block(
                    &evm_config,
                    pre_block_db.clone(),
                    &reference_block,
                    &[tx1.clone(), tx2.clone()],
                )
            } else {
                // State-gas admission must also precede a speculative BAL miss at this slot.
                partial_bal
            };
            let block = empty_amsterdam_block_with_gas_limit(
                compute_block_access_list_hash(&reference_bal),
                1_000_000,
            );
            let mut evm_env = evm_config.evm_env(block.header()).unwrap();
            assert!(evm_env.version.feature(evm2::EvmFeatures::EIP8037));
            // Both capped regular limits fit. The full limit of the second transaction
            // must still fit the state budget consumed by the first account creation.
            evm_env.version.tx_gas_limit_cap = 400_000;
            let ctx = evm_config.context_for_block(&block).unwrap();
            let evm = evm_config.evm_with_env(pre_block_db.clone(), evm_env.clone());
            let mut serial = evm_config.block_executor_factory().create_executor(evm, ctx.clone());
            serial.apply_pre_execution_changes().unwrap();
            serial.execute_transaction(tx1.clone()).unwrap();
            let serial_result = serial.execute_transaction(tx2.clone());

            let (receipt_tx, _receipt_rx) = channel::unbounded();
            let parallel_result = execute_block(
                &Runtime::test(),
                &evm_config,
                &|_: bool| Ok(pre_block_db.clone()),
                to_arc_decoded(reference_bal),
                evm_env,
                ctx,
                2,
                tx_stream(vec![tx1, tx2]),
                receipt_tx,
            );
            if tx_gas_limit == 500_000 {
                serial_result.unwrap();
                assert_eq!(parallel_result.unwrap().0.receipts, serial.receipts());
            } else {
                let serial_error = serial_result.unwrap_err();
                let Some(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    block_available_gas,
                    ..
                }) = serial_error.as_validation()
                else {
                    panic!("expected serial state-gas admission error, got {serial_error:?}");
                };
                assert!(*block_available_gas < 990_000);
                let Err(BalExecutionError::Execution(parallel_error)) = parallel_result else {
                    panic!("expected parallel state-gas admission error");
                };
                assert_eq!(parallel_error.to_string(), serial_error.to_string());
            }
        }
    }

    #[reth_concurrency::test]
    fn shadow_mixed_frame_transactions() {
        let evm_config =
            EthEvmConfig::new(Arc::new(ChainSpecBuilder::mainnet().bogota_activated().build()));
        let sender = Address::with_last_byte(0x42);
        let contract = Address::repeat_byte(0xab);
        let conditional = Address::repeat_byte(0xcd);
        let recipient = Address::repeat_byte(0xef);
        let key = generate_key(&mut rng());
        let signer = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
        for rollback in [false, true] {
            let mut db = system_contracts_db();
            insert_funded(&mut db, signer, U256::from(10u64.pow(18)));
            for (address, code) in [
                (sender, alloy_primitives::bytes!("60035f5faa00")),
                // Increment storage and emit a log, so rollback affects both state and receipts.
                (contract, alloy_primitives::bytes!("5f546001015f5560aa5f5260205fa000")),
                (
                    conditional,
                    if rollback { alloy_primitives::bytes!("5f5ffd") } else { Bytes::new() },
                ),
            ] {
                db.insert_account_info(
                    &address,
                    AccountInfo::default()
                        .with_balance(U256::from(10u64.pow(18)))
                        .with_nonce(1)
                        .with_code(Bytecode::new_legacy(code)),
                );
            }
            let mut payload = TxEip8141 {
                chain_id: 1,
                sender,
                nonce: 1,
                nonce_keys: Some(vec![]),
                frames: vec![
                    Frame {
                        mode: FrameMode::Verify,
                        flags: 3,
                        limits: FrameLimits { execution: 20_000, state: 0 },
                        ..Default::default()
                    },
                    Frame {
                        mode: FrameMode::Sender,
                        flags: ATOMIC_BATCH_FLAG,
                        target: contract.into(),
                        value: U256::from(1),
                        limits: FrameLimits { execution: 600_000, state: 600_000 },
                        ..Default::default()
                    },
                    Frame {
                        mode: FrameMode::Sender,
                        flags: ATOMIC_BATCH_FLAG,
                        target: conditional.into(),
                        limits: FrameLimits { execution: 20_000, state: 0 },
                        ..Default::default()
                    },
                    Frame {
                        mode: FrameMode::Sender,
                        flags: ATOMIC_BATCH_FLAG,
                        target: contract.into(),
                        limits: FrameLimits { execution: 20_000, state: 60_000 },
                        ..Default::default()
                    },
                    Frame {
                        mode: FrameMode::Sender,
                        target: contract.into(),
                        limits: FrameLimits { execution: 20_000, state: 60_000 },
                        ..Default::default()
                    },
                ],
                fees: TransactionFees {
                    max_fee: U256::from(2_000_000),
                    max_priority_fee_per_gas: U256::from(1),
                },
                ..Default::default()
            };
            let frame = Recovered::new_unchecked(
                TransactionSigned::Eip8141(payload.clone().seal_slow()),
                sender,
            );
            assert!(frame.gas_limit() > 1_000_000);
            payload.nonce += 1;
            let txs = vec![
                signed_transfer!(key, signer, recipient, 1, 0, 100_000),
                frame,
                signed_transfer!(key, signer, recipient, 1, 1, 100_000),
                Recovered::new_unchecked(TransactionSigned::Eip8141(payload.seal_slow()), sender),
            ];
            assert_shadow_equal(
                evm_config.clone(),
                db,
                empty_amsterdam_block_with_gas_limit(B256::ZERO, 1_000_000),
                txs,
            );
        }
    }

    #[reth_concurrency::test]
    fn frame_gas_admission_matches_serial_execution() {
        let evm_config =
            EthEvmConfig::new(Arc::new(ChainSpecBuilder::mainnet().bogota_activated().build()));
        let sender = Address::with_last_byte(0x42);
        let recipient = Address::repeat_byte(0xef);
        let key = generate_key(&mut rng());
        let signer = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
        let mut db = system_contracts_db();
        insert_funded(&mut db, signer, U256::from(10u64.pow(18)));
        db.insert_account_info(
            &sender,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_legacy(alloy_primitives::bytes!("60035f5faa00"))),
        );
        let block_gas_limit = 1_000_000;
        let first = signed_transfer!(key, signer, recipient, 1, 0, block_gas_limit);
        let reference_block = empty_amsterdam_block(B256::ZERO);
        let admission_block = empty_amsterdam_block_with_gas_limit(B256::ZERO, block_gas_limit);
        let version = evm_config.evm_env(admission_block.header()).unwrap().version;
        for (execution, complete_bal) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut serial = evm_config.executor_for_block(db.clone(), &admission_block).unwrap();
            serial.apply_pre_execution_changes().unwrap();
            let first_gas = serial.execute_transaction(first.clone()).unwrap();
            let used =
                if execution { first_gas.regular_gas_used() } else { first_gas.state_gas_used() };
            assert!(used > 0);
            let available = block_gas_limit - used;
            let mut payload = TxEip8141 {
                chain_id: 1,
                sender,
                nonce: 1,
                nonce_keys: Some(vec![]),
                frames: vec![Frame {
                    mode: FrameMode::Verify,
                    flags: 3,
                    limits: FrameLimits { execution: 20_000, state: 0 },
                    ..Default::default()
                }],
                ..Default::default()
            };
            if execution {
                payload.frames.push(Frame {
                    mode: FrameMode::Sender,
                    target: recipient.into(),
                    limits: FrameLimits { execution: 0, state: 0 },
                    ..Default::default()
                });
                let gas = FrameGas::calculate(&payload, &version).unwrap();
                payload.frames[1].limits.execution = available + 1 - gas.execution;
            } else {
                payload.frames[0].limits.state = available + 1;
            }
            let frame =
                Recovered::new_unchecked(TransactionSigned::Eip8141(payload.seal_slow()), sender);
            let txs = vec![first.clone(), frame.clone()];
            let bal = reference_bal_for_block(
                &evm_config,
                db.clone(),
                &reference_block,
                if complete_bal { &txs } else { &txs[..1] },
            );
            let block = empty_amsterdam_block_with_gas_limit(
                compute_block_access_list_hash(&bal),
                block_gas_limit,
            );
            let error = serial.execute_transaction(frame).unwrap_err();
            assert!(matches!(
                error.as_validation(),
                Some(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    transaction_gas_limit,
                    block_available_gas,
                }) if *transaction_gas_limit == available + 1 && *block_available_gas == available
            ));
            let Err(BalExecutionError::Execution(parallel)) = run_execute_block(
                &Runtime::test(),
                evm_config.clone(),
                db_factory(db.clone()),
                to_arc_decoded(bal),
                &block,
                txs,
            ) else {
                panic!("expected frame admission error");
            };
            assert_eq!(parallel.to_string(), error.to_string());
        }
    }
}
