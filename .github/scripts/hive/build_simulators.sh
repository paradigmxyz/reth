#!/usr/bin/env bash
set -eo pipefail

eels_tag="hegota-devnet-0"
enginex_tag="${eels_tag}@sha256:f163ca04dfef48a7e8eb17ea17868b373351dfebdaee3ab5913411e9b8a938fb"
wirex_tag="${eels_tag}@sha256:c24a182e6dee73dc813844f134a1a81f86af366f979280398ca0568081469bb7"
stable_tag="v21.0.3"
reorg_tag="${stable_tag}@sha256:3bad340f1f8d24809beb93b8ba06a89ca854b604d7af136ed3fec9939a0af010"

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
./hive -client reth --sim "ethereum/eels/consume-reorg" \
    --sim.buildarg tag="${reorg_tag}" \
    --sim.timelimit 1s || true &
./hive -client reth --sim "ethereum/eels/execute-blobs" \
    --sim.buildarg tag="${stable_tag}" \
    --sim.buildarg fork=Amsterdam \
    --sim.timelimit 1s || true &
wait

# Apply the client-reuse fix to the pinned WireX image before exporting it.
docker build -t hive/simulators/ethereum/eels/consume-wirex:latest -f - ../.github/scripts/hive <<'EOF'
FROM hive/simulators/ethereum/eels/consume-wirex:latest
RUN --mount=type=bind,source=wirex-replace-stalled-client.patch,target=/tmp/wirex.patch cd /execution-specs && git apply /tmp/wirex.patch
EOF

# Run docker save in parallel, wait and exit on error
echo "Saving images"
saving_pids=( )
docker save hive/hiveproxy:latest -o ../hive_assets/hiveproxy.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/consume-enginex:latest -o ../hive_assets/eels_enginex.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/consume-wirex:latest -o ../hive_assets/eels_wirex.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/consume-reorg:latest -o ../hive_assets/eels_reorg.tar & saving_pids+=( $! )
docker save hive/simulators/ethereum/eels/execute-blobs:latest -o ../hive_assets/eels_blobs.tar & saving_pids+=( $! )
for pid in "${saving_pids[@]}"; do
    wait "$pid" || exit
done

# Make sure we don't rebuild images on the CI jobs
git apply ../.github/scripts/hive/no_sim_build.diff
go build .
mv ./hive ../hive_assets/
