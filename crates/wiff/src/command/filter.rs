//! The comment selection flags shared by `wiff render` and `wiff comment list`.

use clap::Args;
use wiff_core::record::{CommentRef, Seq};

use crate::render::{CommentFilter, StatusFilter};

/// Flags that choose which comments to show. Every flag given narrows the
/// selection. A thread's root is included whenever any reply in the thread
/// matches, even if the root does not.
#[derive(Debug, Args)]
pub(super) struct FilterArgs {
    /// Show only open or only resolved comments.
    #[arg(long, value_enum, default_value_t = StatusFilter::All)]
    status: StatusFilter,
    /// Show only comments written by this author name.
    #[arg(long, value_name = "NAME")]
    author: Option<String>,
    /// Show every comment in each thread this author name wrote in.
    #[arg(long, value_name = "NAME")]
    participant: Option<String>,
    /// Show only comments on this file path, matched exactly. A reply counts
    /// as being on its thread's file.
    #[arg(long, value_name = "PATH")]
    file: Option<String>,
    /// Show only this comment, named by its number or ULID. Repeat to name
    /// several.
    #[arg(long = "id", value_name = "ID")]
    ids: Vec<CommentRef>,
    /// Show only comments created or changed after this seq, the number
    /// `wiff render` prints as `seq` (`last_seq` in JSON). Moving a comment
    /// onto a new diff version does not count as a change. A comment that was
    /// already present at this seq and withdrawn after it is included. One
    /// created and withdrawn after it is left out.
    #[arg(long, value_name = "SEQ")]
    since_seq: Option<u64>,
}

impl FilterArgs {
    /// Returns the selection these flags describe.
    pub(super) fn filter(&self) -> CommentFilter {
        CommentFilter {
            status: self.status,
            author: self.author.clone(),
            participant: self.participant.clone(),
            file: self.file.clone(),
            ids: self.ids.clone(),
            since_seq: self.since_seq.map(Seq),
        }
    }
}
