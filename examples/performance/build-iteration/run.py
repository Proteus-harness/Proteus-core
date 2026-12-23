#!/usr/bin/env python3
"""Measure cached Cargo builds and one repeatable source edit; never clean target."""
import argparse
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import signal
import stat
import statistics
import subprocess
import tempfile
import time
import tomllib


def command_output(command, project):
    return subprocess.check_output(command, cwd=project, text=True).strip()


def sha(data):
    return hashlib.sha256(data).hexdigest()


def build(command, project, output, name):
    started = time.monotonic()
    with (output / f'{name}.stdout.jsonl').open('wb') as stdout, \
            (output / f'{name}.stderr.log').open('wb') as stderr:
        process = subprocess.Popen(command, cwd=project, stdout=stdout, stderr=stderr,
                                   start_new_session=True)
        try:
            _, status, usage = os.wait4(process.pid, 0)
            process.returncode = os.waitstatus_to_exitcode(status)
        except BaseException:
            # Finish the Cargo process group before restoring its source file.
            os.killpg(process.pid, signal.SIGTERM)
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
            raise
    elapsed = time.monotonic() - started
    artifacts = []
    with (output / f'{name}.stdout.jsonl').open(encoding='utf-8') as events:
        for line in events:
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue
            if event.get('reason') == 'compiler-artifact':
                artifacts.append(dict(package_id=event['package_id'],
                                      target=event['target']['name'], fresh=event['fresh']))
    result = dict(phase=name, exit_code=process.returncode,
                  wall_seconds=elapsed,
                  user_seconds=usage.ru_utime, system_seconds=usage.ru_stime,
                  wait4_maxrss_kib=usage.ru_maxrss, artifacts=artifacts,
                  fresh_artifacts=sum(row['fresh'] for row in artifacts),
                  rebuilt_artifacts=sum(not row['fresh'] for row in artifacts),
                  fresh_packages=sorted({row['package_id'] for row in artifacts if row['fresh']}),
                  rebuilt_packages=sorted({row['package_id'] for row in artifacts if not row['fresh']}))
    (output / f'{name}.json').write_text(json.dumps(result, indent=2) + '\n')
    print(f"{name}: {result['wall_seconds']:.3f}s, exit {process.returncode}", flush=True)
    if process.returncode:
        raise RuntimeError(f'{name} failed; see {output / (name + ".stderr.log")}')
    return result


@contextmanager
def staged_source(source, content):
    """Prepare a complete replacement without touching the live source."""
    with tempfile.TemporaryDirectory(prefix=".proteus-build-edit-", dir=source.parent) as directory:
        staged = Path(directory) / source.name
        with staged.open("wb") as stream:
            stream.write(content)
            stream.flush()
            os.fchmod(stream.fileno(), stat.S_IMODE(source.stat().st_mode))
            os.fsync(stream.fileno())
        yield staged


def save_report(path, report):
    """Publish a complete report without truncating the previous checkpoint."""
    with tempfile.TemporaryDirectory(prefix=".proteus-build-report-", dir=path.parent) as directory:
        staged = Path(directory) / path.name
        with staged.open("w", encoding="utf-8") as stream:
            stream.write(json.dumps(report, indent=2) + '\n')
            stream.flush()
            if path.exists():
                os.fchmod(stream.fileno(), stat.S_IMODE(path.stat().st_mode))
        os.replace(staged, path)


