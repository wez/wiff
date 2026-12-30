# wiff design spec

> sniff out the wiff in your diff, from the comfort of your terminal

wiff is a terminal-centric diff and code-review utility. It captures a diff,
lets you browse and annotate it with syntax highlighting, and persists the
review as a local session that both a human (via the TUI) and an agent (via
CLI and a skill) can read and write concurrently.

This document is the v0 design reference. It also records the shape of features
deferred past v0 so the v0 architecture leaves room for them.

## Goals

- Keyboard-first review of a unified diff in the terminal.
- Comment on lines, line ranges, whole files, and the review overall.
- Comments attributed to a named author that is either a human or an agent.
- Sessions persist locally and survive restarts; multiple processes can read
  and append concurrently.
- Comments rebase forward as the underlying diff is regenerated.
- An agent can discover the session for a directory, read the review state,
  and add comments, guided by a skill file.

## Non-goals for v0

- Suggested code-change blocks (plain-text comments only in v0).
- The TUI watching the source and recapturing it on its own (it recaptures only
  when the reviewer triggers it: `ctrl-r`, a refresh chosen from the launch
  prompt, or adding a file in an explore review. Versions captured by other
  processes, such as a `wiff comment` write, are also picked up automatically
  without a reviewer trigger).
- Forge integration (git-pkgs/forge), jj source, whitespace-ignoring diffs.

## Terminology

- **Source**: where a diff comes from (git, piped unified diff; jj and forges
  later). Abstracted behind a trait so new sources do not ripple through the
  code.
- **Session**: a persisted review. Owns an ordered list of diff versions and a
  log of annotations. Identified by a short, creation-ordered id, bucketed under
  a project.
- **Diff version**: one captured snapshot of the source's diff, with enough
  file content to highlight and to rebase comments against.
- **Annotation**: a comment. Anchored to a line range, a whole file, or the
  review overall. Attributed to an author.
- **Project**: the bucket a session belongs to, derived from the repository
  root (see Identity).

## Storage model

Modeled on wallah's session log: an append-only JSON-lines file, lock-free
reads, and an exclusive `flock` held only for the duration of appends.

### Layout

```
$XDG_DATA_HOME/wiff/                 (e.g. ~/.local/share/wiff)
  sessions/
    <project>/
      <id>.jsonl                     the append-only record log
      <id>.d/                        sideband files for that session
        v0.diff                      raw captured unified diff for version 0
        v1.diff
        ...
```

- One directory per project; enumerating a project's sessions is a directory
  listing. Enumerating all sessions is a listing of every project directory.
- The **active session** for a project is the most recently modified `.jsonl`.
- `WIFF_DATA_DIR` overrides the base directory (for tests and for an agent's
  discovery); the core also exposes `*_in(base, ...)` seams for tests.
- The captured diff text for each version lives in the sideband `.d/` directory
  (`vN.diff`), not inline in the JSONL, so the log stays small and cheap to
  scan. The `DiffVersion` record holds parsed metadata and references the
  sideband file, which is content-addressed (blake3) for integrity.

### Concurrency

- Reads go by path and are lock-free, so a reader always sees a consistent
  prefix of whole lines even while a writer holds the lock.
- Appends require an exclusive, non-blocking `flock`. A writer that finds the
  file advanced past its in-memory position reports divergence rather than
  duplicating a `seq`.
- Each record's `seq` is its 0-based line position and its stable id within the
  session. External references are `(session-ulid, seq)`.
- A header record is written first, under the lock, at creation.
- When the review is idle, the TUI periodically stat-checks the session file (a
  cheap size and mtime check that does not rely on inotify). If another actor
  has appended, it folds the new committed comments in without disturbing the
  reviewer's cursor, folds, or pending drafts, noting in the status line what
  was added, updated, or removed. The reload waits while a comment edit, search
  prompt, or exit dialog is open and resumes when the reviewer returns to the
  plain view. A new diff version that another actor captured is adopted the same
  way, keeping the reviewer's place. The TUI recaptures the source only when the
  reviewer refreshes. On reopening a session whose source has moved on since the
  last capture, it offers to refresh from the launch prompt (see Version
  comparison and refresh).

### Record schema

Every line is a `Record { seq, at, body }` where `body` is a tagged enum. v0
bodies:

- `Session` (header): format version, project canonical name and aliases, the
  originating cwd, and the source descriptor (how to regenerate: e.g. `git
  diff`, `git diff --cached`, or `stdin` which is not regenerable).
- `DiffVersion`: a monotonically numbered snapshot. Stores the parsed diff: the
  file set and, per file, its status and hunk structure (each hunk's `@@`
  ranges and its tagged lines: context, added, removed). The raw diff text is
  written to the sideband `vN.diff` and referenced by content hash. The diff
  itself is the source of truth (not separately captured file blobs), so any
  source that can produce a unified diff integrates uniformly; full before/after
  blobs are not assumed to be available. Numbered `v0`, `v1`, ... matching the
  sideband file.
