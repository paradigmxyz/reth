//! Execution tests.

use alloy_consensus::{constants::ETH_TO_WEI, Header, TxLegacy};
use alloy_eip7928::BlockAccessList;
use alloy_eips::{
    eip2935::{HISTORY_SERVE_WINDOW, HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE},
    eip4788::{BEACON_ROOTS_ADDRESS, BEACON_ROOTS_CODE, SYSTEM_ADDRESS},
    eip4895::Withdrawal,
    eip7002::{WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_CODE},
    eip7251::{CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_CODE},
    eip7685::EMPTY_REQUESTS_HASH,
};
use alloy_primitives::{
    address, b256, bytes, fixed_bytes, keccak256, Address, Bytes, TxKind, B256, U256,
};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, Database, InMemoryDB},
};
use reth_chainspec::{ChainSpecBuilder, EthereumHardfork, ForkCondition, MAINNET};
use reth_concurrency::sync::channel;
use reth_ethereum_primitives::{Block, BlockBody, Transaction};
use reth_evm::{
    execute::{BasicBlockExecutor, Executor},
    BlockExecutor, BlockValidationError, ConfigureEvm, Evm,
};
use reth_evm_ethereum::EthEvmConfig;
use reth_execution_types::{BlockExecutionResult, BundleSource, StateUpdate};
use reth_primitives_traits::{Block as _, RecoveredBlock};
use reth_testing_utils::generators::{self, sign_tx_with_key_pair};
use std::sync::Arc;

fn create_database_with_beacon_root_contract() -> InMemoryDB {
    let mut db = InMemoryDB::default();

    let beacon_root_contract_account = AccountInfo {
        balance: U256::ZERO,
        code_hash: keccak256(BEACON_ROOTS_CODE.clone()),
        nonce: 1,
        code: Some(Bytecode::new_raw(BEACON_ROOTS_CODE.clone())),
        ..AccountInfo::empty()
    };

    db.insert_account_info(&BEACON_ROOTS_ADDRESS, beacon_root_contract_account);

    db
}

/// Deploys the EIP-7002 and EIP-7251 request contracts, which Prague blocks call.
fn insert_request_contracts(db: &mut InMemoryDB) {
    for (address, code) in [
        (WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_CODE.clone()),
        (CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_CODE.clone()),
    ] {
        let account = AccountInfo {
            nonce: 1,
            balance: U256::ZERO,
            code_hash: keccak256(&code),
            code: Some(Bytecode::new_raw(code)),
            ..AccountInfo::empty()
        };
        db.insert_account_info(&address, account);
    }
}

fn create_database_with_withdrawal_requests_contract() -> InMemoryDB {
    let mut db = InMemoryDB::default();
    insert_request_contracts(&mut db);
    db
}

#[test]
fn eip_4788_non_genesis_call() {
    let mut header =
        Header { timestamp: 1, number: 1, excess_blob_gas: Some(0), ..Header::default() };

    let mut db = create_database_with_beacon_root_contract();

    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .with_fork(EthereumHardfork::Cancun, ForkCondition::Timestamp(1))
            .build(),
    );

    let provider = EthEvmConfig::new(chain_spec);

    let mut executor = BasicBlockExecutor::new(provider, db.clone());

    // attempt to execute a block without parent beacon block root, expect err
    let err = executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block {
                header: header.clone(),
                body: BlockBody { transactions: vec![], ommers: vec![], withdrawals: None },
            },
            vec![],
        ))
        .expect_err("Executing cancun block without parent beacon block root field should fail");

    assert!(matches!(
        err.as_validation().unwrap(),
        BlockValidationError::MissingParentBeaconBlockRoot
    ));

    // fix header, set a gas limit
    header.parent_beacon_block_root = Some(B256::with_last_byte(0x69));

    // Now execute a block with the fixed header, ensure that it does not fail
    executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block {
                header: header.clone(),
                body: BlockBody { transactions: vec![], ommers: vec![], withdrawals: None },
            },
            vec![],
        ))
        .unwrap();

    // check the actual storage of the contract - it should be:
    // * The storage value at header.timestamp % HISTORY_BUFFER_LENGTH should be
    // header.timestamp
    // * The storage value at header.timestamp % HISTORY_BUFFER_LENGTH + HISTORY_BUFFER_LENGTH //
    //   should be parent_beacon_block_root
    let history_buffer_length = 8191u64;
    let timestamp_index = header.timestamp % history_buffer_length;
    let parent_beacon_block_root_index =
        timestamp_index % history_buffer_length + history_buffer_length;

    db.commit_source(&BundleSource(&executor.into_state()));
    let timestamp_storage =
        db.get_storage(&BEACON_ROOTS_ADDRESS, &U256::from(timestamp_index)).unwrap();
    assert_eq!(timestamp_storage, U256::from(header.timestamp));

    // get parent beacon block root storage and compare
    let parent_beacon_block_root_storage = db
        .get_storage(&BEACON_ROOTS_ADDRESS, &U256::from(parent_beacon_block_root_index))
        .expect("storage value should exist");
    assert_eq!(parent_beacon_block_root_storage, U256::from(0x69));
}

