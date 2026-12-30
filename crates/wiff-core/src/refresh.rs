//! Capturing a new diff version into a session and rebasing its comments.
//!
//! A refresh appends the freshly captured diff as the next version, then moves
//! every live line-range comment forward onto it via the [`rebase`](crate::rebase)
//! engine, recording each move as an append-only re-anchor event. The whole
//! sequence is written under one held lock so the new version and its rebased
//! comments land together.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;

use wiff_diff::parse::parse;
use wiff_diff::{Diff, SectionMatchers};

use crate::capture::write_diff_version;
use crate::comment::reanchor_event;
use crate::error::{Error, Result};
use crate::hash::SidebandHash;
use crate::rebase::rebase_line_comment;
use crate::record::{
    Author, CommentReanchor, Confidence, DiffVersionRecord, Record, RevisionId, VersionNumber,
};
use crate::review::{ReviewState, fold};
use crate::session::{LockWait, SessionLock, SessionLog};
use crate::source::{CapturedDiff, capture_explore};

/// A tally of a refresh: the version it captured and how its comments fared.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RefreshOutcome {
    /// The number of the newly captured version.
    pub version: VersionNumber,
    /// Comments that moved to unchanged code.
    pub exact: usize,
    /// Comments relocated to their captured snippet elsewhere.
    pub approximate: usize,
    /// Comments repositioned by tracing the shared base when their reviewed
    /// content itself was gone.
    pub relocated: usize,
    /// Comments whose reviewed code could not be located.
    pub outdated: usize,
    /// The base commit that shifted since the prior version, present only when a
    /// base not anchored to the tip resolved to a different commit.
    pub base_shift: Option<BaseShift>,
}

/// A base that resolved to a different commit than the prior version was
/// captured against, meaning the review's starting point moved independently of
/// the reviewer's own commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseShift {
    /// The base the prior version was captured against.
    pub from: RevisionId,
    /// The base the new version was captured against.
    pub to: RevisionId,
}

/// The base move to report for this capture against the `prior` version, if any.
/// A base anchored to the tip under review is expected to move as the tip
/// advances, so a shift is left unremarked when either base was tip-anchored;
/// a tip-anchored prior base was never a stable starting point, and switching
/// the ruleset to or from one is a config change rather than an upstream move.
/// Otherwise a base resolving to a commit other than the prior version's is a
/// genuine move of the starting point.
fn base_shift(prior: &DiffVersionRecord, captured: &CapturedDiff) -> Option<BaseShift> {
    if prior.base_tip_relative || captured.base_tip_relative {
        return None;
    }
    let (from, to) = (
        prior.base_revision.as_ref()?,
        captured.base_revision.as_ref()?,
    );
    if from == to {
        return None;
    }
    Some(BaseShift {
        from: from.clone(),
        to: to.clone(),
    })
}

/// Capture `captured` as the session's next diff version and rebase its comments
/// onto it. Returns `None` when the diff is identical to the current version, so
/// nothing is captured.
pub fn refresh_session(
    log: &mut SessionLog,
    captured: &CapturedDiff,
    author: Author,
    wait: LockWait,
    sections: &SectionMatchers,
) -> Result<Option<RefreshOutcome>> {
    refresh_session_with(log, author, wait, sections, |_state| Ok(captured.clone()))
}

/// Capture the diff `capture` produces as the session's next version and rebase
/// its comments onto it, like [`refresh_session`], but with the diff computed
/// under the held session lock from the freshly folded [`ReviewState`]. A
/// capture whose content depends on the current state, such as an explore review
/// whose reviewed file set lives in its latest version, must read that state
/// atomically with the append it produces, or a concurrent writer's version is
/// lost. Returns `None` when the captured diff matches the current version.
pub fn refresh_session_with<F>(
    log: &mut SessionLog,
    author: Author,
    wait: LockWait,
    sections: &SectionMatchers,
    capture: F,
) -> Result<Option<RefreshOutcome>>
where
    F: FnOnce(&ReviewState) -> Result<CapturedDiff>,
{
    let (mut lock, records) = log.lock_and_sync(wait)?;
    refresh_locked(log, &mut lock, &records, author, sections, capture)
}

