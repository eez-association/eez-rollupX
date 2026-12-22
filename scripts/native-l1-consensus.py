#!/usr/bin/env python3
"""Test-only Engine API driver for the existing embedded Ethereum L1 fixture.

Uses the node's real payload builder, execution, transaction pool and Engine
API. A file barrier can replace an unfinalized ancestor while the composer
keeps its in-memory queue. No state override or fabricated receipt is used.
"""
import argparse
import base64
import hashlib
import hmac
import json
from pathlib import Path
import time
import urllib.parse
import urllib.request


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--rpc', required=True)
    parser.add_argument('--engine', required=True)
    parser.add_argument('--jwt', type=Path, required=True)
    parser.add_argument('--control', type=Path, required=True)
    parser.add_argument('--genesis-time', type=int, required=True)
    parser.add_argument('--block-seconds', type=int, required=True)
    parser.add_argument('--replay-history-until', type=int)
    args = parser.parse_args()
    if args.replay_history_until is not None:
        elapsed = args.replay_history_until - args.genesis_time
        if not 0 < elapsed <= 4 * 86400 or elapsed % args.block_seconds:
            raise ValueError('history replay must be an aligned interval of at most four days')
    for endpoint in (args.rpc, args.engine):
        if urllib.parse.urlparse(endpoint).hostname != '127.0.0.1':
            raise ValueError('native fixture only accepts loopback endpoints')
    secret = bytes.fromhex(args.jwt.read_text().strip().removeprefix('0x'))

    def b64(data):
        return base64.urlsafe_b64encode(data).rstrip(b'=')

    def rpc(method, params, engine=False):
        headers = {'Content-Type': 'application/json'}
        if engine:
            unsigned = b64(b'{"alg":"HS256","typ":"JWT"}') + b'.' + b64(json.dumps({'iat': int(time.time())}).encode())
            token = unsigned + b'.' + b64(hmac.digest(secret, unsigned, 'sha256'))
            headers['Authorization'] = 'Bearer ' + token.decode()
        request = urllib.request.Request(args.engine if engine else args.rpc,
            json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': method, 'params': params}).encode(), headers)
        with urllib.request.urlopen(request, timeout=10) as response:
            result = json.load(response)
        if 'error' in result:
            raise RuntimeError(method + ': ' + json.dumps(result['error']))
        return result['result']

    if int(rpc('eth_chainId', []), 16) != 1337:
        raise ValueError('native consensus driver requires the test chain ID')
    head = rpc('eth_getBlockByNumber', ['latest', False])
    finalized = rpc('eth_getBlockByNumber', ['finalized', False])
    final_hash = finalized['hash'] if finalized else rpc('eth_getBlockByNumber', ['0x0', False])['hash']
    zero = '0x' + '00' * 32

    def fcu(block_hash, attributes=None):
        result = rpc('engine_forkchoiceUpdatedV3', [{
            'headBlockHash': block_hash, 'safeBlockHash': final_hash,
            'finalizedBlockHash': final_hash}, attributes], True)
        if result['payloadStatus']['status'] != 'VALID':
            raise RuntimeError('invalid forkchoice: ' + json.dumps(result))
        return result

    def write(name, value):
        temporary = args.control / (name + '.new')
        temporary.write_text(json.dumps(value))
        temporary.replace(args.control / name)

    def build(parent, timestamp, competing=False):
        # A changing value makes delayed header/opcode checks meaningful even
        # when most historical blocks contain no transactions.
        randao = hashlib.sha256(f'{timestamp}:{competing}'.encode()).hexdigest()
        attributes = {'timestamp': hex(timestamp),
            'prevRandao': ('0x' + randao if args.replay_history_until is not None
                           else '0x' + '01' * 32 if competing else zero),
            'suggestedFeeRecipient': '0x0000000000000000000000000000000000000000',
            'withdrawals': [], 'parentBeaconBlockRoot': zero}
        payload_id = fcu(parent['hash'], attributes)['payloadId']
        if payload_id is None:
            raise RuntimeError('client did not start building on the current head')
        return rpc('engine_getPayloadV5', [payload_id], True)

    # Orphaned payloads can disappear from the node's public block index. Keep
    # their Engine inputs on fixture-owned disk for the interactive test, even
    # when a slow runner advances by many slots before restoring a branch.
    history = args.control / "payload-history"
    history.mkdir(exist_ok=True)

    def import_payload(params):
        result = rpc('engine_newPayloadV4', params, True)
        if result['status'] != 'VALID':
            raise RuntimeError('invalid built payload: ' + json.dumps(result))

    def adopt(built):
        payload = built['executionPayload']
        commitments = (built.get('blobsBundle') or {}).get('commitments', [])
        hashes = ['0x01' + hashlib.sha256(bytes.fromhex(c.removeprefix('0x'))).hexdigest()[2:] for c in commitments]
        params = [payload, hashes, zero, built.get('executionRequests', [])]
        import_payload(params)
        if history_ready:
            (history / payload['blockHash']).write_text(json.dumps(params))
        fcu(payload['blockHash'])
        return rpc('eth_getBlockByHash', [payload['blockHash'], False])

    fcu(head['hash'])
    write('ready.json', {'head': head['hash'], 'number': head['number']})
    history_ready = args.replay_history_until is None
    alternatives = {}
    skipped_timestamps = set()
    delayed_timestamp = None
    delayed_payload = None
    while True:
        if not history_ready and int(head['timestamp'], 16) >= args.replay_history_until:
            # Deployment begins only after the real historical payloads have
            # been adopted; process readiness alone does not establish this.
            write('history-ready.json', {'head': head['hash'],
                'number': head['number'], 'timestamp': head['timestamp']})
            history_ready = True
        finalize_path = args.control / 'finalize-head.json'
        if finalize_path.exists():
            finalize_path.rename(args.control / 'finalize-head.used.json')
            number = json.loads((args.control / 'finalize-head.used.json').read_text())
            finalized = head if number is None else rpc('eth_getBlockByNumber', [hex(number), False])
            final_hash = finalized['hash']
            fcu(head['hash'])
            write('finalized-head.json', {'number': finalized['number'], 'hash': final_hash})
        hold = args.control / 'hold.json'
        if hold.exists():
            write('held.json', {'hash': head['hash'], 'number': head['number']})
            release = args.control / 'resume.json'
            while not release.exists():
                time.sleep(0.05)
            target = json.loads(release.read_text())
            timestamp = target['timestamp']
            if (target['parent'] != head['hash']
                    or timestamp <= int(head['timestamp'], 16)
                    or (timestamp - args.genesis_time) % args.block_seconds):
                raise ValueError('held slot must extend its acknowledged parent')
            # Keep the selected slot even when preparation outlasts wall time.
            while timestamp > int(time.time()):
                time.sleep(0.05)
            head = adopt(build(head, timestamp))
            hold.unlink()
            release.unlink()
            write('resumed.json', {'hash': head['hash']})
        delay_path = args.control / 'delay-slot.json'
        if delay_path.exists():
            pending = json.loads(delay_path.read_text())
            delay_path.rename(args.control / 'delay-slot.used.json')
            requested = pending['timestamp']
            if (not isinstance(requested, int) or requested <= int(time.time())
                    or requested <= int(head['timestamp'], 16)
                    or (requested - args.genesis_time) % args.block_seconds):
                raise ValueError('delay request must identify a future aligned slot')
            delayed_timestamp = requested
            write('delay-slot-armed.json', pending)
        if delayed_payload is not None:
            release = args.control / 'release-slot.json'
            if not release.exists():
                time.sleep(0.05)
                continue
            selection = json.loads(release.read_text())
            release.rename(args.control / 'release-slot.used.json')
            if selection.get('parkOriginal'):
                # Keep the genuine signed payload off-chain. The dedicated EL's
                # pool must not leak its post into descendants of the empty sibling.
                sibling = alternatives[head['hash']]
                alternatives[head['hash']] = delayed_payload
                rpc('debug_clearTxpool', [])
                head = adopt(sibling)
            else:
                head = adopt(delayed_payload)
            write('delay-slot-released.json', {'number': head['number'], 'hash': head['hash']})
            alternatives[head['hash']] = build(head, int(head['timestamp'], 16) + args.block_seconds, competing=True)
            delayed_payload = None
            delayed_timestamp = None
        skip_path = args.control / 'skip-slot.json'
        if skip_path.exists():
            pending = json.loads(skip_path.read_text())
            skip_path.rename(args.control / 'skip-slot.used.json')
            requested = pending['timestamp']
            if (not isinstance(requested, int) or requested <= int(time.time())
                    or requested <= int(head['timestamp'], 16)
                    or (requested - args.genesis_time) % args.block_seconds):
                raise ValueError('skip request must identify a future aligned slot')
            skipped_timestamps.add(requested)
            write('skip-slot-armed.json', pending)
        request_path = args.control / 'reorg.json'
        if request_path.exists():
            pending = json.loads(request_path.read_text())
            request_path.rename(args.control / 'reorg.used.json')
            block_hash, number = pending['hash'], pending['number']
            if finalized and number <= int(finalized['number'], 16):
                raise ValueError('cannot replace finalized fixture history')
            # Re-import the exact old payloads in parent order before selecting
            # their child. An RPC receipt or a remembered hash cannot restore state.
            path = []
            while True:
                canonical = rpc('eth_getBlockByNumber', [hex(number), False])
                if canonical and canonical['hash'] == block_hash:
                    break
                if len(block_hash) != 66 or not block_hash.startswith('0x') or not all(c in '0123456789abcdef' for c in block_hash[2:]):
                    raise ValueError('invalid reorg block hash')
                saved_path = history / block_hash
                saved = json.loads(saved_path.read_text()) if saved_path.is_file() else None
                if (not saved or int(saved[0]['blockNumber'], 16) != number
                        or number == 0 or (finalized and number <= int(finalized['number'], 16))):
                    raise ValueError('reorg parent is outside retained fixture history')
                path.append(saved)
                block_hash, number = saved[0]['parentHash'], number - 1
            for params in reversed(path):
                import_payload(params)
            pending['previousHead'] = {'hash': head['hash'], 'number': head['number']}
            # Reth correctly ignores FCU rewinds to an older canonical ancestor.
            # Import a real sibling payload instead, then select that fork.
            # It was built on this parent before the later settlement arrived.
            head = adopt(alternatives[pending['hash']])
            if private_source := pending.get('privateSource'):
                # The paused bundle fixture cannot submit new sources here. Wait
                # for asynchronous L1 pool recovery before selecting the next payload.
                until = time.monotonic() + 10
                while time.monotonic() < until:
                    tx = rpc('eth_getTransactionByHash', [private_source])
                    if tx and tx['blockHash'] is None:
                        rpc('debug_clearTxpool', [])
                        break
                    time.sleep(0.02)
                else:
                    raise RuntimeError('private source did not return to the fixture pool')
            write('reorg-result.json', {**pending,
                'replacement': {'number': head['number'], 'hash': head['hash']}})
        now = int(time.time())
        timestamp = args.genesis_time + ((now - args.genesis_time) // args.block_seconds) * args.block_seconds
        replaying = (args.replay_history_until is not None
                     and int(head['timestamp'], 16) < args.replay_history_until)
        if replaying:
            # Produce every intervening block through the real payload builder.
            # An old genesis alone would jump to now and exercise only a short
            # ancestry bridge, regardless of the apparent timestamp duration.
            timestamp = int(head['timestamp'], 16) + args.block_seconds
        if timestamp <= int(head['timestamp'], 16) or timestamp in skipped_timestamps:
            time.sleep(0.05)
            continue
        built = build(head, timestamp)
        if timestamp == delayed_timestamp:
            delayed_payload = built
            write('delay-slot-built.json', {'timestamp': timestamp,
                'transactions': built['executionPayload']['transactions']})
            continue
        head = adopt(built)
        # Build a competing successor immediately, before the next submission
        # window. Its execution and roots come from the real payload builder;
        # no account/state/receipt override or hand-built block is involved.
        if not replaying:
            alternatives[head['hash']] = build(head, timestamp + args.block_seconds, competing=True)
        if not replaying or int(head['number'], 16) % 1024 == 0:
            print(json.dumps({'number': head['number'], 'hash': head['hash']}), flush=True)


if __name__ == '__main__':
    main()
