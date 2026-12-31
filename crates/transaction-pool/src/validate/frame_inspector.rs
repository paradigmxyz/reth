//! Public frame-prefix trace restrictions. This inspector never warms EVM state.

use super::{
    frame_policy::FrameValidationPolicy,
    frame_state::{FrameDependencies, FrameSignerDependency},
};
use alloy_eips::eip8141::{
    is_protocol_verifier, Frame, FrameReceipt, FrameStatus, DEFAULT_ACCOUNT,
    DEFAULT_ACCOUNT_KEY_SLOT, EXPIRY_VERIFIER, EXPIRY_VERIFIER_RUNTIME,
};
use alloy_primitives::{Address, Bytes, B256, KECCAK256_EMPTY, U256};
use evm2::{
    constants::FRAMEPARAM_EXECUTION_GAS_USED,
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
    error: Option<&'static str>,
    database_error: Option<DatabaseError>,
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
            error: None,
            database_error: None,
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

    /// Returns the canonical expiry deadline, if representable as a block timestamp.
    pub const fn expiry(&self) -> Option<u64> {
        self.expiry
    }

    /// Returns the code, storage and signer dependencies observed while executing the prefix.
    pub fn dependencies(&self) -> FrameDependencies {
        FrameDependencies {
            code: self.code.iter().copied().collect(),
            storage: self.storage.iter().copied().collect(),
            signers: self.signers.iter().copied().collect(),
            ..Default::default()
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
        if host.precompiles().contains(&address) {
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
        if sender_entry && code.eip7702_address() == Some(DEFAULT_ACCOUNT) {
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
        let target = frame.target_address().unwrap_or(self.sender);
        if !host.precompiles().contains(&target) && !is_protocol_verifier(target) {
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
        _: &mut Evm<'_, T>,
    ) {
        if receipt.status != FrameStatus::Success {
            self.reject("validation prefix frame failed");
        }
        self.keyed_default_account = None;
        self.current_frame = None;
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let opcode = interp.opcode();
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
            0x42 if !expiry_timestamp => self.reject("TIMESTAMP outside canonical expiry verifier"),
            0x4b => self.reject("SLOTNUM in validation prefix"),
            op::GAS
                if interp.original_bytecode_slice().get(interp.pc() + 1) !=
                    Some(&op::STATICCALL) =>
            {
                self.reject("GAS must immediately precede a STATICCALL")
            }
            0xf0 | 0xf5 | 0xf6 | op::SETSELFDELEGATE => {
                self.reject("code installation in validation prefix")
            }
            0x55 => self.reject("storage write in validation prefix"),
            0x54 => {
                if address != self.sender {
                    self.reject("validation accessed storage outside sender")
                } else if let Some(slot) = interp.stack().peek(0) {
                    self.storage.insert((address, slot));
                }
            }
            op::EXTCODESIZE | op::EXTCODECOPY | op::EXTCODEHASH => {
                self.reject("account code read in validation prefix")
            }
            op::CALL | op::CALLCODE | op::DELEGATECALL => {
                self.reject("call other than STATICCALL in validation prefix")
            }
            // Checked here because a call that fails early never reaches `call`.
            op::STATICCALL => {
                if let Some(target) = interp.stack().peek(1) &&
                    !interp.host().is_pure_precompile(&Address::from_word(target.into()))
                {
                    self.reject("STATICCALL to other than a stateless precompile")
                }
            }
            op::FRAMEPARAM
                if interp.stack().peek(1) == Some(U256::from(FRAMEPARAM_EXECUTION_GAS_USED)) =>
            {
                self.reject("execution gas used read in validation prefix")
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
        precompiles::{SECP256K1_ECRECOVER, SHA256},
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
            expiry_index: None,
            declared_execution_gas: 10_000,
            state_gas: 0,
        }
    }

    // Runs `code` followed by an approval as the sender's VERIFY frame, after an expiry frame.
    fn wallet_error(code: &[u8]) -> Option<&'static str> {
        let sender = Address::repeat_byte(1);
        let payload = TxEip8141 {
            chain_id: 1,
            sender,
            frames: vec![
                Frame {
                    mode: FrameMode::Verify,
                    target: EXPIRY_VERIFIER.into(),
                    limits: FrameLimits { execution: 10_000, state: 0 },
                    data: Bytes::from(vec![0xff; 8]),
                    ..Default::default()
                },
                Frame {
                    mode: FrameMode::Verify,
                    flags: 3,
                    limits: FrameLimits { execution: 50_000, state: 0 },
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut db = InMemoryDB::default();
        let wallet = [code, &[op::PUSH1, 3, op::PUSH0, op::PUSH0, op::APPROVE]].concat();
        for (address, code) in [
            (sender, wallet),
            (Address::repeat_byte(2), vec![op::STOP]),
            (EXPIRY_VERIFIER, EXPIRY_VERIFIER_RUNTIME.to_vec()),
        ] {
            db.insert_account_info(
                &address,
                AccountInfo::default().with_code(Bytecode::new_legacy(code.into())),
            );
        }
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::BOGOTA,
            BlockEnvExt::default(),
            ethereum_tx_registry(SpecId::BOGOTA),
            db,
            Precompiles::base(SpecId::BOGOTA),
        );
        let policy = FrameValidationPolicy::new(&payload).unwrap();
        evm.set_inspector(FrameValidationInspector::new(sender, policy));
        let tx = Recovered::new_unchecked(TxEnvelope::Eip8141(payload), sender);
        let approved = evm.validate_frame_prefix(&tx, 2).is_ok_and(|result| result.sender_approved);
        let error = evm.clear_inspector_as::<FrameValidationInspector>().unwrap().error();
        assert_eq!(approved, error.is_none());
        error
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
    fn rejects_environment_reads_and_requires_immediate_staticcall_after_gas() {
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
            0xf0,
            0xf5,
            0xf6,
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
                0xf0 | 0xf5 | 0xf6 | op::SETSELFDELEGATE => {
                    "code installation in validation prefix"
                }
                _ => "banned opcode in validation prefix",
            };
            assert_eq!(inspector.error(), Some(reason), "opcode {opcode:#x}");
            assert_eq!(interp.result(), Err(InstrStop::Revert));
        }
        for (next, expected) in [
            (op::STATICCALL, None),
            (op::CALL, Some("GAS must immediately precede a STATICCALL")),
            (op::CALLCODE, Some("GAS must immediately precede a STATICCALL")),
            (op::DELEGATECALL, Some("GAS must immediately precede a STATICCALL")),
            (op::POP, Some("GAS must immediately precede a STATICCALL")),
        ] {
            let mut inspector = FrameValidationInspector::new(Address::ZERO, policy());
            let message = Message::<BaseEvmTypes> {
                code: Bytecode::new_legacy(Bytes::from(vec![0x5a, next])),
                ..Default::default()
            };
            let mut interp = Interpreter::<BaseEvmTypes>::new(&message);
            inspector.step(&mut interp);
            assert_eq!(inspector.error(), expected, "next {next:#x}");
        }
    }

    #[test]
    fn sender_verification_only_calls_stateless_precompiles() {
        let sha256 = SHA256::<BaseEvmTypes>().address();
        let ecrecover = SECP256K1_ECRECOVER::<BaseEvmTypes>().address();
        let contract = Address::repeat_byte(2);
        let call = |opcode, target: Address| {
            // CALL and CALLCODE take a zero value as a fifth zero operand.
            let mut code = vec![op::PUSH0; if opcode < op::DELEGATECALL { 5 } else { 4 }];
            code.push(op::PUSH20);
            code.extend_from_slice(target.as_slice());
            code.extend([op::PUSH2, 0x03, 0xe8, opcode, op::POP]);
            code
        };
        let mut staticcall_with_gas = vec![op::PUSH0; 4];
        staticcall_with_gas.extend([op::PUSH1, 2, op::GAS, op::STATICCALL, op::POP]);

        let other_call = Some("call other than STATICCALL in validation prefix");
        let target = Some("STATICCALL to other than a stateless precompile");
        let code_read = Some("account code read in validation prefix");
        for (code, expected) in [
            (vec![], None),
            (staticcall_with_gas, None),
            (call(op::STATICCALL, sha256), None),
            (call(op::STATICCALL, contract), target),
            (call(op::STATICCALL, ecrecover), target),
            (call(op::CALL, sha256), other_call),
            (call(op::CALLCODE, sha256), other_call),
            (call(op::DELEGATECALL, sha256), other_call),
            (vec![op::ADDRESS, op::EXTCODESIZE, op::POP], code_read),
            (vec![op::ADDRESS, op::EXTCODEHASH, op::POP], code_read),
            (vec![op::PUSH0, op::PUSH0, op::PUSH0, op::ADDRESS, op::EXTCODECOPY], code_read),
            // Selector 1 reads the execution gas limit of the completed expiry frame.
            (vec![op::PUSH1, 1, op::PUSH0, op::FRAMEPARAM, op::POP], None),
            (
                vec![op::PUSH1, 0x0a, op::PUSH0, op::FRAMEPARAM, op::POP],
                Some("execution gas used read in validation prefix"),
            ),
        ] {
            assert_eq!(wallet_error(&code), expected, "code {code:02x?}");
        }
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
    fn only_sender_storage_reads_are_allowed() {
        let sender = Address::repeat_byte(1);
        for (address, opcode, expected) in [
            (sender, 0x54, None),
            (Address::ZERO, 0x54, Some("validation accessed storage outside sender")),
            (sender, 0x55, Some("storage write in validation prefix")),
        ] {
            let mut inspector = FrameValidationInspector::new(sender, policy());
            let message = Message::<BaseEvmTypes> {
                destination: address,
                code: Bytecode::new_legacy(Bytes::from(vec![opcode])),
                ..Default::default()
            };
            let mut interp = Interpreter::<BaseEvmTypes>::new(&message);
            interp.stack_mut().push(U256::from(7)).unwrap();
            inspector.step(&mut interp);
            assert_eq!(inspector.error(), expected);
            if expected.is_none() {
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
                let mut inspector = FrameValidationInspector::new(sender, policy());
                assert!(inspector.check_code(&mut evm, address, false, entry));
                assert_eq!(inspector.error(), None);
                assert_eq!(inspector.dependencies().code, vec![address]);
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
