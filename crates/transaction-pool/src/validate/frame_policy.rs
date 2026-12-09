//! Structural public-mempool policy for EIP-8141 validation prefixes.

use super::constants::MAX_VERIFY_GAS;
use alloy_consensus::TxEip8141;
use alloy_eips::eip8141::{Frame, FrameMode, MAX_VERIFY_STATE_GAS};
use alloy_primitives::Address;

/// The structurally recognized public-mempool validation prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameValidationPolicy {
    /// Exclusive end of the validation prefix in `tx.frames`.
    pub prefix_end: usize,
    /// Index of the optional deploy frame.
    pub deploy_index: Option<usize>,
    /// Index of the optional canonical expiry frame.
    pub expiry_index: Option<usize>,
    /// Sum of execution gas limits in the prefix.
    pub declared_execution_gas: u64,
    /// Sum of state gas limits in the prefix.
    pub state_gas: u64,
}

impl FrameValidationPolicy {
    /// Recognizes one of the four public validation-prefix shapes.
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

        let rest = &tx.frames[start..];
        let (prefix_len, deploy_index) = match rest {
            [self_verify, ..] if is_sender_verify(self_verify, tx.sender, 3) => (1, None),
            [deploy, self_verify, ..]
                if is_deploy(deploy) && is_sender_verify(self_verify, tx.sender, 3) =>
            {
                (2, Some(start))
            }
            [only, pay, ..] if is_sender_verify(only, tx.sender, 2) && is_pay(pay) => (2, None),
            [deploy, only, pay, ..]
                if is_deploy(deploy) && is_sender_verify(only, tx.sender, 2) && is_pay(pay) =>
            {
                (3, Some(start))
            }
            _ => return Err("unrecognized validation prefix"),
        };

        let prefix_end = start + prefix_len;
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

        Ok(Self { prefix_end, deploy_index, expiry_index, declared_execution_gas, state_gas })
    }
}

fn is_deploy(frame: &Frame) -> bool {
    frame.mode == FrameMode::Default && frame.flags == 0
}

fn is_sender_verify(frame: &Frame, sender: Address, flags: u8) -> bool {
    frame.mode == FrameMode::Verify &&
        frame.flags == flags &&
        frame.target_address().is_none_or(|target| target == sender)
}

fn is_pay(frame: &Frame) -> bool {
    frame.mode == FrameMode::Verify && frame.flags == 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip8141::{FrameAddress, FrameLimits, EXPIRY_DATA_LENGTH, EXPIRY_VERIFIER};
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
    fn recognizes_all_four_shapes() {
        let s = sender();
        let cases = [
            (vec![frame(FrameMode::Verify, 3, s)], 1),
            (
                vec![
                    frame(FrameMode::Default, 0, FrameAddress::default()),
                    frame(FrameMode::Verify, 3, s),
                ],
                2,
            ),
            (
                vec![
                    frame(FrameMode::Verify, 2, s),
                    frame(FrameMode::Verify, 1, FrameAddress::default()),
                ],
                2,
            ),
            (
                vec![
                    frame(FrameMode::Default, 0, FrameAddress::default()),
                    frame(FrameMode::Verify, 2, s),
                    frame(FrameMode::Verify, 1, FrameAddress::default()),
                ],
                3,
            ),
        ];
        for (frames, expected) in cases {
            assert_eq!(FrameValidationPolicy::new(&tx(frames)).unwrap().prefix_end, expected);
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
        transaction.frames[0].limits.execution = MAX_VERIFY_GAS;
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
            FrameValidationPolicy::with_max_verify_gas(&transaction, u64::MAX),
            Err("verification gas budget exceeded")
        );
    }

    #[test]
    fn validation_respects_the_devnet_verify_gas_cap() {
        let mut transaction = tx(vec![frame(FrameMode::Verify, 3, sender())]);
        transaction.frames[0].limits.execution = 100_000;
        assert!(FrameValidationPolicy::new(&transaction).is_ok());
        transaction.frames[0].limits.execution = 100_001;
        assert_eq!(
            FrameValidationPolicy::new(&transaction),
            Err("verification gas budget exceeded")
        );
    }
}
