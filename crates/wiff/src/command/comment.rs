//! `wiff comment`: author comments against a session.

use std::path::Path;

use anyhow::{Context, anyhow, bail};
use clap::{Args, Subcommand};
use ulid::Ulid;
use wiff_config::Config;
use wiff_core::record::{CommentRef, CommentTarget, Disposition, SourceKind};
use wiff_core::review::{CommentState, ReviewState};
use wiff_core::{
    AddedComment, DraftComment, LockWait, SessionLog, delete_comments, edit_comment,
    explore_file_set, set_disposition, set_resolved_many,
};
use wiff_diff::{LineNo, SectionMatchers, Side};

use super::explore::normalize_path;
use super::filter::FilterArgs;
use super::write_refresh::{ExploreTarget, Printed, Recapture, refresh_for_write, refresh_notes};
use super::{explore_root, read_piped_stdin, resolve_author, resolve_session};
use crate::render::render_list;

/// Hint attached when refreshing a line comment fails: `--no-refresh` would
/// anchor the comment to the last captured version instead.
const NO_REFRESH_HINT: &str = "could not refresh the review to read the line numbers against the current code; pass \
     --no-refresh to anchor them against the last captured version";

/// Arguments for `wiff comment`.
#[derive(Debug, Args)]
pub struct CommentArgs {
    #[command(subcommand)]
    command: CommentCommand,
}

impl CommentArgs {
    /// Dispatch the selected `wiff comment` subcommand.
    pub async fn run(self) -> anyhow::Result<()> {
        match self.command {
            CommentCommand::Add(args) => args.run().await,
            CommentCommand::Edit(args) => args.run().await,
            CommentCommand::List(args) => args.run(),
            CommentCommand::Resolve(args) => args.run().await,
            CommentCommand::Verdict(args) => args.run().await,
            CommentCommand::Rm(args) => args.run().await,
        }
    }
}

/// The `wiff comment` subcommands.
#[derive(Debug, Subcommand)]
enum CommentCommand {
    /// Append a comment to a session.
    Add(CommentAddArgs),
    /// Rewrite a comment's body.
    Edit(CommentEditArgs),
    /// List a session's comments with their ids.
    List(CommentListArgs),
    /// Mark comments resolved, or reopen them.
    Resolve(CommentResolveArgs),
    /// Set or clear a comment's verdict.
    Verdict(CommentVerdictArgs),
    /// Withdraw comments.
    Rm(CommentRmArgs),
}

/// Arguments for `wiff comment add`.
#[derive(Debug, Args)]
struct CommentAddArgs {
    /// The file to comment on. Without `--line` this is a whole-file comment.
    #[arg(long)]
    file: Option<String>,
    /// A line or inclusive line range within `--file`, as `N` or `N-M`.
    #[arg(long, requires = "file")]
    line: Option<String>,
    /// Which side of the diff `--line` refers to.
    #[arg(long, value_enum, default_value_t = SideArg::After, requires = "line")]
    side: SideArg,
    /// Comment on the review overall rather than a file or line.
    #[arg(long, conflicts_with_all = ["file", "line"])]
    review: bool,
    /// Reply to an existing comment, named by its number or ULID, forming a
    /// thread. The reply takes its position from the comment it answers rather
    /// than a file or line.
    #[arg(long, conflicts_with_all = ["file", "line", "review"])]
    reply_to: Option<String>,
    /// The comment body. When omitted, it is read from stdin.
    #[arg(long)]
    body: Option<String>,
    /// This comment's verdict: sign off, ask for changes, or `none` to leave it
    /// a neutral remark (the default).
    #[arg(long, value_enum)]
    verdict: Option<VerdictArg>,
    /// The author's display name.
    #[arg(long)]
    author: Option<String>,
    /// Attribute the comment to an agent rather than a human.
    #[arg(long)]
    agent: bool,
    /// Comment on a specific session by id instead of the active one.
    #[arg(long)]
    session: Option<String>,
    /// Force the project bucket name when it cannot be derived from the cwd.
    #[arg(long)]
    project: Option<String>,
    /// Skip recapturing the source.
    #[arg(long)]
    no_refresh: bool,
}

impl CommentAddArgs {
    /// Append a comment to a session and report its id.
    async fn run(self) -> anyhow::Result<()> {
        let path = resolve_session(self.session.as_deref(), self.project.as_deref())?;
        let body = comment_body(self.body.clone()).await?;
        self.output(&path, body).await?.emit();
        Ok(())
    }

