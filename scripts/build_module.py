#!/usr/bin/env python3
"""Build Core and SDK binaries, a process fixture or the production Modules bundle."""
import argparse
import json
from pathlib import Path
import subprocess
import sys

from sources import resolve


def build(profile="dev", target_dir=None, env=None, *, host=False, modules=None):
    """Select one executable from Cargo for the CLI host or the aggregate fixture."""
    if host:
        from sources import ROOT as source
        package, binary = "proteus-core", "proteus"
        # Keep install.sh's caller-local Cargo configuration and toolchain.
        cwd = Path.cwd()
    else:
        source = cwd = modules or resolve("modules")
        package = binary = "proteus-reference-module"
    flags = ["--manifest-path", str(source / "Cargo.toml"), "--profile", profile]
    if target_dir:
        flags += ["--target-dir", str(Path(target_dir).resolve())]
    manifest = source / "crates/proteus-core/Cargo.toml" if host else None
    return build_binary(cwd, package, binary, flags, manifest, env=env)


def build_binary(cwd, package, binary, flags, manifest, *, env=None):
    """Resolve one normal executable from this Cargo invocation, not a target layout."""
    command = ["cargo", "build", "--locked", *flags, "-p", package, "--bin", binary,
               "--message-format=json-render-diagnostics"]
    outputs, finished = [], []
    with subprocess.Popen(command, cwd=cwd, env=env, stdout=subprocess.PIPE, encoding="utf-8") as child:
        for line in child.stdout:
            message = json.loads(line)
            reason = message.get("reason")
            if reason == "compiler-message":
                print(message["message"].get("rendered", ""), end="", file=sys.stderr)
            elif reason == "build-finished":
                finished.append(message.get("success"))
            elif reason == "compiler-artifact":
                target = message["target"]
                if (target["name"] != binary or target["kind"] != ["bin"]
                        or message["profile"].get("test") is not False):
                    continue
                if manifest is not None and (cwd / message["manifest_path"]).resolve() != manifest:
                    continue
                executable = message.get("executable")
                if not isinstance(executable, str) or not executable:
                    raise SystemExit(f"Cargo did not report an executable path for {binary}")
                outputs.append(cwd / executable)
    if child.returncode:
        raise SystemExit(child.returncode)
    if (len(finished) != 1 or finished[0] is not True
            or len(outputs) != 1 or not outputs[0].is_file()):
        raise SystemExit(f"Cargo did not report a successful build with one existing {binary} executable")
    return str(outputs[0])


def build_packages(profile="dev", target_dir=None, env=None, destination=None, reuse=False,
                   node_runtimes=False, *, package=None, modules=None):
    """Resolve caller-owned output paths before changing the child working directory."""
    if node_runtimes and destination is None:
        raise ValueError("--node-runtimes requires --bundle")
    source = modules or resolve("modules")
    bundle = Path(destination).resolve() if destination is not None else None
    command = [sys.executable, str(source / "package.py"), "--profile", profile]
    if package is not None:
        command += ["--package", package]
    command += ["--bundle", str(bundle)] if bundle is not None else ["--print-artifacts"]
    if target_dir:
        command += ["--target-dir", str(Path(target_dir).resolve())]
    if reuse:
        command.append("--no-build")
    output = subprocess.check_output(command, cwd=source, env=env, text=True)
    if node_runtimes:
        for relative in ("tool/pi-tools/install.py", "workflow/opencode-runtime/install.py"):
            subprocess.run([sys.executable, str(source / relative), "--prefix", str(bundle)],
                           cwd=source, env=env, check=True)
    return None if bundle is not None else json.loads(output)


def _main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", default="dev")
    parser.add_argument("--target-dir")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--host", action="store_true", help="print the built Core CLI executable")
    mode.add_argument("--bundle", type=Path, help="deliver independent production modules into this runtime root")
    parser.add_argument("--no-build", action="store_true", help="reuse recorded production artifacts with --bundle")
    parser.add_argument("--node-runtimes", action="store_true",
                        help="also install pinned Pi/OpenCode Node workers into --bundle")
    args = parser.parse_args(argv)
    if args.bundle:
        build_packages(args.profile, args.target_dir, destination=args.bundle, reuse=args.no_build,
                       node_runtimes=args.node_runtimes)
    else:
        if args.node_runtimes:
            parser.error("--node-runtimes requires --bundle")
        if args.no_build:
            parser.error("--no-build cannot select a fresh --host executable"
                         if args.host else "--no-build requires --bundle")
        print(build(args.profile, args.target_dir, host=args.host))


if __name__ == "__main__":
    _main(sys.argv[1:])
