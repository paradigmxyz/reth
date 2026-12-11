//! Implements the `GetReceipts` and `Receipts` message types.

use alloc::vec::Vec;
use alloy_consensus::{ReceiptWithBloom, RlpDecodableReceipt, RlpEncodableReceipt, TxReceipt};
use alloy_primitives::B256;
use alloy_rlp::{RlpDecodableWrapper, RlpEncodableWrapper};
use derive_more::{Deref, IntoIterator};
use reth_codecs_derive::add_arbitrary_tests;
use reth_ethereum_primitives::Receipt;

#[cfg(any(test, feature = "arbitrary"))]
use alloy_consensus::TxType;
#[cfg(any(test, feature = "arbitrary"))]
use alloy_eips::Typed2718;

/// A request for transaction receipts from the given block hashes.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    RlpEncodableWrapper,
    RlpDecodableWrapper,
    Default,
    Deref,
    IntoIterator,
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp)]
pub struct GetReceipts(
    /// The block hashes to request receipts for.
    pub Vec<B256>,
);

/// Eth/70 `GetReceipts` request payload that supports partial receipt queries.
///
/// When used with eth/70, the request id is carried by the surrounding
/// [`crate::message::RequestPair`], and the on-wire shape is the flattened list
/// `firstBlockReceiptIndex, [blockhash₁, ...]`.
///
/// See also [eip-7975](https://eips.ethereum.org/EIPS/eip-7975)
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
pub struct GetReceipts70 {
    /// Index into the receipts of the first requested block hash.
    pub first_block_receipt_index: u64,
    /// The block hashes to request receipts for.
    pub block_hashes: Vec<B256>,
}

impl alloy_rlp::Encodable for GetReceipts70 {
    fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
        self.first_block_receipt_index.encode(out);
        self.block_hashes.encode(out);
    }

    fn length(&self) -> usize {
        self.first_block_receipt_index.length() + self.block_hashes.length()
    }
}

impl alloy_rlp::Decodable for GetReceipts70 {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let first_block_receipt_index = u64::decode(buf)?;
        let block_hashes = Vec::<B256>::decode(buf)?;
        Ok(Self { first_block_receipt_index, block_hashes })
    }
}

/// The response to [`GetReceipts`], containing receipt lists that correspond to each block
/// requested.
#[derive(Clone, Debug, PartialEq, Eq, Default, Deref, IntoIterator)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[add_arbitrary_tests(rlp)]
pub struct Receipts<T = Receipt>(
    /// Each receipt hash should correspond to a block hash in the request.
    pub Vec<Vec<ReceiptWithBloom<T>>>,
);

#[cfg(any(test, feature = "arbitrary"))]
impl<'a, T> arbitrary::Arbitrary<'a> for Receipts<T>
where
    T: arbitrary::Arbitrary<'a> + TxReceipt + Typed2718,
{
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let mut receipts = <Vec<Vec<ReceiptWithBloom<T>>> as arbitrary::Arbitrary>::arbitrary(u)?;

        for receipt in receipts.iter_mut().flatten() {
            if receipt.receipt.ty() == u8::from(TxType::Eip8141) {
                // EIP-8141 omits the top-level bloom and reconstructs it from the frame logs.
                receipt.logs_bloom = receipt.receipt.bloom();
            }
        }

        Ok(Self(receipts))
    }
}

impl<T: RlpEncodableReceipt> alloy_rlp::Encodable for Receipts<T> {
    #[inline]
    fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
        self.0.encode(out)
    }
    #[inline]
    fn length(&self) -> usize {
        self.0.length()
    }
}

impl<T: RlpDecodableReceipt> alloy_rlp::Decodable for Receipts<T> {
    #[inline]
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        alloy_rlp::Decodable::decode(buf).map(Self)
    }
}

/// Eth/69 receipt response type that removes bloom filters from the protocol.
///
/// This is effectively a subset of [`Receipts`].
#[derive(
    Clone, Debug, PartialEq, Eq, RlpEncodableWrapper, RlpDecodableWrapper, Deref, IntoIterator,
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp)]
pub struct Receipts69<T = Receipt>(pub Vec<Vec<T>>);