- `Comment`: a new annotation. Fields: an annotation ULID (stable identity
  across edits), author, target (see Anchoring), the diff version it was
  authored against, the anchored snippet and its surrounding context lines
  (for rebasing), and the body text.
- `CommentEdit`: revises a prior comment's body, referencing its annotation
  ULID. A human may edit any comment; an agent may edit only its own, so an
  automated actor cannot rewrite another participant's words. This is gated
  where edits are authored, not in the fold, keeping forge-imported edits
  readable.
- `CommentResolve` / `CommentDelete`: marks a comment resolved or withdrawn,
  attributed to the author who made the change so a reviewer can see who
  resolved or removed it. Deletes are tombstones, not physical removal
  (append-only). Resolving is open to anyone; withdrawal follows the same rule
  as editing (a human may withdraw any comment, an agent only its own),
  likewise gated at authoring rather than in the fold.
- `SetDisposition`: sets or clears the approve/request-changes verdict a
  comment holds. Only the comment's author may set it. Each actor's current
  verdict is reduced from their live comments: a request for changes dominates
  an approval, so one unresolved blocking comment keeps the actor blocking even
  when they have approved elsewhere. A withdrawn comment, or one its author has
  resolved, no longer counts.

Comment mutations are append-only events keyed by annotation ULID; the current
state of a comment is the fold of its event chain, mirroring how wallah folds
config records.

The `Session` header's format version must match the reading binary exactly; a
log whose version differs, older or newer, is refused rather than misread, and
within a matching version an unrecognized record type is a fatal error. Because
wiff is pre-release with a single user who discards sessions between rounds of
work, there is no older binary in the wild to protect from a newer log: adding a
record variant does not require bumping the format version. A session written by
an out-of-step wiff is discarded and re-captured, never migrated. The version is
bumped only when it is useful to force a clean refusal of pre-change sessions,
not as an obligation of every added variant.

## Diff sources

A `DiffSource` trait produces a unified diff (with as much context as the source
can give). v0 implementations:

- **git**: runs `git diff`, `git diff --cached`, or the diff a named revision
  introduces (like `git show REF`), requesting expanded context (a large `-U`)
  so hunks carry as much of each file as possible for better highlighting and
  more reliable rebasing, while the diff stays the single artifact. Regenerable,
  so `wiff refresh` can capture a new `DiffVersion`.
- **stdin unified diff**: parses a unified diff piped in, with whatever context
  it happens to carry. Not regenerable; such a session is a one-shot snapshot.
- **explore**: reviews existing code rather than a change. It reads a chosen set
  of files at their working-copy state and synthesizes an all-context diff (every
  line identical before and after), so comments anchor to real code with no
  change implied. The set starts empty and widens as files are added; a refresh
  re-reads the same set from disk. Regenerable, and content-hashed so re-adding a
  file already under review captures nothing new.

The diff parsing and hunk model are owned by wiff, not delegated to git
plumbing, so all sources are handled uniformly.

### Content reconstitution

Several features need the content of one side of a file within a diff version:
rebasing diffs old against new content, highlighting, and opening a file in an
editor. wiff reconstructs a `(file, side)` side's line content by walking that
file's hunks and emitting context and same-side lines in order. The diff is the
source of truth, so a reconstruction is only as complete as the captured
context: with git's expanded context it is typically the whole file; with a
sparse piped diff there are gaps between hunks.

Gaps are handled two ways. When the source can supply the real current file (git
working tree for the after side), wiff prefers that live content, so the
reconstruction is complete and faithful. Otherwise gaps are marked with a
visible placeholder line noting the omitted region, so a partial reconstruction
never masquerades as the full file. This single reconstruction path backs
rebasing, highlighting, and editor materialization.

## Comment anchoring and rebasing

A session accretes diff versions over time. Comments are **not** duplicated per
version: each comment moves forward onto the latest version, or becomes
outdated.

### Comment numbers

Every comment keeps a full ULID as its durable, cross-session identity, but a
ULID is too long to show or type. Alongside it each comment has a short,
review-scoped **number**: its 1-based position among the review's comments in
the order they were created. The fold assigns it from the log, so the TUI, the
CLI, and the rendered output all derive the same number without coordinating.
It is stable for a committed comment because the log is append-only and
withdrawals are tombstones, so create-order never shifts; a draft has no number
until it is committed. The number is a display and input convenience scoped to
one review, never stored as identity or used across sessions. The TUI and the
rendered output lead each comment with it, and the comment CLI accepts either
the number or the ULID.

### Anchoring

A comment target is one of:

