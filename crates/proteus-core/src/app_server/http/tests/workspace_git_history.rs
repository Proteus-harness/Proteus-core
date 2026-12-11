use super::workspace_fixture::{commit_all, entry, git, init, json};
use super::*;
use std::fs;

use super::super::workspace::git::{self as workspace_git, LogQuery};

fn log(root: &std::path::Path, limit: usize, skip: usize, all: bool) -> Value {
    serde_json::from_slice(&workspace_git::log_json(root, LogQuery { limit, skip, all }).unwrap())
        .unwrap()
}

#[test]
fn workspace_git_badge_summary_matches_scoped_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    assert_eq!(
        json(workspace_git::changes_summary(root).unwrap())["repository"],
        false
    );
    assert_eq!(
        json(workspace_git::changes_paths(root).unwrap()),
        serde_json::json!({"repository": false, "entries": [], "truncated": false})
    );
    init(root);
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/tracked"), "first").unwrap();
    fs::write(root.join("outside"), "one").unwrap();
    git(root, &["add", "."]);
    let unborn = json(workspace_git::changes_summary(root).unwrap());
    assert_eq!(unborn["count"], 2);
    assert!(unborn["detached_head"].is_null());
    git(root, &["commit", "-qm", "fixture"]);
    git(root, &["checkout", "--detach", "-q"]);
    git(root, &["mv", "sub/tracked", "sub/moved"]);
    fs::write(root.join("outside"), "two").unwrap();
    fs::write(root.join("sub/new"), "new").unwrap();
    let sub = root.join("sub");
    let full = json(workspace_git::changes(&sub).unwrap());
    let simple = json(workspace_git::changes_paths(&sub).unwrap());
    let expected = full["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| serde_json::json!({"path": entry["path"], "status": entry["status"]}))
        .collect::<Vec<_>>();
    assert_eq!(
        simple,
        serde_json::json!({"repository": true, "entries": expected, "truncated": full["truncated"]})
    );
    let badge = json(workspace_git::changes_summary(&sub).unwrap());
    assert_eq!(badge["count"], 2);
    assert_eq!(badge["count"], full["entries"].as_array().unwrap().len());
    assert_eq!(badge["detached_head"], full["head"]["short"]);
    for key in [
        "repository",
        "branch",
        "upstream",
        "ahead",
        "behind",
        "truncated",
    ] {
        assert_eq!(badge[key], full[key]);
    }
    assert!(badge.get("entries").is_none());
}

#[test]
fn workspace_git_changes_count_lines_against_head() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    init(root);
    fs::write(root.join("edited.txt"), "a\nb\nc\n").unwrap();
    fs::write(root.join("old.txt"), "same\nlines\n").unwrap();
    fs::write(root.join("binary"), [0, 1, 2]).unwrap();
    commit_all(root, "base");
    // Staged and unstaged edits of one file are counted together.
    fs::write(root.join("edited.txt"), "a\nB\nc\nd\n").unwrap();
    git(root, &["add", "edited.txt"]);
    fs::write(root.join("edited.txt"), "a\nB\nc\nd\ne\n").unwrap();
    git(root, &["mv", "old.txt", "new.txt"]);
    fs::write(root.join("binary"), [0, 3]).unwrap();
    fs::write(root.join("untracked.txt"), "one\ntwo\nno newline").unwrap();
    fs::write(root.join("untracked.bin"), [7, 0, 7]).unwrap();
    let body = json(workspace_git::changes(root).unwrap());
    let counts = |path: &str| {
        let entry = entry(&body, path);
        (entry["added"].clone(), entry["deleted"].clone())
    };
    assert_eq!(counts("edited.txt"), (json!(3), json!(1)));
    assert_eq!(counts("new.txt"), (json!(0), json!(0)));
    assert_eq!(counts("binary"), (Value::Null, Value::Null));
    assert_eq!(counts("untracked.txt"), (json!(3), json!(0)));
    assert_eq!(counts("untracked.bin"), (Value::Null, Value::Null));
    assert_eq!((&body["added"], &body["deleted"]), (&json!(6), &json!(1)));

    // Without commits everything tracked is counted against the empty tree.
    let unborn = tempfile::tempdir().unwrap();
    init(unborn.path());
    fs::write(unborn.path().join("staged.txt"), "x\ny\n").unwrap();
    git(unborn.path(), &["add", "staged.txt"]);
    let body = json(workspace_git::changes(unborn.path()).unwrap());
    assert_eq!(entry(&body, "staged.txt")["added"], 2);
}

