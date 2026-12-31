//! An abstraction over ethereum signers.

use alloy_dyn_abi::TypedData;
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{map::AddressMap, Address, Signature, B256};
use alloy_signer::SignerSync;
use alloy_signer_local::{coins_bip39::English, MnemonicBuilder, PrivateKeySigner};
use reth_rpc_convert::{SignTxRequestError, SignableTxRequest};
use reth_rpc_eth_api::helpers::{signer::Result, EthSigner};
use reth_rpc_eth_types::SignError;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Holds developer keys
#[derive(Debug, Clone)]
pub struct DevSigner {
    addresses: Vec<Address>,
    accounts: AddressMap<PrivateKeySigner>,
    /// Shared by all clones of this signer, see [`EthSigner::nonce_lock`].
    nonce_lock: Arc<Mutex<()>>,
}

impl DevSigner {
    /// Generates provided number of random dev signers
    /// which satisfy [`EthSigner`] trait
    pub fn random_signers<T: Decodable2718, TxReq: SignableTxRequest<T>>(
        num: u32,
    ) -> Vec<Box<dyn EthSigner<T, TxReq> + 'static>> {
        let mut signers = Vec::with_capacity(num as usize);
        for _ in 0..num {
            let sk = PrivateKeySigner::random();

            let address = sk.address();
            let addresses = vec![address];

            let accounts = AddressMap::from_iter([(address, sk)]);
            signers.push(Box::new(Self { addresses, accounts, nonce_lock: Default::default() })
                as Box<dyn EthSigner<T, TxReq>>);
        }
        signers
    }

    /// Generates dev signers deterministically from a fixed mnemonic.
    /// Uses the Ethereum derivation path: `m/44'/60'/0'/0/{index}`
    pub fn from_mnemonic<T: Decodable2718, TxReq: SignableTxRequest<T>>(
        mnemonic: &str,
        num: u32,
    ) -> Vec<Box<dyn EthSigner<T, TxReq> + 'static>> {
        let mut signers = Vec::with_capacity(num as usize);

        for i in 0..num {
            let sk = MnemonicBuilder::<English>::default()
                .phrase(mnemonic)
                .index(i)
                .expect("invalid derivation path")
                .build()
                .expect("failed to build signer from mnemonic");

            let address = sk.address();
            let addresses = vec![address];
            let accounts = AddressMap::from_iter([(address, sk)]);

            signers.push(Box::new(Self { addresses, accounts, nonce_lock: Default::default() })
                as Box<dyn EthSigner<T, TxReq>>);
        }

        signers
    }

    fn get_key(&self, account: Address) -> Result<&PrivateKeySigner> {
        self.accounts.get(&account).ok_or(SignError::NoAccount)
    }

    fn sign_hash(&self, hash: B256, account: Address) -> Result<Signature> {
        let signature = self.get_key(account)?.sign_hash_sync(&hash);
        signature.map_err(|_| SignError::CouldNotSign)
    }
}

#[async_trait::async_trait]
impl<T: Decodable2718, TxReq: SignableTxRequest<T>> EthSigner<T, TxReq> for DevSigner {
    fn accounts(&self) -> Vec<Address> {
        self.addresses.clone()
    }

    fn is_signer_for(&self, addr: &Address) -> bool {
        self.accounts.contains_key(addr)
    }

    async fn sign(&self, address: Address, message: &[u8]) -> Result<Signature> {
        self.get_key(address)?.sign_message_sync(message).map_err(|_| SignError::CouldNotSign)
    }

    async fn sign_transaction(&self, request: TxReq, address: &Address) -> Result<T> {
        // create local signer wallet from signing key
        let signer = self.accounts.get(address).ok_or(SignError::NoAccount)?.clone();

        // build and sign transaction with signer
        let tx = request.try_build_and_sign(&signer).await.map_err(|error| match error {
            SignTxRequestError::UnsupportedFrameProof(message) => {
                SignError::UnsupportedFrameProof(message)
            }
            _ => SignError::InvalidTransactionRequest,
        })?;

        Ok(tx)
    }

