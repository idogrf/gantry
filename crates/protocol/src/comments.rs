//! Review comments a user writes on a previewed markdown file.

use serde::{Deserialize, Serialize};

/// Where a comment is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentState {
    /// Written, not yet sent to Claude.
    Open,
    /// Sent to Claude, not yet resolved.
    Sent,
    /// Claude resolved it.
    Resolved,
}

/// One comment on a span of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    /// Stable id within the file: `c1`, `c2`, ...
    pub id: String,
    /// The text the comment is about.
    pub quote: String,
    /// Text just before the quote, to find it again.
    pub before: String,
    /// Text just after the quote, to find it again.
    pub after: String,
    /// Index of the block the quote starts in.
    pub block: usize,
    /// The comment itself.
    pub text: String,
    /// Where the comment is in its life.
    pub state: CommentState,
    /// When it was written, in milliseconds since the epoch.
    pub created_ms: u64,
    /// When it was last sent to Claude.
    pub sent_ms: Option<u64>,
    /// When Claude resolved it.
    pub resolved_ms: Option<u64>,
    /// Claude's one-line note on what it did.
    pub note: Option<String>,
    /// The session it was sent to.
    pub session: Option<String>,
}

/// A comment about to be added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewComment {
    /// The text the comment is about.
    pub quote: String,
    /// Text just before the quote.
    pub before: String,
    /// Text just after the quote.
    pub after: String,
    /// Index of the block the quote starts in.
    pub block: usize,
    /// The comment itself.
    pub text: String,
}
