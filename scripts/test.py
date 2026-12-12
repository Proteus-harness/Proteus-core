#!/usr/bin/env python3
"""Run harness tests with independently built process-module fixtures."""
import os
import json
from pathlib import Path
import subprocess
import sys
import time

from build_module import build, build_packages, resolve
from sources import ROOT


def test_env():
    env = os.environ.copy()
    env.setdefault("CARGO_BUILD_JOBS", "2")
    env.setdefault("RUST_TEST_THREADS", "4")
    env.setdefault("PYTHONDONTWRITEBYTECODE", "1")
    for key in ("NO_PROXY", "no_proxy"):
        values = [value for value in env.get(key, "").split(",") if value]
        env[key] = ",".join(dict.fromkeys([*values, "localhost", "127.0.0.1", "::1"]))
    return env


def build_fixture_package(name, env):
    source = resolve("modules")
    return json.loads(subprocess.check_output(
        [sys.executable, str(source / "package.py"), "--profile", "dev", "--package", name, "--print-artifacts"],
        cwd=source, env=env, text=True,
    ))


def add_inventory(env, binaries):
    env["PROTEUS_TEST_MODULE_BINARIES"] = json.dumps(binaries)
    directories = list(dict.fromkeys(str(Path(path).parent) for path in binaries.values()))
    env["PATH"] = os.pathsep.join([*directories, env.get("PATH", "")])


def selected_packages(args):
    packages = []
    for index, arg in enumerate(args):
        if arg in ("-p", "--package") and index + 1 < len(args):
            packages.append(args[index + 1])
        elif arg.startswith("--package="):
            packages.append(arg.split("=", 1)[1])
        elif arg.startswith("-p") and len(arg) > 2:
            packages.append(arg[2:])
    return packages


def core_lib_only(args):
    cargo_args = args[:args.index("--")] if "--" in args else args
    other_targets = {
        "--all", "--workspace", "--all-targets", "--bin", "--bins", "--test", "--tests",
        "--example", "--examples", "--bench", "--benches", "--doc",
    }
    return (
        "--lib" in cargo_args
        and selected_packages(cargo_args) == ["proteus-core"]
        and not any(arg.split("=", 1)[0] in other_targets for arg in cargo_args)
    )


def core_test_targets(args, *, selector="--test"):
    """Return distinct test executables for one exact Core target selector."""
    boundary = args.index("--") if "--" in args else len(args)
    flags = {"--locked", "--offline", "--frozen", "--no-run", "--no-fail-fast",
             "--release", "-r", "-q", "--quiet", "-v", "-vv", "--verbose"}
    package = 0
    targets = []
    filter_seen = False
    cargo_args = iter(args[:boundary])
    for arg in cargo_args:
        if arg in ("-p", "--package"):
            arg = "--package=" + next(cargo_args, "")
        elif arg == selector:
            arg = selector + "=" + next(cargo_args, "")
        if arg in ("--package=proteus-core", "-pproteus-core"):
            package += 1
        elif arg.startswith(selector + "="):
            target = arg.partition("=")[2]
            if not target or target in targets:
                return ()
            targets.append(target)
        elif arg in flags:
            continue
        elif arg and not arg.startswith("-") and not filter_seen:
            filter_seen = True
        else:
            # Foreign packages, broader target selectors and unknown options
            # all keep the standard fixture path.
            return ()
    return tuple(targets) if package == 1 else ()


def has_fixture_overrides(env):
    overrides = ("PROTEUS_MODULES_SOURCE", "PROTEUS_TEST_MODULE_BINARIES",
                 "PROTEUS_TEST_SESSION_STORAGE_MODULE", "PROTEUS_TEST_REFERENCE_MODULE")
    return any(key in env for key in overrides)


COMPILE_FLAGS = {"--no-run", "--offline", "--frozen", "--locked"}


def core_lib_compile_scope(args):
    """Admit only a literal Core library selection and plain compile flags."""
    boundary = args.index("--") if "--" in args else len(args)
    cargo_args = iter(args[:boundary])
    selection = set()
    required = {"--package=proteus-core", "--lib"}
    allowed = required | COMPILE_FLAGS
    for arg in cargo_args:
        if arg in ("-p", "--package"):
            arg = "--package=" + next(cargo_args, "")
        elif arg == "-pproteus-core":
            arg = "--package=proteus-core"
        if arg not in allowed or arg in selection:
            return False
        selection.add(arg)
    return required <= selection


def compile_without_runtime_fixtures(args, env):
    """Recognize the Cargo flag, not an argument forwarded to libtest."""
    boundary = args.index("--") if "--" in args else len(args)
    return args[:boundary].count("--no-run") == 1 and not has_fixture_overrides(env)