#[test]
fn eip_4788_no_code_cancun() {
    // This test ensures that we "silently fail" when cancun is active and there is no code at
    // // BEACON_ROOTS_ADDRESS
    let header = Header {
        timestamp: 1,
        number: 1,
        parent_beacon_block_root: Some(B256::with_last_byte(0x69)),
        excess_blob_gas: Some(0),
        ..Header::default()
    };

    let db = InMemoryDB::default();

    // DON'T deploy the contract at genesis
    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .with_fork(EthereumHardfork::Cancun, ForkCondition::Timestamp(1))
            .build(),
    );

    let provider = EthEvmConfig::new(chain_spec);

    // attempt to execute an empty block with parent beacon block root, this should not fail
    provider
        .batch_executor(db)
        .execute_one(&RecoveredBlock::new_unhashed(
            Block {
                header,
                body: BlockBody { transactions: vec![], ommers: vec![], withdrawals: None },
            },
            vec![],
        ))
        .expect("Executing a block with no transactions while cancun is active should not fail");
}

#[test]
fn eip_4788_empty_account_call() {
    // This test ensures that we do not increment the nonce of an empty SYSTEM_ADDRESS account
    // // during the pre-block call

    let mut db = create_database_with_beacon_root_contract();

    // insert an empty SYSTEM_ADDRESS
    db.insert_account_info(&SYSTEM_ADDRESS, Default::default());

    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .with_fork(EthereumHardfork::Cancun, ForkCondition::Timestamp(1))
            .build(),
    );

    let provider = EthEvmConfig::new(chain_spec);

    // construct the header for block one
    let header = Header {
        timestamp: 1,
        number: 1,
        parent_beacon_block_root: Some(B256::with_last_byte(0x69)),
        excess_blob_gas: Some(0),
        ..Header::default()
    };

    let mut executor = BasicBlockExecutor::new(provider, db.clone());

    // attempt to execute an empty block with parent beacon block root, this should not fail
    executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block {
                header,
                body: BlockBody { transactions: vec![], ommers: vec![], withdrawals: None },
            },
            vec![],
        ))
        .expect("Executing a block with no transactions while cancun is active should not fail");

    // ensure that the nonce of the system address account has not changed
    db.commit_source(&BundleSource(&executor.into_state()));
    let nonce = db.get_account(&SYSTEM_ADDRESS).unwrap().unwrap().nonce;
    assert_eq!(nonce, 0);
}