@contextmanager
def checkout_lock(project):
    """Lock a stable directory inode, not the source that is replaced."""
    fd = os.open(project, os.O_RDONLY | os.O_DIRECTORY)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise RuntimeError(f"another build benchmark is using {project}") from error
        yield
    finally:
        os.close(fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--project', type=Path, required=True)
    parser.add_argument('--package', default='proteus-native')
    parser.add_argument('--profile', choices=['dev', 'fast', 'release'], default='dev')
    parser.add_argument('--jobs', type=int, default=2)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--edit-file', type=Path, required=True)
    parser.add_argument('--old', required=True)
    parser.add_argument('--new', required=True)
    parser.add_argument('--repeats', type=int, default=3)
    parser.add_argument('--timings', action='store_true')
    args = parser.parse_args()
    project, output = args.project.resolve(), args.output.resolve()
    source = (project / args.edit_file).resolve()
    relative = source.relative_to(project)
    if args.jobs < 1 or args.repeats < 1 or not args.old or args.old == args.new:
        parser.error('jobs/repeats must be positive; old must be nonempty and differ from new')
    with checkout_lock(project):
        run_benchmark(args, parser, project, output, source, relative)


def run_benchmark(args, parser, project, output, source, relative):
    if output.exists():
        parser.error(f'output already exists: {output}')
    command_output(['git', 'ls-files', '--error-unmatch', '--', str(relative)], project)
    if subprocess.run(['git', 'diff', '--quiet', 'HEAD', '--', str(relative)],
                      cwd=project).returncode:
        parser.error('edit-file must be clean relative to HEAD, including the index')
    original = source.read_bytes()
    old, new = args.old.encode(), args.new.encode()
    if original.count(old) != 1:
        parser.error(f'old must occur exactly once, found {original.count(old)}')
    edited = original.replace(old, new, 1)
    command = ['cargo', 'build', '--locked', '--profile', args.profile,
               '-p', args.package, '--jobs', str(args.jobs),
               '--message-format=json-render-diagnostics']
    if args.timings:
        command.append('--timings')
    manifest = tomllib.loads((project / 'Cargo.toml').read_text())
    report = dict(command=command, project=str(project), source=str(relative),
                  original_sha256=sha(original), edited_sha256=sha(edited),
                  commit=command_output(['git', 'rev-parse', 'HEAD'], project),
                  git_status=command_output(['git', 'status', '--porcelain'], project),
                  rustc=command_output(['rustc', '-Vv'], project),
                  cargo=command_output(['cargo', '-V'], project),
                  environment={key: value for key, value in os.environ.items()
                               if key.startswith(('CARGO_', 'RUST', 'SCCACHE_'))
                               and not any(secret in key for secret in ('TOKEN', 'KEY', 'SECRET', 'PASSWORD'))},
                  profiles=manifest.get('profile', {}), repeats=args.repeats,
                  cargo_lock_sha256=sha((project / 'Cargo.lock').read_bytes()),
                  maxrss_scope='Linux wait4 rusage of Cargo and its waited children; '
                               'not a simultaneous sum of process RSS or PSS',
                  phases=[], status='running')
    output.mkdir(parents=True)
    (output / 'source.original').write_bytes(original)
    def save():
        save_report(output / 'report.json', report)
    save()
    try:
        report['phases'].append(build(command, project, output, 'warmup'))
        for repeat in range(1, args.repeats + 1):
            if source.read_bytes() != original:
                raise RuntimeError('source changed externally before repeat; refusing to overwrite')
            report['phases'].append(build(command, project, output, f'{repeat}-noop'))
            # Reserve the restoration bytes while the live source is still
            # intact; a build can exhaust the filesystem before returning.
            with staged_source(source, original) as restore, staged_source(source, edited) as candidate:
                try:
                    if source.read_bytes() != original:
                        raise RuntimeError('source changed externally during noop; refusing to overwrite')
                    os.replace(candidate, source)
                    report['phases'].append(build(command, project, output, f'{repeat}-edit'))
                finally:
                    # A successfully consumed candidate means the edit was
                    # published, even if a signal arrived just after rename.
                    if not candidate.exists():
                        if source.read_bytes() != edited:
                            raise RuntimeError('edited source changed externally; refusing to overwrite')
                        os.replace(restore, source)
                        report['source_restored_sha256'] = sha(source.read_bytes())
            report['phases'].append(build(command, project, output, f'{repeat}-restore'))
            save()
        report['summary'] = {}
        for phase in ('noop', 'edit', 'restore'):
            rows = [row for row in report['phases'] if row['phase'].endswith('-' + phase)]
            report['summary'][phase] = {
                key: dict(median=statistics.median(values), minimum=min(values), maximum=max(values))
                for key in ('wall_seconds', 'user_seconds', 'system_seconds', 'wait4_maxrss_kib')
                if (values := [row[key] for row in rows])}
        report['status'] = 'complete'
    except BaseException as error:
        report['status'], report['error'] = 'failed', repr(error)
        raise
    finally:
        report['final_source_sha256'] = sha(source.read_bytes())
        save()


if __name__ == '__main__':
    def terminate(*_):
        raise KeyboardInterrupt('received SIGTERM')
    signal.signal(signal.SIGTERM, terminate)
    main()
