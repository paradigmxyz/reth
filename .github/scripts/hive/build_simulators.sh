#!/usr/bin/env bash
set -eo pipefail

eels_tag="hegota-devnet-v0.0.0"
enginex_tag="${eels_tag}@sha256:d00eff59a245130f6afc46e36f666a823c6cc01861ed75313140d540494e5342"
wirex_tag="${eels_tag}@sha256:71110f7a2f04aa0372d3d37d28bab596580e0ed2f5cf071503e018f0c6789f57"

# Create the hive_assets directory
mkdir hive_assets/

cd hivetests
go build .

./hive -client reth # first builds and caches the client

# Run each hive command in the background for each simulator and wait
echo "Building images"
./hive -client reth --sim "ethereum/eels/consume-enginex" \
    --sim.buildarg tag="${enginex_tag}" \
    --sim.timelimit 1s || true &
./hive -client reth --sim "ethereum/eels/consume-wirex" \
    --sim.buildarg tag="${wirex_tag}" \
    --sim.timelimit 1s || true &
wait

# Run docker save in parallel, wait and exit on error
echo "Saving images"
saving_pids=( )
docker save hive/hiveproxy:latest -o ../hive_assets/hiveproxy.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/consume-enginex:latest -o ../hive_assets/eels_enginex.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/consume-wirex:latest -o ../hive_assets/eels_wirex.tar & saving_pids+=( $! )
for pid in "${saving_pids[@]}"; do
    wait "$pid" || exit
done

# Make sure we don't rebuild images on the CI jobs
git apply ../.github/scripts/hive/no_sim_build.diff
go build .
mv ./hive ../hive_assets/