#[test]
fn eip_4788_genesis_call() {
    let db = create_database_with_beacon_root_contract();

    // activate cancun at genesis
    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .with_fork(EthereumHardfork::Cancun, ForkCondition::Timestamp(0))
            // The DAO drain would create its accounts at block 0.
            .with_fork(EthereumHardfork::Dao, ForkCondition::Never)
            .build(),
    );

    let mut header = chain_spec.genesis_header().clone();
    let provider = EthEvmConfig::new(chain_spec);
    let mut executor = BasicBlockExecutor::new(provider, db);

    // attempt to execute the genesis block with non-zero parent beacon block root, expect err
    header.parent_beacon_block_root = Some(B256::with_last_byte(0x69));
    let _err = executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block { header: header.clone(), body: Default::default() },
            vec![],
        ))
        .expect_err(
            "Executing genesis cancun block with non-zero parent beacon block root field
    should fail",
        );

    // fix header
    header.parent_beacon_block_root = Some(B256::ZERO);

    // now try to process the genesis block again, this time ensuring that a system contract
    // call does not occur
    executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block { header, body: Default::default() },
            vec![],
        ))
        .unwrap();

    // Genesis must not produce a system-call state transition.
    assert!(executor.into_state().state.is_empty());
}

#[test]
fn eip_4788_high_base_fee() {
    // This test ensures that if we have a base fee, then we don't return an error when the
    // system contract is called, due to the gas price being less than the base fee.
    let header = Header {
        timestamp: 1,
        number: 1,
        parent_beacon_block_root: Some(B256::with_last_byte(0x69)),
        base_fee_per_gas: Some(u64::MAX),
        excess_blob_gas: Some(0),
        ..Header::default()
    };

    let mut db = create_database_with_beacon_root_contract();

    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .with_fork(EthereumHardfork::Cancun, ForkCondition::Timestamp(1))
            .build(),
    );

    let provider = EthEvmConfig::new(chain_spec);

    // execute header
    let mut executor = BasicBlockExecutor::new(provider, db.clone());

    // Now execute a block with the fixed header, ensure that it does not fail
    executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block { header: header.clone(), body: Default::default() },
            vec![],
        ))
        .unwrap();

    // check the actual storage of the contract - it should be:
    // * The storage value at header.timestamp % HISTORY_BUFFER_LENGTH should be
    // header.timestamp
    // * The storage value at header.timestamp % HISTORY_BUFFER_LENGTH + HISTORY_BUFFER_LENGTH //
    //   should be parent_beacon_block_root
    let history_buffer_length = 8191u64;
    let timestamp_index = header.timestamp % history_buffer_length;
    let parent_beacon_block_root_index =
        timestamp_index % history_buffer_length + history_buffer_length;

    // get timestamp storage and compare
    db.commit_source(&BundleSource(&executor.into_state()));
    let timestamp_storage =
        db.get_storage(&BEACON_ROOTS_ADDRESS, &U256::from(timestamp_index)).unwrap();
    assert_eq!(timestamp_storage, U256::from(header.timestamp));

    // get parent beacon block root storage and compare
    let parent_beacon_block_root_storage =
        db.get_storage(&BEACON_ROOTS_ADDRESS, &U256::from(parent_beacon_block_root_index)).unwrap();
    assert_eq!(parent_beacon_block_root_storage, U256::from(0x69));
}

/// Create a state provider with blockhashes and the EIP-2935 system contract.
fn create_database_with_block_hashes(latest_block: u64) -> InMemoryDB {
    let mut db = InMemoryDB::default();
    for block_number in 0..=latest_block {
        db.cache.block_hashes.insert(U256::from(block_number), keccak256(block_number.to_string()));
    }

    let blockhashes_contract_account = AccountInfo {
        balance: U256::ZERO,
        code_hash: keccak256(HISTORY_STORAGE_CODE.clone()),
        code: Some(Bytecode::new_raw(HISTORY_STORAGE_CODE.clone())),
        nonce: 1,
        ..AccountInfo::empty()
    };

    db.insert_account_info(&HISTORY_STORAGE_ADDRESS, blockhashes_contract_account);
    insert_request_contracts(&mut db);

    db
}
#[test]
fn eip_2935_pre_fork() {
    let mut db = create_database_with_block_hashes(1);

    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .with_fork(EthereumHardfork::Prague, ForkCondition::Never)
            .build(),
    );

    let provider = EthEvmConfig::new(chain_spec);
    let mut executor = BasicBlockExecutor::new(provider, db.clone());

    // construct the header for block one
    let header = Header { timestamp: 1, number: 1, ..Header::default() };

    // attempt to execute an empty block, this should not fail
    executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block { header, body: Default::default() },
            vec![],
        ))
        .expect("Executing a block with no transactions while Prague is active should not fail");

    // ensure that the block hash was *not* written to storage, since this is before the fork
    // was activated

    db.commit_source(&BundleSource(&executor.into_state()));
    assert!(db.get_storage(&HISTORY_STORAGE_ADDRESS, &U256::ZERO).unwrap().is_zero());
}

