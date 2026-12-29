//! Shared helpers for the crate's tests.

use std::path::Path;
use std::process::Command;

use wiff_core::record::{Author, AuthorKind, CommentTarget, SourceKind};
use wiff_core::{
    CapturedDiff, DraftComment, LockWait, ProjectIdentity, SessionLog, create_session, set_resolved,
};
use wiff_diff::{LineNo, SectionMatchers, Side};

/// Run `git` in `repo` for its effect under a laundered environment, panicking
/// if git cannot be spawned or exits nonzero. See [`git_out`] for the isolation
/// this provides.
pub(crate) fn git(repo: &Path, args: &[&str]) {
    git_out(repo, args);
}

/// Run `git` in `repo` and return its trimmed stdout, for reading back the
/// commit ids a test's setup produced.
///
/// Neither ambient nor per-user configuration can perturb the run: the
/// environment is emptied, `HOME` points at a throwaway directory, and system
/// and global config are disabled outright. A fixed identity with signing off
/// keeps any commit deterministic. Panics if git cannot be spawned or exits
/// nonzero.
pub(crate) fn git_out(repo: &Path, args: &[&str]) -> String {
    let home = tempfile::tempdir().expect("git home tempdir");
    let output = Command::new("git")
        .env_clear()
        .env("HOME", home.path())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .args(["-c", "user.name=wiff", "-c", "user.email=wiff@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(repo)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("git stdout is utf-8")
        .trim()
        .to_string()
}

/// Creates a review session under `base` and returns its log, seeded with
/// resolved and open comments from a human and an agent.
pub(crate) fn review_session(base: &Path) -> SessionLog {
    const DIFF: &str = "\
diff --git a/f.txt b/f.txt
--- a/f.txt
+++ b/f.txt
@@ -1,3 +1,3 @@
 one
-two
+TWO
 three
";
    let captured = CapturedDiff {
        text: DIFF.to_string(),
        source: SourceKind::Stdin,
        base_revision: None,
        base_tip_relative: false,
        head_revision: None,
    };
    let identity = ProjectIdentity {
        canonical: "demo".to_string(),
        repo_root: None,
        scm: None,
    };
    let mut log = create_session(base, &identity, Path::new("/work"), &captured, None)
        .expect("create session");
    let wez = Author {
        name: "wez".to_string(),
        kind: AuthorKind::Human,
    };
    let assistant = Author {
        name: "assistant".to_string(),
        kind: AuthorKind::Agent,
    };
    let mut add = |author: &Author, target: CommentTarget, body: &str| {
        DraftComment {
            author: author.clone(),
            target,
            body: body.to_string(),
            disposition: None,
        }
        .append(&mut log, LockWait::Block, &SectionMatchers::builtins())
        .expect("append comment")
        .id
    };
    let line = add(
        &wez,
        CommentTarget::Lines {
            file: "f.txt".to_string(),
            side: Side::After,
            start_line: LineNo::new(2).expect("line 2"),
            end_line: LineNo::new(2).expect("line 2"),
        },
        "why uppercase?",
    );
    add(
        &assistant,
        CommentTarget::Comment { id: line },
        "it is a constant now",
    );
    add(&wez, CommentTarget::Review, "looks fine otherwise");
    set_resolved(&mut log, line, true, wez, LockWait::Block).expect("resolve #1");
    log
}
