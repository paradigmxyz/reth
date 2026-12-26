use crate::blobstore::BlobTransactionCellSidecar;
use alloy_eips::{
    eip4844::{
        c_kzg::KzgSettings,
        env_settings::EnvKzgSettings,
        trusted_setup_points::{FIELD_ELEMENTS_PER_BLOB, NUM_G1_POINTS, NUM_G2_POINTS},
        Blob, BLS_MODULUS, BYTES_PER_BLOB,
    },
    eip7594::{
        BlobCellMask, BlobTransactionSidecarEip7594, Cell, BYTES_PER_CELL, CELLS_PER_EXT_BLOB,
        FIELD_ELEMENTS_PER_CELL, FIELD_ELEMENTS_PER_EXT_BLOB,
    },
};
use alloy_primitives::{hex, U256};
use blst::{min_pk, min_sig};
use std::{
    iter, slice,
    sync::{Arc, OnceLock},
};

// The secret of the test setup, known so it can be built quickly.
const TAU: U256 = U256::from_limbs([1337, 0, 0, 0]);
// The generator of the scalar field's multiplicative group the blob domain is taken from.
const PRIMITIVE_ROOT: U256 = U256::from_limbs([7, 0, 0, 0]);
// Powers 1, 64 and 128 of the secret of mainnet's trusted setup, times the generator.
const MAINNET_TAU_1: [u8; 48] = hex!(
    "ad3eb50121139aa34db1d545093ac9374ab7bca2c0f3bf28e27c8dcd8fc7cb42d25926fc0c97b336e9f0fb35e5a04c81"
);
const MAINNET_TAU_64: [u8; 48] = hex!(
    "a9ef67304dc297ab5af778cf8afa849eeac27db4b6978963e97b95ef7a8d3264d0d07775f728c298a2b6daed2ecf5053"
);
const MAINNET_TAU_128: [u8; 48] = hex!(
    "83dcae2568a0c518793c0f6e38b42f9ceb50673d100b556a17ec8bd9faeec84afe50b8d72422c6b2356959667bb8e2de"
);

/// Returns KZG settings of an insecure trusted setup that differs from mainnet's, so proofs made
/// with it fail against the default settings.
pub fn custom_kzg_settings() -> EnvKzgSettings {
    static SETTINGS: OnceLock<EnvKzgSettings> = OnceLock::new();
    SETTINGS
        .get_or_init(|| {
            let n = U256::from(FIELD_ELEMENTS_PER_BLOB);
            // `L_i(tau) = w^i (tau^n - 1) / (n (tau - w^i))` over the roots of unity `w^i`.
            let scale =
                mul(TAU.pow_mod(n, BLS_MODULUS) - U256::ONE, n.inv_mod(BLS_MODULUS).unwrap());
            let lagrange = |w: U256| {
                let denominator = TAU.add_mod(BLS_MODULUS - w, BLS_MODULUS);
                mul(mul(w, scale), denominator.inv_mod(BLS_MODULUS).unwrap())
            };
            let g1 = |x: U256| g1(x).compress();
            let g2 = |x: U256| {
                min_sig::SecretKey::from_bytes(&x.to_be_bytes::<32>())
                    .unwrap()
                    .sk_to_pk()
                    .compress()
            };
            let g1_monomial = powers(TAU).take(NUM_G1_POINTS).flat_map(g1).collect::<Vec<_>>();
            let g1_lagrange =
                roots_of_unity(NUM_G1_POINTS).map(lagrange).flat_map(g1).collect::<Vec<_>>();
            let g2_monomial = powers(TAU).take(NUM_G2_POINTS).flat_map(g2).collect::<Vec<_>>();
            let settings =
                KzgSettings::load_trusted_setup(&g1_monomial, &g1_lagrange, &g2_monomial, 0)
                    .expect("valid trusted setup");
            EnvKzgSettings::Custom(Arc::new(settings))
        })
        .clone()
}