/// Capture and rebase like [`refresh_session_with`], under a `lock` that is
/// already held by the caller. `records` must be the records synced when that
/// lock was taken, so that the fold sees every version and comment already in
/// the log.
pub(crate) fn refresh_locked<F>(
    log: &mut SessionLog,
    lock: &mut SessionLock,
    records: &[Record],
    author: Author,
    sections: &SectionMatchers,
    capture: F,
) -> Result<Option<RefreshOutcome>>
where
    F: FnOnce(&ReviewState) -> Result<CapturedDiff>,
{
    let state = fold(records)?;
    let captured = capture(&state)?;
    let latest = state.latest_version().ok_or(Error::NoDiffVersion)?;
    if latest.diff_hash == SidebandHash::of(captured.text.as_bytes()) {
        return Ok(None);
    }
    let number = latest.number.next();
    let base_shift = base_shift(latest, &captured);
    let new_diff = parse(&captured.text)?;

    write_diff_version(
        log,
        lock,
        number,
        &captured.text,
        captured.base_revision.clone(),
        captured.base_tip_relative,
        captured.head_revision.clone(),
    )?;

    // Comments authored against the same version share a parsed old diff.
    let mut old_diffs: HashMap<VersionNumber, Diff> = HashMap::new();
    let mut outcome = RefreshOutcome {
        version: number,
        base_shift,
        ..Default::default()
    };
    for comment in &state.comments {
        if comment.deleted {
            continue;
        }
        let old_diff = match old_diffs.entry(comment.version) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let text = log.read_diff(comment.version)?;
                entry.insert(parse(&text)?)
            }
        };
        let Some(rebased) = rebase_line_comment(
            &comment.target,
            comment.anchor.as_ref(),
            old_diff,
            &new_diff,
            sections,
        ) else {
            continue;
        };
        match rebased.confidence {
            Confidence::Exact => outcome.exact += 1,
            Confidence::Approximate => outcome.approximate += 1,
            Confidence::Relocated => outcome.relocated += 1,
            Confidence::Outdated => outcome.outdated += 1,
        }
        log.append(
            lock,
            reanchor_event(
                comment.id,
                author.clone(),
                CommentReanchor {
                    version: number,
                    target: rebased.target,
                    confidence: rebased.confidence,
                },
            ),
        )?;
    }
    Ok(Some(outcome))
}

/// The after-side paths of `state`'s latest version, the reviewed file set of an
/// explore review: each file is recorded there as an all-context modification.
pub fn explore_file_set(state: &ReviewState) -> Vec<String> {
    state
        .latest_version()
        .map(|version| {
            version
                .files
                .iter()
                .map(|file| file.new_path.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Widen an explore review's file set with `requested` and capture the result as
/// the session's next version, rebasing comments onto it. The current file set
/// is read from the latest version and the union with `requested` captured under
/// the held session lock, so two concurrent widens cannot each drop the other's
/// addition. `root` is the directory the paths are read under. Returns `None`
/// when every requested path is already under review, so nothing changed.
///
/// A requested path that cannot be read as text fails the widen with no version
/// written. A path already under review that has since vanished is tolerated: it
/// drops out of the capture and its comments go outdated.
pub fn widen_explore(
    log: &mut SessionLog,
    root: &Path,
    requested: &[String],
    author: Author,
    wait: LockWait,
    sections: &SectionMatchers,
) -> Result<Option<RefreshOutcome>> {
    refresh_session_with(log, author, wait, sections, |state| {
        capture_widened_explore(state, root, requested)
    })
}

/// Capture the files under review in `state`'s latest version plus `requested`,
/// each read from disk under `root`, as the session's next version. A `state`
/// read earlier may miss files another writer has since added, and this capture
/// would drop them.
///
/// A requested path that cannot be read as text fails the capture. A path
/// already under review that has since vanished drops out of the capture.
pub fn capture_widened_explore(
    state: &ReviewState,
    root: &Path,
    requested: &[String],
) -> Result<CapturedDiff> {
    let mut paths = explore_file_set(state);
    paths.extend(requested.iter().cloned());
    let capture = capture_explore(root, &paths);
    if let Some((path, reason)) = capture
        .skipped
        .iter()
        .find(|(path, _)| requested.contains(path))
    {
        return Err(Error::UnreadablePath {
            path: path.clone(),
            reason: reason.describe().to_string(),
        });
    }
    Ok(capture.captured)
}
