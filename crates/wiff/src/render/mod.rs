//! Rendering a folded [`ReviewState`] for consumption.
//!
//! `wiff render` emits the current review state either as markdown for a human
//! or an agent prompt, or as JSON for programmatic use. Both are derived from
//! the same folded state via [`render`]; the per-format detail lives in the
//! `markdown` and `json` submodules.

mod json;
mod list;
mod markdown;
mod select;

use clap::ValueEnum;
use wiff_core::record::FileSummary;
use wiff_core::review::{CommentState, ReviewState, threads};

pub use self::select::CommentFilter;

/// A thread reduced to the root and replies that should be displayed.
pub(super) struct VisibleThread<'a> {
    /// The root comment that the thread's replies are attached to. It can be
    /// withdrawn: a withdrawn root still heads a thread whose replies are shown.
    pub root: &'a CommentState,
    /// The replies to the root comment, ordered oldest first.
    pub replies: Vec<&'a CommentState>,
}

/// The output format for `wiff render`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// Human- and agent-readable markdown.
    Markdown,
    /// The folded current state as JSON.
    Json,
}

/// Render the comments of `state` that `filter` selects in the requested
/// `format`, leaving out snippets and pointers to them when `no_snippets` is
/// set. Fails when `filter` names a comment `state` does not have.
pub fn render(
    state: &ReviewState,
    format: Format,
    filter: &CommentFilter,
    no_snippets: bool,
) -> anyhow::Result<String> {
    match format {
        Format::Markdown => markdown::render(state, filter, no_snippets),
        Format::Json => json::render(state),
    }
}

/// Render `state`'s comments as a compact, number-first list for `wiff comment
/// list`.
pub fn render_list(state: &ReviewState) -> String {
    list::render(state)
}

/// Returns the threads of `state` that a full render shows, in the order their
/// roots were created, each with its live replies. A thread is shown while its
/// root or any reply under it is live.
fn visible_threads(state: &ReviewState) -> Vec<VisibleThread<'_>> {
    threads(&state.comments)
        .into_iter()
        .filter_map(|thread| {
            let replies: Vec<&CommentState> = thread
                .replies
                .into_iter()
                .filter(|reply| !reply.deleted)
                .collect();
            (!thread.root.deleted || !replies.is_empty()).then_some(VisibleThread {
                root: thread.root,
                replies,
            })
        })
        .collect()
}

/// The visible comments flattened in thread order: each root followed by its
/// live replies. A reply is never emitted without its root, which stays present
/// as a tombstone once withdrawn.
fn live_comments(state: &ReviewState) -> Vec<&CommentState> {
    visible_threads(state)
        .into_iter()
        .flat_map(|thread| std::iter::once(thread.root).chain(thread.replies))
        .collect()
}

/// The files of the latest diff version, or an empty slice when none.
fn latest_files(state: &ReviewState) -> &[FileSummary] {
    state
        .latest_version()
        .map(|version| version.files.as_slice())
        .unwrap_or(&[])
}

#[cfg(test)]
mod fixture {
    use time::OffsetDateTime;
    use ulid::Ulid;
    use wiff_core::record::{
        Anchor, Author, AuthorKind, CommentNumber, CommentTarget, Confidence, Description,
        DiffVersionRecord, Disposition, FORMAT_VERSION, FileSummary, ScmSource, Seq, SessionHeader,
        SourceKind, TipRule, VersionNumber,
    };
    use wiff_core::review::{ActorVerdict, CommentState, DescriptionState, ReviewState};
    use wiff_core::{BaseRuleset, ScmType, SessionId, SidebandHash};
    use wiff_diff::{FileStatus, LineNo, Side};

    pub(super) fn ulid(text: &str) -> Ulid {
        Ulid::from_string(text).unwrap()
    }

    fn session_id(text: &str) -> SessionId {
        text.parse().unwrap()
    }

    fn author(name: &str, kind: AuthorKind) -> Author {
        Author {
            name: name.to_string(),
            kind,
        }
    }