impl<T: TxReceipt> Receipts69<T> {
    /// Encodes all receipts with the bloom filter.
    ///
    /// Eth/69 omits bloom filters on the wire, while some internal callers
    /// (and legacy APIs) still operate on [`Receipts`] with
    /// [`ReceiptWithBloom`]. This helper reconstructs the bloom locally from
    /// each receipt's logs so the older API can be used on top of eth/69 data.
    ///
    /// Note: This is an expensive operation that recalculates the bloom for
    /// every receipt.
    pub fn into_with_bloom(self) -> Receipts<T> {
        Receipts(
            self.into_iter()
                .map(|receipts| receipts.into_iter().map(|r| r.into_with_bloom()).collect())
                .collect(),
        )
    }
}

impl<T: TxReceipt> From<Receipts69<T>> for Receipts<T> {
    fn from(receipts: Receipts69<T>) -> Self {
        receipts.into_with_bloom()
    }
}

/// Eth/70 `Receipts` response payload.
///
/// This is used in conjunction with [`crate::message::RequestPair`] to encode the full wire
/// message `[request-id, lastBlockIncomplete, [[receipt₁, receipt₂], ...]]`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
pub struct Receipts70<T = Receipt> {
    /// Whether the receipts list for the last block is incomplete.
    pub last_block_incomplete: bool,
    /// Receipts grouped by block.
    pub receipts: Vec<Vec<T>>,
}

impl<T> alloy_rlp::Encodable for Receipts70<T>
where
    T: alloy_rlp::Encodable,
{
    fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
        self.last_block_incomplete.encode(out);
        self.receipts.encode(out);
    }

    fn length(&self) -> usize {
        self.last_block_incomplete.length() + self.receipts.length()
    }
}

impl<T> alloy_rlp::Decodable for Receipts70<T>
where
    T: alloy_rlp::Decodable,
{
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let last_block_incomplete = bool::decode(buf)?;
        let receipts = Vec::<Vec<T>>::decode(buf)?;
        Ok(Self { last_block_incomplete, receipts })
    }
}

impl<T: TxReceipt> Receipts70<T> {
    /// Encodes all receipts with the bloom filter.
    ///
    /// Just like eth/69, eth/70 does not transmit bloom filters over the wire.
    /// When higher layers still expect the older bloom-bearing [`Receipts`]
    /// type, this helper converts the eth/70 payload into that shape by
    /// recomputing the bloom locally from the contained receipts.
    ///
    /// Note: This is an expensive operation that recalculates the bloom for
    /// every receipt.
    pub fn into_with_bloom(self) -> Receipts<T> {
        // Reuse the eth/69 helper, since both variants carry the same
        // receipt list shape (only eth/70 adds request metadata).
        Receipts69(self.receipts).into_with_bloom()
    }
}

