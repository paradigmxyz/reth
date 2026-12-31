//! Structural public-mempool policy for EIP-8141 validation prefixes.

use super::constants::MAX_VERIFY_GAS;
use alloy_consensus::TxEip8141;
use alloy_eips::eip8141::{is_protocol_verifier, Frame, FrameMode, MAX_VERIFY_STATE_GAS};
use alloy_primitives::Address;

/// The structurally recognized public-mempool validation prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameValidationPolicy {
    /// Exclusive end of the validation prefix in `tx.frames`.
    pub prefix_end: usize,
    /// Index of the optional canonical expiry frame.
    pub expiry_index: Option<usize>,
    /// Sum of execution gas limits in the prefix.
    pub declared_execution_gas: u64,
    /// Sum of state gas limits in the prefix.
    pub state_gas: u64,
}

impl FrameValidationPolicy {
    /// Recognizes a sender-paid prefix with optional proofs and expiry.
    ///
    /// This is deliberately structural: approval success and receipt semantics are checked by
    /// execution later, and are not inferred from frame flags here.
    pub fn new(tx: &TxEip8141) -> Result<Self, &'static str> {
        Self::with_max_verify_gas(tx, MAX_VERIFY_GAS)
    }

    /// Recognizes a public prefix using a node cap bounded by the devnet admission limit.
    pub fn with_max_verify_gas(tx: &TxEip8141, max_verify_gas: u64) -> Result<Self, &'static str> {
        if tx.frames.len() > alloy_eips::eip8141::MAX_FRAMES {
            return Err("too many frames");
        }
        let max_verify_gas = max_verify_gas.min(MAX_VERIFY_GAS);
        let mut start = alloy_eips::eip8141::validate_proof_prefix(&tx.frames)
            .map_err(|_| "invalid proof frame prefix")?;
        if !tx.frames[..start]
            .iter()
            .all(|frame| frame.target_address().is_some_and(is_protocol_verifier))
        {
            return Err("proof frame must target a protocol verifier");
        }
        let expiry_index = if tx.frames.get(start).is_some_and(Frame::is_expiry_verifier) {
            let frame = &tx.frames[start];
            if !frame.has_valid_expiry_verifier_fields() {
                return Err("invalid expiry verifier frame");
            }
            let index = start;
            start += 1;
            Some(index)
        } else {
            None
        };

        if !tx.frames.get(start).is_some_and(|frame| is_sender_verify(frame, tx.sender)) {
            return Err("unrecognized validation prefix");
        }

        let prefix_end = start + 1;
        if tx.frames[prefix_end..].iter().any(|frame| frame.mode == FrameMode::Verify) {
            return Err("verify frame after validation prefix");
        }

        let mut declared_execution_gas: u64 = 0;
        let mut state_gas: u64 = 0;
        for frame in &tx.frames[..prefix_end] {
            declared_execution_gas = declared_execution_gas
                .checked_add(frame.limits.execution)
                .ok_or("execution gas overflows u64")?;
            state_gas =
                state_gas.checked_add(frame.limits.state).ok_or("state gas overflows u64")?;
        }
        if declared_execution_gas > max_verify_gas {
            return Err("verification gas budget exceeded");
        }
        if state_gas > MAX_VERIFY_STATE_GAS {
            return Err("state gas budget exceeded");
        }

        Ok(Self { prefix_end, expiry_index, declared_execution_gas, state_gas })
    }
}