#[test]
fn workspace_git_numstat_only_when_tracked_entries_need_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/tracked"), "first\n").unwrap();
    fs::write(root.join("outside"), "one\n").unwrap();
    commit_all(root, "base");
    // Changes outside the session directory do not count toward this view.
    fs::write(root.join("outside"), "two\n").unwrap();
    let sub = root.join("sub");
    let clean = json(workspace_git::changes(&sub).unwrap());
    assert_eq!(clean["entries"], json!([]));
    assert_eq!(
        (clean["added"].as_u64(), clean["deleted"].as_u64()),
        (Some(0), Some(0))
    );
    assert_eq!(clean["head"]["summary"], "base");

    fs::write(sub.join("new"), "a\nb").unwrap();
    fs::write(sub.join("binary"), [7, 0, 7]).unwrap();
    let untracked = json(workspace_git::changes(&sub).unwrap());
    assert_eq!(untracked["entries"].as_array().unwrap().len(), 2);
    assert_eq!(entry(&untracked, "new")["added"], 2);
    assert!(entry(&untracked, "binary")["added"].is_null());
    assert_eq!(untracked["refs_revision"], clean["refs_revision"]);
    assert_eq!(untracked["added"], 2);

    fs::write(sub.join("tracked"), "first\nsecond\n").unwrap();
    let mixed = json(workspace_git::changes(&sub).unwrap());
    assert_eq!(mixed["entries"].as_array().unwrap().len(), 3);
    assert_eq!(entry(&mixed, "tracked")["added"], 1);
    assert_eq!(entry(&mixed, "new")["added"], 2);
    assert_eq!(mixed["added"], 3);
    assert_eq!(mixed["deleted"], 0);
}

#[test]
fn workspace_git_log_pages_graph_parents_and_refs() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    init(root);
    assert_eq!(
        log(root, 50, 0, false),
        json!({"head": null, "entries": [], "has_more": false})
    );
    fs::write(root.join("file.txt"), "one\n").unwrap();
    commit_all(root, "first");
    git(root, &["tag", "v1"]);
    git(root, &["switch", "-q", "-c", "side"]);
    fs::write(root.join("side.txt"), "side\n").unwrap();
    commit_all(root, "side work");
    git(root, &["switch", "-q", "main"]);
    fs::write(root.join("file.txt"), "two\n").unwrap();
    commit_all(root, "second");
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
    let head = git(root, &["rev-parse", "HEAD"]).trim().to_owned();
    let first = git(root, &["rev-parse", "HEAD~1"]).trim().to_owned();

    let body = log(root, 50, 0, false);
    assert_eq!(body["head"], head);
    assert_eq!(body["has_more"], false);
    let entries = body["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{body}");
    assert_eq!(entries[0]["summary"], "second");
    assert_eq!(entries[0]["parents"], json!([first]));
    assert_eq!(entries[0]["email"], "fixture@example.invalid");
    assert_eq!(
        entries[0]["refs"],
        json!([{"name": "HEAD", "kind": "head"}, {"name": "main", "kind": "branch"}])
    );
    assert_eq!(entries[1]["parents"], json!([]));
    let refs = entries[1]["refs"].as_array().unwrap();
    for expected in [
        json!({"name": "v1", "kind": "tag"}),
        json!({"name": "origin/main", "kind": "remote"}),
    ] {
        assert!(refs.contains(&expected), "{refs:?}");
    }

    let all = log(root, 50, 0, true);
    let summaries: Vec<_> = all["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["summary"].as_str().unwrap())
        .collect();
    assert_eq!(summaries.len(), 3);
    assert!(summaries.contains(&"side work"));
    assert_eq!(summaries[2], "first");

    let page = log(root, 1, 0, true);
    assert_eq!(page["has_more"], true);
    assert_eq!(page["entries"].as_array().unwrap().len(), 1);
    let last = log(root, 2, 1, true);
    assert_eq!(last["has_more"], false);
    assert_eq!(last["entries"].as_array().unwrap().len(), 2);
}