impl<T: TxReceipt> From<Receipts70<T>> for Receipts<T> {
    fn from(receipts: Receipts70<T>) -> Self {
        receipts.into_with_bloom()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{message::RequestPair, GetReceipts, Receipts};
    use alloy_consensus::{ReceiptEnvelope, TxType};
    use alloy_eips::eip8141::{
        ssz::Ssz, FrameGasUsed, FrameReceipt, FrameReceiptPayload, FrameStatus,
    };
    use alloy_primitives::{b256, hex, Address, Bloom, Log, B256};
    use alloy_rlp::{Decodable, Encodable};

    #[test]
    fn roundtrip_eip1559() {
        let receipts = Receipts(vec![vec![ReceiptWithBloom {
            receipt: Receipt::standard(TxType::Eip1559, false, 0, vec![]),
            logs_bloom: Default::default(),
        }]]);

        let mut out = vec![];
        receipts.encode(&mut out);

        let mut out = out.as_slice();
        let decoded = Receipts::decode(&mut out).unwrap();

        assert_eq!(receipts, decoded);
    }

    #[test]
    fn frame_receipts_roundtrip_with_reconstructed_bloom() {
        for status in [FrameStatus::Success, FrameStatus::Failure, FrameStatus::SkippedAtomicBatch]
        {
            let receipt = Receipt::from(ReceiptEnvelope::Eip8141(
                FrameReceiptPayload {
                    cumulative_gas_used: 42_000,
                    payer: Address::with_last_byte(0xaa),
                    frame_receipts: vec![
                        FrameReceipt {
                            status: FrameStatus::Success,
                            gas_used: FrameGasUsed { execution: 20_000, state: 1_000 },
                            logs: vec![Log::new_unchecked(
                                Address::with_last_byte(0xbb),
                                vec![B256::repeat_byte(1)],
                                vec![2].into(),
                            )],
                        },
                        FrameReceipt {
                            status,
                            gas_used: FrameGasUsed { execution: 0, state: 0 },
                            logs: vec![],
                        },
                    ],
                }
                .into(),
            ));
            let expected =
                Receipts(vec![vec![ReceiptWithBloom { logs_bloom: receipt.bloom(), receipt }]]);
            let encoded = alloy_rlp::encode(&expected);
            let decoded = Receipts::<Receipt>::decode(&mut encoded.as_slice()).unwrap();
            assert_eq!(decoded, expected);
            assert_eq!(decoded[0][0].logs_bloom, decoded[0][0].receipt.bloom());
            assert_eq!(
                decoded[0][0].receipt.as_eip8141().unwrap().frame_receipts[1].status,
                status
            );
            let without_bloom = Receipts69(vec![vec![expected[0][0].receipt.clone()]]);
            let encoded = alloy_rlp::encode(&without_bloom);
            let decoded = Receipts69::<Receipt>::decode(&mut encoded.as_slice()).unwrap();
            assert_eq!(decoded.into_with_bloom(), expected);
            for last_block_incomplete in [false, true] {
                let receipts =
                    Receipts70 { last_block_incomplete, receipts: without_bloom.0.clone() };
                let encoded = alloy_rlp::encode(&receipts);
                let decoded = Receipts70::<Receipt>::decode(&mut encoded.as_slice()).unwrap();
                assert_eq!(decoded.last_block_incomplete, last_block_incomplete);
                assert_eq!(decoded.into_with_bloom(), expected);
            }
        }
    }

    #[test]
    // Test vector from: https://eips.ethereum.org/EIPS/eip-2481
    fn encode_get_receipts() {
        let expected = hex!(
            "f847820457f842a000000000000000000000000000000000000000000000000000000000deadc0dea000000000000000000000000000000000000000000000000000000000feedbeef"
        );
        let mut data = vec![];
        let request = RequestPair {
            request_id: 1111,
            message: GetReceipts(vec![
                b256!("00000000000000000000000000000000000000000000000000000000deadc0de"),
                b256!("00000000000000000000000000000000000000000000000000000000feedbeef"),
            ]),
        };
        request.encode(&mut data);
        assert_eq!(data, expected);
    }

    #[test]
    // Test vector from: https://eips.ethereum.org/EIPS/eip-2481
    fn decode_get_receipts() {
        let data = hex!(
            "f847820457f842a000000000000000000000000000000000000000000000000000000000deadc0dea000000000000000000000000000000000000000000000000000000000feedbeef"
        );
        let request = RequestPair::<GetReceipts>::decode(&mut &data[..]).unwrap();
        assert_eq!(
            request,
            RequestPair {
                request_id: 1111,
                message: GetReceipts(vec![
                    b256!("00000000000000000000000000000000000000000000000000000000deadc0de"),
                    b256!("00000000000000000000000000000000000000000000000000000000feedbeef"),
                ]),
            }
        );
    }

    // Test vector from: https://eips.ethereum.org/EIPS/eip-2481
    #[test]
    fn encode_receipts() {
        let expected = hex!(
            "f90172820457f9016cf90169f901668001b9010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000f85ff85d940000000000000000000000000000000000000011f842a0000000000000000000000000000000000000000000000000000000000000deada0000000000000000000000000000000000000000000000000000000000000beef830100ff"
        );
        let mut data = vec![];
        let request = RequestPair {
            request_id: 1111,
            message: Receipts(vec![vec![ReceiptWithBloom {
                receipt: Receipt::standard(
                    TxType::Legacy,
                    false,
                    1,
                    vec![Log::new_unchecked(
                        Address::with_last_byte(0x11),
                        vec![
                            b256!(
                                "000000000000000000000000000000000000000000000000000000000000dead"
                            ),
                            b256!(
                                "000000000000000000000000000000000000000000000000000000000000beef"
                            ),
                        ],
                        hex!("0100ff")[..].into(),
                    )],
                ),
                logs_bloom: Bloom::ZERO,
            }]]),
        };
        request.encode(&mut data);
        assert_eq!(data, expected);
    }

    // Test vector from: https://eips.ethereum.org/EIPS/eip-2481
    #[test]
    fn decode_receipts() {
        let data = hex!(
            "f90172820457f9016cf90169f901668001b9010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000f85ff85d940000000000000000000000000000000000000011f842a0000000000000000000000000000000000000000000000000000000000000deada0000000000000000000000000000000000000000000000000000000000000beef830100ff"
        );
        let request = RequestPair::<Receipts>::decode(&mut &data[..]).unwrap();
        assert_eq!(
            request,
            RequestPair {
                request_id: 1111,
                message: Receipts(vec![
                    vec![
                        ReceiptWithBloom {
                            receipt: Receipt::standard(TxType::Legacy, false, 1, vec![
                                    Log::new_unchecked(
                                        Address::with_last_byte(0x11),
                                        vec![
                                            b256!("000000000000000000000000000000000000000000000000000000000000dead"),
                                            b256!("000000000000000000000000000000000000000000000000000000000000beef"),
                                        ],
                                        hex!("0100ff")[..].into(),
                                    ),
                                ]),
                            logs_bloom: Bloom::ZERO,
                        },
                    ],
                ]),
            }
        );
    }

    #[test]
    fn decode_receipts_69() {
        let data = hex!("0xf9026605f90262f9025fc60201826590c0c7800183013cd9c0c702018301a2a5c0c7010183027a36c0c702018302e03ec0c7010183034646c0c702018303ac30c0c78001830483b8c0c702018304e9a2c0c780018305c17fc0c7020183062769c0c7800183068d71c0c702018306f35bc0c702018307cb77c0c701018308a382c0c7020183097ab6c0c78080830b0156c0c70101830b6740c0c70201830bcd48c0c70101830c32f6c0c70101830c98e0c0c70201830cfecac0c70201830d64b4c0c70280830dca9ec0c70101830e30a6c0c70201830f080dc0c70201830f6e15c0c78080830fd41dc0c702018310abbac0c701018310fdc2c0c7020183116370c0c780018311c95ac0c7010183122f44c0c701808312952ec0c7020183136c7dc0c70201831443c0c0c702018314a9c8c0c7020183150f94c0c7018083169634c0c7020183176d68c0c702808317d370c0c70201831838c4c0c701808319bf64c0c70201831a256cc0c78080831bac0cc0c70201831c11d8c0c70201831c77c2c0c78080831cdd34c0c70201831db57bc0c70101831e8d07c0c70101831ef2d3c0c70201831fcb37c0c70180832030e5c0c70201832096cfc0c701018320fcb9c0c70201832162c1c0c702018321c8abc0c7020183229ffac0c70201832305c6c0c7028083236bcec0c702808323d1d6c0c702018324a91cc0c7020183250f06c0c70201832574d2c0c7020183264c15c0c70201832723b6c0c70201832789a0c0c702018327ef8ac0c7020183285574c0c702018328bb40c0c702018329212ac0c7028083298714c0c70201832a5e4ec0c70201832ac438c0c70201832b9b72c0c70201832c017ac0");

        let request = RequestPair::<Receipts69>::decode(&mut &data[..]).unwrap();
        assert_eq!(
            request.message.0[0][0],
            Receipt::standard(TxType::Eip1559, true, 26000, vec![])
        );

        let encoded = alloy_rlp::encode(&request);
        assert_eq!(encoded, data);
    }

    #[test]
    fn encode_get_receipts70_inline_shape() {
        let req = RequestPair {
            request_id: 1111,
            message: GetReceipts70 {
                first_block_receipt_index: 0,
                block_hashes: vec![
                    b256!("00000000000000000000000000000000000000000000000000000000deadc0de"),
                    b256!("00000000000000000000000000000000000000000000000000000000feedbeef"),
                ],
            },
        };

        let mut out = vec![];
        req.encode(&mut out);

        let mut buf = out.as_slice();
        let header = alloy_rlp::Header::decode(&mut buf).unwrap();
        let payload_start = buf.len();
        let request_id = u64::decode(&mut buf).unwrap();
        let first_block_receipt_index = u64::decode(&mut buf).unwrap();
        let block_hashes = Vec::<B256>::decode(&mut buf).unwrap();

        assert!(buf.is_empty(), "buffer not fully consumed");
        assert_eq!(request_id, 1111);
        assert_eq!(first_block_receipt_index, 0);
        assert_eq!(block_hashes.len(), 2);
        // ensure payload length matches header
        assert_eq!(payload_start - buf.len(), header.payload_length);

        let mut buf = out.as_slice();
        let decoded = RequestPair::<GetReceipts70>::decode(&mut buf).unwrap();
        assert!(buf.is_empty(), "buffer not fully consumed on decode");
        assert_eq!(decoded, req);
    }

    #[test]
    fn encode_receipts70_inline_shape() {
        let payload: Receipts70<Receipt> =
            Receipts70 { last_block_incomplete: true, receipts: vec![vec![Receipt::default()]] };

        let resp = RequestPair { request_id: 7, message: payload };

        let mut out = vec![];
        resp.encode(&mut out);

        let mut buf = out.as_slice();
        let header = alloy_rlp::Header::decode(&mut buf).unwrap();
        let payload_start = buf.len();
        let request_id = u64::decode(&mut buf).unwrap();
        let last_block_incomplete = bool::decode(&mut buf).unwrap();
        let receipts = Vec::<Vec<Receipt>>::decode(&mut buf).unwrap();

        assert!(buf.is_empty(), "buffer not fully consumed");
        assert_eq!(payload_start - buf.len(), header.payload_length);
        assert_eq!(request_id, 7);
        assert!(last_block_incomplete);
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].len(), 1);

