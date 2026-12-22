"""Result accounting and synthetic CLI log-policy contracts; no timing or database."""
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("snail_test_runner", Path(__file__).resolve().parents[1] / "scripts" / "test.py")
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


def output(name="adoption_never_discovers_a_database_on_another_server", body="", status="ok", passed=1, failed=0, ignored=0):
    return f"test {name} ... {status}\n\n---- {name} stdout ----\n{body}\n\ntest result: {'FAILED' if failed else 'ok'}. {passed} passed; {failed} failed; {ignored} ignored\n"


class ResultAccounting(unittest.TestCase):
    def test_two_server_self_skip_is_not_a_pass(self):
        self.assertEqual(runner.test_counts(output(body="SKIP two-server adoption contract: two disposable URLs required")), (0, 0, 0, 1))

    def test_a_real_two_server_pass_stays_a_pass(self):
        self.assertEqual(runner.test_counts(output()), (1, 0, 0, 0))

    def test_failed_test_cannot_hide_as_skipped(self):
        self.assertEqual(runner.test_counts(output(body="SKIP unrelated diagnostic", status="FAILED", passed=0, failed=1)), (0, 1, 0, 0))

    def test_duplicate_skip_messages_count_one_test(self):
        self.assertEqual(runner.test_counts(output(body="SKIP fixture absent\nSKIP repeated explanation")), (0, 0, 0, 1))

    def test_ignored_test_stays_ignored(self):
        self.assertEqual(runner.test_counts(output(status="ignored", passed=0, ignored=1)), (0, 0, 1, 0))

    def test_embedded_skip_word_is_not_a_skip_marker(self):
        self.assertEqual(runner.test_counts(output(body="diagnostic: SKIP is quoted here")), (1, 0, 0, 0))

    def test_missing_summary_has_no_fabricated_counts(self):
        self.assertEqual(runner.test_counts(""), (0, 0, 0, 0))

class CiSkipPolicy(unittest.TestCase):
    def test_required_group_skip_is_an_error(self):
        self.assertTrue(runner.ci_skip_errors('prettier',output(name='required_formatter',body='SKIP fixture absent'),{}))

    def test_exact_allowlisted_test_and_diagnostic_has_a_reason(self):
        allowed={'database::optional_here':{'message':'SKIP fixture absent','reason':'Another job runs this exact database contract.'}}
        self.assertEqual(runner.ci_skip_errors('database',output(name='optional_here',body='SKIP fixture absent'),allowed),[])

    def test_allowlist_does_not_accept_a_different_skip_reason(self):
        allowed={'database::optional_here':{'message':'SKIP fixture absent','reason':'Database job covers it.'}}
        self.assertTrue(runner.ci_skip_errors('database',output(name='optional_here',body='SKIP wrong fixture state'),allowed))

    def test_allowlist_without_explanation_is_rejected(self):
        allowed={'database::optional_here':{'message':'SKIP fixture absent','reason':''}}
        self.assertTrue(runner.ci_skip_errors('database',output(name='optional_here',body='SKIP fixture absent'),allowed))

    def test_ignored_required_test_is_an_error(self):
        self.assertTrue(runner.ci_skip_errors('unit',output(status='ignored',passed=0,ignored=1),{}))

    def test_failed_diagnostic_is_not_a_policy_skip(self):
        self.assertEqual(runner.ci_skip_errors('unit',output(body='SKIP unrelated diagnostic',status='FAILED',passed=0,failed=1),{}),[])

    def test_uncaptured_skip_cannot_hide_as_a_pass(self):
        self.assertTrue(runner.ci_skip_errors('unit','test fixture ... SKIP fixture absent\nok\ntest result: ok. 1 passed; 0 failed; 0 ignored\n',{}))

    def test_unknown_profile_is_an_error(self):
        with self.assertRaises(ValueError):
            runner.ci_allowlist('unknown-test-profile')

    def test_cli_log_check_fails_required_skips_but_accepts_real_passes(self):
        import os,subprocess,sys,tempfile
        with tempfile.TemporaryDirectory() as directory:
            path=Path(directory)/'result.log';path.write_text(output(body='SKIP fixture absent'))
            env={**os.environ,'SNAIL_CI':'1'};env.pop('SNAIL_CI_SKIP_PROFILE',None)
            args=[sys.executable,str(runner.ROOT/'scripts/test.py'),'--check-log',str(path)]
            skipped=subprocess.run(args,capture_output=True,text=True,env=env)
            self.assertEqual(skipped.returncode,1,skipped.stderr)
            self.assertIn('UNAPPROVED SKIP',skipped.stdout)
            path.write_text(output());passed=subprocess.run(args,capture_output=True,text=True,env=env)
            self.assertEqual(passed.returncode,0,passed.stdout+passed.stderr)

    def test_ignored_summary_without_names_cannot_hide_a_skip(self):
        self.assertTrue(runner.ci_skip_errors('unit','test result: ok. 0 passed; 0 failed; 1 ignored\n',{}))

    def test_database_exemptions_have_explicit_counterpart_targets(self):
        allowed=runner.ci_allowlist('macos-without-postgres')
        workflow=(runner.ROOT/'.github/workflows/ci.yml').read_text().split('  postgres:',1)[1]
        for key in allowed:
            target,name=key.split('::',1)
            if target=='snail':
                self.assertTrue(name.startswith('sql::'))
                self.assertIn('--lib sql::',workflow)
            else:
                self.assertIn('--test '+target+' ',workflow)
        self.assertFalse(any(name.startswith('prettier::') for name in allowed))

    def test_measurable_floor_timing_contract_is_not_parallel_safe(self):
        self.assertNotIn('scalar_candidate_below_floors_loses_at_one_unscaled_input_size',runner.SAFE)

    def test_database_environment_guards_do_not_silently_count_as_passes(self):
        import re
        guards = 0
        for folder in ('src', 'tests'):
            for path in (runner.ROOT / folder).rglob('*.rs'):
                for branch in re.findall(r'let Ok\([^)]*\)\s*=\s*std::env::var\("SNAIL_TEST_PG(?:_OTHER)?_URL"\)\s*else\s*\{(.*?)\n\s*\};', path.read_text(), re.S):
                    guards += 1
                    self.assertIn('SKIP', branch, str(path.relative_to(runner.ROOT)))
                    self.assertIn('eprintln!', branch, str(path.relative_to(runner.ROOT)))
        self.assertGreater(guards, 0)