#[test]
fn workspace_git_log_all_refs_without_a_current_commit() {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    init(root);
    let empty = json!({"head": null, "entries": [], "has_more": false});
    assert_eq!(log(root, 1, 0, true), empty);

    git(root, &["commit", "--allow-empty", "-qm", "base"]);
    git(root, &["tag", "v1"]);
    git(root, &["commit", "--allow-empty", "-qm", "latest"]);
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(root, &["switch", "--orphan", "docs"]);
    git(root, &["branch", "-D", "main"]);

    assert_eq!(log(root, 1, 0, false), empty);
    let first = log(root, 1, 0, true);
    assert_eq!(first["head"], Value::Null);
    assert_eq!(first["entries"][0]["summary"], "latest");
    assert_eq!(first["has_more"], true);
    let last = log(root, 1, 1, true);
    assert_eq!(last["entries"][0]["summary"], "base");
    assert_eq!(last["has_more"], false);
}

#[test]
fn workspace_git_merge_card_keeps_all_parents_but_file_diff_uses_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    fs::write(root.join("common"), "root\n").unwrap();
    commit_all(root, "base");
    git(root, &["switch", "-qc", "side"]);
    fs::write(root.join("side"), "from side\n").unwrap();
    commit_all(root, "side");
    let side = git(root, &["rev-parse", "HEAD"]).trim().to_owned();
    git(root, &["switch", "-q", "main"]);
    fs::write(root.join("main"), "already on main\n").unwrap();
    commit_all(root, "main");
    let main = git(root, &["rev-parse", "HEAD"]).trim().to_owned();
    git(root, &["merge", "--no-ff", "-qm", "merge", "side"]);
    let merge = git(root, &["rev-parse", "HEAD"]).trim().to_owned();

    let card = json(workspace_git::commit_details(root, &merge).unwrap());
    assert_eq!(card["parents"], json!([main, side]));
    let added = json(workspace_git::commit_diff(root, &merge, "side".into()).unwrap());
    assert!(added["patch"].as_str().unwrap().contains("+from side"));
    let unchanged = json(workspace_git::commit_diff(root, &merge, "main".into()).unwrap());
    assert_eq!(unchanged["kind"], "unavailable");
}

#[test]
fn workspace_git_commit_details_and_file_diff() {
    let repo = tempfile::tempdir().unwrap();
    init(repo.path());
    let root = repo.path().join("sub");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.txt"), "one\n").unwrap();
    fs::write(repo.path().join("top.txt"), "top\n").unwrap();
    commit_all(repo.path(), "root commit");
    fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
    fs::write(repo.path().join("top.txt"), "changed\n").unwrap();
    fs::write(root.join("bin"), [0, 1]).unwrap();
    git(repo.path(), &["add", "-A"]);
    git(
        repo.path(),
        &["commit", "-qm", "second", "-m", "Body text."],
    );
    let hash = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    let parent = git(repo.path(), &["rev-parse", "HEAD~1"]).trim().to_owned();

    let body = json(workspace_git::commit_details(&root, &hash[..10]).unwrap());
    assert_eq!(body["hash"], hash);
    assert_eq!(body["summary"], "second");
    assert_eq!(body["body"], "Body text.");
    assert_eq!(body["email"], "fixture@example.invalid");
    assert_eq!(body["parents"], json!([parent]));
    assert_eq!(body["prefix"], "sub/");
    assert_eq!(body["truncated"], false);
    let file = entry(&json!({"entries": body["files"]}), "sub/a.txt");
    assert_eq!(
        (&file["status"], &file["added"], &file["deleted"]),
        (&json!("modified"), &json!(1), &json!(0))
    );
    let binary = entry(&json!({"entries": body["files"]}), "sub/bin");
    assert_eq!(
        (&binary["status"], &binary["added"]),
        (&json!("added"), &Value::Null)
    );
    // Files outside the session cwd belong to the commit too.
    entry(&json!({"entries": body["files"]}), "top.txt");
    assert!(body["patch"].as_str().unwrap().contains("+two\n"));

    let root_commit = json(workspace_git::commit_details(&root, &parent).unwrap());
    assert_eq!(root_commit["parents"], json!([]));
    assert_eq!(root_commit["files"].as_array().unwrap().len(), 2);

    let diff = json(workspace_git::commit_diff(&root, &hash, "sub/a.txt".to_owned()).unwrap());
    assert_eq!(diff["kind"], "text");
    let patch = diff["patch"].as_str().unwrap();
    assert!(patch.contains("+two\n") && !patch.contains("top.txt"));
    let binary = json(workspace_git::commit_diff(&root, &hash, "sub/bin".to_owned()).unwrap());
    assert_eq!(binary["kind"], "binary");
    let untouched = json(workspace_git::commit_diff(&root, &parent, "missing".to_owned()).unwrap());
    assert_eq!(untouched["kind"], "unavailable");
    for bad in ["abc", "zzzz", "--all", &"a".repeat(65), "deadbeef"] {
        assert!(workspace_git::commit_details(&root, bad).is_err(), "{bad}");
    }
    for path in ["../x", "/etc/passwd", ""] {
        assert!(workspace_git::commit_diff(&root, &hash, path.to_owned()).is_err());
    }
}

