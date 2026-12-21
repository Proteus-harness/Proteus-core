#!/usr/bin/env python3
"""Build Core and SDK binaries, a process fixture or the production Modules bundle."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

from sources import resolve


def offline_source_options(env):
    environment = os.environ if env is None else env
    return {"offline": True} if environment.get("CARGO_NET_OFFLINE", "").lower() == "true" else {}


def build(profile="dev", target_dir=None, env=None, *, host=False, modules=None):
    """Select one executable from Cargo for the CLI host or the aggregate fixture."""
    if host:
        from sources import ROOT as source
        package, binary = "proteus-core", "proteus"
        # Keep install.sh's caller-local Cargo configuration and toolchain.
        cwd = Path.cwd()
    else:
        source = cwd = modules or resolve("modules", **offline_source_options(env))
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
    outputs, finished, invalid = [], [], False
    with subprocess.Popen(command, cwd=cwd, env=env, stdout=subprocess.PIPE) as child:
        for line in child.stdout:
            # Cargo's JSON mode does not cover output from every build participant.
            if not line.lstrip(b" \t\r\n").startswith((b"{", b"[", b'"')):
                sys.stderr.write(line.decode("utf-8", errors="replace"))
                continue
            try:
                message = json.loads(line.decode("utf-8"))
            except ValueError:
                invalid = True
                continue
            if not isinstance(message, dict):
                invalid = True
                continue
            reason = message.get("reason")
            if reason == "compiler-message":
                diagnostic = message.get("message")
                if not isinstance(diagnostic, dict):
                    invalid = True
                    continue
                rendered = diagnostic.get("rendered")
                if isinstance(rendered, str):
                    print(rendered, end="", file=sys.stderr)
                elif rendered is not None:
                    invalid = True
            elif reason == "build-finished":
                finished.append(message.get("success"))
            elif reason == "compiler-artifact":
                target, profile = message.get("target"), message.get("profile")
                if not isinstance(target, dict) or not isinstance(profile, dict):
                    invalid = True
                    continue
                if target.get("name") != binary or target.get("kind") != ["bin"]:
                    continue
                if manifest is not None:
                    emitted_manifest = message.get("manifest_path")
                    if not isinstance(emitted_manifest, str) or not emitted_manifest:
                        invalid = True
                        continue
                    if (cwd / emitted_manifest).resolve() != manifest:
                        continue
                if profile.get("test") is True:
                    continue
                executable = message.get("executable")
                if (finished or profile.get("test") is not False
                        or not isinstance(executable, str) or not executable):
                    invalid = True
                    continue
                outputs.append((cwd / executable).resolve())
    if child.returncode:
        raise SystemExit(child.returncode)
    if (invalid or len(finished) != 1 or finished[0] is not True
            or len(outputs) != 1 or not outputs[0].is_file() or not os.access(outputs[0], os.X_OK)):
        raise SystemExit(f"Cargo did not report a successful build with one existing {binary} executable")
    return str(outputs[0])


def build_packages(profile="dev", target_dir=None, env=None, destination=None, reuse=False,
                   node_runtimes=False, *, package=None, modules=None):
    """Resolve caller-owned output paths before changing the child working directory."""
    if node_runtimes and destination is None:
        raise ValueError("--node-runtimes requires --bundle")
    source = modules or resolve("modules", **offline_source_options(env))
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