- **Line range**: `{ file, side (before|after), start_line, end_line }`.
- **File**: a whole-file comment on a named file.
- **Review**: a comment on the review overall, anchored to no particular file.

When a line-range comment is created, wiff captures the exact text of the
anchored lines plus a window of surrounding context lines (a fixed few lines
each side; the enclosing hunk bounds it), and records which diff version and
which side (before/after) it was authored against.

### Rebasing engine

wiff implements its own rebaser: it reconstructs old and new content itself and
diffs lines with the `similar` crate. For each comment anchored to an older
version, it rebases using offset mapping as the primary strategy, falling back
to a patch-style fuzzy search. This runs on every capture of a new version
(`wiff refresh`, a `wiff comment` write, and later `--watch`):

1. Reconstruct, per `(file, side)`, the line content captured in the old and
   new versions. A comment on an added line rebases against after-content; a
   comment on a removed or context line rebases against before-content.
2. Diff old vs new content with `similar`, yielding an old->new line mapping.
3. Classify the comment's anchor by where its lines fall:
   - within an **equal** run -> move forward to the mapped lines. Tier: exact.
   - within a **changed** run -> the reviewed code itself changed. Tier:
     outdated (this is the desired signal, not a failure). Pinned to a
     best-guess location.
4. Fallback when step 3 is inconclusive (e.g. a rename, or the anchor is not in
   an equal run but its snippet appears elsewhere): search the new content for
   the captured snippet plus context, progressively trimming outer context
   lines in the spirit of `patch` fuzz, accepting the best match at or above a
   `diff_ratio` similarity threshold. Tier: approximate (flagged as shifted).
5. No acceptable match -> outdated, retained (never silently dropped), pinned
   to its last known location.

Confidence tiers are **exact**, **approximate**, and **outdated**. The TUI and
renderers show approximate and outdated comments distinctly. Re-anchoring is
recorded as an append-only event so history is preserved.

## Identity and discovery

- A session's **project** is derived from the repository root containing the
  cwd. This keys the bucket and lets an agent find the right session for a
  directory in one step. The repo root is stored in the header.
- For piped input, wiff still tries to derive the repo root from the cwd; if
  none is found it bails, unless the user forces a project name with a CLI flag
  (`--project <name>`).
- Discovery for the cwd: resolve the project, list its sessions, pick the
  active (most-recently-modified) one unless a specific session is named.

## Author identity

- Author is `{ name, kind: human | agent }`.
- Default name is `$USER` with kind `human`.
- Agents set their identity explicitly via CLI flags (e.g. `--author <name>
  --author-kind agent`), with a suggested default name of `assistant`.
- The kind lets the TUI and renderers distinguish human and agent annotations.

## CLI surface

The binary is `wiff`. There is no bare-invocation review mode: every action is
an explicit subcommand, so behavior is unambiguous. Subcommands (v0):

- `wiff new`: create a session from a source and launch the TUI. Source flags
  select the diff: `--cached` for the staged index, `--rev <REF>` for the
  changes a revision introduces, `--head` as sugar for `--rev HEAD`, or a
  unified diff read from stdin when piped. `--explore` opens an empty review over
  existing code instead of a change; files are added to it afterwards. `--no-tui`
  creates the session without launching the TUI. `--project <name>` forces the
  project bucket when it cannot be derived from the cwd.
- `wiff explore add <PATH>...`: widen an explore review's file set, capturing
  each added file at its current state and rebasing existing comments onto the
  new version. Applies only to a session created with `wiff new --explore`. The
  in-review file picker (`A`) does the same from the TUI.
- `wiff resume`: resume a session (the active one by default, or `--session`)
  and launch the TUI.
- `wiff session list`: list sessions (optionally across all projects).
- `wiff session path`: print the path of a session's log file (the active one by
  default, or `--session`).
- `wiff session rm`: remove a session (deletes its `.jsonl` and `.d/`).
- `wiff refresh`: capture a new diff version into a session and rebase comments.
- `wiff comment add`: append a comment. Flags for target (`--file`, `--line`,
  line range, whole-file, review-level), `--body` (or stdin), author flags, and
  an optional `--session` that defaults to the active session.
- Every `wiff comment` write (`add`, `edit`, `resolve`, `verdict`, `rm`)
  reads a git, jj, or explore session's diff again. When the diff has changed,
  wiff records it as a new version, rebases the comments onto it, and reports
  this on stderr. `add` does this before it records the comment. A line-range
  `add` reads its line numbers against the new version, under the same lock.
  The other writes do this after they succeed. If reading the diff fails, a
  line-range `add` is refused. A write whose explore `--file` is new or
  unreadable is refused too. Other writes print a warning. Stdin and forge
  sessions are skipped. `--no-refresh` skips this step. An explore `--file` not
  yet in the review is still added.
- `wiff comment edit`: rewrite a comment's body from `--body` or stdin. A human
  may edit any comment; an agent may edit only its own.