fn is_sender_verify(frame: &Frame, sender: Address) -> bool {
    frame.mode == FrameMode::Verify &&
        frame.flags == 3 &&
        frame.target_address().is_none_or(|target| target == sender)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip8141::{
        FrameAddress, FrameLimits, EXPIRY_DATA_LENGTH, EXPIRY_VERIFIER, LEANSPHINCS_VERIFIER,
        SECP256K1_VERIFIER,
    };
    use alloy_primitives::{Bytes, U256};

    fn frame(mode: FrameMode, flags: u8, target: FrameAddress) -> Frame {
        Frame {
            mode,
            flags,
            target,
            limits: FrameLimits { execution: 10, state: 20 },
            value: U256::ZERO,
            data: Bytes::new(),
        }
    }

    fn tx(frames: Vec<Frame>) -> TxEip8141 {
        TxEip8141 { sender: Address::repeat_byte(0x11), frames, ..Default::default() }
    }

    fn sender() -> FrameAddress {
        Address::repeat_byte(0x11).into()
    }

    fn expiry_frame() -> Frame {
        let mut expiry = frame(FrameMode::Verify, 0, EXPIRY_VERIFIER.into());
        expiry.data = Bytes::from(vec![0; EXPIRY_DATA_LENGTH]);
        expiry.limits.state = 0;
        expiry
    }

    #[test]
    fn admits_only_sender_paid_verification_without_deployment() {
        let s = sender();
        let cases = [
            (vec![frame(FrameMode::Verify, 3, s)], Ok(1)),
            (
                vec![
                    frame(FrameMode::Default, 0, FrameAddress::default()),
                    frame(FrameMode::Verify, 3, s),
                ],
                Err("unrecognized validation prefix"),
            ),
            (
                vec![
                    frame(FrameMode::Verify, 2, s),
                    frame(FrameMode::Verify, 1, FrameAddress::default()),
                ],
                Err("unrecognized validation prefix"),
            ),
            (
                vec![
                    frame(FrameMode::Default, 0, FrameAddress::default()),
                    frame(FrameMode::Verify, 2, s),
                    frame(FrameMode::Verify, 1, FrameAddress::default()),
                ],
                Err("unrecognized validation prefix"),
            ),
        ];
        for (frames, expected) in cases {
            assert_eq!(FrameValidationPolicy::new(&tx(frames)).map(|p| p.prefix_end), expected);
        }
    }

    #[test]
    fn proof_frames_must_target_protocol_verifiers() {
        let contract = Address::repeat_byte(0x22);
        let not_protocol = Err("proof frame must target a protocol verifier");
        for (targets, expected) in [
            (vec![SECP256K1_VERIFIER], Ok(2)),
            (vec![LEANSPHINCS_VERIFIER], Ok(2)),
            (vec![SECP256K1_VERIFIER, LEANSPHINCS_VERIFIER], Ok(3)),
            (vec![contract], not_protocol),
            (vec![SECP256K1_VERIFIER, contract], not_protocol),
        ] {
            let mut frames = targets
                .into_iter()
                .map(|target| {
                    let mut proof = frame(FrameMode::Proof, 0, target.into());
                    proof.limits.state = 0;
                    proof.data = Bytes::from([&[32, 32][..], &[1; 64]].concat());
                    proof
                })
                .collect::<Vec<_>>();
            frames.push(frame(FrameMode::Verify, 3, sender()));
            let t = tx(frames);
            assert_eq!(FrameValidationPolicy::new(&t).map(|p| p.prefix_end), expected);
        }
    }

    #[test]
    fn expiry_and_suffix_rules() {
        let expiry = expiry_frame();
        let s = sender();
        let mut t = tx(vec![expiry, frame(FrameMode::Verify, 3, s)]);
        let p = FrameValidationPolicy::new(&t).unwrap();
        assert_eq!(p.expiry_index, Some(0));
        t.frames[0].limits.execution = MAX_VERIFY_GAS;
        assert_eq!(FrameValidationPolicy::new(&t), Err("verification gas budget exceeded"));
        t.frames.push(frame(FrameMode::Verify, 0, FrameAddress::default()));
        assert_eq!(FrameValidationPolicy::new(&t), Err("verify frame after validation prefix"));
    }

    #[test]
    fn rejects_invalid_shape_and_budgets_without_overflow() {
        let s = sender();
        for bad in [
            vec![frame(FrameMode::Verify, 7, s)],
            vec![frame(FrameMode::Verify, 3, Address::repeat_byte(0x22).into())],
            vec![frame(FrameMode::Verify, 2, s)],
        ] {
            assert!(FrameValidationPolicy::new(&tx(bad)).is_err());
        }
        assert!(FrameValidationPolicy::new(&tx(vec![
            frame(FrameMode::Verify, 3, s),
            frame(FrameMode::Default, 0, FrameAddress::default()),
        ]))
        .is_ok());
        let mut t = tx(vec![frame(FrameMode::Verify, 3, s)]);
        t.frames[0].limits.execution = MAX_VERIFY_GAS + 1;
        assert!(FrameValidationPolicy::new(&t).is_err());
        t.frames[0].limits.execution = u64::MAX;
        assert!(FrameValidationPolicy::new(&t).is_err());
        t.frames[0].limits.execution = 10;
        t.frames[0].limits.state = MAX_VERIFY_STATE_GAS + 1;
        assert!(FrameValidationPolicy::new(&t).is_err());
    }

    #[test]
    fn configured_public_validation_gas_cannot_exceed_the_devnet_cap() {
        let mut transaction = tx(vec![frame(FrameMode::Verify, 3, sender())]);
        transaction.frames[0].limits.execution = 100_000;
        assert!(FrameValidationPolicy::new(&transaction).is_ok());
        assert!(FrameValidationPolicy::with_max_verify_gas(&transaction, MAX_VERIFY_GAS).is_ok());
        assert!(
            FrameValidationPolicy::with_max_verify_gas(&transaction, MAX_VERIFY_GAS + 1).is_ok()
        );
        assert_eq!(
            FrameValidationPolicy::with_max_verify_gas(&transaction, MAX_VERIFY_GAS - 1),
            Err("verification gas budget exceeded")
        );
        transaction.frames[0].limits.execution += 1;
        assert_eq!(
            FrameValidationPolicy::new(&transaction),
            Err("verification gas budget exceeded")
        );
        assert_eq!(
            FrameValidationPolicy::with_max_verify_gas(&transaction, u64::MAX),
            Err("verification gas budget exceeded")
        );
    }
}
