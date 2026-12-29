//! Chooses which comments of a review to show.
//!
//! An agent driving a review often needs only part of it: comments that are
//! open, comments by one author, comments on one file, or comments changed
//! since its last read.

use std::collections::HashSet;

use clap::ValueEnum;
use ulid::Ulid;
use wiff_core::record::{CommentRef, CommentTarget, Seq};
use wiff_core::review::{CommentState, ReviewState, threads};

use super::{VisibleThread, visible_threads};

/// Which comments to show by their resolved state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum StatusFilter {
    /// Unresolved comments only.
    Open,
    /// Resolved comments only.
    Resolved,
    /// Every comment, open or resolved.
    #[default]
    All,
}

/// Selects comments of a review. Each set selector narrows the selection.
///
/// The selection is per comment, not per thread: a reply can be selected while
/// its root is not. The root is then still returned, as the head of its thread,
/// and replies that were not selected are left out.
///
/// A withdrawn comment is never selected on its own account, except under
/// [`since_seq`](Self::since_seq) when it existed at that point and was
/// withdrawn after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommentFilter {
    /// Selects comments by resolved state.
    pub status: StatusFilter,
    /// Selects comments whose author has this name, whatever their kind.
    pub author: Option<String>,
    /// Selects every comment in a thread where an author of this name took
    /// part, including a withdrawn comment.
    pub participant: Option<String>,
    /// Selects comments on the file at exactly this path. A reply counts as
    /// being on the file of the root comment it belongs to.
    pub file: Option<String>,
    /// Selects only the named comments, when not empty.
    pub ids: Vec<CommentRef>,
    /// Selects comments created or changed after this sequence number, by
    /// their [`changed_seq`](CommentState::changed_seq). A comment withdrawn
    /// after this point is included only if it was already created by this
    /// point: the caller saw it before, so the withdrawal is new
    /// information. A comment created and withdrawn after this point is
    /// left out entirely.
    pub since_seq: Option<Seq>,
}