- `wiff comment list` / `wiff comment resolve` / `wiff comment verdict` /
  `wiff comment rm`. Resolve, verdict, edit, and rm take the same author flags
  as `add`, recording who made the change. `verdict` sets or
  clears an approve/request-changes verdict. Setting a verdict requires the
  comment's author. A human may act on any comment with `edit` or `rm`. An agent
  is confined to its own comments. Each names its comment by either its ULID or
  its review-scoped number (see Comment numbers). `add --reply-to` accepts
  either form too. `resolve` and `rm` take one or more comments and are all or
  nothing: every named comment is checked under one lock before anything is
  written. If any is unknown, or (for `rm`) is one that the agent is not allowed
  to withdraw, nothing changes and the error names every such comment. A comment
  named twice is acted on once. Each prints one line per comment, naming its
  number and ULID. `list` takes the same selection flags as `render` (see
  Selecting comments).
- `wiff render`: emit the review state for consumption. `--format markdown`
  (default) or `--format json`. The format is an option that takes a value,
  rather than a boolean flag, to leave room for more formats later. The
  selection flags (see Selecting comments) choose which comments to show.
  `--no-snippets` leaves out the snippet of code that each line comment is
  anchored to.

`--session` defaults to the active session throughout. All mutating commands go
through the append + lock path.

### Session lifecycle

- `wiff new` always creates a fresh session; `wiff resume` never creates one.
  This keeps the two intents separate and unambiguous.
- Exiting the TUI resolves to keep or remove the session. The default comes
  from config (`on_exit = "prompt" | "keep" | "remove"`, default `prompt`) and
  can be overridden per run by CLI flags (`--keep` / `--remove`).
- The action model has explicit `quit_keep` and `quit_remove` actions in
  addition to a `quit` that honors the configured default (prompting when set
  to prompt). Removing deletes the `.jsonl` and `.d/`.

## Agent integration

- `wiff render --format {markdown,json}` produces the review state for an
  agent prompt (markdown) or programmatic use (json). Markdown groups comments
  by file. Each comment shows its number first, then its author and kind, the
  target location, resolved/outdated state (naming who resolved it), any
  verdict the comment holds, the body, and a fenced code block of the
  surrounding context. When the review has a description, markdown prints it
  under a `## Description` heading ahead of the comments, and each actor's
  current verdict under a `## Verdicts` heading. The markdown header also
  prints `seq`, the sequence number of the log's last record. JSON is the
  folded current state (not the raw event log) under a versioned schema,
  currently version 7
  (`{ schema_version, session, last_seq, files, description, comments,
  verdicts }`, where `description` and `verdicts` are present only when set);
  the raw log remains available by reading the JSONL directly. `last_seq` is
  the same number the markdown header prints as `seq`. Each comment's record
  includes `updated_seq`, the seq of the last record that touched it, and
  `changed_seq`, the seq of the last record that changed what it says or its
  state (create, edit, resolve or reopen, withdrawal, verdict). A re-anchor or
  a forge link advances `updated_seq` only. A comment's `anchor` key is absent
  when it has no anchor or when `--no-snippets` is given.
- `wiff comment add` lets an agent contribute comments, setting its author name
  and `--author-kind agent`.
- `wiff skill-path` writes the bundled agent skill into the data directory and
  prints the path to its `SKILL.md`. The skill documents, for an agent: how to
  select the session for the cwd, how to read a review with `wiff render`, and
  how to leave and revise comments with `wiff comment add` and its siblings. It
  is checked into the repository at `skills/wiff-review/` as a directory that
  already works as a skill for anyone with `wiff` on their PATH; installation
  rewrites each `wiff` invocation to the running binary's absolute path.

### Selecting comments

`wiff render` and `wiff comment list` share a set of flags that choose which
comments to show, so an agent can read a slice of a review without filtering the
output itself. With no flags, every comment shows as before. The render header,
description, and verdicts always show in full. Only comments are selected.

- `--status open|resolved|all` (default `all`) selects by a comment's resolved
  state.
- `--author NAME` selects comments by author name, whatever the author's kind.
- `--participant NAME` selects every comment in each thread where NAME wrote the
  root or any reply, a withdrawn comment included.
- `--file PATH` selects comments on exactly that path. A reply counts as being
  on its root's file.
- `--id ID` (repeatable) selects the named comments, by number or ULID. Naming
  a comment that the review does not have is an error.
- `--since-seq N` selects comments whose `changed_seq` is greater than `N`:
  those created or changed after seq `N`. A re-anchor does not advance
  `changed_seq`. A comment that existed at `N` and was withdrawn after it is
  selected and renders as withdrawn. A comment created and withdrawn after `N`
  is not selected.

