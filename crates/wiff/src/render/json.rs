//! The JSON rendering of a folded review, for programmatic consumers.

use std::borrow::Cow;

use serde::Serialize;
use wiff_core::record::{FileSummary, Seq};
use wiff_core::review::{ActorVerdict, CommentState, DescriptionState, ReviewState};

use super::{CommentFilter, latest_files};

/// The version of the JSON shape emitted by `wiff render --format json`,
/// incremented whenever that shape changes in a way a consumer must notice.
const JSON_SCHEMA_VERSION: u32 = 7;

/// Render `state` as a versioned JSON document holding the comments `filter`
/// selects, each root followed by its selected replies. With `no_snippets`,
/// none of the comments has an `anchor` key. Fails when `filter` names a
/// comment `state` does not have.
pub(super) fn render(
    state: &ReviewState,
    filter: &CommentFilter,
    no_snippets: bool,
) -> anyhow::Result<String> {
    let comments = filter
        .select(state)?
        .into_iter()
        .flat_map(|thread| std::iter::once(thread.root).chain(thread.replies))
        .map(|comment| {
            if no_snippets && comment.anchor.is_some() {
                Cow::Owned(CommentState {
                    anchor: None,
                    ..comment.clone()
                })
            } else {
                Cow::Borrowed(comment)
            }
        })
        .collect();
    let envelope = JsonEnvelope {
        schema_version: JSON_SCHEMA_VERSION,
        session: JsonSession {
            id: state.session.id.to_string(),
            project: &state.session.project,
            repo_root: state.session.repo_root.as_deref(),
            cwd: &state.session.cwd,
            source: state.session.source.describe(),
        },
        last_seq: state.last_seq,
        files: latest_files(state),
        description: state.description.as_ref(),
        comments,
        verdicts: &state.verdicts,
    };
    Ok(serde_json::to_string_pretty(&envelope)?)
}

/// The versioned JSON view of the folded review state.
#[derive(Serialize)]
struct JsonEnvelope<'a> {
    schema_version: u32,
    session: JsonSession<'a>,
    /// The sequence number of the log's last record.
    last_seq: Seq,
    files: &'a [FileSummary],
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a DescriptionState>,
    comments: Vec<Cow<'a, CommentState>>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    verdicts: &'a [ActorVerdict],
}

