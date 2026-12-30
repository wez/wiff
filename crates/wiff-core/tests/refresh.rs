#![allow(missing_docs)]

use std::path::Path;

use time::OffsetDateTime;
use ulid::Ulid;
use wiff_core::record::{
    Anchor, Author, AuthorKind, CommentTarget, RevisionId, ScmSource, Seq, SourceKind, TipRule,
    VersionNumber,
};
use wiff_core::review::{CommentState, fold};
use wiff_core::session::read_records;
use wiff_core::{
    BaseRuleset, BaseShift, CapturedDiff, DraftComment, LockWait, ProjectIdentity, RefreshOutcome,
    ScmType, SessionLog, create_session, refresh_session,
};
use wiff_diff::{LineNo, Side};

/// v0: a four-line added file. The whole after side is present, so line numbers
/// reconstruct cleanly.
const V0: &str = "\
diff --git a/f.txt b/f.txt
new file mode 100644
--- /dev/null
+++ b/f.txt
@@ -0,0 +1,4 @@
+alpha
+beta
+gamma
+delta
";

/// v1: [`V0`] with a fifth line appended, differing enough to capture as a new
/// version.
const V1: &str = "\
diff --git a/f.txt b/f.txt
new file mode 100644
--- /dev/null
+++ b/f.txt
@@ -0,0 +1,5 @@
+alpha
+beta
+gamma
+delta
+epsilon
";

fn identity() -> ProjectIdentity {
    ProjectIdentity {
        canonical: "demo".to_string(),
        repo_root: None,
        scm: None,
    }
}

/// A stdin capture of `text`, the one-shot source a refresh test replays.
fn stdin_capture(text: &str) -> CapturedDiff {
    CapturedDiff {
        text: text.to_string(),
        source: SourceKind::Stdin,
        base_revision: None,
        base_tip_relative: false,
        head_revision: None,
    }
}

/// An scm capture of `text` against `base`, with `tip_relative` recording
/// whether the base was anchored to the tip under review.
fn scm_capture(text: &str, base: &str, tip_relative: bool) -> CapturedDiff {
    CapturedDiff {
        text: text.to_string(),
        source: SourceKind::Scm(ScmSource {
            scm: ScmType::Git,
            base: BaseRuleset::new(if tip_relative {
                "parent(@)"
            } else {
                "merge-base(upstream)"
            }),
            tip: TipRule::WorkingCopy,
            branch_hint: None,
        }),
        base_revision: Some(RevisionId(base.to_string())),
        base_tip_relative: tip_relative,
        head_revision: None,
    }
}