The flags select comments, not threads. A comment must pass every flag given.
When a reply is selected but its root is not, the root is still shown, exactly
as it would render on its own, with its own state flags and no extra marker.
Replies that are not selected are left out. Without `--since-seq`, a withdrawn
comment is never selected on its own account.

An agent re-reading a review passes the `seq` from its previous render back as
`--since-seq` to see only what changed in between.

## TUI

Built on ratatui. Priorities: readable and maintainable, minimal boilerplate,
no thousand-line nested match driving the UI.

### Action model

Input is decoded into an **action** (an enum of intents: page up/down, next/prev
file, next/prev hunk, next/prev comment, toggle fold, toggle comment, hide
comments, toggle
wrap, pick file, pick comment, pick theme, select lines, add comment, reply
comment, edit comment, resolve
comment, delete comment, submit comment, cancel
comment, save, search forward/backward, search next/prev, refresh,
`open_in_editor`, `quit`, `quit_keep`, `quit_remove`, etc.). Nothing in the UI
logic branches on raw keys; it branches on actions. This keeps bindings
reassignable and keeps the update logic small.

### Keymap

- Config maps **action -> one or more key chords** (multiple bindings per action
  allowed).
- A chord is a sequence of key presses; v0 needs single keys and ctrl/alt/shift
  modified keys, but the schema is a sequence so leader-key and multi-key chords
  can be added without a format change.
- Defaults resemble `less` for navigation (space, b, g, G, q, ...) plus
  review actions layered on top. Sequence navigation follows a paired scheme:
  `,`/`.` prev/next file, `[`/`]` prev/next hunk, `{`/`}` prev/next comment.
  Search follows `less`: `/` and `?` open the prompt forward and backward, and
  `n`/`N` repeat in the same or the opposite direction. The review summary sits
  at the top of the document, so the existing top jump (`g`, and `<` as a
  `less`-style alias) reaches it; there is no separate jump-to-review action.
  `t` opens the file picker, `C` the comment picker, and `T` the theme picker
  (see below). `v` starts a line selection for anchoring a comment to a range
  (see Comments), `V` opens the compare-versions picker, `H` hides and shows all
  comments. On a comment, `r` replies (threading beneath it), `e` edits, `x`
  resolves, and `d` withdraws. `ctrl-r` refreshes (see Version comparison and
  refresh), mirroring `ctrl-s` for save. Lowercase `h` is left unbound for a
  planned help modal.

### Modal pickers

A reusable modal list floats centered over the review for choosing one item from
many. It shows the items one per line with one highlighted, moved with the same
navigation bindings as the main view, and enter activates the highlight while
escape cancels. A list taller than the space it is given scrolls to keep the
highlight in view. The widget is generic over what a row does when chosen, so
the same modal serves several pickers. `pick_file` (`t`) lists the diff's files
and jumps the cursor to the chosen file's header; `pick_comment` (`C`) lists the
diff's comments grouped by status -- draft, then open, resolved, and withdrawn,
each group kept in document order -- with a status marker, its location, its
author, and the start of its body, and jumps to the chosen comment; `pick_theme`
(`T`) lists the built-in color themes,
opening on the one in effect, and recolors the whole view to the chosen theme;
`compare_versions` (`V`) lists the captured versions to view the change against
(see Version comparison and refresh).

### Version comparison and refresh

The review normally shows the latest captured diff. The compare-versions picker
(`V`) views the change since an earlier captured version instead: the right side
stays the latest, the left is the chosen version, so the reviewer sees only what
moved since then. The list opens on the version in effect, and choosing the
latest returns to the full diff.

Refresh (`ctrl-r`) recaptures the source into a new version and rebases comments and
drafts forward (see Comments & anchoring). It keeps the reviewer on the version
they were viewing and then opens the compare-versions picker, opening on where
they were and marking where they last committed comments, so they choose how to
see what changed. Cancelling keeps their prior perspective against the fresh
capture, which stays valid since the comparison's right side is always the
latest.

On reopening a session whose source has moved on since the last capture, the TUI
opens over the existing review and asks whether to refresh, rather than silently
showing a stale diff. This launch prompt is skipped for diffs piped on stdin,
which cannot be recaptured once the TUI owns the terminal.

### Rendering

- Unified diff with syntect syntax highlighting of the file content, over as
  much context as the diff carries (expanded for git, so highlighting has
  plenty to work with).
- The whole palette is derived from the chosen syntect theme, so a theme colors
  both the file content and the interface around it. The background, text, and
  selection are taken from the theme; the gutter and other structural text are
  dimmed out of the text color and lifted to a legible contrast against the
  background; the added and removed tints blend a fixed green and red into the
  background; and the accents (added green, removed red, review gold, warning
  orange) keep a fixed hue with only their lightness adapted, so their meaning
  stays constant across themes. The view is painted with the theme background so
  a light or dark theme reads coherently over whatever background the terminal
  itself uses.