impl CommentFilter {
    /// Returns the threads of `state` that hold a selected comment, each with
    /// its root and its selected replies, in the order the roots were created.
    /// When the selector is empty, returns exactly the threads a full render
    /// shows. Fails when [`ids`](Self::ids) names a comment `state` does not
    /// have, naming every such reference.
    pub(super) fn select<'a>(
        &self,
        state: &'a ReviewState,
    ) -> anyhow::Result<Vec<VisibleThread<'a>>> {
        let ids = self.resolve_ids(state)?;
        if self.is_empty() {
            return Ok(visible_threads(state));
        }
        // Walk every thread rather than only the visible ones: under
        // `since_seq` a withdrawn reply, or a thread whose comments are all
        // withdrawn, can still hold a selected comment.
        let selected = threads(&state.comments)
            .into_iter()
            .filter(|thread| self.thread_matches(thread.root, &thread.replies))
            .filter_map(|thread| {
                let replies: Vec<&CommentState> = thread
                    .replies
                    .into_iter()
                    .filter(|reply| self.comment_matches(reply, &ids))
                    .collect();
                (self.comment_matches(thread.root, &ids) || !replies.is_empty()).then_some(
                    VisibleThread {
                        root: thread.root,
                        replies,
                    },
                )
            })
            .collect();
        Ok(selected)
    }

    /// Whether all selectors are unset.
    fn is_empty(&self) -> bool {
        self.status == StatusFilter::All
            && self.author.is_none()
            && self.participant.is_none()
            && self.file.is_none()
            && self.ids.is_empty()
            && self.since_seq.is_none()
    }

    /// Resolves [`ids`](Self::ids) to the ids of comments in `state`, failing
    /// with one error that names every reference whose comment is missing from
    /// `state`.
    fn resolve_ids(&self, state: &ReviewState) -> anyhow::Result<HashSet<Ulid>> {
        let mut ids = HashSet::new();
        let mut unknown = Vec::new();
        for &reference in &self.ids {
            match state
                .resolve_ref(reference)
                .ok()
                .filter(|id| state.comments.iter().any(|comment| comment.id == *id))
            {
                Some(id) => {
                    ids.insert(id);
                }
                None => unknown.push(match reference {
                    CommentRef::Number(number) => number.to_string(),
                    CommentRef::Ulid(id) => id.to_string(),
                }),
            }
        }
        if !unknown.is_empty() {
            anyhow::bail!("no comment {} in this session", unknown.join(", "));
        }
        Ok(ids)
    }

    /// Whether the thread headed by `root` passes the selectors that apply to
    /// a whole thread: [`participant`](Self::participant) and
    /// [`file`](Self::file).
    fn thread_matches(&self, root: &CommentState, replies: &[&CommentState]) -> bool {
        let participant = self.participant.as_deref().is_none_or(|name| {
            std::iter::once(root)
                .chain(replies.iter().copied())
                .any(|comment| comment.author.name == name)
        });
        let file = self.file.as_deref().is_none_or(|path| match &root.target {
            CommentTarget::Lines { file, .. } | CommentTarget::File { file } => file == path,
            CommentTarget::Review | CommentTarget::Comment { .. } => false,
        });
        participant && file
    }

    /// Whether `comment` passes the selectors that apply to a comment:
    /// [`status`](Self::status), [`author`](Self::author),
    /// [`since_seq`](Self::since_seq) and [`ids`](Self::ids), given `ids`
    /// resolved against the review.
    fn comment_matches(&self, comment: &CommentState, ids: &HashSet<Ulid>) -> bool {
        let current = match self.since_seq {
            Some(since) => {
                comment.changed_seq > since && (!comment.deleted || comment.created_seq <= since)
            }
            None => !comment.deleted,
        };
        let status = match self.status {
            StatusFilter::Open => !comment.resolved,
            StatusFilter::Resolved => comment.resolved,
            StatusFilter::All => true,
        };
        let author = self
            .author
            .as_deref()
            .is_none_or(|name| comment.author.name == name);
        let id = self.ids.is_empty() || ids.contains(&comment.id);
        current && status && author && id
    }
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;
    use wiff_core::record::{AuthorKind, CommentNumber, CommentRef, CommentTarget, Seq};
    use wiff_core::review::{CommentState, ReviewState};

    use super::{CommentFilter, StatusFilter};
    use crate::render::fixture::{author, comment, state, ulid};
    use crate::render::{VisibleThread, visible_threads};

    /// Returns one line per thread: the root's number, then the numbers of
    /// its replies.
    fn outline(threads: &[VisibleThread<'_>]) -> Vec<String> {
        threads
            .iter()
            .map(|thread| {
                let mut line = label(thread.root);
                if !thread.replies.is_empty() {
                    let replies: Vec<String> = thread.replies.iter().copied().map(label).collect();
                    line.push_str(": ");
                    line.push_str(&replies.join(", "));
                }
                line
            })
            .collect()
    }

    fn label(comment: &CommentState) -> String {
        let number = comment.number.expect("a folded comment has a number");
        if comment.deleted {
            format!("{number} [withdrawn]")
        } else {
            number.to_string()
        }
    }

    fn select(state: &ReviewState, filter: CommentFilter) -> Vec<String> {
        outline(&filter.select(state).unwrap())
    }

    /// Returns the fixture with reply #7 withdrawn at seq 12. Its root, #5,
    /// was already withdrawn at seq 8.
    fn state_with_withdrawn_reply() -> ReviewState {
        let mut state = state();
        let reply = state
            .comments
            .iter_mut()
            .find(|comment| comment.number == Some(CommentNumber(7)))
            .unwrap();
        reply.deleted = true;
        reply.deleted_by = Some(reply.author.clone());
        reply.deleted_at = Some(OffsetDateTime::UNIX_EPOCH);
        reply.updated_seq = Seq(12);
        reply.changed_seq = Seq(12);
        state.last_seq = Seq(12);
        state
    }

    #[test]
    fn the_empty_filter_selects_exactly_the_visible_threads() {
        let state = state();
        let selected = select(&state, CommentFilter::default());
        wince::assert_eq!(selected, outline(&visible_threads(&state)));
        wince::assert_eq!(
            selected,
            vec!["#1: #6", "#2", "#3", "#4", "#5 [withdrawn]: #7"]
        );
    }

    #[test]
    fn status_selects_by_resolved_state() {
        let state = state();
        let open = select(
            &state,
            CommentFilter {
                status: StatusFilter::Open,
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(open, vec!["#1: #6", "#3", "#4", "#5 [withdrawn]: #7"]);
        let resolved = select(
            &state,
            CommentFilter {
                status: StatusFilter::Resolved,
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(resolved, vec!["#2"]);
    }

    #[test]
    fn an_open_reply_keeps_its_resolved_root() {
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
        state.comments[7].number = Some(CommentNumber(8));
        let open = select(
            &state,
            CommentFilter {
                status: StatusFilter::Open,
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(
            open,
            vec!["#1: #6", "#2: #8", "#3", "#4", "#5 [withdrawn]: #7"]
        );
    }

    #[test]
    fn author_selects_by_name() {
        let selected = select(
            &state(),
            CommentFilter {
                author: Some("dev".to_string()),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(selected, vec!["#4", "#5 [withdrawn]: #7"]);
    }

    #[test]
    fn participant_selects_a_whole_thread_through_a_reply() {
        let selected = select(
            &state(),
            CommentFilter {
                participant: Some("opus".to_string()),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(selected, vec!["#1: #6"]);
    }

    #[test]
    fn file_selects_replies_by_their_roots_file() {
        let main = select(
            &state(),
            CommentFilter {
                file: Some("main.rs".to_string()),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(main, vec!["#1: #6", "#2", "#5 [withdrawn]: #7"]);
        let other = select(
            &state(),
            CommentFilter {
                file: Some("other.rs".to_string()),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(other, vec!["#4"]);
    }

    #[test]
    fn ids_select_by_number_and_by_ulid() {
        let selected = select(
            &state(),
            CommentFilter {
                ids: vec![
                    CommentRef::Number(CommentNumber(6)),
                    CommentRef::Ulid(ulid("00000000000000000000000002")),
                ],
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(selected, vec!["#1: #6", "#2"]);
    }

    #[test]
    fn an_unknown_id_is_an_error() {
        let error = |ids: Vec<CommentRef>| {
            CommentFilter {
                ids,
                ..CommentFilter::default()
            }
            .select(&state())
            .err()
            .expect("an unknown id fails")
            .to_string()
        };
        wince::assert_eq!(
            error(vec![CommentRef::Number(CommentNumber(99))]),
            "no comment #99 in this session"
        );
        wince::assert_eq!(
            error(vec![CommentRef::Ulid(ulid("0000000000000000000000000Z"))]),
            "no comment 0000000000000000000000000Z in this session"
        );
        wince::assert_eq!(
            error(vec![
                CommentRef::Number(CommentNumber(99)),
                CommentRef::Number(CommentNumber(1)),
                CommentRef::Ulid(ulid("0000000000000000000000000Z")),
            ]),
            "no comment #99, 0000000000000000000000000Z in this session"
        );
    }

    #[test]
    fn selectors_combine() {
        let selected = select(
            &state(),
            CommentFilter {
                status: StatusFilter::Open,
                author: Some("wez".to_string()),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(selected, vec!["#1", "#3"]);
    }

    #[test]
    fn since_seq_ignores_a_reanchor() {
        let mut state = state();
        // A reanchor of #1 at seq 12 advances only its `updated_seq`.
        state.comments[0].updated_seq = Seq(12);
        state.last_seq = Seq(12);
        let after_11 = select(
            &state,
            CommentFilter {
                since_seq: Some(Seq(11)),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(after_11, Vec::<String>::new());
        let after_9 = select(
            &state,
            CommentFilter {
                since_seq: Some(Seq(9)),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(after_9, vec!["#1: #6", "#5 [withdrawn]: #7"]);
    }

    #[test]
    fn since_seq_selects_a_comment_withdrawn_after_it() {
        // Root #5 was created at 7 and withdrawn at 8. Reply #7 was created at
        // 11 and withdrawn at 12.
        let state = state_with_withdrawn_reply();
        let after_11 = select(
            &state,
            CommentFilter {
                since_seq: Some(Seq(11)),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(after_11, vec!["#5 [withdrawn]: #7 [withdrawn]"]);
        let after_7 = select(
            &state,
            CommentFilter {
                since_seq: Some(Seq(7)),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(after_7, vec!["#1: #6", "#2", "#5 [withdrawn]"]);
    }

    #[test]
    fn since_seq_skips_a_comment_created_and_withdrawn_after_it() {
        let after_6 = select(
            &state_with_withdrawn_reply(),
            CommentFilter {
                since_seq: Some(Seq(6)),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(after_6, vec!["#1: #6", "#2"]);
    }

    #[test]
    fn since_seq_keeps_a_root_created_and_withdrawn_after_it_for_a_live_reply() {
        let after_6 = select(
            &state(),
            CommentFilter {
                since_seq: Some(Seq(6)),
                ..CommentFilter::default()
            },
        );
        wince::assert_eq!(after_6, vec!["#1: #6", "#2", "#5 [withdrawn]: #7"]);
    }
}