#[test]
fn eip_2935_fork_activation_genesis() {
    let mut db = create_database_with_block_hashes(0);

    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .cancun_activated()
            .prague_activated()
            .build(),
    );

    let header = chain_spec.genesis_header().clone();
    let provider = EthEvmConfig::new(chain_spec);
    let mut executor = BasicBlockExecutor::new(provider, db.clone());

    // attempt to execute genesis block, this should not fail
    executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block { header, body: Default::default() },
            vec![],
        ))
        .expect("Executing a block with no transactions while Prague is active should not fail");

    // ensure that the block hash was *not* written to storage, since there are no blocks
    // preceding genesis

    db.commit_source(&BundleSource(&executor.into_state()));
    assert!(db.get_storage(&HISTORY_STORAGE_ADDRESS, &U256::ZERO).unwrap().is_zero());
}

#[test]
fn eip_2935_fork_activation_within_window_bounds() {
    let fork_activation_block = (HISTORY_SERVE_WINDOW - 10) as u64;
    let mut db = create_database_with_block_hashes(fork_activation_block);

    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .cancun_activated()
            .with_fork(EthereumHardfork::Prague, ForkCondition::Timestamp(1))
            .build(),
    );

    let header = Header {
        parent_hash: B256::random(),
        timestamp: 1,
        number: fork_activation_block,
        requests_hash: Some(EMPTY_REQUESTS_HASH),
        excess_blob_gas: Some(0),
        parent_beacon_block_root: Some(B256::random()),
        ..Header::default()
    };
    let provider = EthEvmConfig::new(chain_spec);
    let mut executor = BasicBlockExecutor::new(provider, db.clone());

    // attempt to execute the fork activation block, this should not fail
    executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block { header, body: Default::default() },
            vec![],
        ))
        .expect("Executing a block with no transactions while Prague is active should not fail");

    // the hash for the ancestor of the fork activation block should be present
    db.commit_source(&BundleSource(&executor.into_state()));
    assert!(db.get_account(&HISTORY_STORAGE_ADDRESS).unwrap().is_some());
    assert_ne!(
        db.get_storage(&HISTORY_STORAGE_ADDRESS, &U256::from(fork_activation_block - 1)).unwrap(),
        U256::ZERO
    );

    // the hash of the block itself should not be in storage
    assert!(db
        .get_storage(&HISTORY_STORAGE_ADDRESS, &U256::from(fork_activation_block))
        .unwrap()
        .is_zero());
}

// <https://github.com/ethereum/EIPs/pull/9144>
#[test]
fn eip_2935_fork_activation_outside_window_bounds() {
    let fork_activation_block = (HISTORY_SERVE_WINDOW + 256) as u64;
    let mut db = create_database_with_block_hashes(fork_activation_block);

    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .cancun_activated()
            .with_fork(EthereumHardfork::Prague, ForkCondition::Timestamp(1))
            .build(),
    );

    let provider = EthEvmConfig::new(chain_spec);
    let mut executor = BasicBlockExecutor::new(provider, db.clone());

    let header = Header {
        parent_hash: B256::random(),
        timestamp: 1,
        number: fork_activation_block,
        requests_hash: Some(EMPTY_REQUESTS_HASH),
        excess_blob_gas: Some(0),
        parent_beacon_block_root: Some(B256::random()),
        ..Header::default()
    };

    // attempt to execute the fork activation block, this should not fail
    executor
        .execute_one(&RecoveredBlock::new_unhashed(
            Block { header, body: Default::default() },
            vec![],
        ))
        .expect("Executing a block with no transactions while Prague is active should not fail");

    // the hash for the ancestor of the fork activation block should be present
    db.commit_source(&BundleSource(&executor.into_state()));
    assert!(db.get_account(&HISTORY_STORAGE_ADDRESS).unwrap().is_some());
}

