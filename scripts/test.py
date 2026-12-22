#!/usr/bin/env python3
"""Offline full gate: parallel isolated correctness tests, serial timing/DB groups.

Discover Cargo tests plus runner contracts; reconcile executed/skipped counts.
Never classify an unknown test as parallel-safe. Logs stay under target/.
"""
import argparse
import concurrent.futures
import json
import os
from pathlib import Path
import re
import subprocess
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
SAFE = {
    "empty_candidates_emit_only_original_and_report_inside_workdir",
    "quick_wrong_candidate_has_deterministic_stdout_and_real_measurements",
    "custom_report_relative_and_absolute_paths_stay_inside_workdir",
    "stdout_newline_policy_preserves_crlf_and_existing_blank_lines",
    "filesystem_candidate_is_failed_and_cannot_write",
    "normal_typescript_is_not_mistaken_for_jsx",
    "default_object_array_finishes_verified_quick_timing",
    "nested_array_scales_and_nested_values_stay_bounded",
    "mismatches_have_bounded_expected_actual_previews",
    "nullable_and_optional_generate_null_missing_and_undefined",
    "timeout_identifies_phase_variant_size_and_case",
    "explicit_marker_overrides_default_and_false_disables_scaling",
    "incomplete_baseline_always_has_calibration_or_timing_context",
    "post_timing_timeout_keeps_its_exact_size_and_case",
    "optional_nullable_compositions_cover_null_undefined_and_missing",
    "correctness_cases_exceed_nested_array_timing_bound",
    "small_domains_and_verdict_basis_are_visible_in_summary_text",
    "readable_ts_paths_and_known_fix_label_have_no_trust",
    "missing_workdir_has_own_usage_error_and_no_writes",
    "malformed_manifests_have_fixed_codes_and_no_stdout",
    "unknown_language_and_candidate_ui_are_unsupported",
    "workdir_file_and_report_escape_are_usage_errors",
    "help_version_and_bad_flags_do_not_read_stdin_or_create_files",
    "cli_report_symlinks_cannot_escape_workdir",
    "manifest_failure_preserves_an_existing_report",
    "thresholds_below_plan_floors_are_manifest_errors",
    "missing_workdir_message_collapses_clap_whitespace",
    "stdin_over_eight_mib_is_a_manifest_error",
    "template_cli_refuses_database_management_before_connecting",
    "remote_plaintext_is_refused_before_connection_without_leaking_password",
    "deterministic_rule_preconditions_and_opt_out",
    "every_key_dependency_invalidates_and_candidate_changes_are_local",
    "cache_symlink_is_never_followed",
    "lru_cap_removes_oldest_owned_entries_only",
    "quick_budget_never_skips_required_checks_to_emit_a_winner",
}

def failure_diagnostics(text):
    """Small failure evidence; never dump source or whole correctness reports."""
    lines = [line for line in text.splitlines() if
             re.match(r"test .+ \.\.\. FAILED$", line) or
             (line.startswith("thread '") and "panicked at" in line)]
    decoder = json.JSONDecoder()
    for match in re.finditer(r"(?m)^\{$", text):
        try:
            report, _ = decoder.raw_decode(text[match.start():])
        except ValueError:
            continue
        if not isinstance(report, dict) or "decision" not in report:
            continue
        def measurements(m):
            return {k: m.get(k) for k in ("samples_per_size", "post_timing_checks_passed", "timings_per_size")}
        lines.append(json.dumps({"decision": report["decision"],
            "quick_budget_reached": report.get("quick_budget_reached"),
            "original_measurements": measurements(report.get("original_measurements", {})),
            "candidates": [{"status": c.get("status"), "measurements": measurements(c.get("measurements", {}))}
                           for c in report.get("candidates", [])]}, separators=(",", ":")))
    return lines

CAPTURED_BODY = r"(?ms)^---- ([^\n]+) stdout ----\n(.*?)(?=^---- |^test result:|\Z)"

def skip_details(text):
    passed = set(re.findall(r"(?m)^test (.+) \.\.\. ok$", text))
    return {name: [line for line in body.splitlines() if re.match(r"^SKIP(?:\s|:)", line)]
            for name, body in re.findall(CAPTURED_BODY, text)
            if name in passed and re.search(r"(?m)^SKIP(?:\s|:)", body)}

def test_counts(text):
    """Passed/failed/ignored/self-skipped counts from captured libtest output."""
    matches = re.findall(r"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored", text)
    counts = tuple(map(int, matches[-1])) if matches else (0, 0, 0)
    skipped_count = min(len(skip_details(text)), counts[0])
    return counts[0] - skipped_count, counts[1], counts[2], skipped_count

def ci_allowlist(profile):
    """Checked-in, exact-test/diagnostic exemptions with a human explanation."""
    if not profile:
        return {}
    profiles = json.loads((ROOT / "tests" / "ci-skips.json").read_text())
    if profile not in profiles:
        raise ValueError("unknown CI skip profile: " + profile)
    entry = profiles[profile]
    reason = entry.get("reason", "")
    if not isinstance(reason, str) or not reason.strip():
        raise ValueError("CI skip profile requires an explanation")
    return {name: {"message": message, "reason": reason}
            for name, message in entry["tests"].items()}