- A syntect foreground is chosen to read on the theme background, so wherever a
  glyph is painted over a different background -- an added or removed tint, or
  the cursor wash -- its foreground is re-checked and lifted back to the
  contrast it had on the plain background when the new background would dim it.
  A glyph the theme keeps dim on purpose, such as a comment, stays dim: the
  target never exceeds the contrast it had on the plain background.
- The view type (unified or side-by-side, chosen by the `diff_mode` config or
  switched live) and options like ignore-whitespace are user-selectable. See
  side-by-side.md for the two-column layout.
- Diff content lines soft-wrap to the viewport width by default. The
  `toggle_wrap` action, and the `wrap_lines` config default it starts from,
  switch to clipping them at the edge instead. Wrapping reuses the same
  column-wrapper that wraps comment bodies: a wrapped line keeps its gutter on
  the first row and indents each continuation under the code, reflowing when the
  terminal is resized.
- The gutter shows line numbers by default. The `toggle_line_numbers` action,
  and the `show_line_numbers` config default it starts from, hide them, narrowing
  the gutter to the change marker and widening the content column.

### Search

Search is incremental and modeled on `less`. `/` and `?` open a prompt in the
status line and scan forward or backward; the cursor jumps to the first match as
the pattern is typed, and the pattern is a regular expression, matched with smart
case (case-insensitive unless it contains an uppercase letter). A pattern that is
not yet valid regex syntax, as a half-typed one often is, matches nothing and is
flagged as a bad pattern in the tally until it is well formed. Accepting the
prompt keeps the cursor on the match and arms `n`/`N` to repeat in the same or
opposite direction; abandoning it returns the cursor to where the search opened.
While a search is live the status line shows the term, an `X/Y matches` tally
naming which match the cursor is on out of the total, and, once accepted, the
`n`/`N` keys that step through the matches. The progress percent stays
right-aligned in the status line throughout, so the reviewer keeps that bearing
while searching. When a repeat wraps past an end of the document it adds a wrap
note next to the tally rather than replacing the position, so the wrap is
reported without wiping the term, tally, or percent. Every occurrence of the
term in view is washed in a match color, not just the one the cursor is on, so
the reviewer can see at a glance where else it appears on screen.

Matching runs over the semantic text of each row, not the rendered line, so the
gutter line numbers and change markers never produce spurious hits. File paths,
content lines, and comment authors and bodies are searchable; hunk headers and
box edges are not. A line hidden inside a collapsed fold is skipped, matching the
rule that folded context is out of view. A collapsed comment is still searched,
and a match inside one expands the comment so the matched line becomes visible.

### Comments

Comments render inline as a block immediately above the line they anchor (the
GitHub / `hunk` convention), so a reviewer reads each comment next to the code it
is about. Unlike the `wiff render` markdown output, the TUI does not echo the
anchored snippet: the real code sits directly below.

Anchoring by target:

- **Line range**: the block sits above `start_line`, and a rail in the gutter
  marks the span it anchors. The comment box spans the full width; its bottom
  border drops a `┬` into a reserved gutter column, a `│` runs down that column
  across the anchored lines, and a `└` closes it on the last line (shown even for
  a single-line span). The rail lives in the last gutter cell, so it adds no
  width. Overlapping spans currently share that one column, closing together at
  their furthest line. Giving nested spans their own column, outermost leftmost,
  so the enclosing rail resumes below an inner box and the offset reads as the
  nesting depth, is designed but not yet wired; it is what would widen the gutter
  by one cell per depth of overlap.
- **File**: the block sits under the file header.
- **Review**: a review summary row is always present at the top of the document,
  even with no review comment yet, so it is a stable target for a review-level
  comment and the destination of the top jump. Review comments render there.

Several comments on one line stack in creation order. Each comment is
independently collapsible. A collapsed comment occupies a single line showing a
marker, the author (name and kind), and status badges naming who resolved or
withdrew it; metadata only, no body preview. Expanding adds the body. Resolved comments default to collapsed.
Collapse state is per-process view state keyed by annotation ULID, not persisted
across runs. The `hide_comments` action drops every comment from the view,
leaving only the code, so several rounds of annotation do not crowd out the diff;
it is a single per-process flag independent of the per-comment collapse state.

Confidence is shown distinctly: an approximate re-anchor carries a `shifted`
badge and an outdated one an `outdated` badge. An outdated comment whose anchored
line still exists renders on that line; when the line is gone entirely (rename or
deletion), it floats up to the file header block so it stays near its file.

A comment anchored inside a run that would otherwise fold splits the fold rather
than expanding it: the anchored line is kept like a change, with `display_context`
lines of surrounding context, and the rest of the run stays folded. This keeps a
comment always visible with its code without unfolding a potentially huge region.