/// Create a session whose v0 is [`V0`] and attach a comment to line 3 (`gamma`)
/// on the after side, returning the session and the comment's id.
fn session_with_gamma_comment() -> (tempfile::TempDir, SessionLog, Ulid) {
    let base = tempfile::tempdir().unwrap();
    let captured = stdin_capture(V0);
    let mut log = create_session(
        base.path(),
        &identity(),
        Path::new("/work"),
        &captured,
        None,
    )
    .unwrap();
    let added = DraftComment {
        author: Author {
            name: "wez".to_string(),
            kind: AuthorKind::Human,
        },
        target: CommentTarget::Lines {
            file: "f.txt".to_string(),
            side: Side::After,
            start_line: LineNo::new(3).unwrap(),
            end_line: LineNo::new(3).unwrap(),
        },
        body: "why gamma?".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    (base, log, added.id)
}

fn lines_target(start: u32, end: u32) -> CommentTarget {
    CommentTarget::Lines {
        file: "f.txt".to_string(),
        side: Side::After,
        start_line: LineNo::new(start).unwrap(),
        end_line: LineNo::new(end).unwrap(),
    }
}

/// The human reviewer who authors the comment and, in most tests, also runs the
/// refresh, so a reanchor's `updated_by` matches the original author.
fn author() -> Author {
    Author {
        name: "wez".to_string(),
        kind: AuthorKind::Human,
    }
}

/// An agent, distinct from the comment's human author, that runs a refresh in
/// the differing-actor test.
fn agent() -> Author {
    Author {
        name: "opus".to_string(),
        kind: AuthorKind::Agent,
    }
}

/// The single comment's folded state after a refresh, with its wall-clock
/// timestamps normalized to the epoch so the state asserts deterministically.
fn comment_after_refresh(log: &SessionLog) -> CommentState {
    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let mut comments = state.comments;
    wince::assert_eq!(comments.len(), 1);
    let mut comment = comments.pop().unwrap();
    comment.created_at = OffsetDateTime::UNIX_EPOCH;
    comment.updated_at = OffsetDateTime::UNIX_EPOCH;
    comment
}

fn expected_comment(
    id: Ulid,
    target: CommentTarget,
    version: u32,
    confidence: Option<wiff_core::record::Confidence>,
    updated_seq: u64,
) -> CommentState {
    CommentState {
        id,
        author: author(),
        target,
        version: VersionNumber(version),
        anchor: Some(Anchor {
            snippet: vec!["gamma".to_string()],
            context_before: vec!["alpha".to_string(), "beta".to_string()],
            context_after: vec!["delta".to_string()],
            landmark: Some(wiff_core::record::Landmark {
                definition: "gamma".to_string(),
                relation: wiff_core::record::LandmarkRelation::OnDefinition,
                offset: 0,
            }),
        }),
        body: "why gamma?".to_string(),
        created_at: OffsetDateTime::UNIX_EPOCH,
        updated_at: OffsetDateTime::UNIX_EPOCH,
        updated_by: author(),
        resolved: false,
        resolved_by: None,
        resolved_at: None,
        deleted: false,
        deleted_by: None,
        deleted_at: None,
        disposition: None,
        confidence,
        origin: None,
        synced: None,
        number: Some(wiff_core::record::CommentNumber(1)),
        created_seq: Seq(2),
        updated_seq: Seq(updated_seq),
        changed_seq: Seq(2),
    }
}

#[test]
fn an_unchanged_line_shifts_to_its_new_position_exactly() {
    let (_base, mut log, id) = session_with_gamma_comment();
    // A line is inserted at the top, so gamma slides from line 3 to line 4.
    let v1 = "\
diff --git a/f.txt b/f.txt
new file mode 100644
--- /dev/null
+++ b/f.txt
@@ -0,0 +1,5 @@
+zero
+alpha
+beta
+gamma
+delta
";
    let outcome = refresh_session(
        &mut log,
        &stdin_capture(v1),
        author(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 1,
            approximate: 0,
            relocated: 0,
            outdated: 0,
            base_shift: None,
        })
    );
    wince::assert_eq!(
        comment_after_refresh(&log),
        expected_comment(
            id,
            lines_target(4, 4),
            1,
            Some(wiff_core::record::Confidence::Exact),
            4,
        )
    );
}

#[test]
fn a_changed_line_becomes_outdated_pinned_in_place() {
    let (_base, mut log, id) = session_with_gamma_comment();
    // gamma's own text changes, so it cannot be located.
    let v1 = "\
diff --git a/f.txt b/f.txt
new file mode 100644
--- /dev/null
+++ b/f.txt
@@ -0,0 +1,4 @@
+alpha
+beta
+gamma is now different
+delta
";
    let outcome = refresh_session(
        &mut log,
        &stdin_capture(v1),
        author(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 0,
            approximate: 0,
            relocated: 0,
            outdated: 1,
            base_shift: None,
        })
    );
    wince::assert_eq!(
        comment_after_refresh(&log),
        expected_comment(
            id,
            lines_target(3, 3),
            1,
            Some(wiff_core::record::Confidence::Outdated),
            4,
        )
    );
}