    /// Appends a comment with `body` to the session at `path` and returns the
    /// output to print.
    async fn output(&self, path: &Path, body: String) -> anyhow::Result<Printed> {
        let author = resolve_author(self.agent, self.author.clone())?;
        let sections = section_matchers()?;
        let state = ReviewState::load(path)?;
        let explore = self.explore_target(&state)?;
        let file = match &explore {
            Some(explore) => Some(explore.path.clone()),
            None => self.file.clone(),
        };
        let target = self.target(path, file)?;
        let is_lines = matches!(target, CommentTarget::Lines { .. });
        let draft = DraftComment {
            author: author.clone(),
            target,
            body,
            disposition: self.verdict.and_then(VerdictArg::into_disposition),
        };
        let mut log = SessionLog::open(path)?;
        if !is_lines {
            let err = refresh_for_write(
                &mut log,
                self.no_refresh,
                explore.as_ref(),
                author,
                &sections,
            )
            .await?;
            let added = draft.append(&mut log, LockWait::Block, &sections)?;
            return Ok(Printed {
                out: added_report(&added),
                err,
            });
        }
        let recapture = Recapture::plan(&state, self.no_refresh, explore.as_ref())
            .await
            .context(NO_REFRESH_HINT)?;
        let (added, outcome) = match recapture {
            Some(recapture) => {
                let appended =
                    draft.append_refreshed(&mut log, LockWait::Block, &sections, |state| {
                        recapture.capture(state)
                    });
                match appended {
                    Ok(appended) => appended,
                    Err(wiff_core::Error::Refresh(err))
                        if explore.is_some_and(|target| target.new) =>
                    {
                        return Err((*err).into());
                    }
                    Err(wiff_core::Error::Refresh(err)) => {
                        return Err(anyhow::Error::from(*err).context(NO_REFRESH_HINT));
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            None => (draft.append(&mut log, LockWait::Block, &sections)?, None),
        };
        Ok(Printed {
            out: added_report(&added),
            err: refresh_notes(outcome.as_ref()),
        })
    }

    /// Returns the `--file` target, relative to the review's root, when the
    /// review is an explore review.
    fn explore_target(&self, state: &ReviewState) -> anyhow::Result<Option<ExploreTarget>> {
        let Some(file) = &self.file else {
            return Ok(None);
        };
        if !matches!(state.session.source, SourceKind::Explore) {
            return Ok(None);
        }
        let path = normalize_path(&explore_root(&state.session), file)?;
        let new = !explore_file_set(state).contains(&path);
        Ok(Some(ExploreTarget { path, new }))
    }

    /// Resolve the comment's target from the target-selecting flags. A
    /// `--reply-to` reference is resolved against `path`'s folded state so it
    /// accepts a comment number as readily as a ULID. `file` is the resolved
    /// `--file` value, already normalized to the stored spelling for an explore
    /// session.
    fn target(&self, path: &Path, file: Option<String>) -> anyhow::Result<CommentTarget> {
        if self.review {
            return Ok(CommentTarget::Review);
        }
        if let Some(reference) = &self.reply_to {
            return Ok(CommentTarget::Comment {
                id: resolve_comment_ref(path, reference)?,
            });
        }
        let Some(file) = file else {
            bail!("specify a target with --file, --line, --review, or --reply-to");
        };
        match &self.line {
            Some(spec) => {
                let (start_line, end_line) = parse_line_range(spec)?;
                Ok(CommentTarget::Lines {
                    file,
                    side: self.side.into(),
                    start_line,
                    end_line,
                })
            }
            None => Ok(CommentTarget::File { file }),
        }
    }
}

/// Arguments for `wiff comment edit`.
#[derive(Debug, Args)]
struct CommentEditArgs {
    /// The comment to edit, named by its number or ULID. A human may edit any
    /// comment; an agent may edit only its own.
    id: String,
    /// The new body. When omitted, it is read from stdin.
    #[arg(long)]
    body: Option<String>,
    /// The author's display name.
    #[arg(long)]
    author: Option<String>,
    /// Attribute the edit to an agent rather than a human.
    #[arg(long)]
    agent: bool,
    /// Edit a comment in a specific session by id instead of the active one.
    #[arg(long)]
    session: Option<String>,
    /// Force the project bucket name when it cannot be derived from the cwd.
    #[arg(long)]
    project: Option<String>,
    /// Skip recapturing the source.
    #[arg(long)]
    no_refresh: bool,
}

impl CommentEditArgs {
    /// Rewrite a comment's body and report the outcome.
    async fn run(self) -> anyhow::Result<()> {
        let path = resolve_session(self.session.as_deref(), self.project.as_deref())?;
        let body = comment_body(self.body.clone()).await?;
        self.output(&path, body).await?.emit();
        Ok(())
    }

    /// Rewrite the named comment's body to `body` in the session at `path`,
    /// then recapture the session, returning the report and any refresh notes.
    async fn output(&self, path: &Path, body: String) -> anyhow::Result<Printed> {
        let id = resolve_comment_ref(path, &self.id)?;
        let author = resolve_author(self.agent, self.author.clone())?;
        let sections = section_matchers()?;
        let mut log = SessionLog::open(path)?;
        let comment = edit_comment(&mut log, id, body, author.clone(), LockWait::Block)?;
        let err = refresh_for_write(&mut log, self.no_refresh, None, author, &sections).await?;
        // Echo the ULID, not the number: it shows the cross-session identity of
        // the comment the user named.
        Ok(Printed {
            out: format!("edited comment {}\n", comment.id),
            err,
        })
    }
}

/// Arguments for `wiff comment list`.
#[derive(Debug, Args)]
struct CommentListArgs {
    /// List a specific session by id instead of the active one.
    #[arg(long)]
    session: Option<String>,
    /// Force the project bucket name when it cannot be derived from the cwd.
    #[arg(long)]
    project: Option<String>,
    #[command(flatten)]
    filter: FilterArgs,
}

impl CommentListArgs {
    /// Print the session's live comments, number first.
    fn run(self) -> anyhow::Result<()> {
        let path = resolve_session(self.session.as_deref(), self.project.as_deref())?;
        print!("{}", self.output(&path)?);
        Ok(())
    }

    /// Returns the listing of the session log at `path`.
    fn output(&self, path: &Path) -> anyhow::Result<String> {
        let state = ReviewState::load(path)?;
        render_list(&state, &self.filter.filter())
    }
}

/// Arguments for `wiff comment resolve`.
#[derive(Debug, Args)]
struct CommentResolveArgs {
    /// The comments to resolve, each named by its number or ULID. If any named
    /// comment cannot be resolved, none is.
    #[arg(required = true, value_name = "ID")]
    ids: Vec<String>,
    /// Reopen the comments instead of resolving them.
    #[arg(long)]
    reopen: bool,
    /// The author's display name.
    #[arg(long)]
    author: Option<String>,
    /// Attribute the change to an agent rather than a human.
    #[arg(long)]
    agent: bool,
    /// Resolve comments in a specific session by id instead of the active one.
    #[arg(long)]
    session: Option<String>,
    /// Force the project bucket name when it cannot be derived from the cwd.
    #[arg(long)]
    project: Option<String>,
    /// Skip recapturing the source.
    #[arg(long)]
    no_refresh: bool,
}

impl CommentResolveArgs {
    /// Resolves or reopens the named comments, printing one line per comment.
    async fn run(self) -> anyhow::Result<()> {
        let path = resolve_session(self.session.as_deref(), self.project.as_deref())?;
        self.output(&path).await?.emit();
        Ok(())
    }

    /// Sets the resolved state of the named comments in the session log at
    /// `path`, then recaptures the session. Returns one line per comment
    /// changed, and any refresh notes.
    async fn output(&self, path: &Path) -> anyhow::Result<Printed> {
        let ids = resolve_comment_refs(path, &self.ids)?;
        let author = resolve_author(self.agent, self.author.clone())?;
        let sections = section_matchers()?;
        let mut log = SessionLog::open(path)?;
        let comments = set_resolved_many(
            &mut log,
            &ids,
            !self.reopen,
            author.clone(),
            LockWait::Block,
        )?;
        let err = refresh_for_write(&mut log, self.no_refresh, None, author, &sections).await?;
        let verb = if self.reopen { "reopened" } else { "resolved" };
        Ok(Printed {
            out: report(verb, &comments),
            err,
        })
    }
}

/// Arguments for `wiff comment verdict`.
#[derive(Debug, Args)]
struct CommentVerdictArgs {
    /// The comment to set a verdict on, named by its number or ULID. Only its
    /// author may.
    id: String,
    /// The verdict: `approve`, `request_changes`, or `none` to return to
    /// neutral.
    verdict: VerdictArg,
    /// The author's display name.
    #[arg(long)]
    author: Option<String>,
    /// Attribute the change to an agent rather than a human.
    #[arg(long)]
    agent: bool,
    /// Act on a specific session by id instead of the active one.
    #[arg(long)]
    session: Option<String>,
    /// Force the project bucket name when it cannot be derived from the cwd.
    #[arg(long)]
    project: Option<String>,
    /// Skip recapturing the source.
    #[arg(long)]
    no_refresh: bool,
}

impl CommentVerdictArgs {
    /// Set or clear a comment's verdict and report the outcome.
    async fn run(self) -> anyhow::Result<()> {
        let path = resolve_session(self.session.as_deref(), self.project.as_deref())?;
        self.output(&path).await?.emit();
        Ok(())
    }

    /// Set or clear the named comment's verdict in the session at `path`, then
    /// recapture the session, returning the outcome and any refresh notes.
    async fn output(&self, path: &Path) -> anyhow::Result<Printed> {
        let id = resolve_comment_ref(path, &self.id)?;
        let author = resolve_author(self.agent, self.author.clone())?;
        let disposition = self.verdict.into_disposition();
        let sections = section_matchers()?;
        let mut log = SessionLog::open(path)?;
        let comment = set_disposition(&mut log, id, disposition, author.clone(), LockWait::Block)?;
        let err = refresh_for_write(&mut log, self.no_refresh, None, author, &sections).await?;
        // Echo the ULID, not the number: it shows the cross-session identity of
        // the comment the user named.
        Ok(Printed {
            out: format!("{}\n", verdict_outcome(comment.id, disposition)),
            err,
        })
    }
}

/// The line reported after setting or clearing comment `id`'s verdict.
fn verdict_outcome(id: Ulid, disposition: Option<Disposition>) -> String {
    match disposition {
        Some(disposition) => format!("set comment {id} to {}", disposition.as_str()),
        None => format!("cleared the verdict on comment {id}"),
    }
}

/// Arguments for `wiff comment rm`.
#[derive(Debug, Args)]
struct CommentRmArgs {
    /// The comments to withdraw, each named by its number or ULID. A human may
    /// withdraw any comment. An agent may withdraw only comments it wrote. If
    /// any named comment cannot be withdrawn, none is.
    #[arg(required = true, value_name = "ID")]
    ids: Vec<String>,
    /// The author's display name.
    #[arg(long)]
    author: Option<String>,
    /// Attribute the withdrawal to an agent rather than a human.
    #[arg(long)]
    agent: bool,
    /// Withdraw comments in a specific session by id instead of the active one.
    #[arg(long)]
    session: Option<String>,
    /// Force the project bucket name when it cannot be derived from the cwd.
    #[arg(long)]
    project: Option<String>,
    /// Skip recapturing the source.
    #[arg(long)]
    no_refresh: bool,
}

impl CommentRmArgs {
    /// Withdraws the comments named by `self.ids` and prints one line per
    /// comment withdrawn.
    async fn run(self) -> anyhow::Result<()> {
        let path = resolve_session(self.session.as_deref(), self.project.as_deref())?;
        self.output(&path).await?.emit();
        Ok(())
    }

    /// Withdraws the named comments in the session log at `path`, then
    /// recaptures the session. Returns one line per comment withdrawn, and any
    /// refresh notes.
    async fn output(&self, path: &Path) -> anyhow::Result<Printed> {
        let ids = resolve_comment_refs(path, &self.ids)?;
        let author = resolve_author(self.agent, self.author.clone())?;
        let sections = section_matchers()?;
        let mut log = SessionLog::open(path)?;
        let comments = delete_comments(&mut log, &ids, author.clone(), LockWait::Block)?;
        let err = refresh_for_write(&mut log, self.no_refresh, None, author, &sections).await?;
        Ok(Printed {
            out: report("withdrew", &comments),
            err,
        })
    }
}

/// Returns the line reporting the comment `added` appended.
fn added_report(added: &AddedComment) -> String {
    format!("added comment {} (seq {})\n", added.id, added.seq)
}

/// Returns the section patterns from the user's configuration.
fn section_matchers() -> anyhow::Result<SectionMatchers> {
    let config = Config::load()?;
    SectionMatchers::new(&config.section, &config.attachment)
        .context("a configured section pattern is not a valid regex")
}

/// Returns one line per comment saying `verb` was done to it, naming both its
/// number and its ULID.
fn report(verb: &str, comments: &[CommentState]) -> String {
    comments
        .iter()
        .map(|comment| format!("{verb} comment {} ({})\n", comment.handle(), comment.id))
        .collect()
}

/// A verdict word accepted on the command line: sign off, ask for changes, or
/// `none` for a neutral remark. `add` and `verdict` share it; on `add`, `none`
/// (or omitting the flag) leaves the comment without a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum VerdictArg {
    /// Sign off on the change.
    Approve,
    /// Ask for changes before the change is accepted.
    #[value(name = "request_changes")]
    RequestChanges,
    /// Leave the comment a neutral remark, or return it to one.
    None,
}

impl VerdictArg {
    /// The disposition this word sets, or `None` for a neutral remark.
    fn into_disposition(self) -> Option<Disposition> {
        match self {
            VerdictArg::Approve => Some(Disposition::Approve),
            VerdictArg::RequestChanges => Some(Disposition::RequestChanges),
            VerdictArg::None => Option::None,
        }
    }
}

/// Returns the stable id of the comment named by `reference`, a full ULID or a
/// review-scoped number.
///
/// A ULID passes straight through without a read; the mutation it feeds
/// validates the comment's existence under its own lock. A number is looked up
/// in a folded snapshot read here without the lock, which is sound because the
/// log never renumbers (append-only, withdrawals are tombstones), so a number
/// maps to the same comment across the gap to the locked mutation. The one
/// visible effect of the unlocked read is that a number a concurrent writer only
/// just appended can be refused as unknown until the next read; it never
/// resolves to the wrong comment.
fn resolve_comment_ref(path: &Path, reference: &str) -> anyhow::Result<Ulid> {
    let reference: CommentRef = reference.parse().map_err(|message| anyhow!("{message}"))?;
    match reference {
        CommentRef::Ulid(id) => Ok(id),
        reference => Ok(ReviewState::load(path)?.resolve_ref(reference)?),
    }
}

/// Returns the stable ids of the comments named by `references`, in order.
/// Fails with one error naming every reference that is malformed or names an
/// unknown number.
fn resolve_comment_refs(path: &Path, references: &[String]) -> anyhow::Result<Vec<Ulid>> {
    let state = ReviewState::load(path)?;
    let mut ids = Vec::new();
    let mut problems = Vec::new();
    for reference in references {
        match reference.parse::<CommentRef>() {
            Err(message) => problems.push(message),
            Ok(CommentRef::Ulid(id)) => ids.push(id),
            Ok(reference) => match state.resolve_ref(reference) {
                Ok(id) => ids.push(id),
                Err(error) => problems.push(error.to_string()),
            },
        }
    }
    if !problems.is_empty() {
        bail!("{}; nothing was changed", problems.join("; "));
    }
    Ok(ids)
}

/// Which side of the diff a line-range comment refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum SideArg {
    /// The pre-change content (context and removed lines).
    Before,
    /// The post-change content (context and added lines).
    After,
}

impl From<SideArg> for Side {
    fn from(side: SideArg) -> Self {
        match side {
            SideArg::Before => Side::Before,
            SideArg::After => Side::After,
        }
    }
}

/// Parse a `--line` value: a single line `N` or an inclusive range `N-M`.
fn parse_line_range(spec: &str) -> anyhow::Result<(LineNo, LineNo)> {
    let parse_one = |text: &str| -> anyhow::Result<LineNo> {
        let n: u32 = text
            .trim()
            .parse()
            .with_context(|| format!("{spec} is not a valid line or line range"))?;
        LineNo::new(n).with_context(|| format!("line numbers start at 1, but {spec} includes 0"))
    };
    let (start, end) = match spec.split_once('-') {
        Some((start, end)) => (parse_one(start)?, parse_one(end)?),
        None => {
            let only = parse_one(spec)?;
            (only, only)
        }
    };
    if end < start {
        bail!("line range {spec} ends before it starts");
    }
    Ok((start, end))
}

/// The comment body: the `--body` value, else read from stdin.
async fn comment_body(body: Option<String>) -> anyhow::Result<String> {
    if let Some(body) = body {
        return Ok(body);
    }
    let Some(text) = read_piped_stdin().await? else {
        bail!("provide the comment with --body or pipe it on stdin");
    };
    Ok(text.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ulid::Ulid;
    use wiff_core::record::{Author, AuthorKind, CommentTarget, Disposition, SourceKind};
    use wiff_core::{CapturedDiff, DraftComment, LockWait, ProjectIdentity, create_session};

    use super::{
        CommentAddArgs, CommentListArgs, CommentResolveArgs, CommentRmArgs, VerdictArg,
        resolve_comment_ref, verdict_outcome,
    };
    use crate::command::write_refresh::Printed;
    use crate::command::{DiffSelection, capture_scm_diff};
    use crate::render::{CommentFilter, Format, render};
    use crate::testutil::{git, review_session};

    // `CommentResolveArgs` is a `clap::Args`. It flattens into a command but
    // cannot be parsed from an argv, so this top-level `clap::Parser` wraps it.
    #[derive(clap::Parser)]
    struct ResolveCli {
        #[command(flatten)]
        args: CommentResolveArgs,
    }

    #[derive(clap::Parser)]
    struct AddCli {
        #[command(flatten)]
        args: CommentAddArgs,
    }

    // `CommentRmArgs` is a `clap::Args`. It flattens into a command but cannot
    // be parsed from an argv, so this top-level `clap::Parser` wraps it.
    #[derive(clap::Parser)]
    struct RmCli {
        #[command(flatten)]
        args: CommentRmArgs,
    }

    /// Returns `text` with comment ULIDs from the session log at `path`
    /// masked.
    fn mask_ulids(path: &Path, text: &str) -> String {
        let state = wiff_core::review::ReviewState::load(path).unwrap();
        state
            .comments
            .iter()
            .fold(text.to_string(), |text, comment| {
                text.replace(
                    &comment.id.to_string(),
                    &format!("ULID{}", comment.handle()),
                )
            })
    }

    /// Returns the records of the session log at `path`.
    fn records(path: &Path) -> Vec<wiff_core::record::Record> {
        wiff_core::session::read_records(path).unwrap()
    }

    #[tokio::test]
    async fn resolve_reports_each_comment_it_resolves() {
        let base = tempfile::tempdir().unwrap();
        let log = review_session(base.path());
        let cli =
            <ResolveCli as clap::Parser>::try_parse_from(["resolve", "2", "#3", "--author", "wez"])
                .unwrap();
        let printed = cli.args.output(log.path()).await.unwrap();
        // A stdin session cannot be recaptured, so there is nothing on stderr.
        wince::assert_eq!(printed.err, String::new());
        #[rustfmt::skip]
        wince::snapshot_str!(
            mask_ulids(log.path(), &printed.out),
            "resolved comment #2 (ULID#2)\n",
            "resolved comment #3 (ULID#3)\n",
        );
    }

    #[tokio::test]
    async fn rm_refuses_the_whole_batch_when_an_agent_names_anothers_comment() {
        let base = tempfile::tempdir().unwrap();
        let log = review_session(base.path());
        let before = records(log.path());
        let cli = <RmCli as clap::Parser>::try_parse_from([
            "rm",
            "2",
            "3",
            "--agent",
            "--author",
            "assistant",
        ])
        .unwrap();
        let error = cli.args.output(log.path()).await.unwrap_err().to_string();
        wince::snapshot_str!(
            mask_ulids(log.path(), &error),
            "cannot withdraw comment ULID#3: an agent may only withdraw its own comments; nothing was changed"
        );
        wince::assert_eq!(records(log.path()), before);
    }

    #[tokio::test]
    async fn resolve_names_every_unknown_number_and_changes_nothing() {
        let base = tempfile::tempdir().unwrap();
        let log = review_session(base.path());
        let before = records(log.path());
        let cli = <ResolveCli as clap::Parser>::try_parse_from([
            "resolve", "2", "8", "#9", "--author", "wez",
        ])
        .unwrap();
        let error = cli.args.output(log.path()).await.unwrap_err().to_string();
        wince::snapshot_str!(
            error,
            "no comment #8 in this session; no comment #9 in this session; nothing was changed"
        );
        wince::assert_eq!(records(log.path()), before);
    }

    /// A test-only `clap::Parser` that flattens in `CommentListArgs`.
    #[derive(clap::Parser)]
    struct ListCli {
        #[command(flatten)]
        args: CommentListArgs,
    }

    #[test]
    fn list_selects_open_comments() {
        let base = tempfile::tempdir().unwrap();
        let log = review_session(base.path());
        let cli = <ListCli as clap::Parser>::try_parse_from(["list", "--status", "open"]).unwrap();
        #[rustfmt::skip]
        wince::snapshot_str!(
            cli.args.output(log.path()).unwrap(),
            "#1  resolved  f.txt line 2 (after)  wez (human)\n",
            "  why uppercase?\n",
            "  #2  open  reply  assistant (agent)\n",
            "    it is a constant now\n",
            "#3  open  review  wez (human)\n",
            "  looks fine otherwise\n",
        );
    }

    const DIFF: &str = "\
diff --git a/f.txt b/f.txt
--- a/f.txt
+++ b/f.txt
@@ -1 +1 @@
-old
+new
";

    /// A review with two committed review comments, so their numbers are `#1`
    /// and `#2` in the order they were added.
    fn two_comment_session(base: &Path) -> (std::path::PathBuf, Ulid, Ulid) {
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
        let mut log = create_session(base, &identity, Path::new("/work"), &captured, None).unwrap();
        let author = Author {
            name: "wez".to_string(),
            kind: AuthorKind::Human,
        };
        let add = |log: &mut _, body: &str| {
            DraftComment {
                author: author.clone(),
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
        };
        let first = add(&mut log, "first");
        let second = add(&mut log, "second");
        (log.path().to_path_buf(), first, second)
    }

    #[test]
    fn a_comment_reference_resolves_a_number_a_hash_number_and_a_ulid() {
        let base = tempfile::tempdir().unwrap();
        let (path, first, second) = two_comment_session(base.path());
        let resolved: Vec<Option<Ulid>> = ["1", "#2", &second.to_string(), "9", "nope"]
            .into_iter()
            .map(|reference| resolve_comment_ref(&path, reference).ok())
            .collect();
        wince::assert_eq!(
            resolved,
            vec![Some(first), Some(second), Some(second), None, None]
        );
    }

    #[test]
    fn an_unknown_number_reports_the_reference_it_could_not_resolve() {
        let base = tempfile::tempdir().unwrap();
        let (path, _first, _second) = two_comment_session(base.path());
        let message = resolve_comment_ref(&path, "9").unwrap_err().to_string();
        wince::assert_eq!(message, "no comment #9 in this session".to_string());
    }

    #[test]
    fn each_verdict_word_maps_to_its_disposition_or_clears_it() {
        let mapped: Vec<Option<Disposition>> = [
            VerdictArg::Approve,
            VerdictArg::RequestChanges,
            VerdictArg::None,
        ]
        .into_iter()
        .map(VerdictArg::into_disposition)
        .collect();
        wince::assert_eq!(
            mapped,
            vec![
                Some(Disposition::Approve),
                Some(Disposition::RequestChanges),
                None,
            ]
        );
    }

    #[test]
    fn the_outcome_line_reports_the_verdict_set_or_that_it_was_cleared() {
        let id = Ulid::from_string("00000000000000000000000001").unwrap();
        let lines: Vec<String> = [
            Some(Disposition::Approve),
            Some(Disposition::RequestChanges),
            None,
        ]
        .into_iter()
        .map(|disposition| verdict_outcome(id, disposition))
        .collect();
        wince::assert_eq!(
            lines,
            vec![
                "set comment 00000000000000000000000001 to approve".to_string(),
                "set comment 00000000000000000000000001 to request_changes".to_string(),
                "cleared the verdict on comment 00000000000000000000000001".to_string(),
            ]
        );
    }

    /// Runs `wiff comment add` with `argv` (after `add`) against the session at
    /// `path`, taking the body from `--body`.
    async fn add(path: &Path, argv: &[&str]) -> anyhow::Result<Printed> {
        let cli = <AddCli as clap::Parser>::try_parse_from(
            std::iter::once("add").chain(argv.iter().copied()),
        )
        .unwrap();
        let body = cli.args.body.clone().expect("tests pass --body");
        cli.args.output(path, body).await
    }

    /// Runs `wiff comment resolve` with `argv` (after `resolve`) against the
    /// session at `path`.
    async fn resolve(path: &Path, argv: &[&str]) -> anyhow::Result<Printed> {
        let cli = <ResolveCli as clap::Parser>::try_parse_from(
            std::iter::once("resolve").chain(argv.iter().copied()),
        )
        .unwrap();
        cli.args.output(path).await
    }

    /// Returns the markdown `wiff render` prints for the session at `path`,
    /// with the session id masked.
    fn rendered(path: &Path) -> String {
        let state = wiff_core::review::ReviewState::load(path).unwrap();
        let text = render(&state, Format::Markdown, &CommentFilter::default(), false).unwrap();
        mask_ulids(
            path,
            &text.replace(&state.session.id.to_string(), "SESSION"),
        )
    }

    /// Returns the number of diff versions the session at `path` holds.
    fn version_count(path: &Path) -> usize {
        records(path)
            .iter()
            .filter(|record| matches!(record.body, wiff_core::record::RecordBody::DiffVersion(_)))
            .count()
    }

    /// Creates a git working-copy session under `data` for a repository in
    /// `repo`, with one comment on line 4 of `f.txt`, and returns the session's
    /// path.
    async fn git_session(repo: &Path, data: &Path) -> std::path::PathBuf {
        let file = repo.join("f.txt");
        git(repo, &["init", "-q", "-b", "main"]);
        std::fs::write(&file, "alpha\nbeta\ngamma\n").unwrap();
        git(repo, &["add", "f.txt"]);
        git(repo, &["commit", "-q", "-m", "base"]);
        std::fs::write(&file, "alpha\nbeta\ngamma\ndelta\n").unwrap();
        let identity = ProjectIdentity {
            canonical: "demo".to_string(),
            repo_root: Some(repo.to_path_buf()),
            scm: Some(wiff_core::ScmType::Git),
        };
        let captured = capture_scm_diff(
            Some(wiff_core::ScmType::Git),
            repo.to_path_buf(),
            DiffSelection::WorkingCopy,
            None,
        )
        .await
        .unwrap();
        let mut log = create_session(data, &identity, repo, &captured, None).unwrap();
        DraftComment {
            author: Author {
                name: "wez".to_string(),
                kind: AuthorKind::Human,
            },
            target: CommentTarget::Lines {
                file: "f.txt".to_string(),
                side: wiff_diff::Side::After,
                start_line: wiff_diff::LineNo::new(4).unwrap(),
                end_line: wiff_diff::LineNo::new(4).unwrap(),
            },
            body: "why delta?".to_string(),
            disposition: None,
        }
        .append(
            &mut log,
            LockWait::Block,
            &wiff_diff::SectionMatchers::builtins(),
        )
        .unwrap();
        log.path().to_path_buf()
    }

    #[tokio::test]
    async fn a_line_comment_reads_its_line_number_against_the_current_working_tree() {
        let repo = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = git_session(repo.path(), data.path()).await;
        std::fs::write(
            repo.path().join("f.txt"),
            "zero\nalpha\nbeta\ngamma\ndelta\nepsilon\n",
        )
        .unwrap();
        let printed = add(
            &path,
            &[
                "--file",
                "f.txt",
                "--line",
                "6",
                "--body",
                "why epsilon?",
                "--author",
                "wez",
            ],
        )
        .await
        .unwrap();
        wince::assert_eq!(
            Printed {
                out: mask_ulids(&path, &printed.out),
                err: printed.err,
            },
            Printed {
                out: "added comment ULID#2 (seq 5)\n".to_string(),
                err: "captured v1; rebased 1 comment: 1 exact, 0 shifted, 0 moved, 0 outdated\n"
                    .to_string(),
            }
        );
        #[rustfmt::skip]
        wince::snapshot_str!(
            rendered(&path),
            "# Review SESSION\n",
            "\n",
            "- project: demo\n",
            "- source: git working copy\n",
            "- version: v1 (1 file)\n",
            "- seq: 5\n",
            "\n",
            "## Comments\n",
            "\n",
            "### f.txt\n",
            "\n",
            "- #1 line 5 (after) by wez (human)\n",
            "  why delta?\n",
            "\n",
            "  ```\n",
            "       2 | alpha\n",
            "       3 | beta\n",
            "       4 | gamma\n",
            "  >    5 | delta\n",
            "  ```\n",
            "- #2 line 6 (after) by wez (human)\n",
            "  why epsilon?\n",
            "\n",
            "  ```\n",
            "       3 | beta\n",
            "       4 | gamma\n",
            "       5 | delta\n",
            "  >    6 | epsilon\n",
            "  ```\n",
        );
    }

    #[tokio::test]
    async fn resolving_captures_the_working_tree_after_the_write() {
        let repo = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = git_session(repo.path(), data.path()).await;
        std::fs::write(repo.path().join("f.txt"), "alpha\nbeta\ngamma\nDELTA\n").unwrap();
        let before = records(&path);
        let error = resolve(&path, &["9", "--author", "wez"])
            .await
            .unwrap_err()
            .to_string();
        wince::assert_eq!(
            (error, records(&path)),
            (
                "no comment #9 in this session; nothing was changed".to_string(),
                before
            )
        );
        let printed = resolve(&path, &["1", "--author", "wez"]).await.unwrap();
        wince::assert_eq!(
            Printed {
                out: mask_ulids(&path, &printed.out),
                err: printed.err,
            },
            Printed {
                out: "resolved comment #1 (ULID#1)\n".to_string(),
                err: "captured v1; rebased 1 comment: 0 exact, 0 shifted, 1 moved, 0 outdated\n"
                    .to_string(),
            }
        );
    }

    #[tokio::test]
    async fn no_refresh_leaves_the_review_on_its_last_capture() {
        let repo = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = git_session(repo.path(), data.path()).await;
        std::fs::write(
            repo.path().join("f.txt"),
            "zero\nalpha\nbeta\ngamma\ndelta\n",
        )
        .unwrap();
        let added = add(
            &path,
            &[
                "--file",
                "f.txt",
                "--line",
                "4",
                "--body",
                "x",
                "--author",
                "wez",
                "--no-refresh",
            ],
        )
        .await
        .unwrap();
        let resolved = resolve(&path, &["1", "--author", "wez", "--no-refresh"])
            .await
            .unwrap();
        wince::assert_eq!(
            (added.err, resolved.err, version_count(&path)),
            (String::new(), String::new(), 1)
        );
    }

    #[tokio::test]
    async fn a_stdin_session_takes_a_line_comment_without_a_refresh() {
        let base = tempfile::tempdir().unwrap();
        let log = review_session(base.path());
        let printed = add(
            log.path(),
            &[
                "--file", "f.txt", "--line", "2", "--body", "x", "--author", "wez",
            ],
        )
        .await
        .unwrap();
        wince::assert_eq!(
            Printed {
                out: mask_ulids(log.path(), &printed.out),
                err: printed.err,
            },
            Printed {
                out: "added comment ULID#4 (seq 6)\n".to_string(),
                err: String::new(),
            }
        );
        wince::assert_eq!(version_count(log.path()), 1);
    }

    #[tokio::test]
    async fn a_moved_branch_fails_a_line_comment_but_only_warns_a_resolve() {
        let repo = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = git_session(repo.path(), data.path()).await;
        git(repo.path(), &["checkout", "-q", "-b", "other"]);
        let before = records(&path);
        let error = add(
            &path,
            &[
                "--file", "f.txt", "--line", "4", "--body", "x", "--author", "wez",
            ],
        )
        .await
        .unwrap_err();
        wince::assert_eq!(records(&path), before);
        #[rustfmt::skip]
        wince::snapshot_str!(
            format!("{error:#}"),
            "could not refresh the review to read the line numbers against the current code; pass --no-refresh to anchor them against the last captured version: This review session was created from a commit based on branch `main` but the working copy is currently checked out on a commit based on branch `other`.\n",
            "\n",
            "You either need to switch the working copy back to branch `main` to refresh the review, or quit this session and start (or resume) a session from the current state of the repo if that is what you wish to review.",
        );
        let printed = resolve(&path, &["1", "--author", "wez"]).await.unwrap();
        wince::assert_eq!(
            mask_ulids(&path, &printed.out),
            "resolved comment #1 (ULID#1)\n".to_string()
        );
        #[rustfmt::skip]
        wince::snapshot_str!(
            printed.err,
            "warning: could not refresh the review, so it still shows the last captured version: This review session was created from a commit based on branch `main` but the working copy is currently checked out on a commit based on branch `other`.\n",
            "\n",
            "You either need to switch the working copy back to branch `main` to refresh the review, or quit this session and start (or resume) a session from the current state of the repo if that is what you wish to review.\n",
        );
    }

    /// Creates an explore review under `data` over `a.txt` in `root`, which
    /// also holds `b.txt`, and returns the session's path.
    fn explore_session(root: &Path, data: &Path) -> std::path::PathBuf {
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join("b.txt"), "red\ngreen\n").unwrap();
        let identity = ProjectIdentity {
            canonical: "demo".to_string(),
            repo_root: Some(root.to_path_buf()),
            scm: None,
        };
        let capture = wiff_core::capture_explore(root, &["a.txt".to_string()]);
        let log = create_session(data, &identity, root, &capture.captured, None).unwrap();
        log.path().to_path_buf()
    }

    #[tokio::test]
    async fn an_explore_line_comment_on_a_new_file_captures_every_change_at_once() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = explore_session(&root, data.path());
        std::fs::write(root.join("a.txt"), "one\nTWO\n").unwrap();
        let b = root.join("b.txt").display().to_string();
        let printed = add(
            &path,
            &[
                "--file",
                &b,
                "--line",
                "2",
                "--body",
                "why green?",
                "--author",
                "wez",
            ],
        )
        .await
        .unwrap();
        wince::assert_eq!(
            (printed.err, version_count(&path)),
            (
                "captured v1; rebased 0 comments: 0 exact, 0 shifted, 0 moved, 0 outdated\n"
                    .to_string(),
                2
            )
        );
        let state = wiff_core::review::ReviewState::load(&path).unwrap();
        let latest = state.latest_version().unwrap().number;
        let diff = wiff_core::SessionLog::open(&path)
            .unwrap()
            .read_diff(latest)
            .unwrap();
        #[rustfmt::skip]
        wince::snapshot_str!(
            diff,
            "diff --git a/a.txt b/a.txt\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1,2 +1,2 @@\n",
            " one\n",
            " TWO\n",
            "diff --git a/b.txt b/b.txt\n",
            "--- a/b.txt\n",
            "+++ b/b.txt\n",
            "@@ -1,2 +1,2 @@\n",
            " red\n",
            " green\n",
        );
        #[rustfmt::skip]
        wince::snapshot_str!(
            rendered(&path),
            "# Review SESSION\n",
            "\n",
            "- project: demo\n",
            "- source: explore\n",
            "- version: v1 (2 files)\n",
            "- seq: 3\n",
            "\n",
            "## Comments\n",
            "\n",
            "### b.txt\n",
            "\n",
            "- #1 line 2 (after) by wez (human)\n",
            "  why green?\n",
            "\n",
            "  ```\n",
            "       1 | red\n",
            "  >    2 | green\n",
            "  ```\n",
        );
    }

    #[tokio::test]
    async fn an_explore_comment_on_an_unreadable_file_fails_and_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = explore_session(&root, data.path());
        let before = records(&path);
        let missing = root.join("missing.txt").display().to_string();
        let error = add(
            &path,
            &["--file", &missing, "--body", "x", "--author", "wez"],
        )
        .await
        .unwrap_err();
        wince::assert_eq!(
            (format!("{error:#}"), records(&path)),
            (
                "cannot include missing.txt in the review: not found or unreadable".to_string(),
                before
            )
        );
    }

