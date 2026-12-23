# Kurtosis local network: canonical L1, builder stack, and eez-node.

ethereum_package = import_module(
    "github.com/ethpandaops/ethereum-package/main.star@199620b24ac979c676010c5a68b2893c2bce4f1f"
)
blockscout = import_module("./blockscout.star")
blobscan = import_module("./blobscan.star")
resources = import_module("./resources.star")

# Pair A fixed ports inside the enclave.
EMBEDDED_L1_RPC_PORT = 18545
EMBEDDED_L1_ENGINE_PORT = 18551
L2_RPC_PORT = 18688
L2_ENGINE_PORT = 18684
L2_P2P_PORT = 30640
L1_XCHAIN_PORT = 18999
L2_XCHAIN_PORT = 18998
BUILDER_FLASHBOTS_RPC_PORT = 8645
PROOF_SIGNER_GRPC_PORT = 50061
UI_HTTP_PORT = 8080
EXTRA_FOLLOWER_RPC_PORT = 8545
EXTRA_FOLLOWER_AUTH_PORT = 8551
EXTRA_FOLLOWER_P2P_PORT = 30303
L2_CHAIN_ID = "696990"


def settlement_environment(values):
    # Preserve the node's authoritative parsing and defaults. This layer only
    # transports explicit strings and catches misspelled deployment keys.
    allowed = [
        "EEZ_PROVER_STREAM_MAX_IN_FLIGHT",
        "EEZ_SETTLEMENT_PURE_L2_MODE", "EEZ_SETTLEMENT_PURE_L2_INTERVAL_MS",
        "EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS",
        "EEZ_SETTLEMENT_START_AFTER_BLOCK",
        "EEZ_SETTLEMENT_START_DELAY_MS",
        # Preserve obsolete values for the node's actionable migration error.
        "EEZ_PREPARATION_TIME_MS",
        "EEZ_SETTLEMENT_BLOB_FULLNESS_BPS", "EEZ_MAX_BLOBS_PER_BATCH",
        "EEZ_MAX_POSTBATCH_GAS", "EEZ_L1_POSTBATCH_PRIORITY_FEE",
        "EEZ_L1_POSTBATCH_PRIORITY_PERCENTILE",
        "EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE", "EEZ_L1_POSTBATCH_MAX_PRIORITY_FEE",
        "EEZ_L1_POSTBATCH_CROSS_CHAIN_PRIORITY_PERCENTILE",
        "EEZ_L1_POSTBATCH_CROSS_CHAIN_MAX_PRIORITY_FEE",
        "EEZ_L1_POSTBATCH_MAX_FEE_PER_GAS", "EEZ_L1_POSTBATCH_MAX_FEE_PER_BLOB_GAS",
        "EEZ_L1_POSTBATCH_EXECUTION_HEADROOM_BPS", "EEZ_L1_POSTBATCH_BLOB_HEADROOM_BPS",
        "EEZ_L1_POSTBATCH_GAS_MARGIN_BPS",
        "EEZ_L2_FEE_RECIPIENT",
        "EEZ_FEES_L1_TO_L2_ENABLED",
        "EEZ_FEES_L2_TO_L1_ENABLED",
        "EEZ_FEES_L1_PER_L2_NUMERATOR",
        "EEZ_FEES_L1_PER_L2_DENOMINATOR",
        "EEZ_FEES_PROVING_COST_L1",
        "EEZ_FEES_OPERATIONS_COST_L1",
        "EEZ_FEES_TREASURY_COST_L1",
        "EEZ_FEES_RISK_BPS",
        "EEZ_FEES_PROFIT_BPS",
        "EEZ_FEES_EXCLUDED_SENDERS",
        "EEZ_FEES_QUOTE_BASE_FEE_PERCENT",
        "EEZ_FEES_L1_REFUND_RECIPIENT",
        "EEZ_FEES_L1_REFUND_PERCENT",
        # Preserve obsolete inputs for Composer migration errors.
        "EEZ_FEES_VALID_UNTIL_L1_TIMESTAMP",
        "EEZ_L2_FEE_SHADOW_POLICY", "EEZ_L2_FEE_ENFORCE_TARIFF", "EEZ_L1_FEE_REFUND_POLICY",
    ]
    result = {}
    for name, value in values.items():
        if name not in allowed or type(value) != "string":
            fail("settlement_env requires a recognized environment name and a quoted string: " + name)
        result[name] = value
    for name in [
        "EEZ_SETTLEMENT_START_AFTER_BLOCK",
        "EEZ_SETTLEMENT_PURE_L2_MODE",
        "EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS",
        "EEZ_L1_POSTBATCH_MAX_FEE_PER_GAS",
        "EEZ_L1_POSTBATCH_MAX_FEE_PER_BLOB_GAS",
    ]:
        if name not in result:
            fail("settlement_env requires " + name)
    if "EEZ_L1_POSTBATCH_PRIORITY_FEE" not in result and "EEZ_L1_POSTBATCH_MAX_PRIORITY_FEE" not in result:
        fail("settlement_env requires EEZ_L1_POSTBATCH_MAX_PRIORITY_FEE when using fee-history estimation")
    return result


