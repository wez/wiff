#![allow(missing_docs)]

use std::path::Path;

use time::OffsetDateTime;
use ulid::Ulid;
use wiff_core::comment::{delete_event, resolve_event};
use wiff_core::record::{
    Anchor, Author, AuthorKind, CommentEvent, CommentEventKind, CommentTarget, DiffVersionRecord,
    Disposition, FORMAT_VERSION, FileSummary, RecordBody, Seq, SessionHeader, SourceKind,
    VersionNumber,
};
use wiff_core::review::{CommentState, fold};
use wiff_core::session::read_records;
use wiff_core::{
    CapturedDiff, DraftComment, Error, LockWait, ProjectIdentity, Refusal, RefusedComment,
    SessionLog, SidebandHash, capture_draft_anchors, create_session, delete_comment,
    delete_comments, draft_create, edit_comment, set_disposition, set_resolved, set_resolved_many,
};
use wiff_diff::{FileStatus, LineNo, Side};

const DIFF: &str = "\
diff --git a/added.txt b/added.txt
new file mode 100644
--- /dev/null
+++ b/added.txt
@@ -0,0 +1,2 @@
+first
+second
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,3 @@
 let a = 1;
-let b = 2;
+let b = 3;
 let c = 4;
";

fn identity() -> ProjectIdentity {
    ProjectIdentity {
        canonical: "demo".to_string(),
        repo_root: None,
        scm: None,
    }
}

fn session() -> (tempfile::TempDir, SessionLog) {
    let base = tempfile::tempdir().unwrap();
    let captured = CapturedDiff {
        text: DIFF.to_string(),
        source: SourceKind::Stdin,
        base_revision: None,
        base_tip_relative: false,
        head_revision: None,
    };
    let log = create_session(
        base.path(),
        &identity(),
        Path::new("/work"),
        &captured,
        None,
    )
    .unwrap();
    (base, log)
}

fn human(name: &str) -> Author {
    Author {
        name: name.to_string(),
        kind: AuthorKind::Human,
    }
}

fn agent(name: &str) -> Author {
    Author {
        name: name.to_string(),
        kind: AuthorKind::Agent,
    }
}

fn lines_target(file: &str, start: u32, end: u32) -> CommentTarget {
    CommentTarget::Lines {
        file: file.to_string(),
        side: Side::After,
        start_line: LineNo::new(start).unwrap(),
        end_line: LineNo::new(end).unwrap(),
    }
}

/// Normalize each comment's wall-clock timestamps to the epoch so a folded
/// state asserts deterministically; a present resolve/delete time is kept
/// present, only flattened.
fn normalize(mut comments: Vec<CommentState>) -> Vec<CommentState> {
    for comment in &mut comments {
        comment.created_at = OffsetDateTime::UNIX_EPOCH;
        comment.updated_at = OffsetDateTime::UNIX_EPOCH;
        if comment.resolved_at.is_some() {
            comment.resolved_at = Some(OffsetDateTime::UNIX_EPOCH);
        }
        if comment.deleted_at.is_some() {
            comment.deleted_at = Some(OffsetDateTime::UNIX_EPOCH);
        }
    }
    comments
}