#[test]
fn eip_2935_state_transition_inside_fork() {
    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .cancun_activated()
            .prague_activated()
            .build(),
    );

    // Check every prefix, including genesis, through the production batch executor.
    for last_block in 0..=2 {
        let mut db = create_database_with_block_hashes(2);
        let mut executor =
            BasicBlockExecutor::new(EthEvmConfig::new(chain_spec.clone()), db.clone());
        let mut header = chain_spec.genesis_header().clone();
        let mut parent_hashes = Vec::new();
        for number in 0..=last_block {
            if number != 0 {
                let parent_hash = header.hash_slow();
                parent_hashes.push(parent_hash);
                header = Header {
                    parent_hash,
                    timestamp: 1,
                    number,
                    requests_hash: Some(EMPTY_REQUESTS_HASH),
                    excess_blob_gas: Some(0),
                    parent_beacon_block_root: Some(B256::random()),
                    ..Header::default()
                };
            }
            executor
                .execute_one(&RecoveredBlock::new_unhashed(
                    Block { header: header.clone(), body: Default::default() },
                    vec![],
                ))
                .expect("Prague block execution succeeds");
        }

        db.commit_source(&BundleSource(&executor.into_state()));
        for (number, hash) in parent_hashes.into_iter().enumerate() {
            assert_eq!(
                db.get_storage(&HISTORY_STORAGE_ADDRESS, &U256::from(number)).unwrap(),
                U256::from_be_bytes(hash.0)
            );
        }
        assert!(db
            .get_storage(&HISTORY_STORAGE_ADDRESS, &U256::from(last_block))
            .unwrap()
            .is_zero());
    }
}

#[test]
fn eip_7002() {
    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .cancun_activated()
            .prague_activated()
            .build(),
    );

    let mut db = create_database_with_withdrawal_requests_contract();

    let sender_key_pair = generators::generate_key(&mut generators::rng());
    let sender_address =
        Address::from_raw_public_key(&sender_key_pair.public_key().serialize_uncompressed()[1..]);

    db.insert_account_info(
        &sender_address,
        AccountInfo { nonce: 1, balance: U256::from(ETH_TO_WEI), ..Default::default() },
    );

    // https://github.com/lightclient/sys-asm/blob/9282bdb9fd64e024e27f60f507486ffb2183cba2/test/Withdrawal.t.sol.in#L36
    let validator_public_key = fixed_bytes!(
            "111111111111111111111111111111111111111111111111111111111111111111111111111111111111111111111111"
        );
    let withdrawal_amount = fixed_bytes!("0203040506070809");
    let input: Bytes = [&validator_public_key[..], &withdrawal_amount[..]].concat().into();
    assert_eq!(input.len(), 56);

    let mut header = chain_spec.genesis_header().clone();
    header.gas_limit = 1_500_000;
    // measured
    header.gas_used = 135_856;
    header.receipts_root =
        b256!("0xb31a3e47b902e9211c4d349af4e4c5604ce388471e79ca008907ae4616bb0ed3");

    let tx = sign_tx_with_key_pair(
        sender_key_pair,
        Transaction::Legacy(TxLegacy {
            chain_id: Some(chain_spec.chain.id()),
            nonce: 1,
            gas_price: header.base_fee_per_gas.unwrap().into(),
            gas_limit: header.gas_used,
            to: TxKind::Call(WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS),
            // `MIN_WITHDRAWAL_REQUEST_FEE`
            value: U256::from(2),
            input,
        }),
    );

    let provider = EthEvmConfig::new(chain_spec);

    let mut executor = provider.batch_executor(db);

    let BlockExecutionResult { receipts, requests, .. } = executor
        .execute_one(
            &Block { header, body: BlockBody { transactions: vec![tx], ..Default::default() } }
                .try_into_recovered()
                .unwrap(),
        )
        .unwrap();

    let receipt = receipts.first().unwrap();
    assert!(receipt.success());

    // There should be exactly one entry with withdrawal requests
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0][0], 1);
}