    fn sign_typed_data(&self, address: Address, payload: &TypedData) -> Result<Signature> {
        let encoded = payload.eip712_signing_hash().map_err(|_| SignError::InvalidTypedData)?;
        self.sign_hash(encoded, address)
    }

    fn nonce_lock(&self) -> Option<Arc<Mutex<()>>> {
        Some(self.nonce_lock.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Transaction;
    use alloy_eips::eip8141::{
        Frame, FrameLimits, FrameMode, LEANSPHINCS_VERIFIER, SECP256K1_VERIFIER,
    };
    use alloy_primitives::{Bytes, TxKind, U256};
    use alloy_rpc_types_eth::{TransactionInput, TransactionRequest};
    use evm2::{interpreter::GasTracker, precompiles::frame_verifiers};
    use reth_ethereum_primitives::TransactionSigned;

    fn build_signer() -> DevSigner {
        let signer: PrivateKeySigner =
            "4646464646464646464646464646464646464646464646464646464646464646".parse().unwrap();
        let address = signer.address();
        let accounts = AddressMap::from_iter([(address, signer)]);
        let addresses = vec![address];
        DevSigner { addresses, accounts, nonce_lock: Default::default() }
    }

    #[reth_concurrency::test]
    async fn test_sign_type_data() {
        let eip_712_example = r#"{
            "types": {
            "EIP712Domain": [
                {
                    "name": "name",
                    "type": "string"
                },
                {
                    "name": "version",
                    "type": "string"
                },
                {
                    "name": "chainId",
                    "type": "uint256"
                },
                {
                    "name": "verifyingContract",
                    "type": "address"
                }
            ],
            "Person": [
                {
                    "name": "name",
                    "type": "string"
                },
                {
                    "name": "wallet",
                    "type": "address"
                }
            ],
            "Mail": [
                {
                    "name": "from",
                    "type": "Person"
                },
                {
                    "name": "to",
                    "type": "Person"
                },
                {
                    "name": "contents",
                    "type": "string"
                }
            ]
        },
        "primaryType": "Mail",
        "domain": {
            "name": "Ether Mail",
            "version": "1",
            "chainId": 1,
            "verifyingContract": "0xCcCCccccCCCCcCCCCCCcCcCccCcCCCcCcccccccC"
        },
        "message": {
            "from": {
                "name": "Cow",
                "wallet": "0xCD2a3d9F938E13CD947Ec05AbC7FE734Df8DD826"
            },
            "to": {
                "name": "Bob",
                "wallet": "0xbBbBBBBbbBBBbbbBbbBbbbbBBbBbbbbBbBbbBBbB"
            },
            "contents": "Hello, Bob!"
        }
        }"#;
        let data: TypedData = serde_json::from_str(eip_712_example).unwrap();
        let signer = build_signer();
        let from = *signer.addresses.first().unwrap();
        let sig = EthSigner::<reth_ethereum_primitives::TransactionSigned>::sign_typed_data(
            &signer, from, &data,
        )
        .unwrap();
        let expected = Signature::new(
            U256::from_str_radix(
                "5318aee9942b84885761bb20e768372b76e7ee454fc4d39b59ce07338d15a06c",
                16,
            )
            .unwrap(),
            U256::from_str_radix(
                "5e585a2f4882ec3228a9303244798b47a9102e4be72f48159d890c73e4511d79",
                16,
            )
            .unwrap(),
            false,
        );
        assert_eq!(sig, expected)
    }

    #[reth_concurrency::test]
    async fn test_signer() {
        let message = b"Test message";
        let signer = build_signer();
        let from = *signer.addresses.first().unwrap();
        let sig =
            EthSigner::<reth_ethereum_primitives::TransactionSigned>::sign(&signer, from, message)
                .await
                .unwrap();
        let expected = Signature::new(
            U256::from_str_radix(
                "54313da7432e4058b8d22491b2e7dbb19c7186c35c24155bec0820a8a2bfe0c1",
                16,
            )
            .unwrap(),
            U256::from_str_radix(
                "687250f11a3d4435004c04a4cb60e846bc27997271d67f21c6c8170f17a25e10",
                16,
            )
            .unwrap(),
            true,
        );
        assert_eq!(sig, expected)
    }

    #[reth_concurrency::test]
    async fn test_sign_transaction() {
        let message = b"Test message";
        let signer = build_signer();
        let from = *signer.addresses.first().unwrap();
        let request = TransactionRequest {
            chain_id: Some(1u64),
            from: Some(from),
            to: Some(TxKind::Create),
            gas: Some(1000),
            gas_price: Some(1000u128),
            value: Some(U256::from(1000)),
            input: TransactionInput {
                data: Some(Bytes::from(message)),
                input: Some(Bytes::from(message)),
            },
            nonce: Some(0u64),
            ..Default::default()
        };
        let txn_signed: std::result::Result<TransactionSigned, SignError> =
            signer.sign_transaction(request, &from).await;
        assert!(txn_signed.is_ok());

        assert_eq!(Bytes::from(message), txn_signed.unwrap().input().0);
    }

    #[reth_concurrency::test]
    async fn sign_frame_proofs_preserves_supplied_witnesses_and_rejects_unsupported_placeholders() {
        let signer = build_signer();
        let from = signer.addresses[0];
        let mut data = vec![32, 32];
        data.extend_from_slice(from.into_word().as_slice());
        data.extend_from_slice(B256::ZERO.as_slice());
        let request = TransactionRequest {
            from: Some(from),
            chain_id: Some(1),
            nonce: Some(0),
            max_fee: Some(U256::from(100_000)),
            max_priority_fee_per_gas: Some(0),
            frames: Some(vec![Frame {
                mode: FrameMode::Proof,
                target: SECP256K1_VERIFIER.into(),
                limits: FrameLimits { execution: 3100, state: 0 },
                data: data.into(),
                ..Default::default()
            }
            .into()]),
            ..Default::default()
        };
        let placeholder = request.frames.as_ref().unwrap()[0].clone();
        for reserved in [false, true] {
            let mut request = request.clone();
            if reserved {
                let mut data = request.frames.as_ref().unwrap()[0].data.to_vec();
                data.resize(131, 0);
                request.frames.as_mut().unwrap()[0].data = data.into();
            }
            let tx: TransactionSigned = signer.sign_transaction(request, &from).await.unwrap();
            let frame_tx = tx.frame_transaction().unwrap();
            let mut input = frame_tx.frames[0].data.to_vec();
            input[34..66].copy_from_slice(frame_tx.signature_hash().as_slice());
            let mut gas = GasTracker::new_isolated(frame_verifiers::SECP256K1_GAS, 0);
            frame_verifiers::secp256k1(&input, &mut gas).unwrap();
            let unchanged = EthSigner::<TransactionSigned>::sign_transaction(
                &signer,
                frame_tx.clone().into(),
                &from,
            )
            .await
            .unwrap();
            assert_eq!(unchanged, tx);

            let mut mixed: TransactionRequest = frame_tx.clone().into();
            mixed.frames.as_mut().unwrap().push(placeholder.clone());
            let error = EthSigner::<TransactionSigned>::sign_transaction(&signer, mixed, &from)
                .await
                .unwrap_err();
            assert!(matches!(error, SignError::UnsupportedFrameProof(_)));
        }
        for (target, key, msg) in [
            (LEANSPHINCS_VERIFIER, from.into_word(), B256::ZERO),
            (SECP256K1_VERIFIER, B256::repeat_byte(2), B256::ZERO),
            (SECP256K1_VERIFIER, from.into_word(), B256::repeat_byte(1)),
        ] {
            let mut request = request.clone();
            let frame = &mut request.frames.as_mut().unwrap()[0];
            frame.target = target.into();
            let mut data = vec![32, 32];
            data.extend_from_slice(key.as_slice());
            data.extend_from_slice(msg.as_slice());
            frame.data = data.into();
            let error = EthSigner::<TransactionSigned>::sign_transaction(&signer, request, &from)
                .await
                .unwrap_err();
            assert!(matches!(error, SignError::UnsupportedFrameProof(_)));
        }
    }
}
