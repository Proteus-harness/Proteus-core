use super::*;
use std::{fs, path::Path, process::Command};

mod safety_tests;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(["--literal-pathspecs"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "user.name", "Workspace fixture"]);
    git(root, &["config", "user.email", "fixture@example.invalid"]);
    git(root, &["config", "commit.gpgsign", "false"]);
}

fn changes(root: &Path) -> Value {
    serde_json::to_value(super::super::workspace::git::changes(root).unwrap()).unwrap()
}

fn diff(root: &Path, path: &str) -> Value {
    serde_json::to_value(super::super::workspace::git::diff(root, path.to_owned()).unwrap())
        .unwrap()
}

#[test]
fn workspace_git_combines_staged_and_unstaged_changes_against_head() {
    let root = tempfile::tempdir().unwrap();
    init(root.path());
    for name in [
        "edited.txt",
        "deleted.txt",
        "removed-index.txt",
        "old.txt",
        ":(glob)*.txt",
    ] {
        fs::write(root.path().join(name), "base\n").unwrap();
    }
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "-qm", "base"]);
    fs::write(root.path().join("edited.txt"), "staged\n").unwrap();
    git(root.path(), &["add", "edited.txt"]);
    fs::write(root.path().join("edited.txt"), "working\n").unwrap();
    fs::remove_file(root.path().join("deleted.txt")).unwrap();
    // Still present in the working tree, but absent from the index. Do not
    // classify it as an ordinary new file when it exists in HEAD.
    git(root.path(), &["rm", "--cached", "-q", "removed-index.txt"]);
    git(root.path(), &["mv", "old.txt", "renamed.txt"]);
    fs::write(root.path().join(":(glob)*.txt"), "literal\n").unwrap();
    fs::write(root.path().join("new name\nline.txt"), "new\n").unwrap();
    let body = changes(root.path());
    assert_eq!(body["repository"], true);
    assert_eq!(body["truncated"], false);
    for (path, status) in [
        ("edited.txt", "modified"),
        ("deleted.txt", "deleted"),
        ("removed-index.txt", "deleted"),
        ("renamed.txt", "renamed"),
        ("new name\nline.txt", "untracked"),
    ] {
        assert!(
            body["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["path"] == path && e["status"] == status),
            "{body}"
        );
    }
    let [edited, deleted, removed_index, _, untracked] = [
        "edited.txt",
        "deleted.txt",
        "removed-index.txt",
        "renamed.txt",
        "new name\nline.txt",
    ]
    .map(|path| {
        let revision = &body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == path)
            .unwrap()["revision"];
        assert!(revision.is_string(), "{path}");
        let actual = diff(root.path(), path);
        assert_eq!(&actual["revision"], revision, "{path}");
        actual
    });
    let patch = edited["patch"].as_str().unwrap();
    assert!(
        patch.contains("-base\n") && patch.contains("+working\n") && !patch.contains("+staged\n")
    );
    for deleted_diff in [deleted, removed_index] {
        assert!(deleted_diff["patch"].as_str().unwrap().contains("-base\n"));
    }
    assert!(
        diff(root.path(), ":(glob)*.txt")["patch"]
            .as_str()
            .unwrap()
            .contains("+literal\n")
    );
    assert!(untracked["patch"].as_str().unwrap().contains("+new\n"));
}

#[test]
fn workspace_git_handles_unborn_nonrepo_binary_and_output_limits() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("new.txt"), "new\n").unwrap();
    assert_eq!(changes(root.path())["repository"], false);
    assert_eq!(diff(root.path(), "new.txt")["kind"], "unavailable");
    init(root.path());
    git(root.path(), &["add", "new.txt"]);
    assert_eq!(changes(root.path())["entries"][0]["status"], "added");
    assert!(
        diff(root.path(), "new.txt")["patch"]
            .as_str()
            .unwrap()
            .contains("+new\n")
    );
    fs::write(root.path().join("binary"), [0, 255]).unwrap();
    assert_eq!(diff(root.path(), "binary")["kind"], "binary");
    fs::write(root.path().join("large"), vec![b'x'; 512 * 1024 + 1]).unwrap();
    assert_eq!(diff(root.path(), "large")["kind"], "too_large");
    // Each source is below the limit, but the deleted+added patch exceeds it.
    fs::write(root.path().join("bounded"), "a\n".repeat(100_000)).unwrap();
    git(root.path(), &["add", "bounded"]);
    git(root.path(), &["commit", "-qm", "base"]);
    fs::write(root.path().join("bounded"), "b\n".repeat(100_000)).unwrap();
    assert_eq!(diff(root.path(), "bounded")["kind"], "too_large");
    assert_eq!(diff(root.path(), "missing")["kind"], "unavailable");
    for i in 0..1001 {
        fs::write(root.path().join(format!("untracked-{i}")), "").unwrap();
    }
    // A later directory still needs a tint after the detailed panel fills up.
    fs::create_dir(root.path().join("z-last")).unwrap();
    fs::write(root.path().join("z-last/new.rs"), "").unwrap();
    let status = changes(root.path());
    assert_eq!(status["truncated"], true);
    assert_eq!(status["entries"].as_array().unwrap().len(), 1000);
    let paths = super::super::workspace::git::changes_paths(root.path()).unwrap();
    let paths = serde_json::to_value(paths).unwrap();
    assert_eq!(paths["truncated"], false);
    assert_eq!(
        paths["entries"].as_array().unwrap().last().unwrap(),
        &json!({"path":"z-last/new.rs", "status":"untracked"})
    );
    let summary = super::super::workspace::git::changes_summary(root.path()).unwrap();
    let summary = serde_json::to_value(summary).unwrap();
    assert_eq!(summary["count"], 1000);
    assert_eq!(summary["truncated"], true);
}

