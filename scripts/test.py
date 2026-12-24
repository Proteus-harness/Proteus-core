#!/usr/bin/env python3
"""Run harness tests with independently built process-module fixtures."""
from fnmatch import fnmatchcase
import json
import os
from contextlib import ExitStack
from tempfile import TemporaryDirectory
from pathlib import Path
import subprocess
import sys
import time

from build_module import build, build_binary, build_packages, offline_source_options
from sources import ROOT, check_pin, select_source


SDK_SMOKE_ARTIFACT_RECEIPT = 1


def test_env():
    env = os.environ.copy()
    env.setdefault("CARGO_BUILD_JOBS", "2")
    env.setdefault("RUST_TEST_THREADS", "4")
    env.setdefault("PYTHONDONTWRITEBYTECODE", "1")
    for key in ("NO_PROXY", "no_proxy"):
        values = [value for value in env.get(key, "").split(",") if value]
        env[key] = ",".join(dict.fromkeys([*values, "localhost", "127.0.0.1", "::1"]))
    return env


def add_inventory(env, binaries, resources):
    env["PROTEUS_TEST_MODULE_BINARIES"] = json.dumps(binaries)
    # A shared Forge target may also contain extensions named `git`, etc.
    # Only put the selected workers ahead of the inherited system tools.
    if os.name == "posix":
        directory = Path(resources.enter_context(TemporaryDirectory(prefix="proteus-workers-")))
        for executable in dict.fromkeys(binaries.values()):
            source = Path(executable).absolute()
            (directory / source.name).symlink_to(source)
        directories = [str(directory)]
    else:
        directories = list(dict.fromkeys(str(Path(path).parent) for path in binaries.values()))
    env["PATH"] = os.pathsep.join([*directories, env.get("PATH", "")])


def fixture_options(cargo_args):
    """Normalize Cargo selectors only for the plan. Pass original argv to Cargo."""
    tokens = iter(cargo_args)
    for arg in tokens:
        if arg in ("-p", "--package"):
            if (value := next(tokens, None)) is not None:
                arg = "--package=" + value
        elif arg.startswith("-p") and len(arg) > 2:
            arg = "--package=" + arg[2:].removeprefix("=")
        elif arg in ("--test", "--bin"):
            arg += "=" + next(tokens, "")
        yield arg


def may_select_core(package):
    # Cargo accepts name globs, name@version and name:version. Do not guess
    # which package a qualified source URL names; use the full fixture plan.
    name = package.partition("@")[0].partition(":")[0]
    return "/" in package or "#" in package or fnmatchcase("proteus-core", name)


def core_lib_only(cargo_args):
    other_targets = {
        "--all", "--workspace", "--all-targets", "--bin", "--bins", "--test", "--tests",
        "--example", "--examples", "--bench", "--benches", "--doc",
    }
    return (
        "--lib" in cargo_args
        and not any(arg.split("=", 1)[0] in other_targets for arg in cargo_args)
    )


def core_targets(cargo_args):
    """A single Core package can select exactly one kind of explicit target."""
    flags = {"--locked", "--offline", "--frozen", "--no-run", "--no-fail-fast",
             "--release", "-r", "-q", "--quiet", "-v", "-vv", "--verbose"}
    targets = {}
    filter_seen = False
    for arg in cargo_args:
        if arg == "--package=proteus-core" or arg in flags:
            continue
        if arg.startswith(("--test=", "--bin=")):
            kind, _, name = arg.partition("=")
            names = targets.setdefault(kind, [])
            if not name or len(targets) > 1 or name in names:
                return {}
            names.append(name)
        elif arg and not arg.startswith("-") and not filter_seen:
            filter_seen = True
        else:
            # Foreign packages, broader target selectors and unknown options
            # all keep the standard fixture path.
            return {}
    return targets


def has_fixture_overrides(env):
    overrides = ("PROTEUS_MODULES_SOURCE", "PROTEUS_TEST_MODULE_BINARIES",
                 "PROTEUS_TEST_SESSION_STORAGE_MODULE", "PROTEUS_TEST_REFERENCE_MODULE")
    return any(key in env for key in overrides)


COMPILE_FLAGS = {"--no-run", "--offline", "--frozen", "--locked"}


def compile_only(args, *, full, selected_test):
    """Recognize only plain full/library builds or the proven config_profiles target."""
    if args.count("--no-run") != 1:
        return False
    if selected_test == "config_profiles":
        return True
    selection = set(args)
    required = set() if full else {"--package=proteus-core", "--lib"}
    return len(selection) == len(args) and required <= selection <= required | COMPILE_FLAGS


def sdk_smoke():
    # Separate workspaces and locks; share the cache, never infer executable paths.
    env = test_env()
    env["CARGO_TARGET_DIR"] = str((ROOT / (env.get("CARGO_TARGET_DIR") or "target")).resolve())
    starter = ROOT / "examples/modules/rust-tool"
    manifest = starter / "Cargo.toml"
    module = build_binary(ROOT, "proteus-rust-tool-example", "proteus-rust-tool-example",
                          ["--manifest-path", str(manifest)], manifest, env=env)
    checker = build_binary(ROOT, "proteus-module-sdk", "proteus-component-conformance",
                           ["--features", "conformance-cli"],
                           ROOT / "crates/proteus-module-sdk/Cargo.toml", env=env)
    return subprocess.call([sys.executable, str(starter / "smoke.py"),
                            "--module", module, "--conformance", checker], cwd=ROOT, env=env)