#[test]
fn adding_comments_captures_anchors_and_folds_to_current_state() {
    let (_base, mut log) = session();

    let line = DraftComment {
        author: human("wez"),
        target: lines_target("src/main.rs", 2, 2),
        body: "why 3?".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    let whole = DraftComment {
        author: Author {
            name: "assistant".to_string(),
            kind: AuthorKind::Agent,
        },
        target: CommentTarget::File {
            file: "added.txt".to_string(),
        },
        body: "needs a newline".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    let overall = DraftComment {
        author: human("wez"),
        target: CommentTarget::Review,
        body: "looks good".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();

    // The line comment captured the changed line and one context line each side.
    wince::assert_eq!(
        line.anchor,
        Some(Anchor {
            snippet: vec!["let b = 3;".to_string()],
            context_before: vec!["let a = 1;".to_string()],
            context_after: vec!["let c = 4;".to_string()],
            landmark: None,
        })
    );
    wince::assert_eq!(whole.anchor, None);
    wince::assert_eq!(overall.anchor, None);
    wince::assert_eq!((line.seq, line.version), (Seq(2), VersionNumber(0)));
    wince::assert_eq!((whole.seq, whole.version), (Seq(3), VersionNumber(0)));
    wince::assert_eq!((overall.seq, overall.version), (Seq(4), VersionNumber(0)));

    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let expected_header = SessionHeader {
        id: log.id(),
        version: FORMAT_VERSION,
        project: "demo".to_string(),
        repo_root: None,
        cwd: "/work".to_string(),
        source: SourceKind::Stdin,
        forge: None,
    };
    wince::assert_eq!(state.session, expected_header);
    wince::assert_eq!(
        state.versions,
        vec![DiffVersionRecord {
            number: VersionNumber(0),
            diff_hash: SidebandHash::of(DIFF.as_bytes()),
            base_revision: None,
            base_tip_relative: false,
            head_revision: None,
            files: vec![
                FileSummary {
                    old_path: "added.txt".to_string(),
                    new_path: "added.txt".to_string(),
                    status: FileStatus::Added,
                    hunk_count: 1,
                },
                FileSummary {
                    old_path: "src/main.rs".to_string(),
                    new_path: "src/main.rs".to_string(),
                    status: FileStatus::Modified,
                    hunk_count: 1,
                },
            ],
        }]
    );
    wince::assert_eq!(
        normalize(state.comments),
        vec![
            CommentState {
                id: line.id,
                author: human("wez"),
                target: lines_target("src/main.rs", 2, 2),
                version: VersionNumber(0),
                anchor: Some(Anchor {
                    snippet: vec!["let b = 3;".to_string()],
                    context_before: vec!["let a = 1;".to_string()],
                    context_after: vec!["let c = 4;".to_string()],
                    landmark: None,
                }),
                body: "why 3?".to_string(),
                created_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                updated_by: human("wez"),
                resolved: false,
                resolved_by: None,
                resolved_at: None,
                deleted: false,
                deleted_by: None,
                deleted_at: None,
                disposition: None,
                confidence: None,
                origin: None,
                synced: None,
                number: Some(wiff_core::record::CommentNumber(1)),
                created_seq: Seq(2),
                updated_seq: Seq(2),
                changed_seq: Seq(2),
            },
            CommentState {
                id: whole.id,
                author: Author {
                    name: "assistant".to_string(),
                    kind: AuthorKind::Agent,
                },
                target: CommentTarget::File {
                    file: "added.txt".to_string(),
                },
                version: VersionNumber(0),
                anchor: None,
                body: "needs a newline".to_string(),
                created_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                updated_by: Author {
                    name: "assistant".to_string(),
                    kind: AuthorKind::Agent,
                },
                resolved: false,
                resolved_by: None,
                resolved_at: None,
                deleted: false,
                deleted_by: None,
                deleted_at: None,
                disposition: None,
                confidence: None,
                origin: None,
                synced: None,
                number: Some(wiff_core::record::CommentNumber(2)),
                created_seq: Seq(3),
                updated_seq: Seq(3),
                changed_seq: Seq(3),
            },
            CommentState {
                id: overall.id,
                author: human("wez"),
                target: CommentTarget::Review,
                version: VersionNumber(0),
                anchor: None,
                body: "looks good".to_string(),
                created_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                updated_by: human("wez"),
                resolved: false,
                resolved_by: None,
                resolved_at: None,
                deleted: false,
                deleted_by: None,
                deleted_at: None,
                disposition: None,
                confidence: None,
                origin: None,
                synced: None,
                number: Some(wiff_core::record::CommentNumber(3)),
                created_seq: Seq(4),
                updated_seq: Seq(4),
                changed_seq: Seq(4),
            },
        ]
    );
}

#[test]
fn a_line_range_anchors_across_multiple_lines() {
    let (_base, mut log) = session();
    let added = DraftComment {
        author: human("dev"),
        target: lines_target("added.txt", 1, 2),
        body: "both lines".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(
        added.anchor,
        Some(Anchor {
            snippet: vec!["first".to_string(), "second".to_string()],
            context_before: vec![],
            context_after: vec![],
            landmark: Some(wiff_core::record::Landmark {
                definition: "first".to_string(),
                relation: wiff_core::record::LandmarkRelation::OnDefinition,
                offset: 0,
            }),
        })
    );
}

#[test]
fn a_line_beyond_the_captured_window_is_recorded_without_an_anchor() {
    let (_base, mut log) = session();
    let added = DraftComment {
        author: human("wez"),
        target: lines_target("src/main.rs", 100, 100),
        body: "look here for context".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(added.anchor, None);

    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    wince::assert_eq!(
        normalize(state.comments),
        vec![CommentState {
            id: added.id,
            author: human("wez"),
            target: lines_target("src/main.rs", 100, 100),
            version: VersionNumber(0),
            anchor: None,
            body: "look here for context".to_string(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            updated_by: human("wez"),
            resolved: false,
            resolved_by: None,
            resolved_at: None,
            deleted: false,
            deleted_by: None,
            deleted_at: None,
            disposition: None,
            confidence: None,
            origin: None,
            synced: None,
            number: Some(wiff_core::record::CommentNumber(1)),
            created_seq: Seq(2),
            updated_seq: Seq(2),
            changed_seq: Seq(2),
        }]
    );
}

#[test]
fn resolving_and_withdrawing_comments_folds_to_current_state() {
    let (_base, mut log) = session();
    let keep = DraftComment {
        author: human("wez"),
        target: CommentTarget::File {
            file: "added.txt".to_string(),
        },
        body: "needs a newline".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    let gone = DraftComment {
        author: human("wez"),
        target: CommentTarget::Review,
        body: "never mind".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();

    // Resolve then reopen the kept comment; its state reflects the last write.
    set_resolved(&mut log, keep.id, true, human("wez"), LockWait::Block).unwrap();
    set_resolved(&mut log, keep.id, false, human("wez"), LockWait::Block).unwrap();
    delete_comment(&mut log, gone.id, human("wez"), LockWait::Block).unwrap();

    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    wince::assert_eq!(
        normalize(state.comments),
        vec![
            CommentState {
                id: keep.id,
                author: human("wez"),
                target: CommentTarget::File {
                    file: "added.txt".to_string(),
                },
                version: VersionNumber(0),
                anchor: None,
                body: "needs a newline".to_string(),
                created_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                updated_by: human("wez"),
                resolved: false,
                resolved_by: Some(human("wez")),
                resolved_at: Some(OffsetDateTime::UNIX_EPOCH),
                deleted: false,
                deleted_by: None,
                deleted_at: None,
                disposition: None,
                confidence: None,
                origin: None,
                synced: None,
                number: Some(wiff_core::record::CommentNumber(1)),
                created_seq: Seq(2),
                updated_seq: Seq(5),
                changed_seq: Seq(5),
            },
            CommentState {
                id: gone.id,
                author: human("wez"),
                target: CommentTarget::Review,
                version: VersionNumber(0),
                anchor: None,
                body: "never mind".to_string(),
                created_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                updated_by: human("wez"),
                resolved: false,
                resolved_by: None,
                resolved_at: None,
                deleted: true,
                deleted_by: Some(human("wez")),
                deleted_at: Some(OffsetDateTime::UNIX_EPOCH),
                disposition: None,
                confidence: None,
                origin: None,
                synced: None,
                number: Some(wiff_core::record::CommentNumber(2)),
                created_seq: Seq(3),
                updated_seq: Seq(6),
                changed_seq: Seq(6),
            },
        ]
    );
}

#[test]
fn setting_a_verdict_records_it_and_folds_it_onto_the_comment() {
    let (_base, mut log) = session();
    let added = DraftComment {
        author: human("wez"),
        target: CommentTarget::Review,
        body: "needs work".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    set_disposition(
        &mut log,
        added.id,
        Some(Disposition::RequestChanges),
        human("wez"),
        LockWait::Block,
    )
    .unwrap();

    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let folded: Vec<(Author, Option<Disposition>)> = state
        .comments
        .iter()
        .map(|comment| (comment.author.clone(), comment.disposition))
        .collect();
    wince::assert_eq!(
        (folded, state.verdicts),
        (
            vec![(human("wez"), Some(Disposition::RequestChanges))],
            vec![wiff_core::review::ActorVerdict {
                author: human("wez"),
                disposition: Disposition::RequestChanges,
            }],
        )
    );
}

#[test]
fn setting_a_verdict_on_another_authors_comment_is_refused() {
    let (_base, mut log) = session();
    let added = DraftComment {
        author: human("wez"),
        target: CommentTarget::Review,
        body: "mine".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    let error = set_disposition(
        &mut log,
        added.id,
        Some(Disposition::Approve),
        human("dev"),
        LockWait::Block,
    )
    .unwrap_err();
    wince::assert_eq!(matches!(error, Error::ForeignDisposition(_)), true);
    wince::assert_eq!(
        error.to_string(),
        format!(
            "cannot set a verdict on comment {}, which you did not author",
            added.id
        )
    );
}

#[test]
fn mutating_an_unknown_comment_is_an_error() {
    let (_base, mut log) = session();
    let missing = Ulid::generate();
    let resolve_err =
        set_resolved(&mut log, missing, true, human("wez"), LockWait::Block).unwrap_err();
    let delete_err = delete_comment(&mut log, missing, human("wez"), LockWait::Block).unwrap_err();
    wince::assert_eq!(
        resolve_err.to_string(),
        format!("no comment {missing} in this session")
    );
    wince::assert_eq!(
        delete_err.to_string(),
        format!("no comment {missing} in this session")
    );
}

#[test]
fn a_human_may_edit_and_withdraw_an_agents_comment() {
    let (_base, mut log) = session();
    let added = DraftComment {
        author: agent("opus"),
        target: CommentTarget::Review,
        body: "agent take".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    edit_comment(
        &mut log,
        added.id,
        "human reworded it".to_string(),
        human("wez"),
        LockWait::Block,
    )
    .unwrap();
    delete_comment(&mut log, added.id, human("wez"), LockWait::Block).unwrap();

    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let folded: Vec<(Author, String, bool, Author)> = state
        .comments
        .iter()
        .map(|comment| {
            (
                comment.author.clone(),
                comment.body.clone(),
                comment.deleted,
                comment.updated_by.clone(),
            )
        })
        .collect();
    wince::assert_eq!(
        folded,
        vec![(
            agent("opus"),
            "human reworded it".to_string(),
            true,
            human("wez"),
        )]
    );
}

#[test]
fn an_agent_may_edit_and_withdraw_its_own_comment() {
    let (_base, mut log) = session();
    let added = DraftComment {
        author: agent("opus"),
        target: CommentTarget::Review,
        body: "agent take".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    edit_comment(
        &mut log,
        added.id,
        "agent reworded it".to_string(),
        agent("opus"),
        LockWait::Block,
    )
    .unwrap();
    delete_comment(&mut log, added.id, agent("opus"), LockWait::Block).unwrap();

    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let folded: Vec<(String, bool)> = state
        .comments
        .iter()
        .map(|comment| (comment.body.clone(), comment.deleted))
        .collect();
    wince::assert_eq!(folded, vec![("agent reworded it".to_string(), true)]);
}

#[test]
fn an_agent_cannot_edit_or_withdraw_a_comment_it_did_not_author() {
    let (_base, mut log) = session();
    let added = DraftComment {
        author: human("wez"),
        target: CommentTarget::Review,
        body: "human take".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    let edit_err = edit_comment(
        &mut log,
        added.id,
        "agent meddling".to_string(),
        agent("opus"),
        LockWait::Block,
    )
    .unwrap_err();
    let delete_err =
        delete_comment(&mut log, added.id, agent("opus"), LockWait::Block).unwrap_err();

    // A refused mutation must write nothing: the comment is still its original
    // create record, unedited and not withdrawn.
    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let folded: Vec<(String, bool, bool)> = state
        .comments
        .iter()
        .map(|comment| {
            (
                comment.body.clone(),
                comment.deleted,
                comment.updated_seq == comment.created_seq,
            )
        })
        .collect();
    wince::assert_eq!(
        (
            matches!(edit_err, Error::ForeignEdit(_)),
            edit_err.to_string(),
            matches!(delete_err, Error::ForeignDelete(_)),
            delete_err.to_string(),
            folded,
        ),
        (
            true,
            format!(
                "cannot edit comment {}: an agent may only edit its own comments",
                added.id
            ),
            true,
            format!(
                "cannot withdraw comment {}: an agent may only withdraw its own comments",
                added.id
            ),
            vec![("human take".to_string(), false, true)],
        )
    );
}

#[test]
fn editing_a_withdrawn_comment_is_refused() {
    let (_base, mut log) = session();
    let added = DraftComment {
        author: human("wez"),
        target: CommentTarget::Review,
        body: "first take".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    delete_comment(&mut log, added.id, human("wez"), LockWait::Block).unwrap();
    let error = edit_comment(
        &mut log,
        added.id,
        "revised after withdrawal".to_string(),
        human("wez"),
        LockWait::Block,
    )
    .unwrap_err();

    // The tombstone keeps its withdrawn body; the refused edit wrote nothing.
    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let folded: Vec<(String, bool)> = state
        .comments
        .iter()
        .map(|comment| (comment.body.clone(), comment.deleted))
        .collect();
    wince::assert_eq!(
        (
            matches!(error, Error::EditWithdrawn(_)),
            error.to_string(),
            folded,
        ),
        (
            true,
            format!("cannot edit withdrawn comment {}", added.id),
            vec![("first take".to_string(), true)],
        )
    );
}

#[test]
fn a_reply_names_its_parent_and_folds_beneath_it() {
    let (_base, mut log) = session();
    let root = DraftComment {
        author: human("wez"),
        target: CommentTarget::Review,
        body: "why 3?".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    let reply = DraftComment {
        author: human("dev"),
        target: CommentTarget::Comment { id: root.id },
        body: "it is the bound".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    wince::assert_eq!(reply.anchor, None);

    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let threaded: Vec<(Ulid, Option<Ulid>, CommentTarget)> = state
        .comments
        .iter()
        .map(|comment| (comment.id, comment.reply_to(), comment.target.clone()))
        .collect();
    wince::assert_eq!(
        threaded,
        vec![
            (root.id, None, CommentTarget::Review),
            (
                reply.id,
                Some(root.id),
                CommentTarget::Comment { id: root.id }
            ),
        ]
    );
}

#[test]
fn a_reply_to_an_unknown_comment_is_rejected_before_it_corrupts_the_session() {
    // Fold treats a reply to an unknown id as a corrupt log, so appending one
    // unchecked would make the whole session unreadable. `append` must refuse
    // the reply and leave the log foldable.
    let (_base, mut log) = session();
    let missing = Ulid::generate();
    let error = DraftComment {
        author: human("wez"),
        target: CommentTarget::Comment { id: missing },
        body: "reply to nothing".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap_err();
    wince::assert_eq!(matches!(error, Error::UnknownComment(_)), true);
    wince::assert_eq!(
        error.to_string(),
        format!("no comment {missing} in this session")
    );

    // The refused reply never reached the log, so it still folds cleanly.
    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    wince::assert_eq!(state.comments, Vec::<CommentState>::new());
}

#[test]
fn a_reply_to_a_withdrawn_comment_is_refused_at_authoring() {
    // Authoring a fresh reply to an already-withdrawn comment is refused locally;
    // a sync from another actor may still fold a reply under a parent withdrawn
    // after the reply was written, but a local author sees the tombstone and is
    // stopped before adding an orphaned comment.
    let (_base, mut log) = session();
    let root = DraftComment {
        author: human("wez"),
        target: CommentTarget::Review,
        body: "why 3?".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap();
    delete_comment(&mut log, root.id, human("wez"), LockWait::Block).unwrap();

    let error = DraftComment {
        author: human("dev"),
        target: CommentTarget::Comment { id: root.id },
        body: "too late".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap_err();
    wince::assert_eq!(matches!(error, Error::WithdrawnComment(_)), true);
    wince::assert_eq!(
        error.to_string(),
        format!("cannot reply to withdrawn comment {}", root.id)
    );

    // The refused reply never reached the log; only the withdrawn root remains.
    let state = fold(&read_records(log.path()).unwrap()).unwrap();
    let ids: Vec<(Ulid, bool)> = state
        .comments
        .iter()
        .map(|comment| (comment.id, comment.deleted))
        .collect();
    wince::assert_eq!(ids, vec![(root.id, true)]);
}

#[test]
fn capturing_draft_anchors_fills_a_line_range_comment_authored_without_one() {
    // A comment drafted in the TUI is buffered without an anchor. Capturing the
    // batch fills the line-range comment from its version's diff and leaves the
    // review-level comment, which has no lines to anchor, untouched.
    let (_base, log) = session();
    let mut drafts = vec![
        RecordBody::CommentEvent(draft_create(
            human("wez"),
            lines_target("src/main.rs", 2, 2),
            VersionNumber(0),
            None,
            "why 3?".to_string(),
        )),
        RecordBody::CommentEvent(draft_create(
            human("wez"),
            CommentTarget::Review,
            VersionNumber(0),
            None,
            "looks good".to_string(),
        )),
        RecordBody::CommentEvent(draft_create(
            human("wez"),
            lines_target("src/main.rs", 40, 40),
            VersionNumber(0),
            None,
            "beyond the window".to_string(),
        )),
        RecordBody::CommentEvent(draft_create(
            human("wez"),
            lines_target("nope.rs", 1, 1),
            VersionNumber(0),
            None,
            "not in the diff".to_string(),
        )),
    ];
    let failures =
        capture_draft_anchors(&log, &mut drafts, &wiff_diff::SectionMatchers::builtins());
    let errors: Vec<String> = failures.errors.iter().map(ToString::to_string).collect();

    // The in-window line comment gains its snippet; the review comment and the
    // out-of-window line comment stay bare locators without error; only the
    // comment on a file absent from the diff is counted and reported as a
    // failure.
    let anchors: Vec<Option<Anchor>> = drafts
        .iter()
        .map(|draft| match draft {
            RecordBody::CommentEvent(CommentEvent {
                kind: CommentEventKind::Create(create),
                ..
            }) => create.anchor.clone(),
            other => panic!("expected a create event, got {other:?}"),
        })
        .collect();
    wince::assert_eq!(
        anchors,
        vec![
            Some(Anchor {
                snippet: vec!["let b = 3;".to_string()],
                context_before: vec!["let a = 1;".to_string()],
                context_after: vec!["let c = 4;".to_string()],
                landmark: None,
            }),
            None,
            None,
            None,
        ]
    );
    wince::assert_eq!(failures.unanchored, 1);
    wince::assert_eq!(
        errors,
        vec!["cannot anchor comment: nope.rs is not part of diff v0".to_string()]
    );
}

#[test]
fn capturing_draft_anchors_reports_one_fault_per_damage_across_drafts() {
    // Two drafts share a version whose diff cannot be read, and two more share a
    // file absent from a readable version's diff. Each fault is reported once,
    // however many comments it leaves unanchored, while every affected comment
    // is counted.
    let (_base, log) = session();

    // v0 is the only captured version, so reading any other version's diff fails.
    let unread_version = VersionNumber(7);

    let mut drafts = vec![
        RecordBody::CommentEvent(draft_create(
            human("wez"),
            lines_target("src/main.rs", 2, 2),
            unread_version,
            None,
            "first against the unread diff".to_string(),
        )),
        RecordBody::CommentEvent(draft_create(
            human("wez"),
            lines_target("src/main.rs", 3, 3),
            unread_version,
            None,
            "second against the unread diff".to_string(),
        )),
        RecordBody::CommentEvent(draft_create(
            human("wez"),
            lines_target("nope.rs", 1, 1),
            VersionNumber(0),
            None,
            "first on the absent file".to_string(),
        )),
        RecordBody::CommentEvent(draft_create(
            human("wez"),
            lines_target("nope.rs", 2, 2),
            VersionNumber(0),
            None,
            "second on the absent file".to_string(),
        )),
    ];
    let failures =
        capture_draft_anchors(&log, &mut drafts, &wiff_diff::SectionMatchers::builtins());
    let sideband = log.sideband_dir().display().to_string();
    let errors: Vec<String> = failures
        .errors
        .iter()
        .map(|err| err.to_string().replace(&sideband, "TMPDIR"))
        .collect();

    // No draft gained an anchor.
    let anchors: Vec<Option<Anchor>> = drafts
        .iter()
        .map(|draft| match draft {
            RecordBody::CommentEvent(CommentEvent {
                kind: CommentEventKind::Create(create),
                ..
            }) => create.anchor.clone(),
            other => panic!("expected a create event, got {other:?}"),
        })
        .collect();
    wince::assert_eq!(anchors, vec![None, None, None, None]);

    // All four comments are counted, but the two shared faults report once each.
    wince::assert_eq!(failures.unanchored, 4);
    wince::assert_eq!(
        errors,
        vec![
            "io error at TMPDIR/v7.diff: No such file or directory (os error 2)".to_string(),
            "cannot anchor comment: nope.rs is not part of diff v0".to_string(),
        ]
    );
}

#[test]
fn a_file_outside_the_diff_cannot_be_anchored() {
    let (_base, mut log) = session();
    let error = DraftComment {
        author: human("wez"),
        target: lines_target("nope.rs", 1, 1),
        body: "nowhere".to_string(),
        disposition: None,
    }
    .append(
        &mut log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap_err();
    wince::assert_eq!(matches!(error, Error::Anchor(_)), true);
    wince::snapshot_display!(
        error,
        "cannot anchor comment: nope.rs is not part of diff v0"
    );
}

/// Appends a review comment by `author` and returns its id.
fn add_review_comment(log: &mut SessionLog, author: Author, body: &str) -> Ulid {
    DraftComment {
        author,
        target: CommentTarget::Review,
        body: body.to_string(),
        disposition: None,
    }
    .append(
        log,
        LockWait::Block,
        &wiff_diff::SectionMatchers::builtins(),
    )
    .unwrap()
    .id
}

/// Returns the bodies of the records `log` holds.
fn bodies(log: &SessionLog) -> Vec<RecordBody> {
    read_records(log.path())
        .unwrap()
        .into_iter()
        .map(|record| record.body)
        .collect()
}

#[test]
fn a_batch_naming_an_unknown_comment_changes_nothing() {
    let (_base, mut log) = session();
    let known = add_review_comment(&mut log, human("wez"), "known");
    let missing = Ulid::from_string("0000000000000000000000000Z").unwrap();
    let before = bodies(&log);
    let error = set_resolved_many(
        &mut log,
        &[known, missing],
        true,
        human("wez"),
        LockWait::Block,
    )
    .unwrap_err();
    wince::assert_eq!(
        error.to_string(),
        "no comment 0000000000000000000000000Z in this session; nothing was changed".to_string()
    );
    let Error::BatchRefused(refused) = error else {
        panic!("expected a refused batch, got {error:?}");
    };
    wince::assert_eq!(
        refused,
        vec![RefusedComment {
            id: missing,
            reason: Refusal::Unknown,
        }]
    );
    wince::assert_eq!(bodies(&log), before);
}

#[test]
fn an_agent_batch_withdrawal_of_another_authors_comment_changes_nothing() {
    let (_base, mut log) = session();
    let own = add_review_comment(&mut log, agent("opus"), "mine");
    let foreign = add_review_comment(&mut log, human("wez"), "theirs");
    let before = bodies(&log);
    let error =
        delete_comments(&mut log, &[own, foreign], agent("opus"), LockWait::Block).unwrap_err();
    wince::assert_eq!(
        error.to_string(),
        format!(
            "cannot withdraw comment {foreign}: an agent may only withdraw its own comments; \
             nothing was changed"
        )
    );
    wince::assert_eq!(bodies(&log), before);
}

#[test]
fn a_batch_naming_a_comment_twice_changes_it_once() {
    let (_base, mut log) = session();
    let id = add_review_comment(&mut log, human("wez"), "once");
    let mut expected = bodies(&log);
    let changed =
        set_resolved_many(&mut log, &[id, id], true, human("wez"), LockWait::Block).unwrap();
    wince::assert_eq!(
        changed.iter().map(|comment| comment.id).collect::<Vec<_>>(),
        vec![id]
    );
    expected.push(resolve_event(id, human("wez"), true));
    wince::assert_eq!(bodies(&log), expected);
}

#[test]
fn a_valid_batch_appends_one_event_per_comment() {
    let (_base, mut log) = session();
    let first = add_review_comment(&mut log, human("wez"), "first");
    let second = add_review_comment(&mut log, human("wez"), "second");
    let mut expected = bodies(&log);
    set_resolved_many(
        &mut log,
        &[second, first],
        true,
        human("wez"),
        LockWait::Block,
    )
    .unwrap();
    expected.push(resolve_event(second, human("wez"), true));
    expected.push(resolve_event(first, human("wez"), true));
    let after_resolve = expected.clone();
    wince::assert_eq!(bodies(&log), after_resolve);
    delete_comments(&mut log, &[first, second], human("wez"), LockWait::Block).unwrap();
    expected.push(delete_event(first, human("wez")));
    expected.push(delete_event(second, human("wez")));
    wince::assert_eq!(bodies(&log), expected);
}