        let mut buf = out.as_slice();
        let decoded = RequestPair::<Receipts70>::decode(&mut buf).unwrap();
        assert!(buf.is_empty(), "buffer not fully consumed on decode");
        assert_eq!(decoded, resp);
    }

    #[test]
    fn frame_receipts_eth69_match_network_form() {
        // [request_id, [[frame_receipt, ordinary_eip1559_receipt]]].
        let receipts = network_receipts();
        let expected = rlp_list(&[&[7], &rlp_list(&[&rlp_list(&[&receipts])])]);
        let request = RequestPair {
            request_id: 7,
            message: Receipts69(vec![vec![
                flat_frame_receipt(),
                Receipt::standard(TxType::Eip1559, true, 0, vec![]),
            ]]),
        };
        assert_eq!(alloy_rlp::encode(&request), expected);
        assert_eq!(request.length(), expected.len());
        assert_eq!(alloy_rlp::decode_exact::<RequestPair<Receipts69>>(&expected).unwrap(), request);
        for end in 0..expected.len() {
            assert_eq!(
                RequestPair::<Receipts69>::decode(&mut &expected[..end]).unwrap_err(),
                alloy_rlp::Error::InputTooShort
            );
        }
        assert_frame_receipt_length_is_enforced::<Receipts69>(&expected, receipts.len());
    }

    #[test]
    fn frame_receipts_eth70_match_network_form() {
        // [request_id, lastBlockIncomplete, [[frame_receipt, ordinary_eip1559_receipt]]].
        let receipts = network_receipts();
        for last_block_incomplete in [false, true] {
            let flag = alloy_rlp::encode(last_block_incomplete);
            let expected = rlp_list(&[&[7], &flag, &rlp_list(&[&rlp_list(&[&receipts])])]);
            let request = RequestPair {
                request_id: 7,
                message: Receipts70 {
                    last_block_incomplete,
                    receipts: vec![vec![
                        flat_frame_receipt(),
                        Receipt::standard(TxType::Eip1559, true, 0, vec![]),
                    ]],
                },
            };
            assert_eq!(alloy_rlp::encode(&request), expected);
            assert_eq!(request.length(), expected.len());
            assert_eq!(
                alloy_rlp::decode_exact::<RequestPair<Receipts70>>(&expected).unwrap(),
                request
            );
            for end in 0..expected.len() {
                assert_eq!(
                    RequestPair::<Receipts70>::decode(&mut &expected[..end]).unwrap_err(),
                    alloy_rlp::Error::InputTooShort
                );
            }
            assert_frame_receipt_length_is_enforced::<Receipts70>(&expected, receipts.len());
        }
    }

    #[test]
    fn frame_receipt_matches_spec_vector() {
        // The receipt of the spec's `test_receipts`, with its eth/69 bytes serialized outside reth.
        let log = Log::new_unchecked(
            Address::repeat_byte(0x22),
            vec![B256::with_last_byte(1), B256::with_last_byte(2)],
            hex!("0080ff").into(),
        );
        let payload = FrameReceiptPayload {
            cumulative_gas_used: 121_000,
            payer: Address::repeat_byte(0x11),
            frame_receipts: [
                (FrameStatus::Success, 8_000, 0, vec![]),
                (FrameStatus::Success, 41_000, 32_000, vec![log.clone(), log]),
                (FrameStatus::Failure, 30_000, 0, vec![]),
                (FrameStatus::SkippedAtomicBatch, 0, 0, vec![]),
            ]
            .into_iter()
            .map(|(status, execution, state, logs)| FrameReceipt {
                status,
                gas_used: FrameGasUsed { execution, state },
                logs,
            })
            .collect(),
        };
        assert_eq!(
            payload.tree_root(),
            b256!("3f3e7983830488e65ac01775115047df92b1d644a089de428c2235f4124ea779")
        );
        let receipt = Receipt::from(ReceiptEnvelope::Eip8141(payload.into()));
        let expected = hex!(
            "f9015306b9014f01a8d80100000000001111111111111111111111111111111111111111200000001000000026000000"
            "02010000180100000101401f000000000000000000000000000015000000010128a0000000000000007d000000000000"
            "15000000080000006700000022222222222222222222222222222222222222221c0000005c0000000000000000000000"
            "000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000"
            "00000000000000020080ff22222222222222222222222222222222222222221c0000005c000000000000000000000000"
            "000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000"
            "000000000000020080ff0100307500000000000000000000000000001500000001020000000000000000000000000000"
            "000015000000"
        );
        assert_eq!(alloy_rlp::encode(&receipt), expected);
        assert_eq!(Receipt::decode(&mut expected.as_slice()).unwrap(), receipt);
    }

    // Returns the eth/69 encodings of the frame and ordinary receipts, concatenated.
    fn network_receipts() -> Vec<u8> {
        let mut frame = vec![];
        flat_frame_receipt().encode(&mut frame);
        // A frame receipt is `[type, ssz(receipt)]`.
        assert_eq!(frame[2], TxType::Eip8141 as u8);
        let ordinary = alloy_rlp::encode(Receipt::standard(TxType::Eip1559, true, 0, vec![]));
        [frame, ordinary].concat()
    }

    // Encodes the concatenated `items` as an RLP list.
    fn rlp_list(items: &[&[u8]]) -> Vec<u8> {
        let payload = items.concat();
        let mut out = vec![];
        alloy_rlp::Header { list: true, payload_length: payload.len() }.encode(&mut out);
        out.extend(payload);
        out
    }

    // Shrinks and grows the frame receipt's declared length, which starts `receipts` bytes before
    // the end of `encoded`.
    fn assert_frame_receipt_length_is_enforced<M: Decodable + core::fmt::Debug>(
        encoded: &[u8],
        receipts: usize,
    ) {
        // The frame receipt list has a one-byte long length.
        let length = encoded.len() - receipts + 1;
        for (delta, error) in
            [(-1, alloy_rlp::Error::InputTooShort), (1, alloy_rlp::Error::UnexpectedLength)]
        {
            let mut malformed = encoded.to_vec();
            malformed[length] = malformed[length].wrapping_add_signed(delta);
            assert_eq!(RequestPair::<M>::decode(&mut malformed.as_slice()).unwrap_err(), error);
        }
    }

    fn flat_frame_receipt() -> Receipt {
        Receipt::from(ReceiptEnvelope::Eip8141(
            FrameReceiptPayload {
                cumulative_gas_used: 42_000,
                payer: Address::repeat_byte(4),
                frame_receipts: [
                    (FrameStatus::Failure, 1, 2),
                    (FrameStatus::Success, 3, 4),
                    (FrameStatus::SkippedAtomicBatch, 5, 6),
                ]
                .into_iter()
                .map(|(status, execution, state)| FrameReceipt {
                    status,
                    gas_used: FrameGasUsed { execution, state },
                    logs: vec![],
                })
                .collect(),
            }
            .into(),
        ))
    }
}