Comment bodies are plain wrapped text in v0. A body line wider than the comment
box soft-wraps to fit inside it, so a long line an agent writes on one physical
row spreads across several rows rather than being clipped; the wrap follows the
viewport, reflowing when the terminal is resized. The wrapping is a shared
column-wrapper that breaks at spaces and hard-splits an overlong word while
preserving span styling, and the same wrapper wraps syntax-highlighted diff
lines when `toggle_wrap` is on. The body-to-lines step is isolated so a markdown block
renderer can replace it later; the collapse model (a header line plus body lines)
already accommodates a body that renders as several lines.

### Authoring and drafts

Editing in the TUI is buffered. Adding, editing, resolving, and deleting are held
in memory as **drafts** against the session and are not written until the review
is committed. Drafts render distinctly (a `draft` badge) so pending work is
obvious. Reviews are not heavily concurrent (typically one human and sometimes
one agent), so buffering the whole review and flushing on commit is acceptable;
a crash loses only uncommitted drafts, like an editor's unsaved buffer.

Anchoring a comment to a range is a linewise selection. The `select_lines`
action (default `v`) starts a selection at the cursor's line; the navigation
bindings then extend it, held within one file and one side. `add_comment` with a
selection active anchors the new comment to the selected `start_line..=end_line`
rather than the single cursor line; without a selection it anchors the one line.
While a selection is open the marked lines wash as one block, so the reviewer
sees the span before committing to it.

Re-ranging an existing comment is designed but not yet wired: starting a
selection on a draft comment is meant to seed it from that comment's current
range so confirming edits the draft's anchor. Editing a range stays limited to
drafts; re-anchoring an already committed comment by hand is deferred to the
same path.

The detached editor still insets its floating box a couple of columns while it
roams the diff, keeping the reviewer's cursor visible beside it. That inset is a
property of the floating overlay alone; the gutter rail belongs to the inline
comment box and the document gutter beneath, so the two coexist without either
widening the other.

The inline comment editor is a separate input mode: while it is open the app
hands most presses to the text buffer and honors only two actions,
`submit_comment` (default `ctrl-d`) to move the typed body into the drafts and
`cancel_comment` (default `esc`) to abandon it, confirming first when the body
has changed. These are ordinary keymap actions, so they route through config
like the rest. Submitting into the drafts is deliberately a different key and
concept from `save`, which flushes the whole draft buffer to disk: an accidental
repeat of the editor's confirm key cannot cross the draft-to-committed boundary.

Committing flushes the pending drafts as append events. The `save` action does
this while leaving the review open; leaving via the Commit choice does it on the
way out (see Exit behavior). Save is also the natural flush point a future
`--watch` / auto-refresh mode would use.

A draft holds the same anchor data a committed comment does (snippet, surrounding
context, authored-against version and side), so `refresh` rebases drafts forward
onto a new diff version alongside committed comments. A draft never authored
against a persisted version still carries its anchor, so it is not stranded when
the review advances.

### Exit behavior

Quitting with pending drafts opens a dialog with three choices:

- **Commit review**: flush the drafts as append events, keep the session.
- **Quit without saving**: discard the drafts, keep the session.
- **Remove session**: discard the drafts and remove the session.

The `on_exit` config (and any `--keep` / `--remove` override) sets the default
choice: `keep` defaults to Commit, `remove` to Remove, `prompt` leaves no default
and always shows the dialog. With no pending drafts there is nothing to lose, so
the dialog is skipped and `on_exit` (with overrides) decides keep-or-remove
directly. `quit_keep` and `quit_remove` actions still choose explicitly.

## Opening files in an editor

The `open_in_editor` action hands the focused file to the user's editor so they
can explore it with a familiar interface, then returns to the TUI. It targets
the after side by default (the current state of the code).

The file the editor opens is a reconstruction of the after side (see Content
reconstitution). For a git source with the file present in the working tree this
is effectively that file; for other sources it is rebuilt from the diff, with
placeholders for any gaps. wiff materializes it to a cache directory rather than
editing anything in place, so exploration never disturbs the working tree; edits
made there are not fed back into the review (a later feature could).

Materialization has two scopes, both under a session-scoped cache directory
(`<ULID>.d/cache/vN/after/...`, a regenerable cache kept separate from the
source-of-truth `vN.diff`, cleaned up with the session):

- single file: materialize just the focused file and open it.
- whole tree: materialize the after side of every file in the version into a
  directory tree, then open the editor there, so cross-file navigation and
  search work. This is the richer mode and the reason for a directory rather
  than a lone temp file.

The editor command comes from config, then `$VISUAL`, then `$EDITOR`, then a
sensible default. Because jumping to a line differs per editor, the editor is
configured as a command template with `{file}` and `{line}` placeholders (a
template without `{line}` simply opens the file), so the focused line can be
passed through where the editor supports it.

