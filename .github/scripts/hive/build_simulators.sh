#!/usr/bin/env bash
set -eo pipefail

# Heze v4.1.0 fixtures from devnets/heze/4.
eels_tag="heze-devnet-v4.1.0"
rlp_tag="${eels_tag}@sha256:77ae67fee17867b9c331bcd0148a5537a3974aa81e025fc9d0a8e09b80165e6b"
enginex_tag="${eels_tag}@sha256:5d73a9254ada1677f8e82cfd63f2a6f449e433537e718e643a4010d2f857c57b"
wirex_tag="${eels_tag}@sha256:e12f3be8bc152d972602435d8a29cbfc8800bf4e501dc0d46ec958ca97a6b618"
stable_tag="v21.0.3"
reorg_tag="${stable_tag}@sha256:3bad340f1f8d24809beb93b8ba06a89ca854b604d7af136ed3fec9939a0af010"

# Create the hive_assets directory
mkdir hive_assets/

cd hivetests
git apply ../.github/scripts/hive/heze_timestamp.diff
go build .

./hive -client reth # first builds and caches the client

# Run each hive command in the background for each simulator and wait
echo "Building images"
./hive -client reth --sim "ethereum/eels/consume-rlp" \
    --sim.buildarg tag="${rlp_tag}" \
    --sim.timelimit 1s || true &
./hive -client reth --sim "ethereum/eels/consume-enginex" \
    --sim.buildarg tag="${enginex_tag}" \
    --sim.timelimit 1s || true &
./hive -client reth --sim "ethereum/eels/consume-wirex" \
    --sim.buildarg tag="${wirex_tag}" \
    --sim.timelimit 1s || true &
./hive -client reth --sim "ethereum/eels/consume-reorg" \
    --sim.buildarg tag="${reorg_tag}" \
    --sim.timelimit 1s || true &
./hive -client reth --sim "ethereum/eels/execute-blobs" \
    --sim.buildarg tag="${stable_tag}" \
    --sim.buildarg fork=Amsterdam \
    --sim.timelimit 1s || true &
./hive -client reth --sim "ethereum/engine" -sim.timelimit 1s || true &
./hive -client reth --sim "devp2p" -sim.timelimit 1s || true &
./hive -client reth --sim "ethereum/rpc-compat" -sim.timelimit 1s || true &
./hive -client reth --sim "smoke/genesis" -sim.timelimit 1s || true &
./hive -client reth --sim "smoke/network" -sim.timelimit 1s || true &
./hive -client reth --sim "ethereum/sync" -sim.timelimit 1s || true &
wait

# Run docker save in parallel, wait and exit on error
echo "Saving images"
saving_pids=( )
docker save hive/hiveproxy:latest -o ../hive_assets/hiveproxy.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/consume-rlp:latest -o ../hive_assets/eels_rlp.tar & saving_pids+=( $! )
docker save hive/simulators/devp2p:latest -o ../hive_assets/devp2p.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/engine:latest -o ../hive_assets/engine.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/rpc-compat:latest -o ../hive_assets/rpc_compat.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/consume-enginex:latest -o ../hive_assets/eels_enginex.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/consume-wirex:latest -o ../hive_assets/eels_wirex.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/consume-reorg:latest -o ../hive_assets/eels_reorg.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/execute-blobs:latest -o ../hive_assets/eels_blobs.tar & saving_pids+=( $! )
docker save hive/simulators/smoke/genesis:latest -o ../hive_assets/smoke_genesis.tar & saving_pids+=( $! )
docker save hive/simulators/smoke/network:latest -o ../hive_assets/smoke_network.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/sync:latest -o ../hive_assets/ethereum_sync.tar & saving_pids+=( $! )
for pid in "${saving_pids[@]}"; do
    wait "$pid" || exit
done

# Make sure we don't rebuild images on the CI jobs
git apply ../.github/scripts/hive/no_sim_build.diff
go build .
mv ./hive ../hive_assets/
