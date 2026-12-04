use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn locations(reference: Option<&str>) -> [Option<String>; 6] {
    let commands: [&[_]; 6] = [
        &["--git-path", "HEAD"],
        &["--git-path", reference.unwrap_or("HEAD")],
        &["--git-path", "refs"],
        &["--git-path", "packed-refs"],
        &["--git-common-dir"],
        &["--git-dir"],
    ];
    let args: Vec<_> = ["rev-parse"]
        .into_iter()
        .chain(commands.into_iter().flatten().copied())
        .collect();
    if let Some(output) = git(&args) {
        let mut lines = output.split('\n');
        let paths = std::array::from_fn(|_| lines.next().map(str::trim).map(str::to_owned));
        if lines.next().is_none() && paths.iter().all(Option::is_some) {
            return paths;
        }
    }
    // Preserve the independent queries if Git rejects the combined command
    // or emits an ambiguous result (a path can contain a newline).
    let [head, loose, refs, packed, common, worktree] = commands;
    let resolve = |command: &[&str]| git(&[&["rev-parse"], command].concat());
    let head = resolve(head);
    let loose = reference.and_then(|_| resolve(loose));
    let [refs, packed] = if loose
        .as_deref()
        .is_some_and(|path| !Path::new(path).exists())
    {
        [resolve(refs), resolve(packed)]
    } else {
        [None, None]
    };
    [
        head,
        loose,
        refs,
        packed,
        resolve(common),
        resolve(worktree),
    ]
}

fn main() {
    let reference = git(&["symbolic-ref", "-q", "HEAD"]);
    let [head, loose_ref, refs, packed, common, git_dir] = locations(reference.as_deref());
    if let Some(path) = head.as_deref().map(Path::new).filter(|path| path.exists()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    if let Some(path) = loose_ref.as_deref().filter(|_| reference.is_some()) {
        let path = Path::new(path);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        } else {
            // Packed branches have no loose ref: watching the missing file
            // makes every build dirty. Watch its nearest existing directory
            // within refs to detect a later commit creating the loose ref.
            if let Some(refs) = refs.as_deref() {
                if let Some(parent) = path
                    .ancestors()
                    .skip(1)
                    .take_while(|parent| parent.starts_with(Path::new(refs)))
                    .find(|parent| parent.is_dir())
                {
                    println!("cargo:rerun-if-changed={}", parent.display());
                }
            }
            if let Some(packed) = packed.as_deref().filter(|path| Path::new(path).is_file()) {
                println!("cargo:rerun-if-changed={packed}");
            }
        }
    }
    // Reftable keeps shared refs in the common directory and a linked
    // worktree's HEAD in its own Git directory. Watch only existing stores.
    for directory in [common, git_dir].into_iter().flatten() {
        let store = Path::new(&directory).join("reftable");
        if store.is_dir() {
            println!("cargo:rerun-if-changed={}", store.display());
        }
    }
    let revision =
        git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=PROTEUS_BUILD_COMMIT={revision}");
}
