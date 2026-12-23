"""Exercise the actual CI shell with synchronized, offline process fixtures."""
import fcntl
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import unittest


REPO = Path(__file__).resolve().parents[3]
WORKER = '''#!/usr/bin/env python3
import os, signal, subprocess, sys, time
from pathlib import Path
root = Path(os.environ['FIXTURE'])
role = Path(sys.argv[0]).name
(root / (role + '-started')).touch()
if role == 'network' and not all((root / marker).exists() for marker in ('build-done', 'integration-done')):
    print('network started before fixture compilation finished', file=sys.stderr)
    raise SystemExit(90)
if os.environ.get('FAIL_ROLE') == role or (
    role == 'forge' and os.environ.get('FAIL_BUILD') == Path(sys.argv[3]).name
):
    raise SystemExit(19 if role == 'forge' else 17)
if os.environ.get('HANG_ROLE') == role:
    child = subprocess.Popen([sys.executable, '-c',
        'import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)'])
    (root / 'child-pid').write_text(str(child.pid))
    time.sleep(60)
if role == 'forge':
    target = Path(sys.argv[3])
    assert target in (root / 'eez-core-protocol', root / 'contracts')
    assert sys.argv[1:] == ['build', '--root', str(target), '--threads', '1']
    # Leave enough time for the former parallel startup to reach its assertion.
    time.sleep(.2)
    (root / ('build-done' if target.name == 'eez-core-protocol' else 'integration-done')).touch()
'''


class KurtosisPreparationTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix='eez-kurtosis-preparation.')
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.package = self.root / 'testing/kurtosis'
        scripts = self.package / 'scripts'
        scripts.mkdir(parents=True)
        tools = self.root / 'bin'
        tools.mkdir()
        for name in ('run-ci.sh', 'ci-args.yaml'):
            shutil.copy2(REPO / 'testing/kurtosis' / name, self.package / name)
        (self.root / 'scripts').mkdir()
        (self.root / 'scripts/update-eezl2-genesis.sh').write_text('exit 0\n')
        (self.package / 'start.sh').write_text('exec network\n')
        (self.package / 'stop.sh').write_text('touch "$FIXTURE/stopped"\n')
        (self.package / 'ports.sh').write_text('EEZ_DEVNET_L1_RPC=l1\nEEZ_DEVNET_L2_RPC=l2\n')
        (scripts / 'verify-eezl2-deployment.sh').write_text('exit 0\n')
        (scripts / 'verify-cross-chain-waves.sh').write_text('touch "$FIXTURE/waves-done"\n')
        (scripts / 'verify-fault-recovery.sh').write_text('test -f "$FIXTURE/scenarios-started"\n')
        (scripts / 'run-protocol-e2e.sh').write_text('''set -e
test -f "$FIXTURE/build-done"
test -f "$FIXTURE/integration-done"
test -f "$FIXTURE/waves-done"
flock -n "$FIXTURE/eez-core-protocol/tmp/.eez-network-e2e.lock" true
touch "$FIXTURE/scenarios-started"
mkdir -p "$EEZ_CI_RESULT_DIR/protocol-e2e"
printf '%s\\n' "$SCENARIO_SUMMARY" > "$EEZ_CI_RESULT_DIR/protocol-e2e/summary.json"
''')
        self.tool('git', '''#!/bin/bash
case "$*" in
    *ls-files*) printf '160000 '; printf '%040d\\n' "${PIN:-1}" ;;
    *) printf '%040d\\n' 1 ;;
esac
''')
        self.tool('forge', WORKER)
        self.tool('network', WORKER)
        self.tool('cast', '#!/bin/sh\necho 0\n')
        self.tool('kurtosis', '''#!/bin/sh
echo 'validator registrations call processed numRegistrations=128'
echo 'Updated validator registrations len=128'
echo '"event_name":"eez.deriver.safe.advanced"'
echo eez.proof_signer.window_signed
echo eez.prover_client.attested
''')
        self.env = dict(os.environ, FIXTURE=str(self.root),
                        PATH=str(tools) + os.pathsep + os.environ['PATH'],
                        KURTOSIS_ENCLAVE='fixture-only',
                        SCENARIO_SUMMARY=json.dumps({
                            'suite': {'complete': True, 'excluded_from_all': []},
                            'skipped': []}),
                        KURTOSIS_ARGS_FILE=str(self.package / 'ci-args.yaml'),
                        EEZ_CI_RESULT_DIR=str(self.root / 'results'))

    def tool(self, name, text):
        path = self.root / 'bin' / name
        path.write_text(text)
        path.chmod(0o755)

    def command(self):
        return ['bash', str(self.package / 'run-ci.sh')]

    def run_fixture(self, **settings):
        return subprocess.run(self.command(), env=dict(self.env, **settings),
                              capture_output=True, text=True, timeout=12)

    def assert_stopped(self):
        pid_file = self.root / 'child-pid'
        if not pid_file.exists():
            return
        pid = int(pid_file.read_text())
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            try:
                if Path(f'/proc/{pid}/stat').read_text().split(') ', 1)[1].split()[0] == 'Z':
                    return
            except (FileNotFoundError, ProcessLookupError):
                return
            time.sleep(.01)
        self.fail(f'owned descendant {pid} survived cancellation')

    def test_compilation_finishes_before_network_and_all_checks_precede_scenarios(self):
        result = self.run_fixture()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((self.root / 'scenarios-started').exists())
        rows = [json.loads(row) for row in (self.root / 'results/timings.jsonl').read_text().splitlines()]
        self.assertEqual({row['phase'] for row in rows}, {
            'network-start', 'settlement-readiness', 'waves-and-state-chaining',
            'network-checks', 'protocol-build', 'integration-build', 'protocol-suite', 'fault-recovery'})
        self.assertTrue(all(row['exit_code'] == 0 for row in rows))

    def test_build_failure_never_starts_network_or_scenarios(self):
        result = self.run_fixture(FAIL_ROLE='forge')
        self.assertEqual(result.returncode, 19, result.stdout + result.stderr)
        self.assertFalse((self.root / 'network-started').exists())
        self.assertFalse((self.root / 'scenarios-started').exists())

    def test_successful_runner_cannot_qualify_incomplete_or_skipped_suite(self):
        for summary in (
            {'suite': {'complete': False, 'excluded_from_all': []}, 'skipped': []},
            {'suite': {'complete': True, 'excluded_from_all': ['scenario']}, 'skipped': []},
            {'suite': {'complete': True, 'excluded_from_all': []}, 'skipped': ['scenario']},
            {},
        ):
            with self.subTest(summary=summary):
                result = self.run_fixture(SCENARIO_SUMMARY=json.dumps(summary))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('CI requires the complete pinned protocol suite', result.stderr)

    def test_integration_compile_failure_never_starts_network(self):
        result = self.run_fixture(FAIL_BUILD='contracts')
        self.assertEqual(result.returncode, 19, result.stdout + result.stderr)
        self.assertTrue((self.root / 'build-done').exists())
        self.assertFalse((self.root / 'integration-done').exists())
        self.assertFalse((self.root / 'network-started').exists())
        self.assertFalse((self.root / 'scenarios-started').exists())

    def test_build_timeout_stops_descendants_and_fails_the_suite(self):
        timeout = shutil.which('timeout')
        self.tool('timeout', f'''#!/bin/bash
if [[ "$1" == --foreground ]]; then
    shift 3
    exec {timeout} --foreground --kill-after=.1s .2s "$@"
fi
exec {timeout} "$@"
''')
        result = self.run_fixture(HANG_ROLE='forge')
        self.assertEqual(result.returncode, 124, result.stdout + result.stderr)
        self.assertFalse((self.root / 'network-started').exists())
        self.assertFalse((self.root / 'scenarios-started').exists())
        self.assert_stopped()

    def test_network_failure_preserves_failure_and_never_runs_scenarios(self):
        result = self.run_fixture(FAIL_ROLE='network')
        self.assertEqual(result.returncode, 17, result.stdout + result.stderr)
        self.assertTrue((self.root / 'build-done').exists())
        self.assertFalse((self.root / 'scenarios-started').exists())

    def test_signal_stops_owned_descendants_but_not_unrelated_process(self):
        with subprocess.Popen(['sleep', '60']) as unrelated:
            try:
                process = subprocess.Popen(self.command(), env=dict(self.env, HANG_ROLE='forge'),
                                           stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                try:
                    deadline = time.monotonic() + 5
                    while not (self.root / 'child-pid').exists():
                        self.assertLess(time.monotonic(), deadline)
                        time.sleep(.01)
                    process.send_signal(signal.SIGTERM)
                    out, err = process.communicate(timeout=8)
                    self.assertEqual(process.returncode, 143, out + err)
                    self.assert_stopped()
                    self.assertIsNone(unrelated.poll())
                finally:
                    if process.poll() is None:
                        process.kill()
                        process.communicate()
            finally:
                unrelated.terminate()
                unrelated.wait()

    def test_pin_mismatch_or_busy_lock_does_not_start_or_stop_network(self):
        result = self.run_fixture(PIN='2')
        self.assertNotEqual(result.returncode, 0)
        lock = self.root / 'eez-core-protocol/tmp/.eez-network-e2e.lock'
        lock.parent.mkdir(parents=True, exist_ok=True)
        evidence = self.root / 'results/result.json'
        evidence.parent.mkdir()
        evidence.write_text('existing evidence')
        with lock.open('w') as stream:
            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.run_fixture()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('already running', result.stderr)
            self.assertEqual(evidence.read_text(), 'existing evidence')
        for marker in ('forge-started', 'network-started', 'stopped'):
            self.assertFalse((self.root / marker).exists())

    def test_wave_timings_preserve_failure_and_do_not_run_later_checks(self):
        scripts = self.package / 'scripts'
        shutil.copy2(REPO / 'testing/kurtosis/scripts/verify-cross-chain-waves.sh', scripts)
        (scripts / 'cross-chain-wave.sh').write_text('''echo "$EEZ_WAVE_MODE"
[[ "$EEZ_WAVE_MODE" != outbound ]] || exit 17
''')
        result = subprocess.run(['bash', str(scripts / 'verify-cross-chain-waves.sh')],
                                env=self.env, capture_output=True, text=True, timeout=5)
        self.assertEqual(result.returncode, 17, result.stdout + result.stderr)
        rows = [json.loads(row) for row in (self.root / 'results/timings.jsonl').read_text().splitlines()]
        self.assertEqual([(row['phase'], row['exit_code']) for row in rows],
                         [('cross-chain-wave-inbound', 0), ('cross-chain-wave-outbound', 17)])

    def use_scenario_stubs(self):
        """Replace ordering fixtures with recorders so each scenario can run alone."""
        scripts = self.package / 'scripts'
        self.tool('network', '#!/bin/sh\ntouch "$FIXTURE/network-started"\n')
        (scripts / 'verify-cross-chain-waves.sh').write_text(
            'printf %s "${EEZ_WAVE_CHECKS-unset}" > "$FIXTURE/wave-checks"\n')
        (scripts / 'run-protocol-e2e.sh').write_text('''printf %s "${EEZ_PROTOCOL_SHARD-unset}" > "$FIXTURE/shard"
mkdir -p "$EEZ_CI_RESULT_DIR/protocol-e2e"
printf '%s\\n' "$SCENARIO_SUMMARY" > "$EEZ_CI_RESULT_DIR/protocol-e2e/summary.json"
''')
        (scripts / 'verify-fault-recovery.sh').write_text('exit 0\n')
        (scripts / 'verify-extra-followers.sh').write_text('printf %s "${1:-}" > "$FIXTURE/extra-followers"\n')
        (scripts / 'verify-extra-composer.sh').write_text('touch "$FIXTURE/extra-composer"\n')

    def phases(self):
        rows = (self.root / 'results/timings.jsonl').read_text().splitlines()
        return {json.loads(row)['phase'] for row in rows}

    def test_scenario_validation_rejects_unknown_scenarios_and_invalid_shards(self):
        self.use_scenario_stubs()
        for scenario in ('bogus', 'waves-', 'protocol-4-of-3', 'protocol-0-of-3', 'protocol-1-of-0'):
            with self.subTest(scenario=scenario):
                result = self.run_fixture(EEZ_CI_SCENARIO=scenario)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertRegex(result.stderr, 'EEZ_CI_SCENARIO|protocol shard')
                self.assertFalse((self.root / 'forge-started').exists())
        result = self.run_fixture(EEZ_CI_SCENARIO='protocol-2-of-3')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.root / 'shard').read_text(), '2/3')

    def test_only_a_protocol_shard_accepts_an_incomplete_suite(self):
        self.use_scenario_stubs()
        incomplete = json.dumps({'suite': {'complete': False, 'excluded_from_all': []}, 'skipped': []})
        summary = self.root / 'step-summary.md'
        for scenario, inherited, passes in (('protocol-2-of-3', None, True), ('protocol', None, False),
                                            ('all', None, False), ('protocol', '2/3', False), ('all', '1/3', False)):
            with self.subTest(scenario=scenario, inherited=inherited):
                summary.write_text('')
                settings = {'EEZ_CI_SCENARIO': scenario, 'SCENARIO_SUMMARY': incomplete,
                            'GITHUB_STEP_SUMMARY': str(summary)}
                if inherited:
                    settings['EEZ_PROTOCOL_SHARD'] = inherited
                result = self.run_fixture(**settings)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)
                if passes:
                    self.assertIn('- Protocol shard 2/3: pass', summary.read_text())
                    self.assertNotIn('Complete pinned protocol network suite', summary.read_text())
                else:
                    self.assertIn('complete pinned protocol suite', result.stderr)

    def test_protocol_shard_rejects_an_inherited_scenario_filter(self):
        self.use_scenario_stubs()
        result = self.run_fixture(EEZ_CI_SCENARIO='protocol-2-of-3', EEZ_PROTOCOL_SCENARIOS='one')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('EEZ_PROTOCOL_SCENARIOS cannot be combined with a protocol shard', result.stderr)
        self.assertFalse((self.root / 'network-started').exists())

    def test_each_scenario_runs_only_its_phases(self):
        self.use_scenario_stubs()
        followers = json.dumps([{'name': 'my-follower', 'image': 'client:eez'}])
        common = {'network-start', 'settlement-readiness', 'network-checks', 'integration-build'}
        waves = {'waves-and-state-chaining'}
        protocol = {'protocol-build', 'protocol-suite'}
        cases = (
            ('all', {}, common | waves | protocol | {'fault-recovery'}, 'unset', None),
            ('all', {'EEZ_EXTRA_FOLLOWERS': followers},
             common | waves | protocol | {'fault-recovery', 'extra-followers'}, 'unset', 'recovery'),
            ('waves', {}, common | waves, 'unset', None),
            ('waves-basic', {}, common | waves, 'inbound outbound mixed', None),
            ('waves-mixed-pure', {}, common | waves, 'inbound mixed-pure', None),
            ('waves-state-chaining', {}, common | waves, 'inbound state-chaining', None),
            ('protocol', {}, common | protocol, None, None),
            ('protocol-1-of-2', {}, common | protocol, None, None),
            ('faults', {}, common | {'fault-recovery'}, None, None),
            ('recovery', {'EEZ_EXTRA_FOLLOWERS': followers},
             common | waves | {'extra-followers'}, 'inbound outbound', 'recovery'),
            ('composer', {'EEZ_EXTRA_COMPOSER_IMAGE': 'composer:eez'}, common | {'extra-composer'}, None, None),
        )
        for scenario, settings, phases, wave_checks, follower_mode in cases:
            with self.subTest(scenario=scenario, settings=settings):
                for marker in ('wave-checks', 'extra-followers', 'extra-composer'):
                    (self.root / marker).unlink(missing_ok=True)
                result = self.run_fixture(EEZ_CI_SCENARIO=scenario, **settings)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(self.phases(), phases)
                checks = self.root / 'wave-checks'
                self.assertEqual(checks.read_text() if checks.exists() else None, wave_checks)
                mode = self.root / 'extra-followers'
                self.assertEqual(mode.read_text() if mode.exists() else None, follower_mode)
                self.assertEqual((self.root / 'extra-composer').exists(), scenario == 'composer')
                record = json.loads((self.root / 'results/result.json').read_text())
                self.assertEqual(record.get('scenario'), None if scenario == 'all' else scenario)
                self.assertEqual('modes' in record, scenario == 'all')

    def test_step_summary_lists_only_completed_wave_checks(self):
        self.use_scenario_stubs()
        scripts = self.package / 'scripts'
        shutil.copy2(REPO / 'testing/kurtosis/scripts/verify-cross-chain-waves.sh', scripts)
        (scripts / 'cross-chain-wave.sh').write_text('echo "$EEZ_WAVE_MODE"\n')
        (scripts / 'verify-state-chaining.sh').write_text('echo state-chaining\n')
        summary = self.root / 'step-summary.md'
        followers = json.dumps([{'name': 'my-follower', 'image': 'client:eez'}])
        for scenario, checks in (('waves-basic', ['inbound', 'outbound', 'mixed']),
                                 ('recovery', ['inbound', 'outbound']),
                                 ('all', ['inbound', 'outbound', 'mixed', 'mixed-pure', 'state-chaining'])):
            with self.subTest(scenario=scenario):
                summary.write_text('')
                result = self.run_fixture(EEZ_CI_SCENARIO=scenario, GITHUB_STEP_SUMMARY=str(summary),
                                          EEZ_WAVE_CHECKS='unknown', EEZ_EXTRA_FOLLOWERS=followers)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                expected = [check if check == 'state-chaining' else f'cross-chain-wave-{check}' for check in checks]
                completed = self.phases() & {'cross-chain-wave-inbound', 'cross-chain-wave-outbound',
                                             'cross-chain-wave-mixed', 'cross-chain-wave-mixed-pure', 'state-chaining'}
                self.assertEqual(completed, set(expected))
                if scenario == 'all':
                    expected += ['Complete pinned protocol network suite',
                                 'Signer, relay and builder outages and clean node restart']
                lines = [line for line in summary.read_text().splitlines() if line.endswith(': pass')]
                self.assertEqual(lines, [f'- {check}: pass' for check in expected])

    def test_extra_followers_reach_the_arguments_only_when_valid(self):
        self.use_scenario_stubs()
        arguments = self.root / 'results/ci-args.yaml'
        result = self.run_fixture(EEZ_CI_SCENARIO='faults')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn('extra_followers', arguments.read_text())
        followers = [{'name': 'my-follower', 'image': 'client:eez', 'env': {'MY_FLAG': '1'}, 'cmd': ['--verbose']}]
        result = self.run_fixture(EEZ_CI_SCENARIO='faults', EEZ_EXTRA_FOLLOWERS=json.dumps(followers))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        lines = arguments.read_text().splitlines()
        injected = lines[lines.index('eez:') + 1]
        self.assertTrue(injected.startswith('  extra_followers: '))
        self.assertEqual(json.loads(injected.split(': ', 1)[1]), followers)
        invalid = (
            {'EEZ_EXTRA_FOLLOWERS': json.dumps([{'name': 'My_Follower', 'image': 'client:eez'}])},
            {'EEZ_EXTRA_FOLLOWERS': json.dumps({'name': 'my-follower', 'image': 'client:eez'})},
            {'EEZ_EXTRA_FOLLOWERS': json.dumps([{'name': 'my-follower', 'image': ''}])},
            {'EEZ_EXTRA_FOLLOWERS': json.dumps([{'name': 'my-follower', 'image': '--privileged'}])},
            {'EEZ_EXTRA_FOLLOWERS': json.dumps([{'name': 'my-follower', 'image': 'c', 'env': {'A': 1}}])},
            {'EEZ_EXTRA_FOLLOWERS': json.dumps([{'name': 'my-follower', 'image': 'c', 'cmd': '--verbose'}])},
            {'EEZ_EXTRA_FOLLOWERS': json.dumps([{'name': 'my-follower', 'image': 'c', 'env': {'EEZ_RPC_PORT': '1'}}])},
            {'EEZ_EXTRA_FOLLOWERS': json.dumps([{'name': 'my-follower', 'image': 'c',
                                                 'env': {'EEZ_L2_REFERENCE_RPC_URL': 'http://eez-node:8545'}}])},
            {'EEZ_CI_SCENARIO': 'recovery'},
            {'EEZ_CI_SCENARIO': 'composer'},
            {'EEZ_CI_SCENARIO': 'composer', 'EEZ_EXTRA_COMPOSER_IMAGE': '--privileged'},
        )
        for settings in invalid:
            with self.subTest(settings=settings):
                (self.root / 'network-started').unlink(missing_ok=True)
                result = self.run_fixture(**dict({'EEZ_CI_SCENARIO': 'faults'}, **settings))
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse((self.root / 'network-started').exists())

    def test_run_ci_reserves_every_standard_extra_follower_input(self):
        star = (REPO / 'testing/kurtosis/main.star').read_text()
        lines = star.split('extra_env = {', 1)[1].splitlines()
        block = lines[:next(i for i, line in enumerate(lines) if line.strip() == '}')]
        standard = {line.strip().split('"')[1] for line in block if line.strip().startswith('"')}
        run_ci = (REPO / 'testing/kurtosis/run-ci.sh').read_text()
        reserved = run_ci.split('def standard: IN(', 1)[1].split(');', 1)[0]
        self.assertEqual({key.strip().strip('"') for key in reserved.split(',')}, standard)
        self.assertEqual(len(standard), 12)

    @unittest.skipUnless(shutil.which('jq'), 'jq required')
    def test_logs_are_ordered_by_hex_block_and_log_index_once_per_transaction(self):
        logs = [
            {'blockNumber': '0x10', 'logIndex': '0x0', 'transactionHash': '0xc'},
            {'blockNumber': '0xA', 'logIndex': '0x1', 'transactionHash': '0xb'},
            {'blockNumber': '0x9', 'logIndex': '0x10', 'transactionHash': '0xa'},
            {'blockNumber': '0xa', 'logIndex': '0x0', 'transactionHash': '0xb'},
            {'blockNumber': '0xa', 'logIndex': '0xF', 'transactionHash': '0xd'},
            {'blockNumber': '0x9', 'logIndex': '0x2', 'transactionHash': '0xa'},
        ]
        result = subprocess.run(['bash', '-c', 'source "$REPO/testing/kurtosis/scripts/lib.sh"; log_transaction_hashes'],
                                input=json.dumps(logs), env=dict(os.environ, REPO=str(REPO)),
                                capture_output=True, text=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.split(), ['0xa', '0xb', '0xd', '0xc'])

    def test_wave_checks_select_part_of_the_real_wave_suite(self):
        scripts = self.package / 'scripts'
        shutil.copy2(REPO / 'testing/kurtosis/scripts/verify-cross-chain-waves.sh', scripts)
        (scripts / 'cross-chain-wave.sh').write_text('echo "$EEZ_WAVE_MODE"\n')
        (scripts / 'verify-state-chaining.sh').write_text('echo state-chaining\n')
        everything = ['cross-chain-wave-inbound', 'cross-chain-wave-outbound', 'cross-chain-wave-mixed',
                      'cross-chain-wave-mixed-pure', 'state-chaining']
        for checks, expected in ((None, everything),
                                 ('inbound mixed-pure', ['cross-chain-wave-inbound', 'cross-chain-wave-mixed-pure']),
                                 ('inbound state-chaining', ['cross-chain-wave-inbound', 'state-chaining'])):
            with self.subTest(checks=checks):
                timings = self.root / 'results/timings.jsonl'
                timings.unlink(missing_ok=True)
                env = dict(self.env)
                env.pop('EEZ_WAVE_CHECKS', None)
                if checks is not None:
                    env['EEZ_WAVE_CHECKS'] = checks
                result = subprocess.run(['bash', str(scripts / 'verify-cross-chain-waves.sh')],
                                        env=env, capture_output=True, text=True, timeout=5)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                rows = [json.loads(row) for row in timings.read_text().splitlines()]
                self.assertEqual([(row['phase'], row['exit_code']) for row in rows], [(p, 0) for p in expected])


if __name__ == '__main__':
    unittest.main()
