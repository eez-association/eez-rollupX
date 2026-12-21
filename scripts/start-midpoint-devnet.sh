#!/usr/bin/env bash
# Start a fresh private midpoint network with verified role binaries and a local
# Docker image. Only the five Unix-socket RPC bridges reach host loopback.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
root=$PWD
roles=$(realpath "${EEZ_TEST_RUNTIME_BIN_DIR:-target/debug}")
runner="$root/target/debug/examples/midpoint_devnet"
for exe in "$roles"/eez-{composer,follower,proof-signer} "$runner"; do test -x "$exe"; done
image=$(docker image inspect python:3.13-slim-trixie --format '{{.Id}}')
ipc=$(mktemp -d /tmp/eez-midpoint-XXXXXX)
name=${ipc##*/}
run="$root/artifacts/midpoint/devnet/$name"
mkdir -p "$run/tmp" "$run/logs" "$run/state"
stop="$run/stop.sh"
fronts=(l1 l2 follower l1-front l2-front)
cat > "$stop" <<'STOP'
#!/usr/bin/env bash
set -eu
cd "$(dirname "$0")"
if test -f proxy-units; then
    while IFS= read -r unit; do
        systemctl --user stop "$unit" 2>/dev/null || true
    done < proxy-units
fi
if test -s container-id; then
    read -r cid < container-id
    if [[ $cid =~ ^[0-9a-f]{64}$ ]] && docker container inspect "$cid" >/dev/null 2>&1; then
        docker stop --timeout 20 "$cid"
    fi
fi
STOP
chmod 700 "$stop"
trap '"$stop" >/dev/null 2>&1 || true' EXIT
printf 'Run directory: %s\n' "$run"
docker run --detach --rm --name "$name" --pull=never --network none --read-only \
  --user "$(id -u):$(id -g)" --cap-drop=ALL --security-opt=no-new-privileges \
  --init --tmpfs /tmp:rw,nosuid,nodev --workdir /data \
  -e HOME=/data -e TMPDIR=/data/tmp -e CARGO_MANIFEST_DIR=/src/crates/eez-testkit \
  -e EEZ_TEST_PREBUILT=1 -e EEZ_TEST_RUNTIME_BIN_DIR=/roles -e EEZ_TEST_PROOF_SIGNER_BIN=/roles/eez-proof-signer \
  -e EEZ_TEST_LOG_DIR=/data/logs -e EEZ_TEST_DATADIR_DIR=/data/state \
  -v "$run:/data" -v "$ipc:/rpc" -v "$roles:/roles:ro" -v "$runner:/midpoint:ro" \
  -v "$root/crates/eez-testkit/Cargo.toml:/src/crates/eez-testkit/Cargo.toml:ro" \
  -v "$root/crates/eez-node-e2e/tests/fixtures:/src/crates/eez-node-e2e/tests/fixtures:ro" \
  -v "$root/contracts/out:/src/contracts/out:ro" \
  -v "$root/scripts/builder-stub.py:/src/scripts/builder-stub.py:ro" \
  -v "$root/scripts/native-l1-consensus.py:/src/scripts/native-l1-consensus.py:ro" \
  --entrypoint /bin/sh "$image" -c 'exec /midpoint /rpc >/data/owner.log 2>&1' \
  > "$run/container-id"
for ((i=0;i<120;i++)); do
    if test -f "$ipc/network.json"; then break; fi
    if ! docker inspect --format '{{.State.Running}}' "$name" 2>/dev/null | rg -qx true; then
        echo 'Devnet exited during startup; see the run directory.' >&2
        exit 1
    fi
    sleep 1
done
test -f "$ipc/network.json"
cp "$ipc/network.json" "$run/network.json"
for front in "${fronts[@]}"; do
    port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
    systemd-run --quiet --user --collect --unit="$name-$front" \
      /usr/bin/systemd-socket-activate --listen="127.0.0.1:$port" /usr/lib/systemd/systemd-socket-proxyd "$ipc/$front.sock"
    printf '%s\n' "$name-$front.service" >> "$run/proxy-units"
    url="http://127.0.0.1:$port"
    curl -fsS --noproxy '*' --retry 5 --retry-connrefused --retry-delay 1 --max-time 10 \
      -H 'Content-Type: application/json' --data '{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]}' "$url" |
      jq -e '.result | type == "string"' >/dev/null
    printf '%s %s\n' "$front" "$url" | tee -a "$run/endpoints"
done
printf 'Stop with %s\n' "$stop"
trap - EXIT