def run(plan, args):
    eth_args = args["ethereum_package"]
    eez = args.get("eez", {})
    enable_explorers = eez.get("enable_explorers", False)
    enable_blobscan = eez.get("enable_blobscan", False)
    enable_ui = eez.get("enable_ui", True)
    enable_demo_apps = eez.get("enable_demo_apps", enable_ui)

    poster_key = eez.get("poster_key", "")
    proof_signer_key = eez.get("proof_signer_key", "")
    if (
        poster_key in ["", "0xCHANGE_ME"]
        or proof_signer_key in ["", "0xCHANGE_ME"]
    ):
        fail(
            "set eez.poster_key and eez.proof_signer_key in the args file "
            + "(set deterministic test keys in the selected args file)"
        )

    blob_sidecar_encoding = eez.get("blob_sidecar_encoding", "")
    if blob_sidecar_encoding not in ["eip4844", "eip7594"]:
        fail(
            "set eez.blob_sidecar_encoding explicitly to eip4844 or eip7594 "
            + "for the selected L1 fork"
        )

    # Pair B: canonical L1, validators, and MEV stack.
    eth = ethereum_package.run(resources.relay_startup_plan(plan), eth_args)
    resources.configure_mev_relay_cpu(plan, eth_args, eez.get("mev_relay_cpu", None))

    participants = eth.all_participants
    l1_el = participants[0].el_context
    l1_cl = participants[0].cl_context

    # Feed the follower all Pair B beacon peers for stable block gossip.
    cl_enrs = [p.cl_context.enr for p in participants]
    cl_multiaddrs = [p.cl_context.multiaddr for p in participants]
    cl_peer_ids = [p.cl_context.peer_id for p in participants]

    # Find the rbuilder participant.
    builder_el = None
    for p in participants:
        if "builder" in p.el_context.service_name:
            builder_el = p.el_context
            break

    # One relay URL or a comma-separated list, passed unchanged to the
    # Composer's EEZ_L1_BUILDER_RPC_URL (validated there). Defaults to the
    # enclave's single rbuilder.
    builder_rpc = eez.get("builder_rpc_url", "")
    if builder_rpc == "":
        if builder_el == None:
            fail(
                "no rbuilder participant found (service name containing 'builder'); "
                + "set eez.builder_rpc_url explicitly"
            )
        builder_rpc = "http://{}:{}".format(
            builder_el.dns_name, BUILDER_FLASHBOTS_RPC_PORT
        )

    chain_id = str(eth_args.get("network_params", {}).get("network_id", "7331"))
    l2_chain_id = L2_CHAIN_ID

    if enable_blobscan:
        blobscan.launch(
            plan=plan,
            chain_id=chain_id,
            execution_rpc_url=l1_el.rpc_http_url,
            beacon_rpc_url=l1_cl.beacon_http_url,
            params={
                "api_image": eez["blobscan_api_image"],
                "web_image": eez["blobscan_web_image"],
                "indexer_image": eez["blobscan_indexer_image"],
                "postgres_image": eez["blobscan_postgres_image"],
                "redis_image": eez["blobscan_redis_image"],
                "indexer_rust_log": eez.get("blobscan_indexer_rust_log", "info"),
            },
        )

    # Pair A engine API JWT.
    jwt = plan.run_sh(
        description="mint engine-API JWT (embedded reth <-> follower)",
        image="alpine:3.20",
        run="mkdir -p /jwt && tr -dc 'a-f0-9' < /dev/urandom | head -c 64 > /jwt/jwtsecret",
        store=[StoreSpec(src="/jwt/jwtsecret", name="eez-jwt")],
    )

    # The devnet pins L1 block zero as its genesis reference: it is final by
    # definition, so startup does not wait the 20+ minutes a fresh
    # mainnet-preset beacon chain needs for its first finalized checkpoint.
    # An open RPC port alone is still insufficient; wait for the header itself.
    plan.wait(
        service_name=l1_el.service_name,
        recipe=PostHttpRequestRecipe(
            port_id="rpc",
            endpoint="/",
            body='{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["0x0",false]}',
            extract={"available": '.error == null and (.result | type == "object")'},
        ),
        field="extract.available",
        assertion="==",
        target_value=True,
        interval="2s",
        timeout="300s",
        description="wait for the canonical L1 genesis reference",
    )

    history_environment = {}
    if "history_update_offset" in eez:
        offset = eez["history_update_offset"]
        if type(offset) != "int" or offset < 0:
            fail("eez.history_update_offset must be a nonnegative integer")
        # deploy.sh validates the offset against the configured Sync interval
        # and binds it into genesis and the on-chain offline profile.
        history_environment["EEZ_L2_HISTORY_UPDATE_OFFSET"] = str(offset)

    # Deploy protocol contracts and emit /out/deployments.env + /out/l2-genesis.json.
    deploy = plan.run_sh(
        description="deploy EEZ contracts + generate L2 genesis on the shared L1",
        image=eez.get("deploy_image", "eez-deploy:dev"),
        files={"/genesis": "el_cl_genesis_data"},
        env_vars=dict({
            "EEZ_L1_RPC_URL": l1_el.rpc_http_url,
            "EEZ_L1_CHAIN_CONFIG": "/genesis/genesis.json",
            "EEZ_L1_POSTER_KEY": poster_key,
            "EEZ_PROOF_SIGNER_KEY": proof_signer_key,
            # Public fixture recipient, bound into the rendered genesis/profile.
            "EEZ_L2_TREASURY_RECIPIENT": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
            "EEZ_L1_BLOCK_TIME_MS": str(eez.get("l1_block_time_ms", 12000)),
            "EEZ_L2_BLOCK_TIME_MS": str(eez.get("l2_block_time_ms", 2000)),
            "EEZ_DEPLOYMENTS_FILE": "/out/deployments.env",
            # Workloads fund L2 accounts from the public development keys.
            "EEZ_GENESIS_BASE": "/repo/genesis.dev.json",
            # Private devnet only: L1 block zero needs no finality wait.
            "EEZ_L1_REFERENCE": "genesis",
            "EEZ_GENESIS_OUT": "/out/l2-genesis.json",
        }, **history_environment),
        run="mkdir -p /out && bash /repo/scripts/deploy.sh && cp -R /repo/contracts/broadcast /out/foundry-broadcast",
        store=[StoreSpec(src="/out", name="eez-deployments")],
        wait="900s",
    )

    capture = "prove_capture_image" in eez
    tls_outputs = [StoreSpec(src="/tls/signer", name="eez-signer-tls"),
                   StoreSpec(src="/tls/composer", name="eez-composer-tls")]
    if capture:
        tls_outputs.extend([StoreSpec(src="/tls/capture-server", name="eez-capture-server-tls"),
                            StoreSpec(src="/tls/capture-client", name="eez-capture-client-tls")])
    tls = plan.run_sh(
        description="mint isolated prover transport identities",
        image=eez.get("deploy_image", "eez-deploy:dev"),
        # Shipping images can run under different UIDs. Each receives only its role artifact.
        run="bash /usr/local/bin/mint-prover-tls.sh /tls {} eez-proof-signer:{} eez-prove-capture:{} && chmod -R a+rX /tls".format(
            "capture" if capture else "direct", PROOF_SIGNER_GRPC_PORT, PROOF_SIGNER_GRPC_PORT,
        ),
        store=tls_outputs,
    )
    signer_cmd = " ".join(
        [
            "set -eu;",
            "test -f /out/deployments.env;",
            "set -a; . /out/deployments.env; set +a;",
            "exec eez-proof-signer",
            "--listen-addr=0.0.0.0:{}".format(PROOF_SIGNER_GRPC_PORT),
            "--chain-config=/out/l2-genesis.json",
            "--l1-chain-config=/genesis/genesis.json",
        ]
    )
    if "proof_signer_max_request_blocks" in eez:
        block_limit = eez["proof_signer_max_request_blocks"]
        if type(block_limit) != "int" or block_limit <= 0:
            fail("eez.proof_signer_max_request_blocks must be a positive integer")
        signer_cmd += " --max-request-blocks={}".format(block_limit)

    plan.add_service(
        name="eez-proof-signer",
        config=ServiceConfig(
            image=eez.get("proof_signer_image", "eez-proof-signer:dev"),
            ports={
                "grpc": PortSpec(
                    number=PROOF_SIGNER_GRPC_PORT,
                    transport_protocol="TCP",
                    wait="2m",
                ),
            },
            files={
                "/tls/server": tls.files_artifacts[0],
                "/out": deploy.files_artifacts[0],
                "/genesis": "el_cl_genesis_data",
            },
            env_vars={
                "EEZ_PROOF_SIGNER_TLS_DIR": "/tls/server",
                "EEZ_PROOF_SIGNER_KEY": proof_signer_key,
                "RUST_LOG": eez.get("proof_signer_rust_log", "info"),
            },
            entrypoint=["/bin/sh", "-c"],
            cmd=[signer_cmd],
        ),
    )

    prover_url = "https://eez-proof-signer:{}".format(PROOF_SIGNER_GRPC_PORT)
    if capture:
        # Explicit opt-in test adapter. Only ACKed evidence and successful
        # finalizations are retained; the real signer remains authoritative.
        plan.add_service(
            name="eez-prove-capture",
            config=ServiceConfig(
                image=eez["prove_capture_image"],
                ports={"grpc": PortSpec(number=PROOF_SIGNER_GRPC_PORT, transport_protocol="TCP")},
                files={"/tls/server": tls.files_artifacts[2], "/tls/client": tls.files_artifacts[3]},
                env_vars={"EEZ_PROOF_SIGNER_TLS_DIR": "/tls/server", "EEZ_PROVER_TLS_DIR": "/tls/client"},
                entrypoint=["capture_prover"],
                cmd=["0.0.0.0:{}".format(PROOF_SIGNER_GRPC_PORT), prover_url, "/data/captures"],
            ),
        )
        prover_url = "https://eez-prove-capture:{}".format(PROOF_SIGNER_GRPC_PORT)

    # eez-node: embedded L1, composer, L2, and cross-chain fronts.
    eez_env = {
        "EEZ_L1_CHAIN": "devnet",
        "EEZ_L1_CHAIN_PATH": "/genesis/genesis.json",
        "EEZ_L1_CHAIN_CONFIG": "/genesis/genesis.json",
        "EEZ_L1_JWT_SECRET": "/jwt/jwtsecret",
        "EEZ_L1_HTTP_PORT": str(EMBEDDED_L1_RPC_PORT),
        "EEZ_L1_AUTH_PORT": str(EMBEDDED_L1_ENGINE_PORT),
        "EEZ_L1_CHAIN_ID": chain_id,
        "EEZ_L1_RPC_URL": "http://127.0.0.1:{}".format(EMBEDDED_L1_RPC_PORT),
        "EEZ_L1_BEACON_URL": l1_cl.beacon_http_url,
        "EEZ_L1_TARGET_RPC_URL": l1_el.rpc_http_url,
        "EEZ_L1_BUILDER_RPC_URL": builder_rpc,
        "EEZ_BUNDLE_CAPTURE_DIR": "/tmp/eez-bundle-captures",
        "EEZ_L1_TRUSTED_PEERS": l1_el.enode,
        "EEZ_L1_BLOCK_TIME_MS": str(eez.get("l1_block_time_ms", 12000)),
        "EEZ_L2_BLOCK_TIME_MS": str(eez.get("l2_block_time_ms", 2000)),
        "EEZ_PROOF_TIME_MS": str(eez.get("proof_time_ms", 5000)),
        "EEZ_SUBMISSION_SLACK_MS": str(eez.get("submission_slack_ms", 2500)),
        "EEZ_BUNDLE_SUBMISSION_LEAD_MS": str(eez.get("bundle_submission_lead_ms", 7500)),
        "EEZ_MAX_SPECULATIVE_DEPTH": str(eez.get("max_speculative_depth", 0)),
        "EEZ_MAX_USER_TXS_PER_BUNDLE": str(eez.get("max_user_txs_per_bundle", 50)),
        "EEZ_COMPOSER_DEBUG_LOGGING": "1"
        if eez.get("composer_debug_logging", False)
        else "0",
        "EEZ_L1_POSTER_KEY": poster_key,
        "EEZ_L1_BLOB_SIDECAR_ENCODING": blob_sidecar_encoding,
        "EEZ_PROVER_URL": prover_url,
        "EEZ_PROVER_TLS_DIR": "/tls/client",
        "EEZ_WITNESS_DB_PATH": "/data/witnesses",
        "EEZ_L2_DATADIR": "/data/l2",
        "EEZ_L2_HTTP_PORT": str(L2_RPC_PORT),
        "EEZ_L2_RPC_URL": "http://127.0.0.1:{}".format(L2_RPC_PORT),
        "EEZ_L1_XCHAIN_PORT": str(L1_XCHAIN_PORT),
        "EEZ_L2_XCHAIN_PORT": str(L2_XCHAIN_PORT),
        "EEZ_L2_AUTH_PORT": str(L2_ENGINE_PORT),
        "EEZ_L2_P2P_PORT": str(L2_P2P_PORT),
        "EEZL2_ADDRESS": "0x4b2760f84b83d6b3829e30a7573b0172b6d6402c",
        "RUST_LOG": eez.get("node_rust_log", "info"),
    }
    eez_env.update(settlement_environment(eez.get("settlement_env", {})))

    node_cmd = " ".join(
        [
            "set -eu;",
            "if [ \"$EEZ_COMPOSER_DEBUG_LOGGING\" = 1 ]; then export RUST_LOG='info,eez_composer=debug'; fi;",
            "echo 'eez-node: sourcing /out/deployments.env';",
            "test -f /out/deployments.env;",
            "grep -E '^(EEZ_REGISTRY_ADDRESS|EEZ_REGISTRY_DEPLOY_BLOCK|EEZ_ROLLUP_ID|EEZ_INITIAL_BLOCK_HASH|EEZ_L2_GENESIS_STATE_ROOT)=' /out/deployments.env;",
            "set -a; . /out/deployments.env; set +a;",
            'echo "eez-node: loaded EEZ_REGISTRY_ADDRESS=$EEZ_REGISTRY_ADDRESS EEZ_ROLLUP_ID=$EEZ_ROLLUP_ID EEZ_INITIAL_BLOCK_HASH=$EEZ_INITIAL_BLOCK_HASH";',
            "exec eez-composer node",
            "--chain=/out/l2-genesis.json",
            "--datadir=$EEZ_L2_DATADIR",
            "--log.stdout.format=json",
            "--log.file.max-files=0",
            "--http --http.addr=0.0.0.0 --http.port=$EEZ_L2_HTTP_PORT --http.api=eth,net,web3,debug,trace",
            "--authrpc.addr=127.0.0.1 --authrpc.port=$EEZ_L2_AUTH_PORT",
            "--port=$EEZ_L2_P2P_PORT --discovery.port=$EEZ_L2_P2P_PORT",
            "--discovery.v5.port=$((EEZ_L2_P2P_PORT+1))",
            "--ipcdisable --disable-discovery",
        ]
    )

    # Follower beacon drives eez-node's embedded reth over the engine API.
    plan.add_service(
        name="eez-node",
        config=ServiceConfig(
            image=eez.get("eez_node_image", "eez-node:dev"),
            ports={
                "l1-engine": PortSpec(
                    number=EMBEDDED_L1_ENGINE_PORT, transport_protocol="TCP"
                ),
                "l2-rpc": PortSpec(
                    number=L2_RPC_PORT,
                    transport_protocol="TCP",
                    application_protocol="http",
                ),
                "l1-xchain": PortSpec(
                    number=L1_XCHAIN_PORT,
                    transport_protocol="TCP",
                    application_protocol="http",
                ),
                "l2-xchain": PortSpec(
                    number=L2_XCHAIN_PORT,
                    transport_protocol="TCP",
                    application_protocol="http",
                ),
            },
            files={
                "/tls/client": tls.files_artifacts[1],
                "/out": deploy.files_artifacts[0],
                "/genesis": "el_cl_genesis_data",
                "/jwt": jwt.files_artifacts[0],
            },
            env_vars=eez_env,
            entrypoint=["/bin/sh", "-c"],
            cmd=[node_cmd],
        ),
    )

    plan.add_service(
        name="eez-follower",
        config=ServiceConfig(
            image=eez.get("follower_image", "sigp/lighthouse:v8.1.2"),
            private_ip_address_placeholder="FOLLOWER_IP",
            ports={
                "http": PortSpec(
                    number=5252, transport_protocol="TCP", application_protocol="http"
                ),
            },
            files={
                "/testnet": "el_cl_genesis_data",
                "/jwt": jwt.files_artifacts[0],
            },
            entrypoint=["lighthouse"],
            cmd=[
                "beacon_node",
                "--testnet-dir=/testnet",
                "--datadir=/data",
                "--execution-endpoint=http://eez-node:{}".format(
                    EMBEDDED_L1_ENGINE_PORT
                ),
                "--jwt-secrets=/jwt/jwtsecret",
                "--boot-nodes=" + ",".join(cl_enrs),
                "--libp2p-addresses=" + ",".join(cl_multiaddrs),
                "--trusted-peers=" + ",".join(cl_peer_ids),
                "--enable-private-discovery",
                "--disable-packet-filter",
                "--disable-enr-auto-update",
                "--enr-address=FOLLOWER_IP",
                "--enr-udp-port=9000",
                "--enr-tcp-port=9000",
                "--subscribe-all-subnets",
                "--listen-address=0.0.0.0",
                "--port=9000",
                "--http",
                "--http-address=0.0.0.0",
                "--http-port=5252",
                "--suggested-fee-recipient="
                + eez.get(
                    "fee_recipient", "0x0000000000000000000000000000000000000000"
                ),
            ],
        ),
    )

    # Optional L2 followers from other execution clients. Each one derives the
    # L2 from the canonical L1 and must serve JSON-RPC on EXTRA_FOLLOWER_RPC_PORT.
    # crates/eez-testkit/src/external.rs gives native tests the same inputs.
    # scripts/verify-extra-followers.sh compares them with eez-node. Their
    # definitions are kept in eez-extra-followers so a follower can join later.
    extra_specs = []
    for extra in eez.get("extra_followers", []):
        if type(extra.get("name")) != "string" or type(extra.get("image")) != "string":
            fail("each eez.extra_followers entry requires a name and an image")
        extra_env = {
            "EEZ_L1_RPC_URL": l1_el.rpc_http_url,
            "EEZ_L1_BEACON_URL": l1_cl.beacon_http_url,
            "EEZ_L1_CHAIN_ID": chain_id,
            "EEZ_L1_CHAIN_CONFIG": "/genesis/genesis.json",
            "EEZ_L2_CHAIN_ID": l2_chain_id,
            "EEZ_L2_GENESIS": "/out/l2-genesis.json",
            "EEZ_L2_BLOCK_TIME_MS": str(eez.get("l2_block_time_ms", 2000)),
            "EEZ_L2_REFERENCE_RPC_URL": "http://eez-node:{}".format(L2_RPC_PORT),
            "EEZ_DEPLOYMENTS_FILE": "/out/deployments.env",
            "EEZ_RPC_PORT": str(EXTRA_FOLLOWER_RPC_PORT),
            "EEZ_L2_AUTH_PORT": str(EXTRA_FOLLOWER_AUTH_PORT),
            "EEZ_L2_P2P_PORT": str(EXTRA_FOLLOWER_P2P_PORT),
        }
        for key, value in extra.get("env", {}).items():
            if key in extra_env:
                fail("eez.extra_followers env cannot replace the standard input {}".format(key))
            extra_env[key] = value
        extra_config = {
            "image": extra["image"],
            "ports": {
                "rpc": PortSpec(
                    number=EXTRA_FOLLOWER_RPC_PORT,
                    transport_protocol="TCP",
                    application_protocol="http",
                    wait="5m",
                ),
            },
            "files": {"/out": deploy.files_artifacts[0], "/genesis": "el_cl_genesis_data"},
            "env_vars": extra_env,
        }
        if "cmd" in extra:
            extra_config["cmd"] = extra["cmd"]
        plan.add_service(name=extra["name"], config=ServiceConfig(**extra_config))
        extra_specs.append({"name": extra["name"], "image": extra["image"], "env": extra_env, "cmd": extra.get("cmd", [])})
    if extra_specs:
        plan.render_templates(
            config={"extra-followers.json": struct(template=json.encode(extra_specs), data={})},
            name="eez-extra-followers",
        )

    demo = None
    if enable_demo_apps:
        demo_key = eez.get(
            "demo_private_key",
            "0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a",
        )
        demo = plan.run_sh(
            description="deploy interactive bridge + flash-loan demo contracts",
            image=eez.get("deploy_image", "eez-deploy:dev"),
            files={
                "/out": deploy.files_artifacts[0],
            },
            env_vars={
                "EEZ_L1_RPC_URL": l1_el.rpc_http_url,
                "EEZ_L2_RPC_URL": "http://eez-node:{}".format(L2_RPC_PORT),
                "EEZ_DEPLOYMENTS_FILE": "/out/deployments.env",
                "EEZ_UI_DEMO_PRIVATE_KEY": demo_key,
                "EEZ_UI_DEMO_OUT": "/demo/demo.env",
            },
            run="mkdir -p /demo && bash /repo/scripts/deploy-ui-demo.sh",
            store=[StoreSpec(src="/demo", name="eez-ui-demo")],
            wait="900s",
        )

    if enable_ui:
        ui_files = {
            "/out": deploy.files_artifacts[0],
        }
        if demo != None:
            ui_files["/demo"] = demo.files_artifacts[0]

        plan.add_service(
            name="eez-ui",
            config=ServiceConfig(
                image=eez.get("ui_image", "eez-rollup-ui:dev"),
                ports={
                    "http": PortSpec(
                        number=UI_HTTP_PORT,
                        transport_protocol="TCP",
                        application_protocol="http",
                        wait="2m",
                    ),
                },
                files=ui_files,
                env_vars={
                    "EEZ_UI_ENCLAVE": "kurtosis",
                    "EEZ_UI_L2_FEES_ENABLED": eez.get("settlement_env", {}).get("EEZ_FEES_L2_TO_L1_ENABLED", "false"),
                    "EEZ_UI_DEMO_PRIVATE_KEY": eez.get(
                        "demo_private_key",
                        "0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a",
                    ),
                    "EEZ_UI_L1_RPC_UPSTREAM": l1_el.rpc_http_url,
                    "EEZ_UI_L2_RPC_UPSTREAM": "http://eez-node:{}".format(L2_RPC_PORT),
                    "EEZ_UI_L1_FRONT_UPSTREAM": "http://eez-node:{}".format(
                        L1_XCHAIN_PORT
                    ),
                    "EEZ_UI_L2_FRONT_UPSTREAM": "http://eez-node:{}".format(
                        L2_XCHAIN_PORT
                    ),
                },
            ),
        )

    if enable_explorers:
        explorer_params = {
            "postgres_image": eez.get("blockscout_postgres_image", "postgres:alpine"),
            "backend_image": eez.get(
                "blockscout_image", "ghcr.io/blockscout/blockscout:latest"
            ),
            "verifier_image": eez.get(
                "blockscout_verifier_image",
                "ghcr.io/blockscout/smart-contract-verifier:latest",
            ),
            "frontend_image": eez.get(
                "blockscout_frontend_image", "ghcr.io/blockscout/frontend:latest"
            ),
        }
        blockscout.launch(
            plan=plan,
            prefix="l1",
            network_name="EEZ L1",
            chain_id=chain_id,
            rpc_url=l1_el.rpc_http_url,
            params=explorer_params,
        )
        l2_explorer_params = dict(explorer_params)
        # EEZL2 is a genesis predeploy, so Blockscout must import the L2 alloc
        # to classify it as a contract before accepting source verification.
        # The Geth adapter understands alloc-based genesis files and uses the
        # debug namespace exposed by the L2 Reth node for internal calls.
        l2_explorer_params["json_rpc_variant"] = "geth"
        l2_explorer_params["chain_spec_artifact"] = deploy.files_artifacts[0]
        l2_explorer_params["chain_spec_path"] = "/chain-spec/l2-genesis.json"
        blockscout.launch(
            plan=plan,
            prefix="l2",
            network_name="EEZ L2",
            chain_id=l2_chain_id,
            rpc_url="http://eez-node:{}/".format(L2_RPC_PORT),
            params=l2_explorer_params,
        )

    plan.print(
        "EEZ local network ready, L1 chain_id={}, L2 chain_id={}".format(
            chain_id, l2_chain_id
        )
    )