#[test]
fn workspace_git_subdirectory_scope_and_deleted_path_validation() {
    let root = tempfile::tempdir().unwrap();
    init(root.path());
    fs::create_dir(root.path().join("sub")).unwrap();
    fs::write(root.path().join("outside"), "before\n").unwrap();
    fs::write(root.path().join("sub/inside"), "before\n").unwrap();
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "-qm", "base"]);
    fs::write(root.path().join("outside"), "outside changed\n").unwrap();
    fs::remove_file(root.path().join("sub/inside")).unwrap();
    let sub = root.path().join("sub");
    let snapshot = changes(&sub);
    let revision = snapshot["entries"][0]["revision"].clone();
    assert!(revision.is_string());
    assert_eq!(
        snapshot["entries"],
        json!([{
            "path": "inside",
            "original": null,
            "status": "deleted",
            "staged": null,
            "unstaged": "deleted",
            "added": 0,
            "deleted": 1,
            "revision": revision,
        }])
    );
    let patch = diff(&sub, "inside")["patch"].as_str().unwrap().to_owned();
    assert!(patch.contains("-before\n") && !patch.contains("outside"));
    for path in ["../outside", "/etc/passwd", ".", ""] {
        assert!(super::super::workspace::git::diff(&sub, path.to_owned()).is_err());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.path(), sub.join("escape")).unwrap();
        for path in ["escape/outside", "escape/deleted"] {
            assert!(super::super::workspace::git::diff(&sub, path.to_owned()).is_err());
        }
    }
}

#[test]
fn workspace_git_path_poll_keeps_worktree_scope_and_empty_nonworktrees() {
    let fixture = tempfile::tempdir().unwrap();
    let paths = |root: &Path| {
        serde_json::to_value(super::super::workspace::git::changes_paths(root).unwrap()).unwrap()
    };
    let empty = json!({"repository": false, "entries": [], "truncated": false});
    let empty_detail = json!({
        "repository": false,
        "branch": null,
        "head": null,
        "refs_revision": null,
        "upstream": null,
        "ahead": 0,
        "behind": 0,
        "added": 0,
        "deleted": 0,
        "entries": [],
        "truncated": false,
    });
    assert_eq!(paths(fixture.path()), empty);
    assert_eq!(changes(fixture.path()), empty_detail);
    let bare = fixture.path().join("bare");
    fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    assert_eq!(paths(&bare), empty);
    assert_eq!(changes(&bare), empty_detail);

    let root = fixture.path().join("worktree");
    fs::create_dir(&root).unwrap();
    init(&root);
    assert_eq!(paths(&root.join(".git")), empty);
    let folder_name = if cfg!(unix) {
        "под\nпапка "
    } else {
        "под папка"
    };
    let subdir = root.join(folder_name);
    fs::create_dir(&subdir).unwrap();
    fs::write(subdir.join("tracked"), "before\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "base"]);
    git(&root, &["checkout", "-qb", "fixture-upstream"]);
    git(&root, &["commit", "-qm", "upstream only", "--allow-empty"]);
    git(&root, &["checkout", "-qb", "fixture-work", "HEAD^"]);
    git(&root, &["commit", "-qm", "local only", "--allow-empty"]);
    git(&root, &["branch", "--set-upstream-to=fixture-upstream"]);
    fs::remove_file(subdir.join("tracked")).unwrap();
    fs::write(subdir.join("new"), "").unwrap();
    fs::write(root.join("outside"), "").unwrap();
    for cwd in [&root, &subdir] {
        let detailed = changes(cwd);
        assert_eq!(detailed["ahead"], 1);
        assert_eq!(detailed["behind"], 1);
        let projection: Vec<_> = detailed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| json!({"path": entry["path"], "status": entry["status"]}))
            .collect();
        assert_eq!(projection.len(), if cwd == &root { 3 } else { 2 });
        assert_eq!(
            paths(cwd),
            json!({"repository": true, "entries": projection, "truncated": false})
        );
    }
}