def ci_skip_errors(target, text, allowed):
    errors = []
    for name, messages in skip_details(text).items():
        key = target + "::" + name
        entry = allowed.get(key, {})
        if (not entry.get("reason", "").strip() or
                not entry.get("message") or messages != [entry["message"]]):
            errors.append("UNAPPROVED SKIP " + key + ": " + " | ".join(messages))
    ignored = re.findall(r"(?m)^test (.+) \.\.\. ignored(?:,.*)?$", text)
    if len(ignored) < sum(map(int, re.findall(r"test result: (?:ok|FAILED)\. \d+ passed; \d+ failed; (\d+) ignored", text))):
        errors.append("UNAPPROVED SKIP " + target + ": unattributed ignored tests")
    for name in ignored:
        key = target + "::" + name
        entry = allowed.get(key, {})
        if not entry.get("reason", "").strip() or entry.get("message") != "libtest ignored":
            errors.append("UNAPPROVED SKIP " + key + ": libtest ignored")
    outside = re.sub(CAPTURED_BODY, "", text)
    if re.search(r"(?m)^(?:test .+ \.\.\. )?SKIP(?:\s|:)", outside):
        errors.append("UNAPPROVED SKIP " + target + ": uncaptured diagnostic; use captured eprintln")
    return errors

def timing_binary_artifact(text):
    """Select the exact production CLI emitted by this release build, never a guessed path."""
    paths = []
    for line in text.splitlines():
        item = json.loads(line)
        profile = item.get("profile", {})
        target = item.get("target", {})
        if (item.get("reason") == "compiler-artifact" and target.get("name") == "snail"
                and "bin" in target.get("kind", []) and profile.get("test") is False
                and profile.get("opt_level") == "3" and profile.get("debug_assertions") is False
                and item.get("executable")):
            paths.append(item["executable"])
    if len(paths) != 1:
        raise ValueError("expected exactly one release CLI artifact for native timing contracts")
    return paths[0]