As of v0 this is designed but not yet wired: the `open_in_editor` action and its
default `o` binding exist, but the materialization and editor launch are not
implemented. The reconstitution path they depend on is shared with rebasing and
highlighting, so the groundwork is present, and the feature is expected to land
after the rest of v0.

## Configuration

- TOML at `$XDG_CONFIG_HOME/wiff/config.toml` (e.g. `~/.config/wiff`).
- Keymap is `action -> [chords]`, action names in snake_case (`page_down`,
  `next_hunk`, `next_comment`, `add_comment`, `save`, `quit_keep`, ...). A chord
  is a space-separated
  sequence of key presses; each press is a key with optional `ctrl-`/`alt-`/
  `shift-` modifier prefixes, lowercased (e.g. `"ctrl-f"`, `"g g"`).
- `on_exit` selects keep/remove/prompt behavior on quit.
- `[theme]` selects the color theme, with `appearance`, a per-appearance `dark`
  and `light` syntax theme, and `probe`. `appearance` is `auto` (the default),
  `dark`, or `light`. `auto` renders the dark theme and queries the terminal
  background at startup, switching to the light theme on a light terminal; a
  terminal that does not answer keeps the dark theme. The defaults are `wez` for
  dark and `GitHub` for light. `probe` (default on, and never run for a fixed
  appearance) can be set false to skip the background query.
- `wrap_lines` (default on) soft-wraps diff content to the viewport width rather
  than clipping it at the edge; the `toggle_wrap` action flips it within a
  session.
- `show_line_numbers` (default on) shows line numbers in the gutter; the
  `toggle_line_numbers` action hides them within a session to widen the content
  column.
- `diff_mode` (`unified`, `side_by_side`, `only_after`, `rendered`, or `auto`;
  default `auto`) selects the starting diff layout; `side_by_side_min_width`
  (default 130) is the terminal width at or above which `auto` chooses
  side-by-side. `only_after` shows the after side alone in one column, dropping
  removed lines so the column reads as the resulting file. `rendered` shows the
  after side formatted through a type-specific renderer (markdown today) so the
  reviewer sees the resulting document; a comment placed on a rendered row
  anchors back to its source line, and a file with no renderer falls back to the
  after-side source column. The `diff_mode_auto`, `diff_mode_side_by_side`,
  `diff_mode_unified`, `diff_mode_only_after`, and `diff_mode_rendered` actions
  switch it within a session.
- `display_context` (default 3) is how many unchanged lines are kept on each
  side of a change before the rest of a run folds away; `min_fold` (default 5)
  is the shortest such run that folds, with shorter runs left expanded.
- `editor` is a command template (`{file}`, `{line}` placeholders) for
  `open_in_editor`; when unset, `$VISUAL` then `$EDITOR` then a default is used.
- Machine-generated files (lock files, minified bundles, files whose head holds
  a generator marker) show a `[generated]` badge and fold to their header by
  default, expanded with the usual fold key or by a search match inside them; a
  comment on one of the file's lines keeps it open, and a whole-file comment
  stays visible above the fold. `[generated] names` and `[generated] markers`
  extend the built-in glob and marker sets, a leading `!` on an entry dropping a
  matching built-in.
- Where user choices are persisted back (e.g. remembered view options), use
  `toml_edit` so the user's file structure and comments are preserved.
- Author defaults may be configured here (overridden by CLI flags).

## Crate layout

A cargo workspace under `crates/`:

- `wiff-core`: session model, records, append/lock, project identity and
  discovery, the diff-source trait, and the rebasing engine (uses `similar`).
  Honors `WIFF_DATA_DIR` and exposes `*_in(base, ...)` test seams.
- `wiff-diff`: unified diff parsing, the hunk model, and syntect highlighting.
- `wiff-tui`: the ratatui UI, the action enum, and the keymap layer.
- `wiff`: the binary: CLI subcommands, `render`, and launching the TUI.

## Deferred (post-v0), designed for

- Generic boxed `DiffSource` so sources are not concrete enum variants
  everywhere.
- jj source; forge integration via git-pkgs/forge (pull, review, push PR
  commentary).
- Suggested code-change blocks in comments.
- Markdown rendering of comment bodies in the TUI (plain wrapped text in v0).
- Ignore-whitespace and other diff options.
- `--watch` live reload of a new diff capture from another process.
- Opening files in an editor (`open_in_editor`): the action and its default
  binding exist, but materialization and editor launch, single-file then
  whole-tree, and feeding editor changes back into the review are deferred.
- Additional `wiff render` output formats.
- Leader-key and multi-key chords (schema already accommodates them).
- Manual re-anchoring of an already committed comment's line range. In v0 a
  draft's range can be edited by re-selecting; a committed comment's range is
  fixed once written.