/// Returns a sidecar with one blob per factor, and all of its cells, that are valid for mainnet's
/// trusted setup.
///
/// Unlike alloy's constructors, this doesn't load the setup, which takes a test about 2 seconds.
/// Each blob is its factor times the polynomial `x^128 + x`, so its commitment and proofs only
/// need a few points of the setup. There must be at least one factor, and all must be below the
/// modulus and not zero. Different factors give different blobs, commitments and proofs, and no
/// two cells or proofs of a blob are equal.
pub fn blob_sidecar(
    factors: &[U256],
) -> (BlobTransactionSidecarEip7594, BlobTransactionCellSidecar) {
    let roots = roots_of_unity(FIELD_ELEMENTS_PER_EXT_BLOB).collect::<Vec<_>>();
    // `x^degree` at all points of an extended blob, which are in bit-reversed order.
    let monomial = |degree: usize| {
        let roots = &roots;
        (0..FIELD_ELEMENTS_PER_EXT_BLOB).map(move |i| {
            let exponent = i.reverse_bits() >> (usize::BITS - FIELD_ELEMENTS_PER_EXT_BLOB.ilog2());
            roots[exponent * degree % FIELD_ELEMENTS_PER_EXT_BLOB]
        })
    };
    let polynomial =
        monomial(128).zip(monomial(1)).map(|(a, b)| a.add_mod(b, BLS_MODULUS)).collect::<Vec<_>>();
    let point = |bytes: [u8; 48]| min_pk::PublicKey::from_bytes(&bytes).unwrap();
    let add =
        |a, b| min_pk::AggregatePublicKey::aggregate(&[&a, &b], false).unwrap().to_public_key();
    let commitment = add(point(MAINNET_TAU_128), point(MAINNET_TAU_1));
    // The proof of a cell commits to `x^64 + h`, where `h` is `x^64` at any point of the cell.
    let proofs = monomial(64)
        .step_by(FIELD_ELEMENTS_PER_CELL)
        .map(|h| add(point(MAINNET_TAU_64), g1(h)))
        .collect::<Vec<_>>();

    let mut blobs = Vec::with_capacity(factors.len());
    let mut commitments = Vec::with_capacity(factors.len());
    let mut cell_proofs = Vec::with_capacity(factors.len() * CELLS_PER_EXT_BLOB);
    let mut cells = Vec::with_capacity(factors.len() * CELLS_PER_EXT_BLOB);
    for &factor in factors {
        let scale = |point: &min_pk::PublicKey| {
            min_pk::AggregatePublicKey::aggregate_with_randomness(
                slice::from_ref(point),
                &factor.to_le_bytes::<32>(),
                factor.bit_len(),
                false,
            )
            .unwrap()
            .to_public_key()
            .compress()
            .into()
        };
        let extended = polynomial
            .iter()
            .map(|&value| mul(value, factor).to_be_bytes::<32>())
            .collect::<Vec<_>>();
        let extended = extended.as_flattened();
        blobs.push(Blob::from_slice(&extended[..BYTES_PER_BLOB]));
        commitments.push(scale(&commitment));
        cell_proofs.extend(proofs.iter().map(scale));
        cells.extend(extended.as_chunks::<BYTES_PER_CELL>().0.iter().map(Cell::from));
    }
    let cells = BlobTransactionCellSidecar::new(
        commitments.clone(),
        cell_proofs.clone(),
        cells,
        BlobCellMask::ALL,
    )
    .expect("at least one blob");
    (BlobTransactionSidecarEip7594::new(blobs, commitments, cell_proofs), cells)
}

fn mul(a: U256, b: U256) -> U256 {
    a.mul_mod(b, BLS_MODULUS)
}

fn powers(base: U256) -> impl Iterator<Item = U256> {
    iter::successors(Some(U256::ONE), move |&power| Some(mul(power, base)))
}

// Returns the `n`-th roots of unity, as powers of a primitive one.
fn roots_of_unity(n: usize) -> impl Iterator<Item = U256> {
    let root = PRIMITIVE_ROOT.pow_mod((BLS_MODULUS - U256::ONE) / U256::from(n), BLS_MODULUS);
    powers(root).take(n)
}

// Returns `x` times the generator, which is the public key of the secret key `x`.
fn g1(x: U256) -> min_pk::PublicKey {
    min_pk::SecretKey::from_bytes(&x.to_be_bytes::<32>()).unwrap().sk_to_pk()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_sidecar_matches_c_kzg() {
        let (full, cells) = blob_sidecar(&[U256::ONE, U256::from(2), BLS_MODULUS - U256::ONE]);
        let expected = BlobTransactionSidecarEip7594::try_from_blobs(full.blobs.clone()).unwrap();
        assert_eq!(
            BlobTransactionCellSidecar::try_from_sidecar(&expected, EnvKzgSettings::Default.get())
                .unwrap(),
            cells
        );
        assert_eq!(expected, full);
    }
}
