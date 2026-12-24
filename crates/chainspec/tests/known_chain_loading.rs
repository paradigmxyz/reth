//! Regression coverage for loading the known chain specs only on demand.
//!
//! The known specs are process-wide statics, so this test needs a process in which no other test
//! loads them. A separate file guarantees that for `cargo test` as well as for nextest.

use alloy_genesis::{ChainConfig, Genesis};
use alloy_primitives::U256;
use reth_chainspec::{
    mainnet::{MAINNET_PARIS_BLOCK, MAINNET_PARIS_TTD},
    sepolia::{SEPOLIA_PARIS_BLOCK, SEPOLIA_PARIS_TTD},
    Chain, ChainSpec, EthereumHardfork, EthereumHardforks, ForkCondition, DEV, HOLESKY, HOODI,
    MAINNET, SEPOLIA,
};
use reth_primitives_traits::sync::LazyLock;

#[test]
fn custom_genesis_does_not_load_known_chains() {
    for (chain, known, ttd, fork_block, activation_block_number) in [
        // Merged at genesis. Holesky and Hoodi only differ in their genesis hash here.
        (Chain::mainnet(), &MAINNET, U256::ZERO, Some(0), 0),
        (Chain::sepolia(), &SEPOLIA, U256::ZERO, Some(0), 0),
        (Chain::holesky(), &HOLESKY, U256::ZERO, Some(0), 0),
        (Chain::hoodi(), &HOODI, U256::ZERO, Some(0), 0),
        (Chain::dev(), &DEV, U256::ZERO, Some(0), 0),
        // The merge height of the known chain only applies to its own TTD.
        (Chain::mainnet(), &MAINNET, U256::ZERO, None, 0),
        (Chain::dev(), &DEV, U256::ONE, None, 0),
        // Shadow forks without a netsplit block use the merge height of the known chain.
        (Chain::mainnet(), &MAINNET, MAINNET_PARIS_TTD, None, MAINNET_PARIS_BLOCK),
        (Chain::sepolia(), &SEPOLIA, SEPOLIA_PARIS_TTD, None, SEPOLIA_PARIS_BLOCK),
    ] {
        let spec = ChainSpec::from(Genesis {
            config: ChainConfig {
                chain_id: chain.id(),
                merge_netsplit_block: fork_block,
                terminal_total_difficulty: Some(ttd),
                ..Default::default()
            },
            ..Default::default()
        });

        assert_eq!(
            spec.ethereum_fork_activation(EthereumHardfork::Paris),
            ForkCondition::TTD { activation_block_number, fork_block, total_difficulty: ttd },
            "{chain}"
        );
        assert!(LazyLock::get(known).is_none(), "TTD {ttd} loaded the {chain} spec");
    }
}