#[test]
fn block_gas_limit_error() {
    // Create a chain specification with fork conditions set for Prague
    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .cancun_activated()
            .with_fork(EthereumHardfork::Prague, ForkCondition::Timestamp(0))
            .build(),
    );

    // Create a state provider with the withdrawal requests contract pre-deployed
    let mut db = create_database_with_withdrawal_requests_contract();

    // Generate a new key pair for the sender
    let sender_key_pair = generators::generate_key(&mut generators::rng());
    // Get the sender's address from the public key
    let sender_address =
        Address::from_raw_public_key(&sender_key_pair.public_key().serialize_uncompressed()[1..]);

    // Insert the sender account into the state with a nonce of 1 and a balance of 1 ETH in Wei
    db.insert_account_info(
        &sender_address,
        AccountInfo { nonce: 1, balance: U256::from(ETH_TO_WEI), ..Default::default() },
    );

    // Define the validator public key and withdrawal amount as fixed bytes
    let validator_public_key = fixed_bytes!(
            "111111111111111111111111111111111111111111111111111111111111111111111111111111111111111111111111"
        );
    let withdrawal_amount = fixed_bytes!("2222222222222222");
    // Concatenate the validator public key and withdrawal amount into a single byte array
    let input: Bytes = [&validator_public_key[..], &withdrawal_amount[..]].concat().into();
    // Ensure the input length is 56 bytes
    assert_eq!(input.len(), 56);

    // Create a genesis block header with a specified gas limit and gas used
    let mut header = chain_spec.genesis_header().clone();
    header.gas_limit = 1_500_000;
    header.gas_used = 134_807;
    header.receipts_root =
        b256!("0xb31a3e47b902e9211c4d349af4e4c5604ce388471e79ca008907ae4616bb0ed3");

    // Create a transaction with a gas limit higher than the block gas limit
    let tx = sign_tx_with_key_pair(
        sender_key_pair,
        Transaction::Legacy(TxLegacy {
            chain_id: Some(chain_spec.chain.id()),
            nonce: 1,
            gas_price: header.base_fee_per_gas.unwrap().into(),
            gas_limit: 2_500_000, // higher than block gas limit
            to: TxKind::Call(WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS),
            value: U256::ONE,
            input,
        }),
    );

    // Create an executor from the state provider
    let evm_config = EthEvmConfig::new(chain_spec);
    let mut executor = evm_config.batch_executor(db);

    // Execute the block and capture the result
    let exec_result = executor.execute_one(
        &Block { header, body: BlockBody { transactions: vec![tx], ..Default::default() } }
            .try_into_recovered()
            .unwrap(),
    );

    // Check if the execution result is an error and assert the specific error type
    match exec_result {
        Ok(_) => panic!("Expected block gas limit error"),
        Err(err) => assert!(matches!(
            *err.as_validation().unwrap(),
            BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: 2_500_000,
                block_available_gas: 1_500_000,
            }
        )),
    }
}