#[test]
fn a_relocated_line_is_found_approximately() {
    let (_base, mut log, id) = session_with_gamma_comment();
    // gamma moves to the top; its old slot is taken by other equal lines, so
    // offset mapping fails but the snippet is found relocated.
    let v1 = "\
diff --git a/f.txt b/f.txt
new file mode 100644
--- /dev/null
+++ b/f.txt
@@ -0,0 +1,4 @@
+gamma
+alpha
+beta
+delta
";
    let outcome = refresh_session(
        &mut log,
        &stdin_capture(v1),
        author(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 0,
            approximate: 1,
            relocated: 0,
            outdated: 0,
            base_shift: None,
        })
    );
    wince::assert_eq!(
        comment_after_refresh(&log),
        expected_comment(
            id,
            lines_target(1, 1),
            1,
            Some(wiff_core::record::Confidence::Approximate),
            4,
        )
    );
}

#[test]
fn a_reanchor_by_a_different_actor_does_not_attribute_a_change() {
    let (_base, mut log, id) = session_with_gamma_comment();
    // A line is inserted at the top, so gamma slides from line 3 to line 4. An
    // agent runs the refresh, but a reanchor is automatic bookkeeping: the
    // comment keeps its original human author and reports no last changer, even
    // though its update sequence advances so the move is still detected.
    let v1 = "\
diff --git a/f.txt b/f.txt
new file mode 100644
--- /dev/null
+++ b/f.txt
@@ -0,0 +1,5 @@
+zero
+alpha
+beta
+gamma
+delta
";
    let outcome = refresh_session(
        &mut log,
        &stdin_capture(v1),
        agent(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 1,
            approximate: 0,
            relocated: 0,
            outdated: 0,
            base_shift: None,
        })
    );
    let comment = comment_after_refresh(&log);
    let last_changed = comment.last_changed_by().cloned();
    // The reanchor advances the update sequence but leaves the author in place
    // as the updater, so `expected_comment`'s default `updated_by` of the
    // human author is correct.
    let expected = expected_comment(
        id,
        lines_target(4, 4),
        1,
        Some(wiff_core::record::Confidence::Exact),
        4,
    );
    wince::assert_eq!(comment, expected);
    // A reanchor by a different actor is not reported as a last change.
    wince::assert_eq!(last_changed, None);
}

#[test]
fn a_refresh_reanchors_the_parent_but_leaves_its_reply_in_place() {
    // A reply has no anchor of its own, so a refresh that moves its parent's
    // line reanchors the parent and never emits a reanchor for the reply: the
    // reply keeps its parent target, its authored-against version, and the
    // update sequence it was created at.
    let (_base, mut log, parent) = session_with_gamma_comment();
    let reply = DraftComment {
        author: agent(),
        target: CommentTarget::Comment { id: parent },
        body: "seconded".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap()
    .id;
    let v1 = "\
diff --git a/f.txt b/f.txt
new file mode 100644
--- /dev/null
+++ b/f.txt
@@ -0,0 +1,5 @@
+zero
+alpha
+beta
+gamma
+delta
";
    let outcome = refresh_session(
        &mut log,
        &stdin_capture(v1),
        author(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    // Only the parent line comment rebases; the reply is not counted.
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 1,
            approximate: 0,
            relocated: 0,
            outdated: 0,
            base_shift: None,
        })
    );
    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let placed: Vec<(Ulid, CommentTarget, Option<Ulid>, u32, u64, u64)> = state
        .comments
        .iter()
        .map(|comment| {
            (
                comment.id,
                comment.target.clone(),
                comment.reply_to(),
                comment.version.get(),
                comment.created_seq.get(),
                comment.updated_seq.get(),
            )
        })
        .collect();
    wince::assert_eq!(
        placed,
        vec![
            (parent, lines_target(4, 4), None, 1, 2, 5),
            (
                reply,
                CommentTarget::Comment { id: parent },
                Some(parent),
                0,
                3,
                3
            ),
        ]
    );
}