#[test]
fn workspace_git_commit_discovery_preserves_worktree_edges() {
    let dir = tempfile::tempdir().unwrap();
    let bare = dir.path().join("bare");
    git(dir.path(), &["init", "-q", "--bare", "bare"]);
    let repo = dir
        .path()
        .join(if cfg!(unix) { "work\ntree" } else { "worktree" });
    fs::create_dir(&repo).unwrap();
    init(&repo);
    fs::write(repo.join("file"), "root\n").unwrap();
    commit_all(&repo, "root");
    let hash = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let linked = dir.path().join("linked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().unwrap(),
            &hash,
        ],
    );
    for worktree in [&repo, &linked] {
        let body = json(workspace_git::commit_details(worktree, &hash).unwrap());
        assert_eq!(body["hash"], hash);
        assert_eq!(body["files"][0]["path"], "file");
        let diff = json(workspace_git::commit_diff(worktree, &hash, "file".to_owned()).unwrap());
        assert!(diff["patch"].as_str().unwrap().contains("+root\n"));
    }
    for outside in [dir.path(), &bare, &repo.join(".git")] {
        assert_eq!(
            workspace_git::commit_details(outside, &hash)
                .err()
                .unwrap()
                .to_string(),
            "session workspace is not a Git repository"
        );
    }
}

#[tokio::test]
async fn workspace_git_branches_report_last_commit() {
    let (state, server, root) = test_state().await;
    let root = root.path();
    let uri = session_uri("/workspace/branches", &server);
    let read = || async {
        let response = route_request(state.clone(), authed_get_request(&uri))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        response_bytes(response).await
    };
    assert_eq!(
        read().await.as_ref(),
        br#"{"current":null,"branches":[],"truncated":false}"#
    );

    init(root);
    fs::write(root.join("file.txt"), "one\n").unwrap();
    commit_all(root, "latest subject");
    let body: Value = serde_json::from_slice(&read().await).unwrap();
    let branch = &body["branches"][0];
    assert_eq!(branch["name"], "main");
    assert_eq!(branch["last_commit_summary"], "latest subject");
    assert_eq!(branch["author"], "Workspace fixture");
    server.shutdown().await;
}

#[test]
fn commit_inspector_preserves_full_metadata_but_never_claims_a_loaded_patch() {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    init(root);
    fs::write(root.join("readme"), "first\n").unwrap();
    commit_all(root, "root");
    for empty in [false, true] {
        if empty {
            git(root, &["commit", "--allow-empty", "-qm", "empty"]);
        }
        let oid = git(root, &["rev-parse", "HEAD"]).trim().to_owned();
        let mut full = json(workspace_git::commit_details(root, &oid).unwrap());
        let inspector = json(workspace_git::commit_inspector(root, &oid[..9]).unwrap());
        let full_fields = full.as_object_mut().unwrap();
        let patch = full_fields.remove("patch").unwrap();
        assert_eq!(patch.as_str().unwrap().is_empty(), empty);
        assert_eq!(full_fields.remove("truncated"), Some(json!(false)));
        assert_eq!(inspector, json!({ "commit_summary": full }));
        assert_eq!(inspector["commit_summary"]["hash"], oid);
    }
}
