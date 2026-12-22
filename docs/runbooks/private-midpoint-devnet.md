# Private midpoint devnet

This launcher starts a fresh local L1, Composer, proof signer and L1-only follower. Ethereum slots are 12 seconds and L2 blocks are two seconds apart. A live Sync with L2 timestamp +6 targets L1 +12. The ordinary children at +8, +10 and +12 can admit new transactions while settlement is pending. A transaction must succeed in order on every covered Sync outcome after executing all earlier published children on that branch. The launcher sets `historyUpdateOffset` to 5 so only Sync blocks can import history. Other offsets are untested and can prevent replay after an L1 reorg.

During an ordinary-only post, each of those three children can admit transactions when it descends from the exact empty or history-only block committed by the sole outstanding attempt. A different Sync ancestor or overlapping attempts keep the ordinary pool on hold while coverage is uncertain.

At +14 and +16, an unresolved covered window or outstanding minimal post holds the entire ordinary pool. A fresh build can use ordinary EVM rules when no attempt remains unresolved and a completed scan confirms the local Sync or passes the target with an empty Sync. Without that evidence even a block with no recorded window or attempt withholds reverting transactions. A late scan can delay inclusion into another window.

If A needs G2 and only G1 settles, A can now revert, pay gas and consume its nonce. A later G2 retry does not repeat A. An L1 reorg can replace that receipt.

For a retained window on the same base, recovery replays the recorded +8, +10 and +12 bodies in order, as well as any +14 or +16 block published empty while unresolved. Hashes and receipts can change. Once settlement covers the window, later cross-chain preparation can discard its record. Reorgs after eviction and Composer restarts have no ordering guarantee. Repeated speculative execution has no separate work quota. Use controlled traffic.

## Start

Use the repository's Rust and Foundry build environment on a Linux host with Docker, a user systemd manager, systemd-socket-activate, systemd-socket-proxyd, curl, jq, ripgrep and Python 3. The launcher uses the locally cached python:3.13-slim-trixie image and runs its role processes in a container with only loopback networking.

```bash
forge build --root contracts
cargo +1.100.0 build --locked -p eez-node -p eez-follower -p eez-proof-signer \
  --bin eez-composer --bin eez-follower --bin eez-proof-signer \
  --features eez-proof-signer/offline-midpoint-prototype
cargo +1.100.0 build --locked -p eez-testkit --example midpoint_devnet \
  --features offline-midpoint-e2e
bash scripts/start-midpoint-devnet.sh
```

The launcher uses target/debug for the three roles by default. Set EEZ_TEST_RUNTIME_BIN_DIR to use an already verified midpoint build. The run directory printed at startup contains network.json with the chain and probe identities, endpoints with the host URLs, the process logs and stop.sh. Each start creates a separate network.

## Use

Use **l2-front** for wallet submissions and Composer methods, **l2** for the producer’s ordinary Ethereum RPC, **l1-front** for cross-chain ingress on L1, and **follower** for independently derived safe blocks. **l1** serves the local canonical L1. All five host endpoints bind to 127.0.0.1. The fixture uses L1 chain ID 1337, L2 chain ID 1 and public development accounts. Use a separate development wallet for this network.

Copy the printed run directory into the first command.

```bash
cd /path/to/printed/run-directory
wallet_rpc=$(awk '$1 == "l2-front" {print $2}' endpoints)
follower_rpc=$(awk '$1 == "follower" {print $2}' endpoints)
cast block-number --rpc-url "$wallet_rpc"
cast block safe --rpc-url "$follower_rpc" --field hash
```

Run `./stop.sh` from the run directory to stop this instance and its host proxies. Process logs and exercise records stay in the run directory. The devnet is disposable. Starting another instance creates a fresh genesis.

## Check the three published children

After building the midpoint role binaries and contracts above, run the four settlement cases and both minimal posts. The rejected-source case checks that a failed cross-chain request leaves ordinary admission open at +8, +10 and +12. Each case starts its own local network. The settlement cases submit at +7, +9 and +11, exercise consecutive nonces and branch-dependent block hashes, and check signed transaction order, receipts, hashes and state roots against an L1-only follower.

```bash
(
  set -e
  export EEZ_TEST_PREBUILT=1 EEZ_TEST_RUNTIME_BIN_DIR="$PWD/target/debug"
  export EEZ_TEST_PROOF_SIGNER_BIN="$EEZ_TEST_RUNTIME_BIN_DIR/eez-proof-signer"
  for outcome in full g1_only registration_only confirmed_miss ordinary_only_post_admits_on_all_three_ticks rejected_only_post_admits_on_all_three_ticks; do
    cargo +1.100.0 test --locked -p eez-node-e2e --features offline-midpoint-e2e \
      --test node_e2e -- "midpoint_settlement::$outcome" --exact --ignored --nocapture
  done
)
```

## Offline checks

Run the three signer controls for partial commitment rejection, +8 eligibility and independent prefix replay without starting a devnet.

```bash
cargo +1.100.0 test --locked -p eez-proof-signer --bin eez-proof-signer \
  --features offline-midpoint-prototype -- 'history_observations::midpoint::' --ignored --test-threads=1
```
