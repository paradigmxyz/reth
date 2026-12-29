//! Public frame-prefix trace restrictions. This inspector never warms EVM state.

use super::{
    frame_policy::FrameValidationPolicy,
    frame_state::{FrameDependencies, FrameSignerDependency},
};
use alloy_eips::eip8141::{
    Frame, FrameReceipt, FrameStatus, DEFAULT_ACCOUNT, DEFAULT_ACCOUNT_KEY_SLOT, EXPIRY_VERIFIER,
    EXPIRY_VERIFIER_RUNTIME,
};
use alloy_primitives::{Address, Bytes, B256, KECCAK256_EMPTY, U256};
use evm2::{
    evm::AccountInfo,
    interpreter::{op, GasTracker, InstrStop, Interpreter, Message, MessageResult},
    DatabaseError, Evm, EvmTypes, Inspector,
};
use reth_evm::FrameValidationResult;
use std::collections::BTreeSet;

/// Enforces public validation-prefix policy independently of consensus execution.
///
/// The first violation remains fatal even when its call is reverted or caught. Callers must
/// check [`Self::database_error`] and [`Self::error`] before accepting the prefix result.
#[derive(Debug)]
pub struct FrameValidationInspector {
    sender: Address,
    policy: FrameValidationPolicy,
    current_frame: Option<usize>,
    current_proof: bool,
    started: bool,
    error: Option<&'static str>,
    database_error: Option<DatabaseError>,
    accounts: BTreeSet<Address>,
    code: BTreeSet<Address>,
    storage: BTreeSet<(Address, U256)>,
    expiry: Option<u64>,
    keyed_default_account: Option<Address>,
    signers: BTreeSet<FrameSignerDependency>,
}

impl FrameValidationInspector {
    /// Creates a fresh inspector for one structurally checked transaction.
    pub const fn new(sender: Address, policy: FrameValidationPolicy) -> Self {
        Self {
            sender,
            policy,
            current_frame: None,
            current_proof: false,
            started: false,
            error: None,
            database_error: None,
            accounts: BTreeSet::new(),
            code: BTreeSet::new(),
            storage: BTreeSet::new(),
            expiry: None,
            keyed_default_account: None,
            signers: BTreeSet::new(),
        }
    }