def worker_binary_artifact(text):
    """Select the normal CLI emitted by the fresh test build, not a libtest harness."""
    paths = []
    for line in text.splitlines():
        item = json.loads(line)
        target = item.get("target", {})
        if (item.get("reason") == "compiler-artifact" and target.get("name") == "snail"
                and "bin" in target.get("kind", []) and item.get("profile", {}).get("test") is False
                and item.get("executable")):
            paths.append(item["executable"])
    if len(paths) != 1:
        raise ValueError("expected exactly one fresh CLI artifact for owned-worker contracts")
    return paths[0]

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--group", help="only this Cargo test target (development)")
    parser.add_argument("--check-log", type=Path, help="fail on skips/ignored tests in a captured libtest log")
    args = parser.parse_args()
    try:
        allowed = ci_allowlist(os.environ.get("SNAIL_CI_SKIP_PROFILE", ""))
    except (ValueError, OSError) as error:
        print("ERROR: " + str(error))
        return 1
    if args.check_log:
        text = args.check_log.read_text()
        errors = ci_skip_errors("captured", text, {})
        if not re.search(r"test result: (?:ok|FAILED)\.", text):
            errors.append("ERROR: captured log has no test summary")
        if re.search(r"test result: FAILED\.", text):
            errors.append("ERROR: captured log has failed tests")
        for error in errors:
            print(error)
        return int(bool(errors))
    enforce_skips = os.environ.get("SNAIL_CI") == "1"
    policy_errors = []
    os.chdir(ROOT)
    print("Environment: Node=" + subprocess.check_output(["node", "--version"], text=True).strip()
          + "; TZ=" + os.environ.get("TZ", "inherited")
          + "; NODE_OPTIONS=" + os.environ.get("NODE_OPTIONS", "<unset>")
          + "; PostgreSQL=" + ("explicit test URL (redacted)" if os.environ.get("SNAIL_TEST_PG_URL") else "not configured: SQL fixtures self-skip"), flush=True)
    started = time.monotonic()
    runner_suite = unittest.defaultTestLoader.discover("tests", pattern="test_test_runner.py")
    runner_result = unittest.TextTestRunner(verbosity=0).run(runner_suite)
    if not runner_result.wasSuccessful():
        return 1
    if enforce_skips and runner_result.skipped:
        print("UNAPPROVED SKIP Python runner contracts")
        return 1
    print(f"runner contracts: {runner_result.testsRun} tests; skipped={len(runner_result.skipped)}", flush=True)
    build = subprocess.run(["cargo", "test", "--locked", "--offline", "--no-run", "--message-format=json"], capture_output=True, text=True)
    if build.returncode:
        print(build.stderr)
        return build.returncode
    try:
        os.environ["SNAIL_TEST_SQLITE_WORKER_BINARY"] = worker_binary_artifact(build.stdout)
    except ValueError as error:
        print("ERROR: " + str(error))
        return 1
    artifacts = []
    for line in build.stdout.splitlines():
        item = json.loads(line)
        if item.get("reason") == "compiler-artifact" and item["profile"]["test"] and item.get("executable"):
            target = item["target"]["name"]
            if args.group and target != args.group:
                continue
            executable = item["executable"]
            listing = subprocess.check_output([executable, "--list", "--format=terse"], text=True)
            tests = [line[:-6] for line in listing.splitlines() if line.endswith(": test")]
            artifacts.append((target, executable, tests))
    if not artifacts:
        raise SystemExit("no test targets discovered")
    if any(target == "python" for target, _, _ in artifacts):
        release = subprocess.run(["cargo", "build", "--release", "--locked", "--offline",
                                  "--bin", "snail", "--message-format=json"], capture_output=True, text=True)
        if release.returncode:
            print(release.stderr)
            return release.returncode
        try:
            os.environ["SNAIL_TEST_TIMING_BINARY"] = timing_binary_artifact(release.stdout)
        except ValueError as error:
            print("ERROR: " + str(error))
            return 1
        print("Native timing contracts: fresh release CLI; other contracts: dev/test CLI", flush=True)
    setup = time.monotonic() - started
    logdir = ROOT / "target" / "test-groups"
    logdir.mkdir(parents=True, exist_ok=True)
    rows = []
    def run(target, executable, names, label, threads):
        start = time.monotonic()
        path = logdir / (re.sub(r"[^A-Za-z0-9_-]", "_", label) + ".log")
        with path.open("w") as log:
            result = subprocess.run([executable, *names, "--exact", "--test-threads", str(threads), "--show-output"], stdout=log, stderr=subprocess.STDOUT)
        text = path.read_text()
        counts = test_counts(text)
        if enforce_skips:
            policy_errors.extend(ci_skip_errors(target, text, allowed))
        return label, time.monotonic()-start, result.returncode, counts, len(names), path
    safe = []
    serial = []
    discovered = runner_result.testsRun
    for target, executable, tests in artifacts:
        discovered += len(tests)
        rest = []
        for name in tests:
            if name in SAFE:
                safe.append((target, executable, [name], target+"-isolated-"+str(len(safe)), 1))
            else:
                rest.append(name)
        if rest:
            serial.append((target, executable, rest, target, 1 if target != "snail" else 8))
    # Longest-known correctness jobs first, avoiding a late serial tail.
    costs = {
        "async_rules_win_and_dependency_loop_skips": 20,
        "optional_nullable_compositions_cover_null_undefined_and_missing": 13,
        "quick_budget_never_skips_required_checks_to_emit_a_winner": 9,
        "normal_typescript_is_not_mistaken_for_jsx": 8,
        "stdout_newline_policy_preserves_crlf_and_existing_blank_lines": 8,
        "incomplete_baseline_always_has_calibration_or_timing_context": 7,
        "post_timing_timeout_keeps_its_exact_size_and_case": 5,
    }
    safe.sort(key=lambda spec: costs.get(spec[2][0], 1), reverse=True)
    parallel_start = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(6, os.cpu_count() or 1)) as pool:
        rows.extend(pool.map(lambda spec: run(*spec), safe))
    parallel_wall = time.monotonic()-parallel_start
    for row in rows:
        print(f"group {row[0]:24} {row[1]:7.3f}s passed/failed/ignored/skipped={row[3]}", flush=True)
    # Nothing timed overlaps any other group or database work.
    for spec in serial:
        row = run(*spec)
        rows.append(row)
        print(f"group {row[0]:24} {row[1]:7.3f}s passed/failed/ignored/skipped={row[3]}", flush=True)
    doc_start = time.monotonic()
    docs = subprocess.run(["cargo", "test", "--locked", "--offline", "--doc"], capture_output=True, text=True) if not args.group else None
    if enforce_skips and docs:
        policy_errors.extend(ci_skip_errors("doctest", docs.stdout + docs.stderr, allowed))
    for error in policy_errors:
        print(error)
    if enforce_skips and allowed:
        print("CI skip exemptions: " + next(iter(allowed.values()))["reason"])
    totals = tuple(sum(row[3][i] for row in rows) for i in range(4))
    totals = (totals[0] + runner_result.testsRun - len(runner_result.skipped), totals[1], totals[2], totals[3] + len(runner_result.skipped))
    failed = [r for r in rows if r[2] or r[3][1] or sum(r[3]) != r[4]]
    print(f"setup/build {setup:.3f}s; parallel isolated ({len(safe)} groups) {parallel_wall:.3f}s; doctests {time.monotonic()-doc_start:.3f}s")
    print(f"TOTAL {time.monotonic()-started:.3f}s: discovered={discovered}; passed/failed/ignored/skipped={totals}")
    for row in failed:
        print(f"FAILED {row[0]}: see {row[5]}")
        for line in failure_diagnostics(row[5].read_text()):
            print(line)
    if sum(totals) != discovered:
        print("ERROR: discovered/executed test counts differ")
        return 1
    return 1 if failed or policy_errors or (docs and docs.returncode) else 0

if __name__ == "__main__":
    raise SystemExit(main())
