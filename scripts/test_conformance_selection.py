"""Runner-selection regression source; no Cargo or fixture process is started."""
import json
import sys
import os
import shutil
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import MagicMock, patch

import build_module
import test as runner


STORAGE = str(Path("/fixture/session-storage").resolve())


class ConformanceSelection(unittest.TestCase):
    def test_cargo_checker_receipt_requires_one_normal_executable_and_success(self):
        with TemporaryDirectory() as directory:
            cwd = Path(directory)
            manifest = cwd / "expected/Cargo.toml"
            executable = cwd / "not-a-target-layout/checker"
            executable.parent.mkdir()
            executable.touch()
            executable.chmod(0o700)
            artifact = {"reason": "compiler-artifact", "manifest_path": "expected/Cargo.toml",
                        "target": {"name": "checker", "kind": ["bin"]}, "profile": {"test": False},
                        "executable": "not-a-target-layout/checker"}
            finished = {"reason": "build-finished", "success": True}
            other = dict(artifact, manifest_path="other/Cargo.toml")
            harness = dict(artifact, profile={"test": True})

            def run(*events, code=0):
                child = MagicMock()
                child.__enter__.return_value = SimpleNamespace(returncode=code, stdout=[
                    event if isinstance(event, bytes) else json.dumps(event).encode() for event in events])
                with patch.object(build_module.subprocess, "Popen", return_value=child) as popen:
                    result = build_module.build_binary(cwd, "sdk", "checker", [], manifest)
                    popen.assert_called_once_with(
                        ["cargo", "build", "--locked", "-p", "sdk", "--bin", "checker",
                         "--message-format=json-render-diagnostics"],
                        cwd=cwd, env=None, stdout=runner.subprocess.PIPE)
                    return result

            self.assertEqual(run(other, harness, artifact, finished), str(executable))
            with patch.object(sys, "stderr") as diagnostics:
                self.assertEqual(run(b"warning: \xff", artifact, finished), str(executable))
                diagnostics.write.assert_called_once_with("warning: \ufffd")
            for events in ((artifact, b'{"bad":"\xff"}', finished), (artifact, b'{', finished),
                           (artifact,), (artifact, finished, finished),
                           (artifact, dict(finished, success=False)), (artifact, dict(finished, success=1)),
                           (artifact, artifact, finished), (finished, artifact), (other, finished),
                           (harness, finished), (artifact, dict(artifact, manifest_path=None), finished),
                           (artifact, dict(artifact, profile={"test": 0}), finished),
                           (artifact, dict(artifact, profile={}), finished),
                           (artifact, dict(artifact, executable=None), finished),
                           (artifact, {"reason": "compiler-message", "message": []}, finished),
                           (artifact, "broken JSON", finished), (artifact, [], finished)):
                with self.subTest(events=events), self.assertRaisesRegex(SystemExit, "successful build"):
                    run(*events)
            with self.assertRaises(SystemExit) as failed:
                run("broken JSON", code=101)
            self.assertEqual(failed.exception.code, 101)
            executable.chmod(0o600)
            with self.assertRaisesRegex(SystemExit, "successful build"):
                run(artifact, finished)
            executable.unlink()
            with self.assertRaisesRegex(SystemExit, "successful build"):
                run(artifact, finished)

    def test_sdk_smoke_uses_both_emitted_paths_without_resolving_modules(self):
        env = {"CARGO_TARGET_DIR": "custom cache"}
        with (patch.object(runner, "test_env", return_value=env),
              patch.object(runner, "select_source", side_effect=AssertionError),
              patch.object(runner, "build_binary", side_effect=["/custom/example", "/custom/checker"]),
              patch.object(runner.subprocess, "call", return_value=17) as smoke):
            self.assertEqual(runner.main(["sdk"]), 17)
        self.assertEqual(env["CARGO_TARGET_DIR"], str(runner.ROOT / "custom cache"))
        smoke.assert_called_once_with(
            [sys.executable, str(runner.ROOT / "examples/modules/rust-tool/smoke.py"),
             "--module", "/custom/example", "--conformance", "/custom/checker"], cwd=runner.ROOT, env=env)

    def invoke(self, arguments, env=None, *, single=None):
        source = Path("/fixture/modules")
        artifacts = ({"skill-pack": "/fixture/bin/skill-pack"} if single == "skill-pack"
                     else {"session-storage": STORAGE})
        with (patch.object(runner, "test_env", return_value={} if env is None else dict(env)),
              patch.object(build_module, "resolve", return_value=source) as standalone,
              patch.object(runner, "select_source", return_value=(source, None)) as resolve,
              patch.object(runner.subprocess, "check_output", return_value=json.dumps(artifacts)) as listing,
              patch.object(runner, "build", return_value="/fixture/reference") as reference,
              patch.object(runner.subprocess, "call", return_value=0) as cargo):
            self.assertEqual(runner.main(arguments), 0)
        if single is not None or listing.called:
            cargo_env = cargo.call_args.kwargs["env"]
            expected = {"offline": True} if cargo_env.get("CARGO_NET_OFFLINE", "").lower() == "true" else {}
            (standalone if single == "skill-pack" else resolve).assert_called_once_with("modules", **expected)
            self.assertEqual(standalone.call_count + resolve.call_count, 1)
            selection = ["--package", single] if single is not None else []
            listing.assert_called_once_with(
                [sys.executable, str(source / "package.py"), "--profile", "dev",
                 *selection, "--print-artifacts"], cwd=source, env=cargo.call_args.kwargs["env"], text=True)
        else:
            resolve.assert_not_called()
            standalone.assert_not_called()
        if reference.called:
            reference.assert_called_once_with(env=cargo.call_args.kwargs["env"],
                                              modules=source if listing.called else None)
        inventories = sum("--package" not in call.args[0] for call in listing.call_args_list)
        return (cargo.call_args.args[0], inventories, reference.call_count, cargo.call_args.kwargs["env"])

    def assert_locked_run(self, args, fixtures, overrides=None, *, single=None):
        """Check exact Cargo arguments and (full inventories, reference builds)."""
        command, packages, reference, env = self.invoke(args, overrides, single=single)
        self.assertEqual(command, ["cargo", "test", "--locked", *args])
        self.assertEqual((packages, reference), fixtures)
        return env

    def assert_source_only(self, args):
        env = self.assert_locked_run(args, (0, 0))
        self.assertFalse(any(key.startswith("PROTEUS_TEST_") for key in env))

    def test_managed_source_change_stops_before_reference_and_tests(self):
        with (patch.object(runner, "test_env", return_value={}),
              patch.object(runner, "select_source", return_value=(Path("/managed"), "pin")),
              patch.object(runner, "build_packages", return_value={"session-storage": STORAGE}),
              patch.object(runner, "check_pin", side_effect=SystemExit("changed")) as check,
              patch.object(runner, "build") as reference,
              patch.object(runner.subprocess, "call") as cargo):
            with self.assertRaisesRegex(SystemExit, "changed"):
                runner.main(["full"])
            check.assert_called_once_with(Path("/managed"), "pin")
            reference.assert_not_called()
            cargo.assert_not_called()

    def test_full_preserves_conformance_binary_coverage(self):
        command, packages, reference, env = self.invoke(["full", "--", "--nocapture"])
        self.assertEqual(command, [
            "cargo", "test", "--locked", "--workspace", "--no-fail-fast",
            "--features", "proteus-module-sdk/conformance-cli",
            "--", "--nocapture",
        ])
        self.assertEqual((packages, reference), (1, 1))
        self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
        self.assertEqual(json.loads(env["PROTEUS_TEST_MODULE_BINARIES"]),
                         {"session-storage": STORAGE})

    def test_explicit_cargo_lock_keeps_fixed_dependencies_without_duplication(self):
        command, packages, reference, _ = self.invoke(["full", "--locked", "--", "--locked"])
        self.assertEqual(command, [
            "cargo", "test", "--workspace", "--no-fail-fast",
            "--features", "proteus-module-sdk/conformance-cli",
            "--locked", "--", "--locked",
        ])
        self.assertEqual((packages, reference), (1, 1))

    def test_core_lib_does_not_build_the_independent_package_inventory(self):
        arguments = ["-p", "proteus-core", "--lib", "process_adapters", "--", "--nocapture"]
        env = self.assert_locked_run(arguments, (0, 1), single="session-storage")
        self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
        self.assertNotIn("PROTEUS_TEST_MODULE_BINARIES", env)

    def test_core_mixed_default_and_full_selections_keep_the_inventory(self):
        for arguments in (
            ["-p", "proteus-core"],
            ["-p", "proteus-core", "--", "--lib"],
            ["-p", "proteus-core", "--lib", "--test=config_profiles"],
            ["-p", "proteus-core", "--lib", "--test", "module_swap"],
            ["-p", "proteus-core", "--lib", "--all-targets"],
            ["full", "--lib"],
        ):
            with self.subTest(arguments=arguments):
                _, packages, reference, env = self.invoke(arguments)
                self.assertEqual((packages, reference), (1, 1))
                self.assertIn("PROTEUS_TEST_MODULE_BINARIES", env)

    def test_cli_dispatch_alone_runs_without_module_sources(self):
        for arguments in (
            ["-p", "proteus-core", "--test", "cli_dispatch"],
            ["--test=cli_dispatch", "--package=proteus-core", "--offline",
             "malformed_commands_fail_before_config_loading_or_inference", "--", "--exact"],
            ["-pproteus-core", "--test=cli_dispatch"],
        ):
            with self.subTest(arguments=arguments):
                self.assert_source_only(arguments)

    def test_cli_dispatch_mixed_selection_keeps_fixture_preparation(self):
        selection = ["-p", "proteus-core", "--test=cli_dispatch"]
        for arguments in (
            ["full", "--test=cli_dispatch"],
            [*selection, "--workspace"],
            [*selection, "--all-targets"],
            [*selection, "--lib"],
            [*selection, "--test=permission_modes"],
            [*selection, "-p", "proteus-module-protocol"],
            [*selection, "--manifest-path=Cargo.toml"],
            [*selection, "--config", "build.jobs=1"],
            ["-p", "proteus-core", "--test=module_swap"],
            ["-p", "proteus-core", "--", "--test=cli_dispatch"],
        ):
            with self.subTest(arguments=arguments):
                _, packages, reference, env = self.invoke(arguments)
                self.assertEqual((packages, reference), (1, 1))
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)

    def test_stock_launch_only_needs_the_packaged_worker(self):
        for flags in (
            ["--test", "storage_launch"],
            ["--test=storage_launch"],
            ["--test=cli_dispatch", "--test=storage_launch", "--test=model_process"],
        ):
            with self.subTest(flags=flags):
                args = ["-p", "proteus-core", *flags]
                env = self.assert_locked_run(args, (0, 0), single="session-storage")
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                self.assertNotIn("PROTEUS_TEST_REFERENCE_MODULE", env)

    def test_physical_journal_tests_also_bind_the_reference_process(self):
        for flags in (
            ["--test", "session_writer_lock", "--test", "session_ownership_slice"],
            ["--test=session_ownership_slice", "--test=session_writer_lock"],
            ["--test=session_ownership_slice", "--test=session_writer_lock", "--test=storage_launch"],
            ["--test=model_process", "--test", "session_writer_lock"],
            ["--test=session_writer_lock", "--test", "session_ownership_slice",
             "--offline", "--", "--nocapture"],
        ):
            with self.subTest(flags=flags):
                args = ["-p", "proteus-core", *flags]
                env = self.assert_locked_run(args, (0, 1), single="session-storage")
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                self.assertIn("PROTEUS_TEST_REFERENCE_MODULE", env)

    def test_storage_targets_in_mixed_selections_keep_reference(self):
        for rest in (["--lib"], ["--test=permission_modes"],
                     ["--workspace"], ["--unknown"]):
            with self.subTest(rest=rest):
                _, _, reference, env = self.invoke(
                    ["-p", "proteus-core", "--test=session_writer_lock", *rest])
                self.assertEqual(reference, 1)
                self.assertIn("PROTEUS_TEST_REFERENCE_MODULE", env)

    def test_storage_only_target_still_validates_explicit_reference(self):
        args = ["-p", "proteus-core", "--test", "session_writer_lock"]
        supplied = {
            "PROTEUS_TEST_SESSION_STORAGE_MODULE": STORAGE,
            "PROTEUS_TEST_REFERENCE_MODULE": "/fixture/reference",
        }
        with patch.object(Path, "is_file", return_value=True):
            _, packages, reference, env = self.invoke(args, supplied)
            self.assertEqual((packages, reference), (0, 0))
            self.assertEqual(env["PROTEUS_TEST_REFERENCE_MODULE"], "/fixture/reference")
        with patch.object(Path, "is_file", return_value=False):
            with self.assertRaisesRegex(SystemExit, "Missing process fixture: /fixture/reference"):
                self.invoke(args, supplied)

    def test_normal_exact_named_test_needs_identical_fixtures_for_both_spellings(self):
        name = "permission_modes"
        case = "experimental_profile_confirms_writes_and_commands_and_full_access_keeps_hard_denials"
        normal = ["--offline", case, "--", "--exact"]
        for flags in (["--test", name], [f"--test={name}"]):
            with self.subTest(flags=flags):
                options = ["-p", "proteus-core", *flags, *normal]
                env = self.assert_locked_run(options, (0, 1), single="session-storage")
                self.assertEqual(env["PROTEUS_TEST_REFERENCE_MODULE"], "/fixture/reference")
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                self.assertNotIn("PROTEUS_TEST_MODULE_BINARIES", env)

    def test_core_library_compile_only_skips_runtime_fixtures(self):
        for args in (
            ["-p", "proteus-core", "--lib", "--no-run"],
            ["--lib", "--package=proteus-core", "--frozen", "--no-run", "--locked"],
            ["--offline", "-pproteus-core", "--no-run", "--lib", "--", "--list"],
            ["--no-run", "--lib", "--package", "proteus-core"],
        ):
            with self.subTest(args=args):
                command, packages, reference, env = self.invoke(args)
                locked = [] if "--locked" in args else ["--locked"]
                self.assertEqual(command, ["cargo", "test", *locked, *args])
                self.assertEqual((packages, reference), (0, 0))
                self.assertFalse(any(key.startswith("PROTEUS_TEST_") for key in env))

    def test_core_library_compile_only_keeps_ambiguous_and_explicit_scopes(self):
        scope = ["-p", "proteus-core", "--lib"]
        for args in (scope, [*scope, "--", "--no-run"],
                     [*scope, "--no-run", "--no-run"],
                     [*scope, "--no-run", "--release"],
                     [*scope, "--no-run", "--test=other"],
                     [*scope, "--no-run", "--workspace"],
                     [*scope, "--no-run", "--lib"],
                     ["-p", "--offline", "proteus-core", "--lib", "--no-run"]):
            with self.subTest(args=args):
                options = list(runner.fixture_options(args))
                self.assertFalse(runner.compile_only(options, full=False, selected_test=None))
        overrides = {
            "PROTEUS_MODULES_SOURCE": "/fixture/modules",
            "PROTEUS_TEST_MODULE_BINARIES": json.dumps({"session-storage": STORAGE}),
            "PROTEUS_TEST_SESSION_STORAGE_MODULE": STORAGE,
            "PROTEUS_TEST_REFERENCE_MODULE": "/fixture/reference",
        }
        for key, value in overrides.items():
            with (self.subTest(key=key),
                  patch.object(Path, "is_file", return_value=True)):
                single = "session-storage" if key in ("PROTEUS_MODULES_SOURCE", "PROTEUS_TEST_REFERENCE_MODULE") else None
                _, packages, reference, env = self.invoke([*scope, "--no-run"], {key: value}, single=single)
                self.assertEqual((packages, reference), (0, int(key != "PROTEUS_TEST_REFERENCE_MODULE")))
                self.assertEqual(env[key], value)
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)

    def test_config_profiles_single_compile_only_does_not_prepare_runtime_fixtures(self):
        for args in (
            ["-p", "proteus-core", "--test=config_profiles", "--no-run"],
            ["--no-run", "--package=proteus-core", "--test", "config_profiles",
             "--offline", "default_profile_enables_code_mode_through_the_tool_catalog",
             "--", "--exact"],
            ["--test=config_profiles", "-pproteus-core", "--no-run", "--", "--list"],
        ):
            with self.subTest(args=args):
                self.assert_source_only(args)

    def test_config_profiles_runtime_and_other_compile_scopes_keep_fixtures(self):
        scope = ["-p", "proteus-core", "--test=config_profiles"]
        for args in (
            scope,
            [*scope, "--", "--no-run"],
            [*scope, "--no-run", "--no-run"],
            [*scope, "--no-run", "--test=module_swap"],
            [*scope, "--no-run", "--lib"],
            [*scope, "--no-run", "--workspace"],
            [*scope, "--no-run", "--config", "build.jobs=1"],
            ["full", "--test=config_profiles", "--no-run"],
            ["-p", "proteus-core", "--test=module_swap", "--no-run"],
            ["-p", "proteus-core", "--test=conf*", "--no-run"],
        ):
            with self.subTest(args=args):
                _, packages, reference, env = self.invoke(args)
                self.assertEqual((packages, reference), (1, 1))
                self.assertIn("PROTEUS_TEST_MODULE_BINARIES", env)
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)

    def test_config_profiles_compile_only_preserves_explicit_fixture_overrides(self):
        args = ["-p", "proteus-core", "--test=config_profiles", "--no-run"]
        for supplied in (
            {"PROTEUS_MODULES_SOURCE": "/fixture/modules"},
            {"PROTEUS_TEST_MODULE_BINARIES": '{"session-storage":"/preexisting/must-be-overwritten"}'},
            {"PROTEUS_TEST_SESSION_STORAGE_MODULE": STORAGE},
            {"PROTEUS_TEST_REFERENCE_MODULE": "/fixture/reference"},
        ):
            with (self.subTest(supplied=supplied),
                  patch.object(Path, "is_file", return_value=True)):
                env = self.assert_locked_run(
                    args, (1, int("PROTEUS_TEST_REFERENCE_MODULE" not in supplied)), supplied)
                for key, value in supplied.items():
                    if key == "PROTEUS_TEST_MODULE_BINARIES":
                        self.assertEqual(json.loads(env[key]), {"session-storage": STORAGE})
                    else:
                        self.assertEqual(env[key], value)
        with patch.object(Path, "is_file", return_value=False):
            with self.assertRaisesRegex(SystemExit, "Missing process fixture: /fixture/reference"):
                self.invoke(args, {"PROTEUS_TEST_REFERENCE_MODULE": "/fixture/reference"})

    def test_model_process_runs_with_its_source_controlled_worker_only(self):
        name = "arbitrary_model_exports_preserve_exact_canonical_request_stream_and_terminal"
        for args in (
            ["-p", "proteus-core", "--test", "model_process"],
            ["--package=proteus-core", "--test=model_process", "--offline", name, "--", "--exact"],
            ["-pproteus-core", "--test=model_process", "--", "--nocapture"],
            ["-p", "proteus-core", "--test", "model_process", "config_profiles", "--", "--exact"],
        ):
            with self.subTest(args=args):
                self.assert_source_only(args)

    def test_fixture_independent_targets_can_share_one_invocation(self):
        pair = ["-p", "proteus-core", "--test=cli_dispatch", "--test=model_process"]
        for args in (pair, ["--test", "model_process", "--test", "cli_dispatch",
                          "--package=proteus-core", "--offline", "--", "--nocapture"]):
            with self.subTest(args=args):
                self.assert_source_only(args)
        for args, overrides in ((pair, {"PROTEUS_MODULES_SOURCE": "explicit"}),
                                ([*pair, "--test=module_swap"], {}),
                                ([*pair, "--test=storage_launch"], {"PROTEUS_MODULES_SOURCE": "explicit"}),
                                ([*pair, "--lib"], {})):
            with self.subTest(args=args, overrides=overrides):
                _, packages, reference, env = self.invoke(args, overrides)
                self.assertEqual((packages, reference), (1, 1))
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)

    def test_model_process_mixed_and_unknown_scopes_keep_fixture_preparation(self):
        scope = ["-p", "proteus-core", "--test=model_process"]
        for args in (
            ["full", "--test=model_process"],
            [*scope, "--test=permission_modes"],
            [*scope, "--test=model_process"],
            [*scope, "--lib"],
            [*scope, "--workspace"],
            [*scope, "--manifest-path=Cargo.toml"],
            [*scope, "--features", "memory-diagnostics"],
            ["-p", "proteus-core", "--test=model_*"],
            ["-p", "proteus-core", "--", "--test=model_process"],
        ):
            with self.subTest(args=args):
                command, packages, reference, env = self.invoke(args)
                self.assertEqual(command[0:3], ["cargo", "test", "--locked"])
                self.assertEqual((packages, reference), (1, 1))
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)

    def test_model_process_preserves_explicit_fixtures_and_validation(self):
        args = ["-p", "proteus-core", "--test=model_process"]
        for overrides, needs_storage, needs_reference in (
            ({"PROTEUS_MODULES_SOURCE": "/fixture/modules"}, 1, 1),
            ({"PROTEUS_TEST_MODULE_BINARIES": json.dumps({"session-storage": STORAGE})}, 0, 1),
            ({"PROTEUS_TEST_SESSION_STORAGE_MODULE": STORAGE}, 0, 1),
            ({"PROTEUS_TEST_REFERENCE_MODULE": "/fixture/reference"}, 1, 0),
        ):
            with (self.subTest(overrides=overrides),
                  patch.object(Path, "is_file", return_value=True)):
                single = "session-storage" if needs_storage else None
                env = self.assert_locked_run(args, (0, needs_reference), overrides, single=single)
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                for key, value in overrides.items():
                    self.assertEqual(env[key], value)

        with patch.object(Path, "is_file", return_value=False):
            supplied = {"PROTEUS_TEST_SESSION_STORAGE_MODULE": STORAGE,
                        "PROTEUS_TEST_REFERENCE_MODULE": "/fixture/reference"}
            with self.assertRaisesRegex(SystemExit, "Missing process fixture: /fixture/reference"):
                self.invoke(args, supplied)

    def test_inventory_is_kept_for_inventory_targets_and_ambiguous_selection(self):
        for flags in (
            *[spelling for name in ("config_profiles", "module_swap")
              for spelling in (["--test", name], [f"--test={name}"])],
            ["--test=model_*"],
            ["--test=*"],
            ["--test="],
            ["--test=model_process", "--test=config_profiles"],
            ["--test=model_process", "--lib"],
            ["--test=model_process", "filter-one", "filter-two"],
            ["--test=model_process", "--unknown"],
            ["--test=model_process", "--config", "build.jobs=1"],
            ["--test=model_process", "--manifest-path=Cargo.toml"],
            ["--test=model_process", "-p", "proteus-module-protocol"],
        ):
            with self.subTest(flags=flags):
                options = ["-p", "proteus-core", *flags]
                env = self.assert_locked_run(options, (1, 1))
                self.assertIn("PROTEUS_TEST_MODULE_BINARIES", env)
                self.assertIn("PROTEUS_TEST_REFERENCE_MODULE", env)
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)

    def test_inventory_cannot_depend_on_test_spelling_or_libtest_filters(self):
        for flags in (["--test", "mod*"], ["--test=mod*"], ["--", "--test"],
                      ["--test=module_swap", "--test", "permission_modes"],
                      ["--test", "permission_modes", "--test=config_profiles"]):
            with self.subTest(flags=flags):
                env = self.assert_locked_run(["-p", "proteus-core", *flags], (1, 1))
                self.assertIn("PROTEUS_TEST_MODULE_BINARIES", env)
        self.assert_source_only(["-p", "proteus-module-sdk", "--", "-p", "proteus-core"])
        with self.assertRaisesRegex(SystemExit, "Select -p"):
            runner.main(["--", "-p", "proteus-core"])

    def test_package_selectors_prepare_core_only_when_it_can_be_selected(self):
        for package in ("proteus-*", "proteus-core@0.2.0", "proteus-core:0.2.0",
                        "proteus-co?e", "=proteus-core", "*"):
            with self.subTest(package=package):
                self.assert_locked_run(["-p" + package, "--test", "module_swap"], (1, 1))
        self.assert_locked_run(["-p", "proteus-module-sdk", "--workspace"], (1, 1))
        for package in ("proteus-module-*", "proteus-module-sdk@0.2.0"):
            self.assert_source_only(["-p", package])

    @unittest.skipUnless(os.name == "posix", "POSIX inventory symlinks")
    def test_inventory_exposes_only_the_selected_workers(self):
        with TemporaryDirectory() as shared, TemporaryDirectory() as system:
            for binary in [Path(shared, "git"), Path(shared, "worker"), Path(system, "git")]:
                binary.touch(mode=0o700)
            env = {"PATH": system}
            with runner.ExitStack() as resources:
                worker = Path(shared, "worker")
                runner.add_inventory(env, {"selected": str(worker)}, resources)
                link = Path(shutil.which("worker", path=env["PATH"]))
                self.assertEqual(link.resolve(), worker.resolve())
                self.assertEqual(shutil.which("git", path=env["PATH"]), str(Path(system, "git")))
            self.assertFalse(link.exists())

    def test_capability_environment_uses_only_the_skill_pack(self):
        fixture = {"skill-pack": "/fixture/bin/skill-pack"}
        for options in (["-p", "proteus-core", "--test", "capability_environment"],
                        ["--package=proteus-core", "--test=capability_environment",
                         "--offline", "--", "--nocapture"]):
            with self.subTest(options=options):
                env = self.assert_locked_run(
                    options, (0, 0), {"PATH": "/original/bin"}, single="skill-pack")
                self.assertEqual(json.loads(env["PROTEUS_TEST_MODULE_BINARIES"]), fixture)
                self.assertEqual(env["PATH"].split(os.pathsep)[1:], ["/original/bin"])
                self.assertNotIn("PROTEUS_TEST_SESSION_STORAGE_MODULE", env)
                self.assertNotIn("PROTEUS_TEST_REFERENCE_MODULE", env)

    def test_capability_environment_mixed_and_override_scopes_keep_the_inventory(self):
        exact = ["-p", "proteus-core", "--test=capability_environment"]
        for args, supplied in (
            ([*exact, "--test=module_swap"], {}), ([*exact, "--lib"], {}),
            ([*exact, "--unknown"], {}), (["full", "--test=capability_environment"], {}),
            (["-p", "proteus-core", "--test=capability_*"], {}),
            *((exact, {key: value}) for key, value in (
                ("PROTEUS_MODULES_SOURCE", "/fixture/modules"),
                ("PROTEUS_TEST_MODULE_BINARIES", "{}"),
                ("PROTEUS_TEST_SESSION_STORAGE_MODULE", STORAGE),
                ("PROTEUS_TEST_REFERENCE_MODULE", "/fixture/reference"))),
        ):
            with self.subTest(args=args, supplied=supplied), patch.object(Path, "is_file", return_value=True):
                _, packages, reference, env = self.invoke(args, supplied)
                self.assertEqual((packages, reference), (1, int("PROTEUS_TEST_REFERENCE_MODULE" not in supplied)))
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                self.assertEqual(env["PROTEUS_TEST_REFERENCE_MODULE"], "/fixture/reference")

    def test_named_inventory_does_not_consume_a_positional_filter(self):
        options = ["-p", "proteus-core", "--test", "permission_modes",
                   "config_profiles", "--", "--exact"]
        env = self.assert_locked_run(options, (0, 1), single="session-storage")
        self.assertNotIn("PROTEUS_TEST_MODULE_BINARIES", env)

    def test_explicit_cli_binary_prepares_storage_and_reference_only(self):
        for args in (
            ["-p", "proteus-core", "--bin", "proteus"],
            ["--bin=proteus", "--package=proteus-core", "--offline"],
            ["-pproteus-core", "--bin=proteus", "doctor", "--", "--nocapture"],
        ):
            with self.subTest(args=args):
                env = self.assert_locked_run(
                    args, (0, 1), {"PATH": "/original/bin"}, single="session-storage")
                self.assertEqual(env["PATH"], "/original/bin")
                self.assertNotIn("PROTEUS_TEST_MODULE_BINARIES", env)
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                self.assertEqual(env["PROTEUS_TEST_REFERENCE_MODULE"], "/fixture/reference")

    def test_cli_binary_mixed_and_explicit_overrides_keep_inventory(self):
        scope = ["-p", "proteus-core", "--bin=proteus"]
        for args, fixture_env in (
            (["full", "--bin=proteus"], {}),
            (["-p", "proteus-core", "--bin=prot*"], {}),
            (["-p", "proteus-core", "--", "--bin=proteus"], {}),
            *(([*scope, *more], {}) for more in (
                ["--test=config_profiles"], ["--test=model_process"], ["--bin", "proteus"],
                ["--workspace"], ["--bins"], ["--lib"], ["--all-targets"],
                ["--target-dir=alternate"], ["-p", "proteus-contracts"])),
            *((scope, {key: ""}) for key in (
                "PROTEUS_MODULES_SOURCE", "PROTEUS_TEST_MODULE_BINARIES",
                "PROTEUS_TEST_SESSION_STORAGE_MODULE", "PROTEUS_TEST_REFERENCE_MODULE")),
        ):
            with self.subTest(args=args, fixture_env=fixture_env):
                _, packages, reference, env = self.invoke(args, {"PATH": "/original/bin", **fixture_env})
                self.assertEqual((packages, reference), (1, 1))
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                self.assertEqual(env["PROTEUS_TEST_REFERENCE_MODULE"], "/fixture/reference")
                self.assertEqual(env["PATH"].split(runner.os.pathsep)[-1], "/original/bin")

    def test_selected_protocol_stays_library_only_by_default(self):
        command, packages, reference, env = self.invoke(["-p", "proteus-module-protocol"])
        self.assertEqual(command, [
            "cargo", "test", "--locked", "-p", "proteus-module-protocol",
        ])
        self.assertEqual((packages, reference), (0, 0))
        self.assertNotIn("PROTEUS_TEST_SESSION_STORAGE_MODULE", env)

    def test_explicit_cli_feature_is_forwarded_without_core_fixtures(self):
        arguments = ["-p", "proteus-module-sdk", "--features", "conformance-cli"]
        env = self.assert_locked_run(arguments, (0, 0))
        self.assertNotIn("PROTEUS_TEST_SESSION_STORAGE_MODULE", env)

    def test_full_compile_only_skips_only_runtime_fixtures(self):
        for flags in ([], ["--offline"], ["--frozen", "--offline"]):
            with self.subTest(flags=flags):
                command, packages, reference, env = self.invoke(["full", "--no-run", *flags])
                self.assertEqual(command, [
                    "cargo", "test", "--locked", "--workspace", "--no-fail-fast",
                    "--features", "proteus-module-sdk/conformance-cli", "--no-run", *flags,
                ])
                self.assertEqual((packages, reference), (0, 0))
                self.assertFalse(any(key.startswith("PROTEUS_TEST_") for key in env))
        for arguments, env in (
            (["full", "--", "--no-run"], {}),
            (["full", "--no-run", "--", "--list"], {}),
            (["full", "--no-run", "--no-run"], {}),
            (["full", "--no-run", "--release"], {}),
            (["full", "--no-run"], {"PROTEUS_MODULES_SOURCE": "/fixture/modules"}),
        ):
            with self.subTest(arguments=arguments, env=env):
                _, packages, reference, _ = self.invoke(arguments, env)
                self.assertEqual((packages, reference), (1, 1))


if __name__ == "__main__":
    unittest.main()