/// Create a session whose v0 was captured against `base`, with `tip_relative`
/// recording whether that base followed the tip, returning it for a refresh test
/// that moves the base.
fn session_captured_against(base: &str, tip_relative: bool) -> (tempfile::TempDir, SessionLog) {
    let dir = tempfile::tempdir().unwrap();
    let log = create_session(
        dir.path(),
        &identity(),
        Path::new("/work"),
        &scm_capture(V0, base, tip_relative),
        None,
    )
    .unwrap();
    (dir, log)
}

#[test]
fn a_base_not_anchored_to_the_tip_reports_its_move() {
    let (_dir, mut log) = session_captured_against("base-a", false);
    let outcome = refresh_session(
        &mut log,
        &scm_capture(V1, "base-b", false),
        author(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 0,
            approximate: 0,
            relocated: 0,
            outdated: 0,
            base_shift: Some(BaseShift {
                from: RevisionId("base-a".to_string()),
                to: RevisionId("base-b".to_string()),
            }),
        })
    );
}

#[test]
fn a_base_anchored_to_the_tip_does_not_report_its_move() {
    // parent(@) follows the tip, so its move as the tip advances is expected and
    // left unremarked even though the resolved base differs.
    let (_dir, mut log) = session_captured_against("base-a", false);
    let outcome = refresh_session(
        &mut log,
        &scm_capture(V1, "base-b", true),
        author(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 0,
            approximate: 0,
            relocated: 0,
            outdated: 0,
            base_shift: None,
        })
    );
}

#[test]
fn a_base_that_resolves_to_the_same_commit_reports_no_move() {
    let (_dir, mut log) = session_captured_against("base-a", false);
    let outcome = refresh_session(
        &mut log,
        &scm_capture(V1, "base-a", false),
        author(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 0,
            approximate: 0,
            relocated: 0,
            outdated: 0,
            base_shift: None,
        })
    );
}

#[test]
fn switching_a_tip_anchored_base_to_a_pinned_one_reports_no_move() {
    // v0's base followed the tip (parent(@)), so the commit it resolved to was
    // never a stable starting point. Switching the ruleset to a pinned base is a
    // config change, not an involuntary upstream move, so it goes unremarked.
    let (_dir, mut log) = session_captured_against("base-a", true);
    let outcome = refresh_session(
        &mut log,
        &scm_capture(V1, "base-b", false),
        author(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 0,
            approximate: 0,
            relocated: 0,
            outdated: 0,
            base_shift: None,
        })
    );
}

#[test]
fn an_identical_diff_captures_nothing() {
    let (_base, mut log, id) = session_with_gamma_comment();
    let outcome = refresh_session(
        &mut log,
        &stdin_capture(V0),
        author(),
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(outcome, None);
    // The comment stays anchored to v0, untouched.
    wince::assert_eq!(
        comment_after_refresh(&log),
        expected_comment(id, lines_target(3, 3), 0, None, 2)
    );
}

/// Return a kind label for each record in the log, in log order.
fn record_kinds(log: &SessionLog) -> Vec<&'static str> {
    read_records(log.path())
        .unwrap()
        .iter()
        .map(|record| match &record.body {
            wiff_core::record::RecordBody::Session(_) => "header",
            wiff_core::record::RecordBody::DiffVersion(_) => "version",
            wiff_core::record::RecordBody::CommentEvent(event) => match &event.kind {
                wiff_core::record::CommentEventKind::Create(_) => "create",
                wiff_core::record::CommentEventKind::Reanchor(_) => "reanchor",
                _ => "other comment event",
            },
            _ => "other",
        })
        .collect()
}

fn agent_comment_on_line_4() -> DraftComment {
    DraftComment {
        author: agent(),
        target: lines_target(4, 4),
        body: "gamma again".to_string(),
        disposition: None,
    }
}

