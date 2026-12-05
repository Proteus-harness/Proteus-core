"""Runner-selection regression source; no Cargo or fixture process is started."""
import json
import sys
import os
from pathlib import Path
import unittest
from unittest.mock import patch

import test as runner


STORAGE = str(Path("/fixture/session-storage").resolve())


class ConformanceSelection(unittest.TestCase):
    def invoke(self, arguments, env=None):
        with (patch.object(runner, "test_env", return_value={} if env is None else dict(env)),
              patch.object(runner, "build_packages",
                           return_value={"session-storage": STORAGE}) as packages,
              patch.object(runner, "build", return_value="/fixture/reference") as reference,
              patch.object(runner.subprocess, "call", return_value=0) as cargo):
            self.assertEqual(runner.main(arguments), 0)
        return (cargo.call_args.args[0], packages.call_count, reference.call_count,
                cargo.call_args.kwargs["env"])

    def test_full_preserves_conformance_binary_coverage(self):
        command, packages, reference, env = self.invoke(["full", "--", "--nocapture"])
        self.assertEqual(command, [
            "cargo", "test", "--locked", "--workspace", "--no-fail-fast",
            "--features", "proteus-module-protocol/conformance-cli",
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
            "--features", "proteus-module-protocol/conformance-cli",
            "--locked", "--", "--locked",
        ])
        self.assertEqual((packages, reference), (1, 1))

    def test_core_lib_does_not_build_the_independent_package_inventory(self):
        arguments = ["-p", "proteus-core", "--lib", "process_adapters", "--", "--nocapture"]
        with (patch.object(runner, "resolve", return_value=Path("/fixture/modules")) as resolve,
              patch.object(runner.subprocess, "check_output",
                           return_value=json.dumps({"session-storage": STORAGE})) as package):
            command, packages, reference, env = self.invoke(arguments)
        self.assertEqual(command, ["cargo", "test", "--locked", *arguments])
        self.assertEqual((packages, reference), (0, 1))
        resolve.assert_called_once_with("modules")
        self.assertEqual(package.call_args.args[0][2:], [
            "--profile", "dev", "--package", "session-storage", "--print-artifacts"
        ])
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
            with (self.subTest(arguments=arguments),
                  patch.object(runner, "resolve",
                               side_effect=AssertionError("unexpected module source resolution")),
                  patch.object(runner.subprocess, "check_output",
                               side_effect=AssertionError("unexpected fixture preparation"))):
                command, packages, reference, env = self.invoke(arguments)
                self.assertEqual(command, ["cargo", "test", "--locked", *arguments])
                self.assertEqual((packages, reference), (0, 0))
                self.assertFalse(any(key.startswith("PROTEUS_TEST_") for key in env))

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

    def test_storage_only_targets_keep_storage_and_omit_reference(self):
        for target in ("session_writer_lock", "session_ownership_slice"):
            for flags in (["--test", target], [f"--test={target}"]):
                with (self.subTest(target=target, flags=flags),
                      patch.object(runner, "resolve", return_value=Path("/fixture/modules")) as resolve,
                      patch.object(runner.subprocess, "check_output",
                                   return_value=json.dumps({"session-storage": STORAGE})) as package):
                    args = ["-p", "proteus-core", *flags]
                    command, packages, reference, env = self.invoke(args)
                    self.assertEqual(command, ["cargo", "test", "--locked", *args])
                    self.assertEqual((packages, reference), (0, 0))
                    self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                    self.assertNotIn("PROTEUS_TEST_REFERENCE_MODULE", env)
                    resolve.assert_called_once_with("modules")
                    package.assert_called_once()

    def test_storage_only_pair_builds_only_storage_once(self):
        for flags in (
            ["--test", "session_writer_lock", "--test", "session_ownership_slice"],
            ["--test=session_ownership_slice", "--test=session_writer_lock"],
            ["--test=session_writer_lock", "--test", "session_ownership_slice",
             "--offline", "--", "--nocapture"],
        ):
            with (self.subTest(flags=flags),
                  patch.object(runner, "resolve", return_value=Path("/fixture/modules")) as resolve,
                  patch.object(runner.subprocess, "check_output",
                               return_value=json.dumps({"session-storage": STORAGE})) as package):
                args = ["-p", "proteus-core", *flags]
                command, packages, reference, env = self.invoke(args)
                self.assertEqual(command, ["cargo", "test", "--locked", *args])
                self.assertEqual((packages, reference), (0, 0))
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                self.assertNotIn("PROTEUS_TEST_REFERENCE_MODULE", env)
                resolve.assert_called_once_with("modules")
                package.assert_called_once()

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
            with (self.subTest(flags=flags),
                  patch.object(runner, "resolve", return_value=Path("/fixture/modules")) as resolve,
                  patch.object(runner.subprocess, "check_output",
                               return_value=json.dumps({"session-storage": STORAGE})) as storage):
                options = ["-p", "proteus-core", *flags, *normal]
                command, packages, reference, env = self.invoke(options)
                self.assertEqual(command, ["cargo", "test", "--locked", *options])
                self.assertEqual((packages, reference), (0, 1))
                self.assertEqual(env["PROTEUS_TEST_REFERENCE_MODULE"], "/fixture/reference")
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                self.assertNotIn("PROTEUS_TEST_MODULE_BINARIES", env)
                resolve.assert_called_once_with("modules")
                storage.assert_called_once()
                self.assertEqual(storage.call_args.args[0][2:],
                                 ["--profile", "dev", "--package", "session-storage",
                                  "--print-artifacts"])

    def test_core_library_compile_only_skips_runtime_fixtures(self):
        for args in (
            ["-p", "proteus-core", "--lib", "--no-run"],
            ["--lib", "--package=proteus-core", "--frozen", "--no-run", "--locked"],
            ["--offline", "-pproteus-core", "--no-run", "--lib", "--", "--list"],
            ["--no-run", "--lib", "--package", "proteus-core"],
        ):
            with (self.subTest(args=args), patch.object(runner, "resolve",
                    side_effect=AssertionError("unexpected Modules checkout")),
                  patch.object(runner.subprocess, "check_output",
                    side_effect=AssertionError("unexpected Storage build"))):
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
                self.assertFalse(runner.core_lib_compile_scope(args)
                                 and runner.compile_without_runtime_fixtures(args, {}))
        overrides = {
            "PROTEUS_MODULES_SOURCE": "/fixture/modules",
            "PROTEUS_TEST_MODULE_BINARIES": json.dumps({"session-storage": STORAGE}),
            "PROTEUS_TEST_SESSION_STORAGE_MODULE": STORAGE,
            "PROTEUS_TEST_REFERENCE_MODULE": "/fixture/reference",
        }
        for key, value in overrides.items():
            with (self.subTest(key=key),
                  patch.object(runner, "resolve", return_value=Path("/fixture/modules")),
                  patch.object(runner.subprocess, "check_output",
                               return_value=json.dumps({"session-storage": STORAGE})),
                  patch.object(Path, "is_file", return_value=True)):
                _, packages, reference, env = self.invoke([*scope, "--no-run"], {key: value})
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
            with (self.subTest(args=args),
                  patch.object(runner, "resolve",
                               side_effect=AssertionError("unexpected module source resolution")),
                  patch.object(runner.subprocess, "check_output",
                               side_effect=AssertionError("unexpected fixture preparation"))):
                command, packages, reference, env = self.invoke(args)
                self.assertEqual(command, ["cargo", "test", "--locked", *args])
                self.assertEqual((packages, reference), (0, 0))
                self.assertFalse(any(key.startswith("PROTEUS_TEST_") for key in env))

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
                command, packages, reference, env = self.invoke(args, supplied)
                self.assertEqual(command, ["cargo", "test", "--locked", *args])
                self.assertEqual((packages, reference),
                                 (1, int("PROTEUS_TEST_REFERENCE_MODULE" not in supplied)))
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
            with (self.subTest(args=args),
                  patch.object(runner, "resolve",
                               side_effect=AssertionError("unexpected module source resolution")),
                  patch.object(runner.subprocess, "check_output",
                               side_effect=AssertionError("unexpected Storage fixture build"))):
                command, packages, reference, env = self.invoke(args)
                self.assertEqual(command, ["cargo", "test", "--locked", *args])
                self.assertEqual((packages, reference), (0, 0))
                self.assertFalse(any(key.startswith("PROTEUS_TEST_") for key in env))

    def test_fixture_independent_targets_can_share_one_invocation(self):
        pair = ["-p", "proteus-core", "--test=cli_dispatch", "--test=model_process"]
        for args in (pair, ["--test", "model_process", "--test", "cli_dispatch",
                          "--package=proteus-core", "--offline", "--", "--nocapture"]):
            with (self.subTest(args=args),
                  patch.object(runner, "resolve", side_effect=AssertionError("Modules checkout")),
                  patch.object(runner.subprocess, "check_output", side_effect=AssertionError("Storage"))):
                command, packages, reference, env = self.invoke(args)
                self.assertEqual(command, ["cargo", "test", "--locked", *args])
                self.assertEqual((packages, reference), (0, 0))
                self.assertFalse(any(key.startswith("PROTEUS_TEST_") for key in env))
        for args, overrides in ((pair, {"PROTEUS_MODULES_SOURCE": "explicit"}),
                                ([*pair, "--test=module_swap"], {}),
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
                  patch.object(runner, "resolve", return_value=Path("/fixture/modules")) as resolve,
                  patch.object(runner.subprocess, "check_output",
                               return_value=json.dumps({"session-storage": STORAGE})) as package,
                  patch.object(Path, "is_file", return_value=True)):
                command, packages, reference, env = self.invoke(args, overrides)
                self.assertEqual(command, ["cargo", "test", "--locked", *args])
                self.assertEqual((packages, reference), (0, needs_reference))
                self.assertEqual((resolve.call_count, package.call_count), (needs_storage, needs_storage))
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
                command, packages, reference, env = self.invoke(options)
                self.assertEqual(command, ["cargo", "test", "--locked", *options])
                self.assertEqual((packages, reference), (1, 1))
                self.assertIn("PROTEUS_TEST_MODULE_BINARIES", env)
                self.assertIn("PROTEUS_TEST_REFERENCE_MODULE", env)
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)

    def test_capability_environment_uses_only_the_skill_pack(self):
        source = Path("/fixture/modules")
        fixture = {"skill-pack": "/fixture/bin/skill-pack"}
        for options in (["-p", "proteus-core", "--test", "capability_environment"],
                        ["--package=proteus-core", "--test=capability_environment",
                         "--offline", "--", "--nocapture"]):
            with (self.subTest(options=options), patch.object(runner, "resolve", return_value=source),
                  patch.object(runner.subprocess, "check_output", return_value=json.dumps(fixture)) as package):
                command, packages, reference, env = self.invoke(options, {"PATH": "/original/bin"})
                self.assertEqual(command, ["cargo", "test", "--locked", *options])
                self.assertEqual((packages, reference), (0, 0))
                self.assertEqual(json.loads(env["PROTEUS_TEST_MODULE_BINARIES"]), fixture)
                self.assertEqual(env["PATH"], os.pathsep.join(["/fixture/bin", "/original/bin"]))
                self.assertNotIn("PROTEUS_TEST_SESSION_STORAGE_MODULE", env)
                self.assertNotIn("PROTEUS_TEST_REFERENCE_MODULE", env)
                package.assert_called_once_with(
                    [sys.executable, str(source / "package.py"), "--profile", "dev",
                     "--package", "skill-pack", "--print-artifacts"], cwd=source, env=env, text=True)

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
        with (patch.object(runner, "resolve", return_value=Path("/fixture/modules")),
              patch.object(runner.subprocess, "check_output",
                           return_value=json.dumps({"session-storage": STORAGE}))):
            command, packages, reference, env = self.invoke(options)
        self.assertEqual(command, ["cargo", "test", "--locked", *options])
        self.assertEqual((packages, reference), (0, 1))
        self.assertNotIn("PROTEUS_TEST_MODULE_BINARIES", env)

    def test_explicit_cli_binary_prepares_storage_and_reference_only(self):
        for args in (
            ["-p", "proteus-core", "--bin", "proteus"],
            ["--bin=proteus", "--package=proteus-core", "--offline"],
            ["-pproteus-core", "--bin=proteus", "doctor", "--", "--nocapture"],
        ):
            with (self.subTest(args=args),
                  patch.object(runner, "resolve", return_value=Path("/fixture/modules")) as resolve,
                  patch.object(runner.subprocess, "check_output",
                               return_value=json.dumps({"session-storage": STORAGE})) as storage):
                command, packages, reference, env = self.invoke(args, {"PATH": "/original/bin"})
                self.assertEqual(command, ["cargo", "test", "--locked", *args])
                self.assertEqual((packages, reference), (0, 1))
                self.assertEqual(env["PATH"], "/original/bin")
                self.assertNotIn("PROTEUS_TEST_MODULE_BINARIES", env)
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], STORAGE)
                self.assertEqual(env["PROTEUS_TEST_REFERENCE_MODULE"], "/fixture/reference")
                resolve.assert_called_once_with("modules")
                storage.assert_called_once()
                self.assertEqual(storage.call_args.args[0][2:],
                                 ["--profile", "dev", "--package", "session-storage",
                                  "--print-artifacts"])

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
        arguments = ["-p", "proteus-module-protocol", "--features", "conformance-cli"]
        command, packages, reference, env = self.invoke(arguments)
        self.assertEqual(command, ["cargo", "test", "--locked", *arguments])
        self.assertEqual((packages, reference), (0, 0))
        self.assertNotIn("PROTEUS_TEST_SESSION_STORAGE_MODULE", env)

    def test_full_compile_only_skips_only_runtime_fixtures(self):
        for flags in ([], ["--offline"], ["--frozen", "--offline"]):
            with self.subTest(flags=flags):
                command, packages, reference, env = self.invoke(["full", "--no-run", *flags])
                self.assertEqual(command, [
                    "cargo", "test", "--locked", "--workspace", "--no-fail-fast",
                    "--features", "proteus-module-protocol/conformance-cli", "--no-run", *flags,
                ])
                self.assertEqual((packages, reference), (0, 0))
                self.assertFalse(any(key.startswith("PROTEUS_TEST_") for key in env))
        for arguments, env in (
            (["full", "--", "--no-run"], {}),
            (["full", "--no-run", "--no-run"], {}),
            (["full", "--no-run", "--release"], {}),
            (["full", "--no-run"], {"PROTEUS_MODULES_SOURCE": "/fixture/modules"}),
        ):
            with self.subTest(arguments=arguments, env=env):
                _, packages, reference, _ = self.invoke(arguments, env)
                self.assertEqual((packages, reference), (1, 1))


if __name__ == "__main__":
    unittest.main()