#[reth_concurrency::test]
fn test_balance_increment_not_duplicated() {
    let chain_spec = Arc::new(
        ChainSpecBuilder::from(&*MAINNET)
            .shanghai_activated()
            .cancun_activated()
            .prague_activated()
            .build(),
    );

    let withdrawal_recipient = address!("0x1000000000000000000000000000000000000000");

    let mut db = create_database_with_withdrawal_requests_contract();
    let initial_balance = 100;
    db.insert_account_info(
        &withdrawal_recipient,
        AccountInfo { balance: U256::from(initial_balance), nonce: 1, ..Default::default() },
    );

    let withdrawal =
        Withdrawal { index: 0, validator_index: 0, address: withdrawal_recipient, amount: 1 };

    let header = Header {
        timestamp: 1,
        number: 1,
        excess_blob_gas: Some(0),
        parent_beacon_block_root: Some(B256::random()),
        ..Header::default()
    };

    let block = &RecoveredBlock::new_unhashed(
        Block {
            header,
            body: BlockBody {
                transactions: vec![],
                ommers: vec![],
                withdrawals: Some(vec![withdrawal].into()),
            },
        },
        vec![],
    );

    let provider = EthEvmConfig::new(chain_spec);
    let executor = provider.batch_executor(db);

    let (tx, rx) = channel::unbounded();
    let tx_clone = tx.clone();

    let _output = executor
        .execute_with_state_hook(block, move |state: StateUpdate| {
            if let Some(info) =
                state.account(&withdrawal_recipient).and_then(|account| account.current.as_ref())
            {
                let _ = tx_clone.send(info.balance);
            }
        })
        .expect("Block execution should succeed");

    drop(tx);
    let balance_changes: Vec<U256> = rx.try_iter().collect();

    let expected_final_balance = U256::from(initial_balance) + U256::from(1_000_000_000);
    assert_eq!(
        balance_changes,
        [expected_final_balance],
        "withdrawal must be streamed exactly once"
    );
}

#[test]
fn prepared_block_access_list_keeps_legacy_ef01_code() {
    // Berlin is active and London (EIP-3541) is not, so a create may deploy `0xEF`-prefixed code.
    let chain_spec = Arc::new(ChainSpecBuilder::from(&*MAINNET).berlin_activated().build());

    let sender_key_pair = generators::generate_key(&mut generators::rng());
    let sender_address =
        Address::from_raw_public_key(&sender_key_pair.public_key().serialize_uncompressed()[1..]);
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &sender_address,
        AccountInfo { balance: U256::from(ETH_TO_WEI), ..Default::default() },
    );

    // Initcode returning the two-byte runtime `0xEF01`, which is valid legacy code here but
    // malformed when read as an EIP-7702 delegation.
    let runtime = Bytes::from_static(&[0xef, 0x01]);
    let tx = sign_tx_with_key_pair(
        sender_key_pair,
        Transaction::Legacy(TxLegacy {
            chain_id: Some(chain_spec.chain.id()),
            nonce: 0,
            gas_price: 1,
            gas_limit: 100_000,
            to: TxKind::Create,
            value: U256::ZERO,
            input: bytes!("0x61ef016000526002601ef3"),
        }),
    );
    let header = Header { number: 1, gas_limit: 1_000_000, ..Header::default() };
    let block = Block { header, body: BlockBody { transactions: vec![tx], ..Default::default() } }
        .try_into_recovered()
        .unwrap();

    let evm_config = EthEvmConfig::new(chain_spec);
    let mut executor = evm_config.executor_for_block(db, block.sealed_block()).unwrap();
    executor.enable_block_access_list_builder();
    executor.apply_pre_execution_changes().unwrap();
    for tx in block.transactions_recovered() {
        executor.execute_transaction(tx).unwrap();
    }
    let (_, bal) = executor.finish_with_prepared_block_access_list().unwrap();

    let alloy_bal = BlockAccessList::from(&bal.unwrap());
    let created = alloy_bal.iter().find(|account| account.address == sender_address.create(0));
    assert_eq!(created.unwrap().code_changes[0].new_code(), &runtime);
    // Reparsing the canonical BAL into evm2's representation rejects the same code.
    assert!(evm2::evm::Bal::try_from(alloy_bal).is_err());
}