    #[tokio::test]
    async fn an_explore_comment_on_a_reviewed_file_since_deleted_fails_unless_not_refreshing() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = explore_session(&root, data.path());
        std::fs::remove_file(root.join("a.txt")).unwrap();
        let a = root.join("a.txt").display().to_string();
        let before = records(&path);
        let error = add(&path, &["--file", &a, "--body", "x", "--author", "wez"])
            .await
            .unwrap_err();
        wince::assert_eq!(
            (format!("{error:#}"), records(&path)),
            (
                "cannot include a.txt in the review: not found or unreadable".to_string(),
                before
            )
        );
        let printed = add(
            &path,
            &[
                "--file",
                &a,
                "--body",
                "x",
                "--author",
                "wez",
                "--no-refresh",
            ],
        )
        .await
        .unwrap();
        wince::assert_eq!(
            Printed {
                out: mask_ulids(&path, &printed.out),
                err: printed.err,
            },
            Printed {
                out: "added comment ULID#1 (seq 2)\n".to_string(),
                err: String::new(),
            }
        );
    }

    #[tokio::test]
    async fn only_a_refresh_failure_suggests_no_refresh_for_a_line_comment() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = explore_session(&root, data.path());
        std::fs::remove_file(root.join("a.txt")).unwrap();
        let a = root.join("a.txt").display().to_string();
        let unreadable = add(
            &path,
            &[
                "--file", &a, "--line", "1", "--body", "x", "--author", "wez",
            ],
        )
        .await
        .unwrap_err();
        let repo = tempfile::tempdir().unwrap();
        let git_data = tempfile::tempdir().unwrap();
        let git_path = git_session(repo.path(), git_data.path()).await;
        let not_in_diff = add(
            &git_path,
            &[
                "--file", "g.txt", "--line", "1", "--body", "x", "--author", "wez",
            ],
        )
        .await
        .unwrap_err();
        wince::assert_eq!(
            (format!("{unreadable:#}"), format!("{not_in_diff:#}")),
            (
                "could not refresh the review to read the line numbers against the current \
                 code; pass --no-refresh to anchor them against the last captured version: \
                 cannot include a.txt in the review: not found or unreadable"
                    .to_string(),
                "cannot anchor comment: g.txt is not part of diff v0".to_string()
            )
        );
    }

    #[tokio::test]
    async fn no_refresh_still_brings_a_new_explore_file_into_the_review() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = explore_session(&root, data.path());
        let b = root.join("b.txt").display().to_string();
        let printed = add(
            &path,
            &[
                "--file",
                &b,
                "--line",
                "2",
                "--body",
                "why green?",
                "--author",
                "wez",
                "--no-refresh",
            ],
        )
        .await
        .unwrap();
        wince::assert_eq!(
            (printed.err, version_count(&path)),
            (
                "captured v1; rebased 0 comments: 0 exact, 0 shifted, 0 moved, 0 outdated\n"
                    .to_string(),
                2
            )
        );
        #[rustfmt::skip]
        wince::snapshot_str!(
            rendered(&path),
            "# Review SESSION\n",
            "\n",
            "- project: demo\n",
            "- source: explore\n",
            "- version: v1 (2 files)\n",
            "- seq: 3\n",
            "\n",
            "## Comments\n",
            "\n",
            "### b.txt\n",
            "\n",
            "- #1 line 2 (after) by wez (human)\n",
            "  why green?\n",
            "\n",
            "  ```\n",
            "       1 | red\n",
            "  >    2 | green\n",
            "  ```\n",
        );
    }
}