def main(args):
    with ExitStack() as resources:
        return run_tests(args, resources)


def run_tests(args, resources):
    if args == ["sdk"]:
        return sdk_smoke()
    if not args or args == ["--help"]:
        print("Usage: scripts/test.py full [Cargo options]\n"
              "       scripts/test.py sdk\n"
              "       scripts/test.py -p PACKAGE [Cargo test options]\n\n"
              "Module implementations have their own test runner in Proteus-modules.\n"
              "Use PROTEUS_MODULES_SOURCE or PROTEUS_TEST_REFERENCE_MODULE to override fixtures.")
        return 0 if args else 2
    full = args[0] == "full"
    cargo_args = args[:args.index("--")] if "--" in args else args
    # Only plain flags qualify the full gate for a compile-only run. For named
    # packages, libtest arguments must never select fixtures or a Cargo package.
    scope = args[1:] if full else list(fixture_options(cargo_args))
    packages = [] if full else [arg.partition("=")[2] for arg in scope if arg.startswith("--package=")]
    if not full and not packages:
        raise SystemExit("Select -p PACKAGE, or full for the harness workspace gate")
    env = test_env()
    if any(flag in cargo_args for flag in ("--offline", "--frozen")):
        # Fixture builders invoke Cargo before the requested test command.
        env["CARGO_NET_OFFLINE"] = "true"
    start = time.monotonic()
    overrides = has_fixture_overrides(env)
    core = (full or "--workspace" in scope or "--all" in scope
            or any(map(may_select_core, packages)))
    core_only = packages == ["proteus-core"]
    targets = core_targets(scope) if core_only else {}
    selected_tests = targets.get("--test", ())
    selected_test = selected_tests[0] if len(selected_tests) == 1 else None
    prepare_fixtures = core and selected_test != "cli_dispatch"
    runtime_tests = set(selected_tests)
    if not overrides:
        # Cargo's CLI and the Python model add no workers to a storage run.
        runtime_tests -= {"cli_dispatch", "model_process"}
        if (selected_tests and not runtime_tests) or compile_only(scope, full=full, selected_test=selected_test):
            prepare_fixtures = False
    if selected_test == "capability_environment" and not overrides:
        # Its isolated HOME scenarios launch only the skill-pack process.
        add_inventory(env, build_packages(env=env, package="skill-pack"), resources)
    elif prepare_fixtures:
        inventory_tests = {"config_profiles", "capability_environment", "module_swap"}
        storage_tests = {"session_ownership_slice", "session_writer_lock", "storage_launch"}
        # Preserve explicit fixture bindings, including the original storage-pair rule.
        if runtime_tests and runtime_tests <= storage_tests and (
            not overrides or (len(runtime_tests) == 2 and "PROTEUS_TEST_MODULE_BINARIES" not in env)
        ):
            needs_inventory = False
        elif selected_test and selected_test.isidentifier():
            # A proven literal target owns the choice, not its flag spelling
            # or a positional libtest filter. Globs keep the conservative path.
            needs_inventory = selected_test in inventory_tests
        elif targets.get("--bin") == ["proteus"] and not overrides:
            # CLI unit tests use Storage and Reference, not the shipped inventory.
            needs_inventory = False
        else:
            # Mixed targets, globs or unknown selectors may run inventory tests.
            # The raw spelling of --test (or a libtest flag) is not evidence.
            needs_inventory = not (core_only and core_lib_only(scope))
        # The workers and the reference must come from the same checkout,
        # even if another sibling worktree appears between Cargo builds.
        source = None
        need_storage = not env.get("PROTEUS_TEST_SESSION_STORAGE_MODULE")
        if needs_inventory or (need_storage and "PROTEUS_TEST_MODULE_BINARIES" not in env):
            source, pin = select_source("modules", **offline_source_options(env))
            workers = build_packages(env=env, modules=source,
                                     package=None if needs_inventory else "session-storage")
            check_pin(source, pin)
            if needs_inventory:
                add_inventory(env, workers, resources)
        elif need_storage:
            workers = json.loads(env["PROTEUS_TEST_MODULE_BINARIES"])
        if need_storage:
            env["PROTEUS_TEST_SESSION_STORAGE_MODULE"] = str(Path(workers["session-storage"]).resolve())
        if env.get("PROTEUS_TEST_REFERENCE_MODULE"):
            path = Path(env["PROTEUS_TEST_REFERENCE_MODULE"]).resolve()
            if not path.is_file():
                raise SystemExit(f"Missing process fixture: {path}")
            env["PROTEUS_TEST_REFERENCE_MODULE"] = str(path)
        elif runtime_tests != {"storage_launch"}:
            env["PROTEUS_TEST_REFERENCE_MODULE"] = build(env=env, modules=source)
            if source is not None:
                check_pin(source, pin)
    prepared = time.monotonic()
    print(f"Preparation: {prepared-start:.2f}s", file=sys.stderr, flush=True)
    command = ["cargo", "test"]
    if "--locked" not in cargo_args:
        command.append("--locked")
    if full:
        args = ["--workspace", "--no-fail-fast",
                "--features", "proteus-module-sdk/conformance-cli", *args[1:]]
    status = subprocess.call([*command, *args], cwd=ROOT, env=env)
    print(f"Test phase: {time.monotonic()-prepared:.2f}s; total: {time.monotonic()-start:.2f}s", file=sys.stderr)
    return status


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