#[test]
fn inspect_transaction_without_commit_returns_inspector() {
    #[derive(Debug, Default)]
    struct CallCounter(usize);

    impl<T: evm2::EvmTypesHost> evm2::Inspector<T> for CallCounter {
        fn call(
            &mut self,
            _interp: &mut evm2::interpreter::Interpreter<'_, '_, T>,
            _message: &mut evm2::interpreter::Message<T>,
        ) -> Option<evm2::interpreter::MessageResult<T>> {
            self.0 += 1;
            None
        }
    }

    let chain_spec = Arc::new(ChainSpecBuilder::from(&*MAINNET).cancun_activated().build());

    let sender_key_pair = generators::generate_key(&mut generators::rng());
    let sender_address =
        Address::from_raw_public_key(&sender_key_pair.public_key().serialize_uncompressed()[1..]);
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &sender_address,
        AccountInfo { balance: U256::from(ETH_TO_WEI), ..Default::default() },
    );

    let mut header = chain_spec.genesis_header().clone();
    header.gas_limit = 1_000_000;
    let tx = sign_tx_with_key_pair(
        sender_key_pair,
        Transaction::Legacy(TxLegacy {
            chain_id: Some(chain_spec.chain.id()),
            nonce: 0,
            gas_price: header.base_fee_per_gas.unwrap().into(),
            gas_limit: 21_000,
            to: TxKind::Call(address!("0x000000000000000000000000000000000000beef")),
            value: U256::ONE,
            input: Bytes::new(),
        }),
    );
    let block = Block { header, body: BlockBody { transactions: vec![tx], ..Default::default() } }
        .try_into_recovered()
        .unwrap();

    let evm_config = EthEvmConfig::new(chain_spec);
    let mut executor = evm_config.executor_for_block(&mut db, block.sealed_block()).unwrap();

    let (inspector, output) = executor
        .inspect_transaction_without_commit(
            block.transactions_recovered().next().unwrap(),
            CallCounter::default(),
        )
        .unwrap();
    assert_eq!(inspector.0, 1);
    assert_eq!(output.result().result.tx_gas_used(), 21_000);
    // the inspector is removed once the transaction is executed
    assert!(executor.evm_mut().take_inspector().is_none());
}

#[test]
fn batch_blockhash_reads_executed_parent() {
    let contract = Address::with_last_byte(0x80);
    let mut db = InMemoryDB::default();
    // The backing state predates block 1. Store BLOCKHASH(1) in slot 0.
    db.insert_block_hash(&U256::ONE, &B256::ZERO);
    db.insert_account_info(
        &contract,
        AccountInfo::empty().with_code(Bytecode::new_raw(bytes!("60014060005500"))),
    );
    db.insert_account_storage(&contract, &U256::ZERO, &U256::from(42));

    let parent =
        Block { header: Header { number: 1, ..Default::default() }, body: Default::default() }
            .try_into_recovered()
            .unwrap();
    let tx = sign_tx_with_key_pair(
        generators::generate_key(&mut generators::rng()),
        Transaction::Legacy(TxLegacy {
            gas_limit: 100_000,
            to: TxKind::Call(contract),
            ..Default::default()
        }),
    );
    let child = Block {
        header: Header {
            number: 2,
            parent_hash: parent.hash(),
            gas_limit: 100_000,
            ..Default::default()
        },
        body: BlockBody { transactions: vec![tx], ..Default::default() },
    }
    .try_into_recovered()
    .unwrap();

    let config = EthEvmConfig::new(Arc::new(ChainSpecBuilder::mainnet().paris_activated().build()));
    let outcome = config.executor(db.clone()).execute_batch([&parent, &child]).unwrap();
    assert!(outcome.receipts[1][0].success());
    assert_eq!(outcome.storage(&contract, U256::ZERO), Some(parent.hash().into()));

    let mut executor = config.batch_executor(db);
    executor.execute_one_with_state_hook(&parent, |_| {}).unwrap();
    let output = executor.execute(&child).unwrap();
    assert!(output.receipts[0].success());
    assert_eq!(output.storage(&contract, U256::ZERO), Some(parent.hash().into()));
}
