use alloy_eips::eip4844::{c_kzg, env_settings::EnvKzgSettings, FIELD_ELEMENTS_PER_BLOB};
use blst::{
    blst_fr, blst_fr_from_uint64, blst_fr_inverse, blst_fr_mul, blst_fr_sub, blst_p1,
    blst_p1_compress, blst_p1_generator, blst_p1_mult, blst_p2, blst_p2_compress,
    blst_p2_generator, blst_p2_mult, blst_scalar, blst_scalar_from_fr,
};
use std::sync::{Arc, OnceLock};

// The secret of the test setup, known so it can be built quickly.
const TAU: u64 = 1337;
// G2 points of a trusted setup.
const G2_POINTS: usize = 65;
// Bytes of a compressed G1 and G2 point.
const BYTES_PER_G1_POINT: usize = 48;
const BYTES_PER_G2_POINT: usize = 96;
// `(r - 1) / 4096` as little-endian limbs, `r` the BLS12-381 scalar field modulus.
const ROOT_EXPONENT: [u64; 4] =
    [0xfffff00000, 0xbda402fffe5bfeff, 0x339d80809a1d8055, 0x73eda753299d7d48];

/// Returns KZG settings of an insecure trusted setup that differs from mainnet's, so proofs made
/// with it fail against the default settings.
pub fn custom_kzg_settings() -> EnvKzgSettings {
    static SETTINGS: OnceLock<EnvKzgSettings> = OnceLock::new();
    SETTINGS
        .get_or_init(|| {
            let (g1_monomial, g1_lagrange, g2_monomial) = trusted_setup();
            let settings =
                c_kzg::KzgSettings::load_trusted_setup(&g1_monomial, &g1_lagrange, &g2_monomial, 0)
                    .expect("valid trusted setup");
            EnvKzgSettings::Custom(Arc::new(settings))
        })
        .clone()
}

// The compressed monomial G1, Lagrange G1 and monomial G2 points of the setup.
fn trusted_setup() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let n = FIELD_ELEMENTS_PER_BLOB as usize;
    let tau = fr(TAU);
    let one = fr(1);
    // `tau^n - 1` over `n`, shared by every Lagrange point.
    let mut tau_n = one;
    for _ in 0..n {
        tau_n = mul(&tau_n, &tau);
    }
    let scale = mul(&sub(&tau_n, &one), &inverse(&fr(FIELD_ELEMENTS_PER_BLOB)));

    let root = pow(&fr(7), &ROOT_EXPONENT);
    let (mut g1_monomial, mut g1_lagrange) = (Vec::new(), Vec::new());
    let (mut power, mut root_power) = (one, one);
    for _ in 0..n {
        g1_monomial.extend(g1(&power));
        // `L_i(tau) = w^i (tau^n - 1) / (n (tau - w^i))` over the roots of unity `w^i`.
        let lagrange = mul(&mul(&root_power, &scale), &inverse(&sub(&tau, &root_power)));
        g1_lagrange.extend(g1(&lagrange));
        power = mul(&power, &tau);
        root_power = mul(&root_power, &root);
    }

    let mut g2_monomial = Vec::new();
    let mut power = one;
    for _ in 0..G2_POINTS {
        g2_monomial.extend(g2(&power));
        power = mul(&power, &tau);
    }
    (g1_monomial, g1_lagrange, g2_monomial)
}

fn fr(value: u64) -> blst_fr {
    let mut out = blst_fr::default();
    // SAFETY: both pointers are valid, and the input has the 4 limbs read.
    unsafe { blst_fr_from_uint64(&raw mut out, [value, 0, 0, 0].as_ptr()) };
    out
}

fn mul(a: &blst_fr, b: &blst_fr) -> blst_fr {
    let mut out = blst_fr::default();
    // SAFETY: all pointers are valid.
    unsafe { blst_fr_mul(&raw mut out, a, b) };
    out
}

fn sub(a: &blst_fr, b: &blst_fr) -> blst_fr {
    let mut out = blst_fr::default();
    // SAFETY: all pointers are valid.
    unsafe { blst_fr_sub(&raw mut out, a, b) };
    out
}

fn inverse(a: &blst_fr) -> blst_fr {
    let mut out = blst_fr::default();
    // SAFETY: both pointers are valid.
    unsafe { blst_fr_inverse(&raw mut out, a) };
    out
}

fn pow(base: &blst_fr, exponent: &[u64; 4]) -> blst_fr {
    let mut out = fr(1);
    for bit in (0..256).rev() {
        out = mul(&out, &out);
        if exponent[bit / 64] >> (bit % 64) & 1 == 1 {
            out = mul(&out, base);
        }
    }
    out
}

fn scalar(value: &blst_fr) -> blst_scalar {
    let mut out = blst_scalar::default();
    // SAFETY: both pointers are valid.
    unsafe { blst_scalar_from_fr(&raw mut out, value) };
    out
}

fn g1(value: &blst_fr) -> [u8; BYTES_PER_G1_POINT] {
    let (mut point, mut out) = (blst_p1::default(), [0; BYTES_PER_G1_POINT]);
    // SAFETY: all pointers are valid, the scalar has 255 bits and `out` fits a compressed point.
    unsafe {
        blst_p1_mult(&raw mut point, blst_p1_generator(), scalar(value).b.as_ptr(), 255);
        blst_p1_compress(out.as_mut_ptr(), &raw const point);
    }
    out
}

fn g2(value: &blst_fr) -> [u8; BYTES_PER_G2_POINT] {
    let (mut point, mut out) = (blst_p2::default(), [0; BYTES_PER_G2_POINT]);
    // SAFETY: all pointers are valid, the scalar has 255 bits and `out` fits a compressed point.
    unsafe {
        blst_p2_mult(&raw mut point, blst_p2_generator(), scalar(value).b.as_ptr(), 255);
        blst_p2_compress(out.as_mut_ptr(), &raw const point);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::{eip4844::Blob, eip7594::BlobTransactionSidecarEip7594};

    #[test]
    fn custom_setup_proofs_fail_against_mainnet() {
        let settings = custom_kzg_settings();
        let mut blob = Blob::default();
        blob[31] = 1;
        let sidecar =
            BlobTransactionSidecarEip7594::try_from_blobs_with_settings(vec![blob], settings.get())
                .unwrap();
        let hashes = sidecar.versioned_hashes().collect::<Vec<_>>();
        assert!(sidecar.validate(&hashes, settings.get()).is_ok());
        assert!(sidecar.validate(&hashes, EnvKzgSettings::Default.get()).is_err());
    }
}
