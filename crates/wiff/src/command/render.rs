//! `wiff render`: emit a session's folded review state for consumption.

use std::path::Path;

use clap::Args;
use wiff_core::review::ReviewState;

use super::filter::FilterArgs;
use super::resolve_session;
use crate::render::{Format, render};

/// Arguments for `wiff render`.
#[derive(Debug, Args)]
pub struct RenderArgs {
    /// The output format.
    #[arg(long, value_enum, default_value_t = Format::Markdown)]
    format: Format,
    /// Render a specific session by id instead of the active one.
    #[arg(long)]
    session: Option<String>,
    /// Force the project bucket name when it cannot be derived from the cwd.
    #[arg(long)]
    project: Option<String>,
    #[command(flatten)]
    filter: FilterArgs,
    /// Leave out each line comment's code snippet.
    #[arg(long)]
    no_snippets: bool,
}

impl RenderArgs {
    /// Render a session's folded review state to stdout.
    pub fn run(self) -> anyhow::Result<()> {
        let path = resolve_session(self.session.as_deref(), self.project.as_deref())?;
        print!("{}", self.output(&path)?);
        Ok(())
    }

    /// Returns the rendering of the session log at `path`.
    fn output(&self, path: &Path) -> anyhow::Result<String> {
        let state = ReviewState::load(path)?;
        render(&state, self.format, &self.filter.filter(), self.no_snippets)
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::RenderArgs;
    use crate::testutil::review_session;

    /// A parser wrapper to parse `wiff render` flags from an argv.
    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: RenderArgs,
    }

    #[test]
    fn render_selects_open_comments_without_snippets() {
        let base = tempfile::tempdir().unwrap();
        let log = review_session(base.path());
        let cli = TestCli::try_parse_from(["render", "--status", "open", "--no-snippets"]).unwrap();
        let out = cli
            .args
            .output(log.path())
            .unwrap()
            .replace(&log.id().to_string(), "SESSION");
        #[rustfmt::skip]
        wince::snapshot_str!(
            out,
            "# Review SESSION\n",
            "\n",
            "- project: demo\n",
            "- source: stdin\n",
            "- version: v0 (1 file)\n",
            "- seq: 5\n",
            "\n",
            "## Comments\n",
            "\n",
            "### Review\n",
            "\n",
            "- #3 review by wez (human)\n",
            "  looks fine otherwise\n",
            "\n",
            "### f.txt\n",
            "\n",
            "- #1 line 2 (after) by wez (human) [resolved by wez (human)]\n",
            "  why uppercase?\n",
            "  - #2 reply by assistant (agent)\n",
            "    it is a constant now\n",
        );
    }
}