class TimingArtifactSelection(unittest.TestCase):
    @staticmethod
    def artifact(path='build/release/snail', opt='3', debug=False, kind='bin'):
        import json
        return json.dumps({'reason':'compiler-artifact', 'target':{'name':'snail','kind':[kind]},
            'profile':{'test':False,'opt_level':opt,'debug_assertions':debug}, 'executable':path})

    def test_uses_the_fresh_release_binary_artifact(self):
        text=self.artifact(kind='lib')+'\n'+self.artifact(opt='2',debug=True)+'\n'+self.artifact()
        self.assertEqual(runner.timing_binary_artifact(text),'build/release/snail')

    def test_refuses_a_debug_binary_without_a_release_artifact(self):
        with self.assertRaises(ValueError):
            runner.timing_binary_artifact(self.artifact(opt='2',debug=True))

    def test_missing_or_ambiguous_release_artifacts_are_errors(self):
        for text in ('',self.artifact()+'\n'+self.artifact('other/release/snail')):
            with self.assertRaises(ValueError):
                runner.timing_binary_artifact(text)

    def test_malformed_artifact_output_has_no_path_fallback(self):
        with self.assertRaises(ValueError):
            runner.timing_binary_artifact('not a Cargo artifact')


class WorkerArtifactSelection(unittest.TestCase):
    def test_selects_the_normal_cli_not_a_test_harness(self):
        import json
        cli = TimingArtifactSelection.artifact('build/debug/snail', opt='2', debug=True)
        harness = json.loads(cli)
        harness['profile']['test'] = True
        harness['executable'] = 'build/debug/test-harness'
        self.assertEqual(runner.worker_binary_artifact(json.dumps(harness)+'\n'+cli), 'build/debug/snail')

    def test_worker_artifact_requires_one_fresh_binary(self):
        cli = TimingArtifactSelection.artifact('build/debug/snail', opt='2', debug=True)
        for text in ('', cli+'\n'+cli, TimingArtifactSelection.artifact(kind='lib')):
            with self.assertRaises(ValueError):
                runner.worker_binary_artifact(text)

    def test_worker_artifact_has_no_malformed_output_fallback(self):
        with self.assertRaises(ValueError):
            runner.worker_binary_artifact('not a Cargo artifact')