#[tokio::test]
async fn workspace_git_http_requires_auth_and_explicit_live_session() {
    let (state, server, root) = test_state().await;
    init(root.path());
    fs::write(root.path().join("file.txt"), "new\n").unwrap();
    for endpoint in [
        "/workspace/changes",
        "/workspace/changes/paths",
        "/workspace/changes/refs",
        "/workspace/diff",
    ] {
        let unauthorized = route_request(
            state.clone(),
            Request::builder().uri(endpoint).body(empty_body()).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let missing_session = route_request(state.clone(), authed_get_request(endpoint))
            .await
            .unwrap();
        assert_eq!(missing_session.status(), StatusCode::BAD_REQUEST);
        let uri = format!(
            "{}{}",
            session_uri(endpoint, &server),
            if endpoint.ends_with("diff") {
                "&path=file.txt"
            } else {
                ""
            }
        );
        let response = route_request(state.clone(), authed_get_request(&uri))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
        if endpoint.ends_with("/refs") {
            assert_eq!(
                body,
                json!({"refs_revision": changes(root.path())["refs_revision"]})
            );
        } else if endpoint.ends_with("diff") {
            assert_eq!(body["kind"], "text");
        } else if endpoint.ends_with("/paths") {
            assert_eq!(
                body,
                serde_json::json!({
                    "repository": true,
                    "entries": [{"path": "file.txt", "status": "untracked"}],
                    "truncated": false,
                })
            );
        } else {
            assert_eq!(body["repository"], true);
        }
    }
    server.shutdown().await;
}

fn search(root: &Path, query: &str) -> Vec<(String, String)> {
    let body = serde_json::to_value(
        super::super::workspace::search::search(root, query.to_owned()).unwrap(),
    )
    .unwrap();
    body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap().to_owned(),
                entry["kind"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn workspace_search_respects_gitignore_and_skips_deleted_files() {
    let root = tempfile::tempdir().unwrap();
    init(root.path());
    fs::create_dir_all(root.path().join("src/deep")).unwrap();
    fs::create_dir_all(root.path().join("target")).unwrap();
    fs::write(root.path().join(".gitignore"), "target/\n").unwrap();
    fs::write(root.path().join("src/deep/needle.rs"), "").unwrap();
    fs::write(root.path().join("src/gone_needle.rs"), "").unwrap();
    fs::write(root.path().join("target/needle.rs"), "").unwrap();
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "-qm", "base"]);
    fs::remove_file(root.path().join("src/gone_needle.rs")).unwrap();
    fs::write(root.path().join("untracked_needle.txt"), "").unwrap();
    let found = search(root.path(), "needle");
    assert_eq!(
        found,
        [
            ("src/deep/needle.rs".to_owned(), "file".to_owned()),
            ("untracked_needle.txt".to_owned(), "file".to_owned()),
        ]
    );
    assert_eq!(
        search(root.path(), "deep"),
        [
            ("src/deep".to_owned(), "directory".to_owned()),
            ("src/deep/needle.rs".to_owned(), "file".to_owned()),
        ]
    );
    // A session rooted in a subdirectory sees paths relative to it.
    assert_eq!(
        search(&root.path().join("src"), "needle"),
        [("deep/needle.rs".to_owned(), "file".to_owned())]
    );
}

#[test]
fn workspace_search_keeps_directory_first_on_a_literal_path_tie() {
    let root = tempfile::tempdir().unwrap();
    init(root.path());
    let cwd = root.path();
    fs::write(cwd.join("needle"), "").unwrap();
    git(cwd, &["add", "needle"]);
    fs::remove_file(cwd.join("needle")).unwrap();
    fs::create_dir(cwd.join("needle")).unwrap();
    fs::write(cwd.join("needle/leaf"), "").unwrap();
    assert_eq!(
        search(cwd, "needle"),
        [
            ("needle".to_owned(), "directory".to_owned()),
            ("needle".to_owned(), "file".to_owned()),
            ("needle/leaf".to_owned(), "file".to_owned()),
        ]
    );
}

#[test]
fn workspace_search_keeps_ranking_and_result_budget_with_deleted_index_entries() {
    let root = tempfile::tempdir().unwrap();
    init(root.path());
    let cwd = root.path();
    fs::write(cwd.join("needle"), "").unwrap();
    git(cwd, &["add", "needle"]);
    fs::remove_file(cwd.join("needle")).unwrap();
    let expected: Vec<String> = (0..200).map(|n| format!("needle-{n:03}")).collect();
    for path in &expected {
        fs::write(cwd.join(path), "").unwrap();
    }
    let read = || {
        serde_json::to_value(
            super::super::workspace::search::search(cwd, "needle".to_owned()).unwrap(),
        )
        .unwrap()
    };
    let first = read();
    assert_eq!(first["truncated"], false);
    let paths = |body: &Value| {
        body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(paths(&first), expected);

    // The cap is checked before probing remaining low-ranked candidates,
    // even when the only candidate beyond it is a deleted index entry.
    fs::write(cwd.join("last-needle"), "").unwrap();
    git(cwd, &["add", "last-needle"]);
    fs::remove_file(cwd.join("last-needle")).unwrap();
    let second = read();
    assert_eq!(second["truncated"], true);
    assert_eq!(second["entries"], first["entries"]);
}

#[test]
fn workspace_search_keeps_lower_ranked_matches_after_many_missing_index_paths() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path();
    init(cwd);
    let missing: Vec<_> = (0..250).map(|n| format!("needle-{n:03}")).collect();
    for path in &missing {
        fs::write(cwd.join(path), "").unwrap();
    }
    git(cwd, &["add", "."]);
    for path in &missing {
        fs::remove_file(cwd.join(path)).unwrap();
    }
    for n in (0..220).rev() {
        fs::write(cwd.join(format!("z-needle-{n:03}")), "").unwrap();
    }

    let expected: Vec<_> = (0..200)
        .map(|n| (format!("z-needle-{n:03}"), "file".to_owned()))
        .collect();
    assert_eq!(search(cwd, "needle"), expected);
}

#[test]
fn workspace_git_revisions_track_same_size_edits_and_per_path_index_stages() {
    let root = tempfile::tempdir().unwrap();
    init(root.path());
    for name in ["edited.txt", "other.txt"] {
        fs::write(root.path().join(name), "base\n").unwrap();
    }
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "-qm", "base"]);
    fs::write(root.path().join("edited.txt"), "one!\n").unwrap();
    fs::write(root.path().join("other.txt"), "stay\n").unwrap();
    let entry = |snapshot: &Value, path: &str| {
        snapshot["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == path)
            .unwrap()
            .clone()
    };
    let before = changes(root.path());
    let old_patch = diff(root.path(), "edited.txt");
    assert_eq!(
        old_patch["revision"],
        entry(&before, "edited.txt")["revision"]
    );
    let modified = fs::metadata(root.path().join("edited.txt"))
        .unwrap()
        .modified()
        .unwrap();
    fs::write(root.path().join("edited.txt"), "two!\n").unwrap();
    // ctime/identity must catch an edit even if a writer restores mtime.
    #[cfg(unix)]
    fs::File::options()
        .write(true)
        .open(root.path().join("edited.txt"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
    #[cfg(not(unix))]
    let _ = modified;
    let after = changes(root.path());
    let old_entry = entry(&before, "edited.txt");
    let new_entry = entry(&after, "edited.txt");
    let mut comparable = old_entry.clone();
    comparable["revision"] = new_entry["revision"].clone();
    assert_eq!(
        comparable, new_entry,
        "all old status/count fields are unchanged"
    );
    assert_ne!(old_entry["revision"], new_entry["revision"]);
    assert_eq!(
        entry(&before, "other.txt")["revision"],
        entry(&after, "other.txt")["revision"]
    );
    let new_patch = diff(root.path(), "edited.txt");
    assert_ne!(old_patch["patch"], new_patch["patch"]);
    assert_eq!(new_patch["revision"], new_entry["revision"]);

    // Staging changes only this path's index signature. Other patches stay cached.
    git(root.path(), &["add", "edited.txt"]);
    let staged = changes(root.path());
    assert_ne!(
        entry(&staged, "edited.txt")["revision"],
        new_entry["revision"]
    );
    assert_eq!(
        entry(&staged, "other.txt")["revision"],
        entry(&after, "other.txt")["revision"]
    );
    let staged_patch = diff(root.path(), "edited.txt");
    assert_eq!(staged_patch["patch"], new_patch["patch"]);
    assert_eq!(
        staged_patch["revision"],
        entry(&staged, "edited.txt")["revision"]
    );
}
