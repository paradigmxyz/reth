use alloy_eips::eip4844::{
    c_kzg::KzgSettings,
    env_settings::EnvKzgSettings,
    trusted_setup_points::{FIELD_ELEMENTS_PER_BLOB, NUM_G1_POINTS, NUM_G2_POINTS},
    BLS_MODULUS,
};
use alloy_primitives::U256;
use blst::{min_pk, min_sig};
use std::{
    iter,
    sync::{Arc, OnceLock},
};

// The secret of the test setup, known so it can be built quickly.
const TAU: U256 = U256::from_limbs([1337, 0, 0, 0]);
// The generator of the scalar field's multiplicative group the blob domain is taken from.
const PRIMITIVE_ROOT: U256 = U256::from_limbs([7, 0, 0, 0]);

/// Returns KZG settings of an insecure trusted setup that differs from mainnet's, so proofs made
/// with it fail against the default settings.
pub fn custom_kzg_settings() -> EnvKzgSettings {
    static SETTINGS: OnceLock<EnvKzgSettings> = OnceLock::new();
    SETTINGS
        .get_or_init(|| {
            let n = U256::from(FIELD_ELEMENTS_PER_BLOB);
            let root = PRIMITIVE_ROOT.pow_mod((BLS_MODULUS - U256::ONE) / n, BLS_MODULUS);
            let mul = |a: U256, b: U256| a.mul_mod(b, BLS_MODULUS);
            let powers =
                |base| iter::successors(Some(U256::ONE), move |&power| Some(mul(power, base)));
            // `L_i(tau) = w^i (tau^n - 1) / (n (tau - w^i))` over the roots of unity `w^i`.
            let scale =
                mul(TAU.pow_mod(n, BLS_MODULUS) - U256::ONE, n.inv_mod(BLS_MODULUS).unwrap());
            let lagrange = |w: U256| {
                let denominator = TAU.add_mod(BLS_MODULUS - w, BLS_MODULUS);
                mul(mul(w, scale), denominator.inv_mod(BLS_MODULUS).unwrap())
            };
            // A secret key's public key is the key times the generator.
            let g1 = |x: U256| {
                min_pk::SecretKey::from_bytes(&x.to_be_bytes::<32>()).unwrap().sk_to_pk().compress()
            };
            let g2 = |x: U256| {
                min_sig::SecretKey::from_bytes(&x.to_be_bytes::<32>())
                    .unwrap()
                    .sk_to_pk()
                    .compress()
            };
            let g1_monomial = powers(TAU).take(NUM_G1_POINTS).flat_map(g1).collect::<Vec<_>>();
            let g1_lagrange =
                powers(root).take(NUM_G1_POINTS).map(lagrange).flat_map(g1).collect::<Vec<_>>();
            let g2_monomial = powers(TAU).take(NUM_G2_POINTS).flat_map(g2).collect::<Vec<_>>();
            let settings =
                KzgSettings::load_trusted_setup(&g1_monomial, &g1_lagrange, &g2_monomial, 0)
                    .expect("valid trusted setup");
            EnvKzgSettings::Custom(Arc::new(settings))
        })
        .clone()
}
