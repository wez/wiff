//! Recapturing a session as part of a `wiff comment` write. An agent reads line
//! numbers from the checkout as it is now, not from the last captured version.

use std::path::PathBuf;

use wiff_core::record::{Author, SourceKind};
use wiff_core::review::ReviewState;
use wiff_core::{
    CapturedDiff, LockWait, RefreshOutcome, SessionLog, capture_widened_explore,
    refresh_session_with,
};
use wiff_diff::SectionMatchers;

use super::refresh::{base_shift_warning, tally};
use super::{explore_root, recapture_diff};

/// Output of a comment command, split by stream.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Printed {
    /// Text for stdout.
    pub out: String,
    /// Text for stderr.
    pub err: String,
}

impl Printed {
    /// Write `out` to stdout and `err` to stderr.
    pub fn emit(&self) {
        print!("{}", self.out);
        eprint!("{}", self.err);
    }
}

/// The file targeted by an explore write via `--file`.
pub(super) struct ExploreTarget {
    /// The file, relative to the review's root.
    pub path: String,
    /// True when the latest version lacks the file.
    pub new: bool,
}

/// How to recapture a session before a write.
pub(super) enum Recapture {
    /// A git or jj capture, taken before the session lock.
    Scm(CapturedDiff),
    /// An explore review. The files under review plus `requested` are not
    /// captured until `capture` runs with the session lock held.
    Explore {
        /// The directory review paths are relative to.
        root: PathBuf,
        /// The target file of the write.
        requested: Vec<String>,
    },
}

impl Recapture {
    /// Returns the recapture for `state`'s session, or `None` to leave the
    /// session unchanged. A new explore `target` is captured even under
    /// `no_refresh`, because a comment cannot anchor to a file no version holds.
    pub async fn plan(
        state: &ReviewState,
        no_refresh: bool,
        target: Option<&ExploreTarget>,
    ) -> anyhow::Result<Option<Self>> {
        match &state.session.source {
            SourceKind::Explore => {
                if no_refresh && !target.is_some_and(|target| target.new) {
                    return Ok(None);
                }
                Ok(Some(Recapture::Explore {
                    root: explore_root(&state.session),
                    requested: target
                        .map(|target| target.path.clone())
                        .into_iter()
                        .collect(),
                }))
            }
            _ if no_refresh => Ok(None),
            SourceKind::Stdin | SourceKind::Unknown | SourceKind::Forge => Ok(None),
            SourceKind::Scm(_) => Ok(recapture_diff(state).await?.map(Recapture::Scm)),
        }
    }

    /// Returns the diff to record, given the session `state` read under the
    /// session lock.
    pub fn capture(&self, state: &ReviewState) -> wiff_core::Result<CapturedDiff> {
        match self {
            Recapture::Scm(captured) => Ok(captured.clone()),
            Recapture::Explore { root, requested } => {
                capture_widened_explore(state, root, requested)
            }
        }
    }
}

/// Recapture the session at `log` for a write that does not use line numbers,
/// returning the notes for stderr. An unreadable explore `target`, or any
/// failure to add a new one, is an error. Any other failure returns a warning.
pub(super) async fn refresh_for_write(
    log: &mut SessionLog,
    no_refresh: bool,
    target: Option<&ExploreTarget>,
    author: Author,
    sections: &SectionMatchers,
) -> anyhow::Result<String> {
    let adding = target.is_some_and(|target| target.new);
    let state = match ReviewState::load(log.path()) {
        Ok(state) => state,
        Err(err) if adding => return Err(err.into()),
        Err(err) => return Ok(refresh_warning(&err.into())),
    };
    let recapture = match Recapture::plan(&state, no_refresh, target).await {
        Ok(Some(recapture)) => recapture,
        Ok(None) => return Ok(String::new()),
        Err(err) => return Ok(refresh_warning(&err)),
    };
    match refresh_session_with(log, author, LockWait::Block, sections, |state| {
        recapture.capture(state)
    }) {
        Ok(outcome) => Ok(refresh_notes(outcome.as_ref())),
        Err(err @ wiff_core::Error::UnreadablePath { .. }) => Err(err.into()),
        Err(err) if adding => Err(err.into()),
        Err(err) => Ok(refresh_warning(&err.into())),
    }
}

/// Returns the stderr notes for `outcome`, or an empty string for `None`.
pub(super) fn refresh_notes(outcome: Option<&RefreshOutcome>) -> String {
    let Some(outcome) = outcome else {
        return String::new();
    };
    let mut notes = String::new();
    if let Some(warning) = base_shift_warning(outcome) {
        notes.push_str(&warning);
        notes.push('\n');
    }
    notes.push_str(&tally(outcome));
    notes.push('\n');
    notes
}

/// Returns the stderr warning for a failed refresh.
fn refresh_warning(err: &anyhow::Error) -> String {
    format!(
        "warning: could not refresh the review, so it still shows the last captured \
         version: {err:#}\n"
    )
}
