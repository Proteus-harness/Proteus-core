"""Resolve separate source repositories for builds and process fixtures."""
import errno
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent


def _detach(path, revision):
    subprocess.run(["git", "checkout", "--detach", revision], cwd=path, check=True,
                   stdout=subprocess.DEVNULL)


def _has_commit(path, revision):
    return subprocess.run(["git", "cat-file", "-e", revision + "^{commit}"], cwd=path,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0


def _ready_checkout(path, revision):
    # An already clean, detached checkout needs no index write. Another
    # build may be holding the index lock even when the sources are ready.
    status = subprocess.run(
        ["git", "--no-optional-locks", "status", "--porcelain=v2", "--branch",
         "--untracked-files=no"],
        cwd=path, capture_output=True,
    )
    expected = f"# branch.oid {revision}\n# branch.head (detached)\n".encode("ascii")
    return status.returncode == 0 and status.stdout == expected


def _require_managed_root(path):
    if path.is_dir():
        root = subprocess.run(["git", "rev-parse", "--show-toplevel"], cwd=path, capture_output=True)
        if root.returncode == 0 and root.stdout:
            actual = Path(os.fsdecode(root.stdout.removesuffix(b"\n"))).resolve()
            if actual == path.resolve():
                return
    raise SystemExit(f"Managed fixture source is not a repository root: {path}")


def _missing_offline_source(path, spec):
    raise SystemExit(
        f"Offline source {path} does not contain pinned commit {spec['rev']}; "
        f"prepare it online or set {spec['env']} to a local checkout"
    )


def _update_checkout(path, spec, *, offline=False):
    revision = spec["rev"]
    if not _has_commit(path, revision):
        if offline:
            _missing_offline_source(path, spec)
        try:
            subprocess.run(["git", "fetch", "origin", revision], cwd=path, check=True)
        except subprocess.CalledProcessError:
            shallow = subprocess.run(["git", "rev-parse", "--is-shallow-repository"],
                                     cwd=path, capture_output=True)
            if shallow.returncode or shallow.stdout.strip() != b"true":
                raise
            # A strict server may accept only advertised refs. Read the
            # history the previous full clone would already have had.
            history = subprocess.run(["git", "fetch", "--unshallow", "--tags", "origin"], cwd=path)
            if history.returncode or not _has_commit(path, revision):
                raise
    _detach(path, revision)


def _first_checkout(destination, spec):
    """Try the one pinned object; fall back for transports that require refs."""
    with tempfile.TemporaryDirectory(dir=destination.parent) as temporary:
        staged = Path(temporary) / "shallow"
        subprocess.run(["git", "init", "--quiet", "--object-format=sha1", staged],
                       cwd=temporary, check=True)
        subprocess.run(["git", "remote", "add", "origin", spec["url"]], cwd=staged, check=True)
        result = subprocess.run(["git", "fetch", "--depth=1", "origin", spec["rev"]],
                                cwd=staged, capture_output=True)
        if result.returncode == 0:
            _detach(staged, spec["rev"])
        else:
            # A failed shallow fetch may have materialized objects or refs.
            # Start the previous full-clone path in a separate clean directory.
            staged = Path(temporary) / "checkout"
            subprocess.run(["git", "clone", "--no-checkout", spec["url"], str(staged)], check=True)
            _update_checkout(staged, spec)
        try:
            staged.rename(destination)
        except OSError as error:
            if error.errno not in (errno.EEXIST, errno.ENOTEMPTY):
                raise
            # Another first checkout may have published the same pinned tree.
            check_pin(destination, spec["rev"])


def resolve(name, *, offline=False):
    return select_source(name, offline=offline)[0]


def select_source(name, *, offline=False):
    """Choose one path, retaining the required revision for managed checkouts."""
    spec = json.loads((ROOT / "repositories.json").read_text())[name]
    override = os.environ.get(spec["env"])
    if override:
        path = Path(override).expanduser().resolve()
        if not (path / spec["marker"]).is_file():
            raise SystemExit(f"Invalid {spec['env']}: {path}")
        return path, None
    local = (ROOT / spec["local"]).resolve()
    if (local / spec["marker"]).is_file():
        return local, None
    path = ROOT / "target/sources" / name
    if path.exists():
        _require_managed_root(path)
        if not _ready_checkout(path, spec["rev"]):
            _update_checkout(path, spec, offline=offline)
    else:
        if offline:
            _missing_offline_source(path, spec)
        path.parent.mkdir(parents=True, exist_ok=True)
        _first_checkout(path, spec)
    return path, spec["rev"]


def check_pin(path, revision):
    """Never mix managed checkouts or reset another build's changes mid-run."""
    if revision is None:
        return  # Explicit and sibling worktrees are development inputs.
    _require_managed_root(path)
    current = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=path, text=True).strip()
    if current != revision or subprocess.run(
            ["git", "diff", "--quiet", "--no-ext-diff", "HEAD", "--"], cwd=path).returncode:
        raise SystemExit(f"Managed fixture source changed: {path}; expected clean {revision}")