    /// Returns the first policy violation, including violations in reverted child calls.
    pub const fn error(&self) -> Option<&'static str> {
        self.error
    }

    /// Returns a state-read failure, which takes precedence over policy or execution failures.
    pub const fn database_error(&self) -> Option<&DatabaseError> {
        self.database_error.as_ref()
    }

    /// Returns `true` once any frame has started executing.
    ///
    /// Native protocol proofs are checked before the first frame starts.
    pub const fn started(&self) -> bool {
        self.started
    }

    /// Returns the canonical expiry deadline, if representable as a block timestamp.
    pub const fn expiry(&self) -> Option<u64> {
        self.expiry
    }

    /// Returns the account, code and storage dependencies observed while executing the prefix.
    pub fn dependencies(&self) -> FrameDependencies {
        FrameDependencies {
            accounts: self.accounts.iter().copied().chain([self.sender]).collect(),
            code: self.code.iter().copied().collect(),
            storage: self.storage.iter().copied().collect(),
            signers: self.signers.iter().copied().collect(),
        }
    }

    /// Checks the executed prefix against approval, gas-budget, and expiry policy.
    pub(super) fn validate_result(
        &self,
        result: &FrameValidationResult,
        timestamp: u64,
    ) -> Result<(), &'static str> {
        if let Some(reason) = self.error() {
            return Err(reason);
        }
        if !result.sender_approved || result.prefix_end != self.policy.prefix_end {
            return Err("validation prefix did not grant the required approvals");
        }
        if result.execution_gas > self.policy.declared_execution_gas {
            return Err("validation prefix exceeded its declared execution-gas budget");
        }
        if result.state_gas > self.policy.state_gas {
            return Err("validation prefix exceeded its declared state-gas budget");
        }
        if self.expiry().is_some_and(|deadline| deadline < timestamp) {
            return Err("frame transaction expired");
        }
        Ok(())
    }

    fn reject(&mut self, reason: &'static str) {
        self.error.get_or_insert(reason);
    }

    fn deploying(&self) -> bool {
        self.policy.deploy_index.is_some() && self.policy.deploy_index == self.current_frame
    }

    fn record_default_account_slots(&mut self, address: Address, first: U256) {
        // A 20-byte verifier and the one-byte length leave 43 key bytes in the first two slots.
        self.storage.insert((address, DEFAULT_ACCOUNT_KEY_SLOT));
        self.storage.insert((address, DEFAULT_ACCOUNT_KEY_SLOT + U256::ONE));
        if first.to_be_bytes::<32>()[20] > 43 {
            self.storage.insert((address, DEFAULT_ACCOUNT_KEY_SLOT + U256::from(2)));
        }
    }

    fn account<T: EvmTypes>(
        host: &mut Evm<'_, T>,
        address: Address,
    ) -> Result<AccountInfo, DatabaseError> {
        host.state_mut().account_info_untracked(&address).map(Option::unwrap_or_default)
    }

    fn check_code<T: EvmTypes>(
        &mut self,
        host: &mut Evm<'_, T>,
        address: Address,
        allow_empty: bool,
        sender_entry: bool,
    ) -> bool {
        if host.precompiles().contains(&address) ||
            (self.current_proof && alloy_eips::eip8141::is_protocol_verifier(address))
        {
            return true
        }
        self.code.insert(address);
        let info = match Self::account(host, address) {
            Ok(info) => info,
            Err(error) => {
                self.database_error.get_or_insert(error);
                return false
            }
        };
        if info.code_hash == KECCAK256_EMPTY || info.code_hash.is_zero() {
            if !allow_empty {
                self.reject("validation accessed an account without code");
            }
            return allow_empty
        }
        let code = match info.code {
            Some(code) => code,
            None => match host.database_mut().get_code_by_hash(&info.code_hash) {
                Ok(code) => code,
                Err(error) => {
                    self.database_error.get_or_insert(error);
                    return false
                }
            },
        };
        if sender_entry && !self.current_proof && code.eip7702_address() == Some(DEFAULT_ACCOUNT) {
            if code.is_ecdsa_disabled() {
                self.keyed_default_account = Some(address);
            }
            return true;
        }
        if let Some(delegate) = code.eip7702_address() &&
            !(sender_entry &&
                address == self.sender &&
                self.check_code(host, delegate, false, false))
        {
            self.reject("validation accessed delegated code");
            return false
        }
        true
    }

    fn rejected<T: EvmTypes>(&self, message: &Message<T>) -> Option<MessageResult<T>> {
        (self.error.is_some() || self.database_error.is_some()).then(|| {
            let mut gas = GasTracker::new_isolated(message.gas_limit, message.reservoir);
            gas.spend_all();
            MessageResult::<T> { stop: InstrStop::OutOfGas, gas, ..Default::default() }
        })
    }
}

impl<T: EvmTypes> Inspector<T> for FrameValidationInspector {
    fn ecrecover(&mut self, address: Address, _: B256, permitted: bool) {
        if address != self.sender {
            self.signers.insert(FrameSignerDependency { address, permitted });
        }
    }

    fn frame_start(&mut self, index: usize, frame: &Frame, host: &mut Evm<'_, T>) {
        self.current_frame = Some(index);
        self.started = true;
        self.current_proof = frame.mode == alloy_eips::eip8141::FrameMode::Proof;
        let target = frame.target_address().unwrap_or(self.sender);
        if !host.precompiles().contains(&target) &&
            !(self.current_proof && alloy_eips::eip8141::is_protocol_verifier(target))
        {
            self.code.insert(target);
        }
        if index >= self.policy.prefix_end {
            self.reject("execution escaped validation prefix");
        }
    }