#[test]
fn appending_with_a_refresh_anchors_against_the_newly_captured_version() {
    let (_base, mut log, id) = session_with_gamma_comment();
    // The draft's line numbers refer to the content `append_refreshed`
    // captures, not to the session's existing version.
    let v1 = "\
diff --git a/f.txt b/f.txt
new file mode 100644
--- /dev/null
+++ b/f.txt
@@ -0,0 +1,5 @@
+zero
+alpha
+beta
+gamma
+delta
";
    let (added, outcome) = agent_comment_on_line_4()
        .append_refreshed(
            &mut log,
            LockWait::Block,
            &wiff_diff::SectionMatchers::builtins(),
            |_state| Ok(stdin_capture(v1)),
        )
        .unwrap();
    wince::assert_eq!(
        outcome,
        Some(RefreshOutcome {
            version: VersionNumber(1),
            exact: 1,
            approximate: 0,
            relocated: 0,
            outdated: 0,
            base_shift: None,
        })
    );
    wince::assert_eq!(
        added,
        wiff_core::AddedComment {
            id: added.id,
            seq: Seq(5),
            version: VersionNumber(1),
            anchor: Some(Anchor {
                snippet: vec!["gamma".to_string()],
                context_before: vec!["zero".to_string(), "alpha".to_string(), "beta".to_string()],
                context_after: vec!["delta".to_string()],
                landmark: Some(wiff_core::record::Landmark {
                    definition: "gamma".to_string(),
                    relation: wiff_core::record::LandmarkRelation::OnDefinition,
                    offset: 0,
                }),
            }),
        }
    );
    // The refresh's version and re-anchor come before the new comment.
    wince::assert_eq!(
        record_kinds(&log),
        vec![
            "header", "version", "create", "version", "reanchor", "create"
        ]
    );
    // The re-anchor moves the existing comment onto gamma's new line and is
    // attributed to the agent whose comment triggered the refresh.
    let records = read_records(log.path()).unwrap();
    let wiff_core::record::RecordBody::CommentEvent(reanchor) = &records[4].body else {
        panic!("record 4 is not a comment event: {:?}", records[4].body);
    };
    wince::assert_eq!(
        (reanchor.id, reanchor.author.clone(), reanchor.kind.clone()),
        (
            id,
            agent(),
            wiff_core::record::CommentEventKind::Reanchor(wiff_core::record::CommentReanchor {
                version: VersionNumber(1),
                target: lines_target(4, 4),
                confidence: wiff_core::record::Confidence::Exact,
            }),
        )
    );
}

#[test]
fn appending_with_an_unchanged_capture_records_no_version() {
    let (_base, mut log, _id) = session_with_gamma_comment();
    let (added, outcome) = DraftComment {
        target: lines_target(3, 3),
        ..agent_comment_on_line_4()
    }
    .append_refreshed(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
        |_state| Ok(stdin_capture(V0)),
    )
    .unwrap();
    wince::assert_eq!(outcome, None);
    wince::assert_eq!(
        added,
        wiff_core::AddedComment {
            id: added.id,
            seq: Seq(3),
            version: VersionNumber(0),
            anchor: Some(Anchor {
                snippet: vec!["gamma".to_string()],
                context_before: vec!["alpha".to_string(), "beta".to_string()],
                context_after: vec!["delta".to_string()],
                landmark: Some(wiff_core::record::Landmark {
                    definition: "gamma".to_string(),
                    relation: wiff_core::record::LandmarkRelation::OnDefinition,
                    offset: 0,
                }),
            }),
        }
    );
    wince::assert_eq!(
        record_kinds(&log),
        vec!["header", "version", "create", "create"]
    );
}

#[test]
fn a_failed_capture_is_reported_as_a_refresh_error_and_appends_nothing() {
    let (_base, mut log, _id) = session_with_gamma_comment();
    let before = read_records(log.path()).unwrap();
    let error = agent_comment_on_line_4()
        .append_refreshed(
            &mut log,
            LockWait::Block,
            &wiff_diff::SectionMatchers::builtins(),
            |_state| Err(wiff_core::Error::Source("boom".to_string())),
        )
        .unwrap_err();
    wince::assert_eq!(
        (format!("{error:?}"), read_records(log.path()).unwrap()),
        (r#"Refresh(Source("boom"))"#.to_string(), before)
    );
}