def main(args):
    if not args or args == ["--help"]:
        print("Usage: scripts/test.py full [Cargo options]\n"
              "       scripts/test.py -p PACKAGE [Cargo test options]\n\n"
              "Module implementations have their own test runner in Proteus-modules.\n"
              "Use PROTEUS_MODULES_SOURCE or PROTEUS_TEST_REFERENCE_MODULE to override fixtures.")
        return 0 if args else 2
    full = args[0] == "full"
    full_compile_flags = set(args[1:]) if full else set()
    full_compile_scope = (
        full and len(full_compile_flags) == len(args) - 1
        and full_compile_flags <= COMPILE_FLAGS
    )
    if full:
        args = ["--workspace", "--no-fail-fast",
                "--features", "proteus-module-sdk/conformance-cli", *args[1:]]
    elif not selected_packages(args):
        raise SystemExit("Select -p PACKAGE, or full for the harness workspace gate")
    env = test_env()
    start = time.monotonic()
    core = full or (
        "proteus-core" in selected_packages(args)
        and not (core_lib_compile_scope(args) and compile_without_runtime_fixtures(args, env))
    )
    selected_tests = core_test_targets(args) if core and not full else ()
    selected_test = selected_tests[0] if len(selected_tests) == 1 else None
    storage_tests = {"session_ownership_slice", "session_writer_lock", "storage_launch"}
    storage_pair = (
        len(selected_tests) == 2 and storage_tests.issuperset(selected_tests)
        and "PROTEUS_TEST_MODULE_BINARIES" not in env
    )
    prepare_fixtures = core and selected_test != "cli_dispatch"
    if (selected_tests and set(selected_tests) <= {"cli_dispatch", "model_process"}
            and not has_fixture_overrides(env)):
        # These targets use Cargo's own CLI or their source-controlled Python
        # model, alone or together. Neither needs the separate Modules checkout.
        prepare_fixtures = False
    if ((full_compile_scope or selected_test == "config_profiles")
            and compile_without_runtime_fixtures(args, env)):
        prepare_fixtures = False
    if selected_test == "capability_environment" and not has_fixture_overrides(env):
        # Its isolated HOME scenarios launch only the skill-pack process.
        add_inventory(env, build_fixture_package("skill-pack", env))
    elif prepare_fixtures:
        inventory_tests = {"config_profiles", "capability_environment", "module_swap"}
        if storage_pair:
            needs_inventory = False
        elif selected_test and selected_test.isidentifier():
            # A proven literal target owns the choice, not its flag spelling
            # or a positional libtest filter. Globs keep the conservative path.
            needs_inventory = selected_test in inventory_tests
        elif (not full and core_test_targets(args, selector="--bin") == ("proteus",)
              and not has_fixture_overrides(env)):
            # CLI unit tests use Storage and Reference, not the shipped inventory.
            needs_inventory = False
        else:
            needs_inventory = full or (not core_lib_only(args) and (
                "--test" not in args or any(target in args for target in inventory_tests)
            ))
        if needs_inventory:
            add_inventory(env, build_packages(env=env))
        if not env.get("PROTEUS_TEST_SESSION_STORAGE_MODULE"):
            if "PROTEUS_TEST_MODULE_BINARIES" in env:
                storage = json.loads(env["PROTEUS_TEST_MODULE_BINARIES"])["session-storage"]
            else:
                storage = build_fixture_package("session-storage", env)["session-storage"]
            env["PROTEUS_TEST_SESSION_STORAGE_MODULE"] = str(Path(storage).resolve())
        if env.get("PROTEUS_TEST_REFERENCE_MODULE"):
            path = Path(env["PROTEUS_TEST_REFERENCE_MODULE"]).resolve()
            if not path.is_file():
                raise SystemExit(f"Missing process fixture: {path}")
            env["PROTEUS_TEST_REFERENCE_MODULE"] = str(path)
        elif not storage_pair and selected_test not in storage_tests:
            env["PROTEUS_TEST_REFERENCE_MODULE"] = build(env=env)
    prepared = time.monotonic()
    print(f"Preparation: {prepared-start:.2f}s", file=sys.stderr, flush=True)
    cargo_args = args[:args.index("--")] if "--" in args else args
    command = ["cargo", "test"]
    if "--locked" not in cargo_args:
        command.append("--locked")
    status = subprocess.call([*command, *args], cwd=ROOT, env=env)
    print(f"Test phase: {time.monotonic()-prepared:.2f}s; total: {time.monotonic()-start:.2f}s", file=sys.stderr)
    return status


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