    fn frame_end(
        &mut self,
        _: usize,
        receipt: &FrameReceipt,
        _: &Bytes,
        _: InstrStop,
        host: &mut Evm<'_, T>,
    ) {
        if receipt.status != FrameStatus::Success {
            self.reject("validation prefix frame failed");
        }
        if self.deploying() {
            match Self::account(host, self.sender) {
                Ok(info) if info.code_hash != KECCAK256_EMPTY && !info.code_hash.is_zero() => {}
                Ok(_) => self.reject("deploy frame did not install sender code"),
                Err(error) => {
                    self.database_error.get_or_insert(error);
                }
            }
        }
        self.keyed_default_account = None;
        self.current_frame = None;
        self.current_proof = false;
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let opcode = interp.opcode();
        let deploying = self.deploying();
        let address = interp.message().destination;
        let expiry_timestamp = opcode == 0x42 &&
            self.policy.expiry_index.is_some() &&
            self.policy.expiry_index == self.current_frame &&
            interp.message().code_address == EXPIRY_VERIFIER &&
            interp.original_bytecode_slice() == EXPIRY_VERIFIER_RUNTIME;

        match opcode {
            0x31 | 0x3a | 0x40 | 0x41 | 0x43..=0x45 | 0x47 | 0x48 | 0x4a | 0xfe | 0xff => {
                self.reject("banned opcode in validation prefix")
            }
            op::SETSELFDELEGATE
                if !deploying ||
                    address != self.sender ||
                    !interp.host().is_initializing_contract(&address) =>
            {
                self.reject("SETSELFDELEGATE outside sender initcode in deploy frame");
            }
            0x42 if !expiry_timestamp => self.reject("TIMESTAMP outside canonical expiry verifier"),
            0x4b => self.reject("SLOTNUM in validation prefix"),
            0x5a if !self.current_proof &&
                !matches!(
                    interp.original_bytecode_slice().get(interp.pc() + 1),
                    Some(0xf1 | 0xf2 | 0xf4 | 0xfa)
                ) =>
            {
                self.reject("GAS must immediately precede a call")
            }
            0xf0 | 0xf5 | 0xf6 if !deploying => {
                self.reject("code installation outside deploy frame")
            }
            // A creation that fails its balance or nonce check never reaches `create`.
            0xf0 | 0xf5 | 0xf6 => {
                self.accounts.insert(address);
            }
            0x54 | 0x55 => {
                if address != self.sender {
                    self.reject("validation accessed storage outside sender")
                } else if opcode == 0x55 && !deploying {
                    self.reject("storage write outside deploy frame")
                } else if let Some(slot) = interp.stack().peek(0) {
                    self.storage.insert((address, slot));
                }
            }
            0x3b | 0x3c | 0x3f => {
                if let Some(word) = interp.stack().peek(0) {
                    let address = Address::from_word(word.into());
                    self.check_code(interp.host(), address, address == self.sender, false);
                }
            }
            _ => {}
        }
        if self.error.is_some() || self.database_error.is_some() {
            interp.set_stop(InstrStop::Revert);
        }
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        let top_level = message.depth == 0;
        if self.current_frame.is_none_or(|index| index >= self.policy.prefix_end) {
            self.reject("execution escaped validation prefix");
        }
        if !message.value.is_zero() {
            self.reject("value transfer in validation prefix");
        }
        self.check_code(
            interp.host(),
            message.call_target,
            top_level || message.call_target == self.sender,
            top_level,
        );
        if top_level &&
            self.current_frame.is_some() &&
            self.current_frame == self.policy.expiry_index
        {
            if message.call_target != EXPIRY_VERIFIER ||
                message.code.original_byte_slice() != EXPIRY_VERIFIER_RUNTIME
            {
                self.reject("expiry verifier runtime does not match canonical code");
            } else {
                match <[u8; 8]>::try_from(message.input.to_bytes(interp.memory()).as_ref()) {
                    Ok(deadline) => self.expiry = Some(u64::from_be_bytes(deadline)),
                    Err(_) => self.reject("invalid expiry deadline encoding"),
                }
            }
        }
        self.rejected::<T>(message)
    }

    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        if message.depth != 0 {
            return;
        }
        if !result.stop.is_success() {
            self.reject("validation prefix frame failed");
            return;
        }
        if let Some(address) = self.keyed_default_account &&
            let Some(first) =
                interp.host().state().get_storage(&address, &DEFAULT_ACCOUNT_KEY_SLOT)
        {
            self.record_default_account_slots(address, first);
        }
    }

    fn create(
        &mut self,
        _: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.accounts.insert(message.caller);
        if !self.deploying() {
            self.reject("creation outside deploy frame");
        }
        if message.destination != self.sender {
            self.reject("deploy frame created an account other than sender");
        }
        self.rejected::<T>(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{transaction::Recovered, TxEip8141};
    use alloy_eips::eip8141::{FrameAddress, FrameLimits, FrameMode};
    use evm2::{
        bytecode::Bytecode,
        env::BlockEnvExt,
        ethereum::{ethereum_tx_registry, TxEnvelope},
        evm::{Database, Db, InMemoryDB},
        registry::{FrameTransactionError, HandlerError},
        BaseEvmTypes, Precompiles, SpecId,
    };

    #[derive(Debug)]
    struct FailingAccountDatabase;

    impl Database for FailingAccountDatabase {
        type Error = std::io::Error;

        fn get_account(&mut self, _: &Address) -> Result<Option<AccountInfo>, Self::Error> {
            Err(std::io::Error::other("frame account read failed"))
        }

        fn get_code_by_hash(&mut self, _: &B256) -> Result<Bytecode, Self::Error> {
            Ok(Bytecode::default())
        }

        fn get_storage(&mut self, _: &Address, _: &U256) -> Result<U256, Self::Error> {
            Ok(U256::ZERO)
        }

        fn get_block_hash(&mut self, _: &U256) -> Result<B256, Self::Error> {
            Ok(B256::ZERO)
        }
    }

    fn policy() -> FrameValidationPolicy {
        FrameValidationPolicy {
            prefix_end: 1,
            deploy_index: None,
            expiry_index: None,
            declared_execution_gas: 10_000,
            state_gas: 0,
        }
    }

    #[test]
    fn dependency_database_failure_preserves_source() {
        let sender = Address::repeat_byte(1);
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::BOGOTA,
            BlockEnvExt::default(),
            ethereum_tx_registry(SpecId::BOGOTA),
            Db::new(FailingAccountDatabase),
            Precompiles::base(SpecId::BOGOTA),
        );
        let mut inspector = FrameValidationInspector::new(sender, policy());
        assert!(!inspector.check_code(&mut evm, sender, true, true));
        assert_eq!(inspector.error(), None);
        let error = inspector.database_error().unwrap();
        assert!(error.is_fatal());
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().to_string(),
            "frame account read failed"
        );
        assert!(inspector.rejected::<BaseEvmTypes>(&Message::<BaseEvmTypes>::default()).is_some());
    }

    #[test]
    fn rejects_environment_reads_and_requires_immediate_call_after_gas() {
        for opcode in [
            0x31,
            0x3a,
            0x40,
            0x41,
            0x42,
            0x43,
            0x44,
            0x45,
            0x47,
            0x48,
            0x4a,
            0x4b,
            op::SETSELFDELEGATE,
            0xfe,
            0xff,
        ] {
            let mut inspector = FrameValidationInspector::new(Address::ZERO, policy());
            let message = Message::<BaseEvmTypes> {
                code: Bytecode::new_legacy(Bytes::from(vec![opcode])),
                ..Default::default()
            };
            let mut interp = Interpreter::<BaseEvmTypes>::new(&message);
            inspector.step(&mut interp);
            let reason = match opcode {
                0x42 => "TIMESTAMP outside canonical expiry verifier",
                0x4b => "SLOTNUM in validation prefix",
                op::SETSELFDELEGATE => "SETSELFDELEGATE outside sender initcode in deploy frame",
                _ => "banned opcode in validation prefix",
            };
            assert_eq!(inspector.error(), Some(reason), "opcode {opcode:#x}");
            assert_eq!(interp.result(), Err(InstrStop::Revert));
        }
        for next in [0xf1, 0xf2, 0xf4, 0xfa, 0x00, 0x50] {
            let mut inspector = FrameValidationInspector::new(Address::ZERO, policy());
            let message = Message::<BaseEvmTypes> {
                code: Bytecode::new_legacy(Bytes::from(vec![0x5a, next])),
                ..Default::default()
            };
            let mut interp = Interpreter::<BaseEvmTypes>::new(&message);
            inspector.step(&mut interp);
            assert_eq!(
                inspector.error(),
                (!matches!(next, 0xf1 | 0xf2 | 0xf4 | 0xfa))
                    .then_some("GAS must immediately precede a call")
            );
        }
    }

    #[test]
    fn proof_frames_may_observe_their_own_gas_without_a_following_call() {
        let mut inspector = FrameValidationInspector::new(Address::ZERO, policy());
        inspector.current_proof = true;
        let message = Message::<BaseEvmTypes> {
            code: Bytecode::new_legacy(Bytes::from_static(&[0x5a, 0x50, 0x00])),
            ..Default::default()
        };
        let mut interp = Interpreter::<BaseEvmTypes>::new(&message);
        inspector.step(&mut interp);
        assert_eq!(inspector.error(), None);
    }

    #[test]
    fn sender_initcode_can_delegate_and_tracks_factory_nonce() {
        let factory = Address::repeat_byte(2);
        let sender = factory.create(0);
        let helper = Address::with_last_byte(0x42);
        let creator = Address::with_last_byte(0x43);
        let mut db = InMemoryDB::default();
        // Call the unfunded creator, whose 1 wei CREATE fails before the `create` hook. Then store
        // the three-byte initcode at offset 29 and deploy the sender with CREATE.
        let code = [
            op::PUSH0,
            op::PUSH0,
            op::PUSH0,
            op::PUSH0,
            op::PUSH0,
            op::PUSH1,
            0x43,
            op::GAS,
            op::CALL,
            op::POP,
            op::PUSH3,
            op::PUSH1,
            0x42,
            op::SETSELFDELEGATE,
            op::PUSH0,
            op::MSTORE,
            op::PUSH1,
            3,
            op::PUSH1,
            29,
            op::PUSH0,
            op::CREATE,
            op::STOP,
        ];
        db.insert_account_info(
            &factory,
            AccountInfo::default().with_code(Bytecode::new_legacy(code.into())),
        );
        db.insert_account_info(
            &helper,
            AccountInfo::default()
                .with_code(Bytecode::new_legacy(alloy_primitives::bytes!("60035f5faa"))),
        );
        db.insert_account_info(
            &creator,
            AccountInfo::default().with_code(Bytecode::new_legacy(
                [op::PUSH0, op::PUSH0, op::PUSH1, 1, op::CREATE, op::STOP].into(),
            )),
        );
        let payload = TxEip8141 {
            chain_id: 1,
            sender,
            frames: vec![
                Frame {
                    mode: FrameMode::Default,
                    target: factory.into(),
                    limits: FrameLimits { execution: 90_000, state: 500_000 },
                    ..Default::default()
                },
                Frame {
                    mode: FrameMode::Verify,
                    flags: 3,
                    limits: FrameLimits { execution: 10_000, state: 0 },
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let policy = FrameValidationPolicy::new(&payload).unwrap();
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::BOGOTA,
            BlockEnvExt::default(),
            ethereum_tx_registry(SpecId::BOGOTA),
            db,
            Precompiles::base(SpecId::BOGOTA),
        );
        evm.set_inspector(FrameValidationInspector::new(sender, policy));
        let tx = Recovered::new_unchecked(TxEnvelope::Eip8141(payload), sender);
        let result = evm.validate_frame_prefix(&tx, 2);
        let inspector = evm.clear_inspector_as::<FrameValidationInspector>().unwrap();
        assert_eq!(inspector.error(), None);
        assert!(result.unwrap().sender_approved);
        let deps = inspector.dependencies();
        assert!(deps.accounts.contains(&factory));
        assert!(deps.accounts.contains(&sender));
        assert!(deps.accounts.contains(&creator));
        assert!(deps.code.contains(&helper));
    }

    #[test]
    fn keyed_default_account_tracks_only_the_slots_read() {
        let sender = Address::repeat_byte(1);
        for (len, slots) in [(43, 2), (44, 3)] {
            let mut inspector = FrameValidationInspector::new(sender, policy());
            let mut header = [0; 32];
            header[20] = len;
            inspector.record_default_account_slots(sender, U256::from_be_bytes(header));
            let expected = (0..slots)
                .map(|offset| (sender, DEFAULT_ACCOUNT_KEY_SLOT + U256::from(offset)))
                .collect::<Vec<_>>();
            assert_eq!(inspector.dependencies().storage, expected);
        }
    }

    #[test]
    fn transient_storage_is_not_a_persistent_state_dependency() {
        let sender = Address::repeat_byte(1);
        for address in [sender, Address::repeat_byte(2)] {
            for opcode in [0x5c, 0x5d] {
                let mut inspector = FrameValidationInspector::new(sender, policy());
                let message = Message::<BaseEvmTypes> {
                    destination: address,
                    code: Bytecode::new_legacy(Bytes::from(vec![opcode])),
                    ..Default::default()
                };
                let mut interp = Interpreter::<BaseEvmTypes>::new(&message);
                interp.stack_mut().push(U256::from(7)).unwrap();
                inspector.step(&mut interp);
                assert_eq!(inspector.error(), None);
                assert_eq!(inspector.dependencies().storage, vec![]);
            }
        }
    }

    #[test]
    fn sender_storage_only_and_writes_only_during_deploy() {
        let sender = Address::repeat_byte(1);
        for (address, opcode, deploy, allowed) in [
            (sender, 0x54, false, true),
            (Address::ZERO, 0x54, false, false),
            (sender, 0x55, false, false),
            (sender, 0x55, true, true),
            (Address::ZERO, 0x55, true, false),
        ] {
            let mut policy = policy();
            policy.deploy_index = deploy.then_some(0);
            let mut inspector = FrameValidationInspector::new(sender, policy);
            inspector.current_frame = Some(0);
            let message = Message::<BaseEvmTypes> {
                destination: address,
                code: Bytecode::new_legacy(Bytes::from(vec![opcode])),
                ..Default::default()
            };
            let mut interp = Interpreter::<BaseEvmTypes>::new(&message);
            interp.stack_mut().push(U256::from(7)).unwrap();
            inspector.step(&mut interp);
            let expected = if allowed {
                None
            } else if address != sender {
                Some("validation accessed storage outside sender")
            } else {
                Some("storage write outside deploy frame")
            };
            assert_eq!(inspector.error(), expected);
            if allowed {
                assert_eq!(inspector.dependencies().storage, vec![(sender, U256::from(7))]);
            }
        }
    }

    #[test]
    fn inspected_prefix_reverts_runtime_and_skips_suffix() {
        let sender = Address::repeat_byte(1);
        let suffix = Address::repeat_byte(2);
        for (code, expected_error) in [
            (&[0x60, 3, 0x5f, 0x5f, 0xaa, 0x00][..], None),
            (&[0x5f, 0x5c, 0x50, 0x60, 3, 0x5f, 0x5f, 0xaa, 0x00][..], None),
            (
                &[0x5f, 0x5f, 0x5d, 0x60, 3, 0x5f, 0x5f, 0xaa, 0x00][..],
                Some("validation prefix frame failed"),
            ),
            (
                &[0x42, 0x60, 3, 0x5f, 0x5f, 0xaa, 0x00][..],
                Some("TIMESTAMP outside canonical expiry verifier"),
            ),
        ] {
            let payload = TxEip8141 {
                chain_id: 1,
                sender,
                nonce_keys: Some(vec![]),
                frames: vec![
                    Frame {
                        mode: FrameMode::Verify,
                        flags: 3,
                        limits: FrameLimits { execution: 10_000, state: 0 },
                        ..Default::default()
                    },
                    Frame {
                        mode: FrameMode::Sender,
                        target: FrameAddress::from(suffix),
                        limits: FrameLimits { execution: 10_000, state: 0 },
                        ..Default::default()
                    },
                ],
                ..Default::default()
            };
            let policy = FrameValidationPolicy::new(&payload).unwrap();
            let prefix_end = policy.prefix_end;
            let transaction = Recovered::new_unchecked(TxEnvelope::Eip8141(payload), sender);
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                &sender,
                AccountInfo::default()
                    .with_code(Bytecode::new_legacy(Bytes::copy_from_slice(code))),
            );
            db.insert_account_info(
                &suffix,
                AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0xfe]))),
            );
            let mut evm = Evm::<BaseEvmTypes>::new(
                SpecId::BOGOTA,
                BlockEnvExt::default(),
                ethereum_tx_registry(SpecId::BOGOTA),
                db,
                Precompiles::base(SpecId::BOGOTA),
            );
            evm.set_inspector(FrameValidationInspector::new(sender, policy));
            let result = evm.validate_frame_prefix(&transaction, prefix_end);
            if expected_error.is_none() {
                assert!(result.unwrap().sender_approved);
            } else {
                assert_eq!(
                    result.unwrap_err(),
                    HandlerError::InvalidFrameTransaction(FrameTransactionError::VerifyFrameFailed)
                );
            }
            let inspector = evm.clear_inspector_as::<FrameValidationInspector>().unwrap();
            assert_eq!(inspector.error(), expected_error);
            assert_eq!(evm.state_mut().account(&sender).unwrap().nonce(), 0);
            assert_eq!(inspector.dependencies().code, vec![sender]);
        }
    }

    #[test]
    fn immutable_code_may_contain_self_delegation() {
        let sender = Address::repeat_byte(1);
        let helper = Address::repeat_byte(2);
        for (bytes, spec) in [
            (vec![op::SETSELFDELEGATE], SpecId::BOGOTA),
            (vec![op::STOP, op::SETSELFDELEGATE], SpecId::BOGOTA),
            (vec![op::PUSH1, op::SETSELFDELEGATE, op::STOP], SpecId::BOGOTA),
            (vec![op::PUSH32, op::SETSELFDELEGATE], SpecId::BOGOTA),
            (vec![op::PUSH1, 0, op::SETSELFDELEGATE], SpecId::BOGOTA),
            (vec![op::STOP, op::SETSELFDELEGATE], SpecId::AMSTERDAM),
        ] {
            for (address, entry) in
                [(sender, true), (sender, false), (helper, true), (helper, false)]
            {
                let mut db = InMemoryDB::default();
                db.insert_account_info(
                    &address,
                    AccountInfo::default().with_code(Bytecode::new_legacy(bytes.clone().into())),
                );
                let mut evm = Evm::<BaseEvmTypes>::new(
                    spec,
                    BlockEnvExt::default(),
                    ethereum_tx_registry(spec),
                    db,
                    Precompiles::base(spec),
                );
                for proof in [false, true] {
                    let mut inspector = FrameValidationInspector::new(sender, policy());
                    inspector.current_proof = proof;
                    assert!(inspector.check_code(&mut evm, address, false, entry));
                    assert_eq!(inspector.error(), None);
                    assert_eq!(inspector.dependencies().code, vec![address]);
                }
            }
        }
    }

    #[test]
    fn delegated_wallet_can_keep_rotation_code_outside_its_validation_path() {
        let sender = Address::repeat_byte(1);
        let helper = Address::repeat_byte(2);
        for code in [Bytecode::new_eip7702(helper), Bytecode::new_eip7851(helper)] {
            let mut db = InMemoryDB::default();
            db.insert_account_info(&sender, AccountInfo::default().with_code(code));
            db.insert_account_info(
                &helper,
                AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[
                    op::PUSH1,
                    3,
                    op::PUSH0,
                    op::PUSH0,
                    op::APPROVE,
                    op::SETSELFDELEGATE,
                ]))),
            );
            let mut evm = Evm::<BaseEvmTypes>::new(
                SpecId::BOGOTA,
                BlockEnvExt::default(),
                ethereum_tx_registry(SpecId::BOGOTA),
                db,
                Precompiles::base(SpecId::BOGOTA),
            );
            let payload = TxEip8141 {
                chain_id: 1,
                sender,
                frames: vec![Frame {
                    mode: FrameMode::Verify,
                    flags: 3,
                    limits: FrameLimits { execution: 10_000, state: 0 },
                    ..Default::default()
                }],
                ..Default::default()
            };
            let policy = FrameValidationPolicy::new(&payload).unwrap();
            evm.set_inspector(FrameValidationInspector::new(sender, policy));
            let tx = Recovered::new_unchecked(TxEnvelope::Eip8141(payload), sender);
            assert!(evm.validate_frame_prefix(&tx, 1).unwrap().sender_approved);
            let inspector = evm.clear_inspector_as::<FrameValidationInspector>().unwrap();
            assert_eq!(inspector.error(), None);
            assert_eq!(inspector.dependencies().code, vec![sender, helper]);
        }
    }

    #[test]
    fn delegated_execution_keeps_immutable_helper_dependencies() {
        let sender = Address::repeat_byte(1);
        let helper = Address::repeat_byte(2);
        for opcode in [op::DELEGATECALL, op::CALLCODE] {
            for code in [
                vec![op::STOP, opcode],
                vec![op::PUSH1, opcode, op::STOP],
                vec![op::PUSH32, opcode],
            ] {
                let mut db = InMemoryDB::default();
                db.insert_account_info(
                    &helper,
                    AccountInfo::default().with_code(Bytecode::new_legacy(code.into())),
                );
                let mut evm = Evm::<BaseEvmTypes>::new(
                    SpecId::BOGOTA,
                    BlockEnvExt::default(),
                    ethereum_tx_registry(SpecId::BOGOTA),
                    db,
                    Precompiles::base(SpecId::BOGOTA),
                );
                let mut inspector = FrameValidationInspector::new(sender, policy());
                for _ in 0..2 {
                    assert!(inspector.check_code(&mut evm, helper, false, false));
                }
                assert_eq!(inspector.dependencies().code, vec![helper]);
            }
        }
    }

    #[test]
    fn prefix_results_share_approval_budget_and_expiry_checks() {
        let mut inspector = FrameValidationInspector::new(Address::ZERO, policy());
        let mut result = FrameValidationResult {
            payer: Address::ZERO,
            max_cost: U256::ONE,
            prefix_end: 1,
            sender_approved: true,
            execution_gas: 10_000,
            state_gas: 0,
        };
        assert_eq!(inspector.validate_result(&result, 10), Ok(()));
        result.sender_approved = false;
        assert_eq!(
            inspector.validate_result(&result, 10),
            Err("validation prefix did not grant the required approvals")
        );
        result.sender_approved = true;
        result.execution_gas += 1;
        assert_eq!(
            inspector.validate_result(&result, 10),
            Err("validation prefix exceeded its declared execution-gas budget")
        );
        result.execution_gas -= 1;
        result.state_gas = 1;
        assert_eq!(
            inspector.validate_result(&result, 10),
            Err("validation prefix exceeded its declared state-gas budget")
        );
        result.state_gas = 0;
        inspector.expiry = Some(9);
        assert_eq!(inspector.validate_result(&result, 10), Err("frame transaction expired"));
        inspector.error = Some("validation opcode is forbidden");
        assert_eq!(inspector.validate_result(&result, 10), Err("validation opcode is forbidden"));
    }

    #[test]
    fn recovered_signers_track_code_permission_independently_of_digest() {
        let sender = Address::repeat_byte(1);
        let signer = Address::repeat_byte(2);
        let hash = B256::repeat_byte(4);
        let mut inspector = FrameValidationInspector::new(sender, policy());
        <FrameValidationInspector as Inspector<BaseEvmTypes>>::ecrecover(
            &mut inspector,
            sender,
            hash,
            true,
        );
        <FrameValidationInspector as Inspector<BaseEvmTypes>>::ecrecover(
            &mut inspector,
            signer,
            hash,
            true,
        );
        <FrameValidationInspector as Inspector<BaseEvmTypes>>::ecrecover(
            &mut inspector,
            signer,
            B256::ZERO,
            true,
        );
        assert_eq!(
            inspector.dependencies().signers,
            vec![FrameSignerDependency { address: signer, permitted: true }]
        );
    }

    #[test]
    fn sponsored_prefix_executes_but_is_not_publicly_admitted() {
        let sender = Address::repeat_byte(1);
        let paymaster = Address::repeat_byte(2);
        let mut payload = TxEip8141 {
            chain_id: 1,
            sender,
            frames: vec![
                Frame {
                    mode: FrameMode::Verify,
                    flags: 2,
                    limits: FrameLimits { execution: 10_000, state: 0 },
                    ..Default::default()
                },
                Frame {
                    mode: FrameMode::Verify,
                    flags: 1,
                    target: paymaster.into(),
                    limits: FrameLimits { execution: 30_000, state: 0 },
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        payload.fees.max_fee = U256::from(3);
        assert_eq!(FrameValidationPolicy::new(&payload), Err("unrecognized validation prefix"));
        let transaction = Recovered::new_unchecked(TxEnvelope::Eip8141(payload), sender);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &sender,
            AccountInfo::default()
                .with_code(Bytecode::new_raw(alloy_primitives::bytes!("60025f5faa"))),
        );
        db.insert_account_info(
            &paymaster,
            AccountInfo::default()
                .with_balance(U256::from(10))
                .with_code(Bytecode::new_raw(alloy_primitives::bytes!("60015f5faa"))),
        );
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::BOGOTA,
            BlockEnvExt::default(),
            ethereum_tx_registry(SpecId::BOGOTA),
            db,
            Precompiles::base(SpecId::BOGOTA),
        );
        assert_eq!(evm.validate_frame_prefix(&transaction, 2).unwrap().payer, paymaster);
    }
}