    fn comment(
        id: &str,
        author: Author,
        target: CommentTarget,
        body: &str,
        seq: u64,
    ) -> CommentState {
        CommentState {
            id: ulid(id),
            author: author.clone(),
            target,
            version: VersionNumber(0),
            anchor: None,
            body: body.to_string(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            updated_by: author,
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
            number: None,
            created_seq: Seq(seq),
            updated_seq: Seq(seq),
            changed_seq: Seq(seq),
        }
    }

    /// Assign each comment its review-scoped number the way the fold does: by
    /// the log's append order, which the fold numbers from directly. Append
    /// order matches ascending `created_seq`, so sorting on that here rather
    /// than trusting the input order keeps the numbers faithful to a real fold
    /// even if the fixture's Vec is later reordered.
    fn number_in_order(mut comments: Vec<CommentState>) -> Vec<CommentState> {
        let mut by_creation: Vec<&mut CommentState> = comments.iter_mut().collect();
        by_creation.sort_by_key(|comment| comment.created_seq);
        for (index, comment) in by_creation.into_iter().enumerate() {
            comment.number = Some(CommentNumber(index as u32 + 1));
        }
        comments
    }

    fn lines(file: &str, start: u32, end: u32) -> CommentTarget {
        CommentTarget::Lines {
            file: file.to_string(),
            side: Side::After,
            start_line: LineNo::new(start).unwrap(),
            end_line: LineNo::new(end).unwrap(),
        }
    }

    /// A review state exercising a description, every comment target, an
    /// anchored range, a re-anchored comment, a withdrawn comment, and a
    /// withdrawn root kept visible by a live reply.
    pub(super) fn state() -> ReviewState {
        let mut line = comment(
            "00000000000000000000000001",
            author("wez", AuthorKind::Human),
            lines("main.rs", 2, 2),
            "why 3?",
            2,
        );
        line.anchor = Some(Anchor {
            snippet: vec!["let b = 3;".to_string()],
            context_before: vec!["let a = 1;".to_string()],
            context_after: vec!["let c = 4;".to_string()],
            landmark: None,
        });
        let mut whole = comment(
            "00000000000000000000000002",
            author("assistant", AuthorKind::Agent),
            CommentTarget::File {
                file: "main.rs".to_string(),
            },
            "needs tests",
            3,
        );
        whole.resolved = true;
        whole.resolved_by = Some(author("wez", AuthorKind::Human));
        whole.resolved_at = Some(OffsetDateTime::UNIX_EPOCH);
        whole.updated_by = author("wez", AuthorKind::Human);
        whole.updated_seq = Seq(9);
        whole.changed_seq = Seq(9);
        let mut review = comment(
            "00000000000000000000000003",
            author("wez", AuthorKind::Human),
            CommentTarget::Review,
            "overall solid",
            4,
        );
        review.disposition = Some(Disposition::Approve);
        let reply = comment(
            "00000000000000000000000006",
            author("opus", AuthorKind::Agent),
            CommentTarget::Comment {
                id: ulid("00000000000000000000000001"),
            },
            "3 is the loop bound",
            10,
        );
        let mut shifted = comment(
            "00000000000000000000000004",
            author("dev", AuthorKind::Human),
            lines("other.rs", 5, 6),
            "moved code",
            5,
        );
        shifted.disposition = Some(Disposition::RequestChanges);
        shifted.confidence = Some(Confidence::Approximate);
        // An agent later edited this human's comment, so it is attributed to the
        // agent while its author stays the human. A reanchor alone would leave
        // `updated_by` as the author.
        shifted.updated_by = author("opus", AuthorKind::Agent);
        shifted.updated_seq = Seq(6);
        shifted.changed_seq = Seq(6);
        let mut gone = comment(
            "00000000000000000000000005",
            author("wez", AuthorKind::Human),
            lines("main.rs", 9, 9),
            "never mind",
            7,
        );
        gone.deleted = true;
        gone.deleted_by = Some(author("wez", AuthorKind::Human));
        gone.deleted_at = Some(OffsetDateTime::UNIX_EPOCH);
        gone.updated_seq = Seq(8);
        gone.changed_seq = Seq(8);
        // A live reply under the withdrawn root keeps the thread visible: the
        // root renders as a tombstone so the reply stays reachable.
        let reply_to_gone = comment(
            "00000000000000000000000007",
            author("dev", AuthorKind::Human),
            CommentTarget::Comment {
                id: ulid("00000000000000000000000005"),
            },
            "still relevant though",
            11,
        );

        ReviewState {
            session: SessionHeader {
                id: session_id("000000000"),
                version: FORMAT_VERSION,
                project: "demo".to_string(),
                repo_root: Some("/repos/demo".to_string()),
                cwd: "/repos/demo".to_string(),
                source: SourceKind::Scm(ScmSource {
                    scm: ScmType::Git,
                    base: BaseRuleset::new("ref(name(deadbeef))"),
                    tip: TipRule::WorkingCopy,
                    branch_hint: None,
                }),
                forge: None,
            },
            versions: vec![DiffVersionRecord {
                number: VersionNumber(0),
                diff_hash: SidebandHash::of(b"main.rs"),
                base_revision: None,
                base_tip_relative: false,
                head_revision: None,
                files: vec![FileSummary {
                    old_path: "main.rs".to_string(),
                    new_path: "main.rs".to_string(),
                    status: FileStatus::Modified,
                    hunk_count: 1,
                }],
            }],
            description: Some(DescriptionState {
                content: Description {
                    title: "Tidy the parser".to_string(),
                    body: "Split the lexer out and cover it with tests.".to_string(),
                },
                author: author("wez", AuthorKind::Human),
                updated_at: OffsetDateTime::UNIX_EPOCH,
                origin: None,
                synced_marker: None,
            }),
            comments: number_in_order(vec![
                line,
                whole,
                review,
                shifted,
                gone,
                reply,
                reply_to_gone,
            ]),
            verdicts: vec![
                ActorVerdict {
                    author: author("wez", AuthorKind::Human),
                    disposition: Disposition::Approve,
                },
                ActorVerdict {
                    author: author("dev", AuthorKind::Human),
                    disposition: Disposition::RequestChanges,
                },
            ],
            pushed_verdicts: Vec::new(),
            last_seq: Seq(11),
        }
    }

    /// Returns the same review as [`state`], plus a second comment anchored to
    /// the exact same range and context as the first, and a third anchored to
    /// the same numeric range and content but on the before side, exercising
    /// the distinction between an incidental same-side match and a same-range
    /// match on the opposite side.
    pub(super) fn shared_anchors() -> ReviewState {
        let mut state = state();
        state.comments.push(comment(
            "00000000000000000000000008",
            author("assistant", AuthorKind::Agent),
            lines("main.rs", 2, 2),
            "also why 3?",
            12,
        ));
        state.comments.push(comment(
            "00000000000000000000000009",
            author("dev", AuthorKind::Human),
            CommentTarget::Lines {
                file: "main.rs".to_string(),
                side: Side::Before,
                start_line: LineNo::new(2).unwrap(),
                end_line: LineNo::new(2).unwrap(),
            },
            "why 3 on the before side?",
            13,
        ));
        let first = state
            .comments
            .iter()
            .find(|comment| comment.id == ulid("00000000000000000000000001"))
            .expect("first comment")
            .anchor
            .clone()
            .expect("first comment anchor");
        for id in ["00000000000000000000000008", "00000000000000000000000009"] {
            state
                .comments
                .iter_mut()
                .find(|comment| comment.id == ulid(id))
                .expect("new comment")
                .anchor = Some(first.clone());
        }
        // Number it in append order like the fold does.
        state.comments = number_in_order(state.comments);
        state.last_seq = Seq(13);
        state
    }

    /// Returns the same review as [`state`], plus an open reply #8 at seq 12
    /// under the resolved comment #2.
    pub(super) fn reply_under_resolved_root() -> ReviewState {
        let mut state = state();
        state.comments.push(comment(
            "00000000000000000000000008",
            author("opus", AuthorKind::Agent),
            CommentTarget::Comment {
                id: ulid("00000000000000000000000002"),
            },
            "added them",
            12,
        ));
        state.comments = number_in_order(state.comments);
        state.last_seq = Seq(12);
        state
    }

    /// Returns the same review as [`state`], with reply #7 withdrawn at seq 12.
    pub(super) fn withdrawn_reply() -> ReviewState {
        let mut state = state();
        let reply = state
            .comments
            .iter_mut()
            .find(|comment| comment.id == ulid("00000000000000000000000007"))
            .expect("reply #7");
        reply.deleted = true;
        reply.deleted_by = Some(reply.author.clone());
        reply.deleted_at = Some(OffsetDateTime::UNIX_EPOCH);
        reply.updated_seq = Seq(12);
        reply.changed_seq = Seq(12);
        state.last_seq = Seq(12);
        state
    }
}
