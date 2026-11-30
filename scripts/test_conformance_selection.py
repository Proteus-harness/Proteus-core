"""Runner-selection regression source; no Cargo or fixture process is started."""
import json
from pathlib import Path
import unittest
from unittest.mock import patch

import test as runner


STORAGE = str(Path("/fixture/session-storage").resolve())


class ConformanceSelection(unittest.TestCase):
    def invoke(self, arguments):
        with (patch.object(runner, "test_env", return_value={}),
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


if __name__ == "__main__":
    unittest.main()