/// The session identity fields exposed in JSON, with the id and source as
/// stable strings rather than their in-memory representations.
#[derive(Serialize)]
struct JsonSession<'a> {
    id: String,
    project: &'a str,
    repo_root: Option<&'a str>,
    cwd: &'a str,
    source: String,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use wiff_core::record::{CommentNumber, CommentRef};
    use wiff_core::review::ReviewState;

    use super::render;
    use crate::render::CommentFilter;
    use crate::render::fixture::{reply_under_resolved_root, state};

    /// Returns the document every test fixture renders to.
    fn document(last_seq: u64, comments: Value) -> Value {
        json!({
            "schema_version": 7,
            "session": {
                "id": "000000000",
                "project": "demo",
                "repo_root": "/repos/demo",
                "cwd": "/repos/demo",
                "source": "git working copy"
            },
            "last_seq": last_seq,
            "files": [
                {
                    "old_path": "main.rs",
                    "new_path": "main.rs",
                    "status": "modified",
                    "hunk_count": 1
                }
            ],
            "description": {
                "title": "Tidy the parser",
                "body": "Split the lexer out and cover it with tests.",
                "author": { "name": "wez", "kind": "human" },
                "updated_at": "1970-01-01T00:00:00Z"
            },
            "comments": comments,
            "verdicts": [
                {
                    "author": { "name": "wez", "kind": "human" },
                    "disposition": "approve"
                },
                {
                    "author": { "name": "dev", "kind": "human" },
                    "disposition": "request_changes"
                }
            ]
        })
    }

    fn rendered(state: &ReviewState, filter: &CommentFilter, no_snippets: bool) -> Value {
        serde_json::from_str(&render(state, filter, no_snippets).unwrap()).unwrap()
    }

    #[test]
    fn json_is_the_versioned_folded_state_threading_replies_and_keeping_withdrawn_roots() {
        let expected = document(
            11,
            json!([
                {
                    "id": "00000000000000000000000001",
                    "author": { "name": "wez", "kind": "human" },
                    "target": {
                        "target": "lines",
                        "file": "main.rs",
                        "side": "after",
                        "start_line": 2,
                        "end_line": 2
                    },
                    "version": 0,
                    "anchor": {
                        "snippet": ["let b = 3;"],
                        "context_before": ["let a = 1;"],
                        "context_after": ["let c = 4;"]
                    },
                    "body": "why 3?",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "wez", "kind": "human" },
                    "resolved": false,
                    "resolved_by": null,
                    "deleted": false,
                    "deleted_by": null,
                    "confidence": null,
                    "number": 1,
                    "created_seq": 2,
                    "updated_seq": 2,
                    "changed_seq": 2
                },
                {
                    "id": "00000000000000000000000006",
                    "author": { "name": "opus", "kind": "agent" },
                    "target": { "target": "comment", "id": "00000000000000000000000001" },
                    "version": 0,
                    "body": "3 is the loop bound",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "opus", "kind": "agent" },
                    "resolved": false,
                    "resolved_by": null,
                    "deleted": false,
                    "deleted_by": null,
                    "confidence": null,
                    "number": 6,
                    "created_seq": 10,
                    "updated_seq": 10,
                    "changed_seq": 10
                },
                {
                    "id": "00000000000000000000000002",
                    "author": { "name": "assistant", "kind": "agent" },
                    "target": { "target": "file", "file": "main.rs" },
                    "version": 0,
                    "body": "needs tests",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "wez", "kind": "human" },
                    "resolved": true,
                    "resolved_by": { "name": "wez", "kind": "human" },
                    "resolved_at": "1970-01-01T00:00:00Z",
                    "deleted": false,
                    "deleted_by": null,
                    "confidence": null,
                    "number": 2,
                    "created_seq": 3,
                    "updated_seq": 9,
                    "changed_seq": 9
                },
                {
                    "id": "00000000000000000000000003",
                    "author": { "name": "wez", "kind": "human" },
                    "target": { "target": "review" },
                    "version": 0,
                    "body": "overall solid",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "wez", "kind": "human" },
                    "resolved": false,
                    "resolved_by": null,
                    "deleted": false,
                    "deleted_by": null,
                    "disposition": "approve",
                    "confidence": null,
                    "number": 3,
                    "created_seq": 4,
                    "updated_seq": 4,
                    "changed_seq": 4
                },
                {
                    "id": "00000000000000000000000004",
                    "author": { "name": "dev", "kind": "human" },
                    "target": {
                        "target": "lines",
                        "file": "other.rs",
                        "side": "after",
                        "start_line": 5,
                        "end_line": 6
                    },
                    "version": 0,
                    "body": "moved code",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "opus", "kind": "agent" },
                    "resolved": false,
                    "resolved_by": null,
                    "deleted": false,
                    "deleted_by": null,
                    "disposition": "request_changes",
                    "confidence": "approximate",
                    "number": 4,
                    "created_seq": 5,
                    "updated_seq": 6,
                    "changed_seq": 6
                },
                {
                    "id": "00000000000000000000000005",
                    "author": { "name": "wez", "kind": "human" },
                    "target": {
                        "target": "lines",
                        "file": "main.rs",
                        "side": "after",
                        "start_line": 9,
                        "end_line": 9
                    },
                    "version": 0,
                    "body": "never mind",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "wez", "kind": "human" },
                    "resolved": false,
                    "resolved_by": null,
                    "deleted": true,
                    "deleted_by": { "name": "wez", "kind": "human" },
                    "deleted_at": "1970-01-01T00:00:00Z",
                    "confidence": null,
                    "number": 5,
                    "created_seq": 7,
                    "updated_seq": 8,
                    "changed_seq": 8
                },
                {
                    "id": "00000000000000000000000007",
                    "author": { "name": "dev", "kind": "human" },
                    "target": { "target": "comment", "id": "00000000000000000000000005" },
                    "version": 0,
                    "body": "still relevant though",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "dev", "kind": "human" },
                    "resolved": false,
                    "resolved_by": null,
                    "deleted": false,
                    "deleted_by": null,
                    "confidence": null,
                    "number": 7,
                    "created_seq": 11,
                    "updated_seq": 11,
                    "changed_seq": 11
                }
            ]),
        );
        wince::assert_eq!(
            rendered(&state(), &CommentFilter::default(), false),
            expected
        );
    }

    #[test]
    fn json_keeps_the_root_of_a_selected_reply() {
        let filter = CommentFilter {
            ids: vec![CommentRef::Number(CommentNumber(8))],
            ..CommentFilter::default()
        };
        let expected = document(
            12,
            json!([
                {
                    "id": "00000000000000000000000002",
                    "author": { "name": "assistant", "kind": "agent" },
                    "target": { "target": "file", "file": "main.rs" },
                    "version": 0,
                    "body": "needs tests",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "wez", "kind": "human" },
                    "resolved": true,
                    "resolved_by": { "name": "wez", "kind": "human" },
                    "resolved_at": "1970-01-01T00:00:00Z",
                    "deleted": false,
                    "deleted_by": null,
                    "confidence": null,
                    "number": 2,
                    "created_seq": 3,
                    "updated_seq": 9,
                    "changed_seq": 9
                },
                {
                    "id": "00000000000000000000000008",
                    "author": { "name": "opus", "kind": "agent" },
                    "target": { "target": "comment", "id": "00000000000000000000000002" },
                    "version": 0,
                    "body": "added them",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "opus", "kind": "agent" },
                    "resolved": false,
                    "resolved_by": null,
                    "deleted": false,
                    "deleted_by": null,
                    "confidence": null,
                    "number": 8,
                    "created_seq": 12,
                    "updated_seq": 12,
                    "changed_seq": 12
                }
            ]),
        );
        wince::assert_eq!(
            rendered(&reply_under_resolved_root(), &filter, false),
            expected
        );
    }

    #[test]
    fn json_without_snippets_has_no_anchor_keys() {
        let filter = CommentFilter {
            ids: vec![CommentRef::Number(CommentNumber(1))],
            ..CommentFilter::default()
        };
        let expected = document(
            11,
            json!([
                {
                    "id": "00000000000000000000000001",
                    "author": { "name": "wez", "kind": "human" },
                    "target": {
                        "target": "lines",
                        "file": "main.rs",
                        "side": "after",
                        "start_line": 2,
                        "end_line": 2
                    },
                    "version": 0,
                    "body": "why 3?",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z",
                    "updated_by": { "name": "wez", "kind": "human" },
                    "resolved": false,
                    "resolved_by": null,
                    "deleted": false,
                    "deleted_by": null,
                    "confidence": null,
                    "number": 1,
                    "created_seq": 2,
                    "updated_seq": 2,
                    "changed_seq": 2
                }
            ]),
        );
        wince::assert_eq!(rendered(&state(), &filter, true), expected);
    }
}
