//! The comment type shared by the GUI, the daemon and Claude's tools.

use serde::{Deserialize, Serialize};

/// Where a comment stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentState {
    /// Not sent to Claude yet.
    Open,
    /// Sent to a session.
    Sent,
    /// Claude dealt with it.
    Resolved,
}

/// One comment on a passage of a previewed file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    /// Short id, unique within the file.
    pub id: String,
    /// The selected text.
    pub quote: String,
    /// Up to 40 characters of the block's text before the quote.
    pub before: String,
    /// Up to 40 characters of the block's text after the quote.
    pub after: String,
    /// The block index when the comment was made (a hint only).
    pub block: usize,
    /// The user's comment.
    pub text: String,
    /// Where it stands.
    pub state: CommentState,
    /// When it was made, ms since the Unix epoch.
    pub created_ms: u64,
    /// When it was sent.
    pub sent_ms: Option<u64>,
    /// When it was resolved.
    pub resolved_ms: Option<u64>,
    /// Claude's resolve note.
    pub note: Option<String>,
    /// The session it was sent to.
    pub session: Option<String>,
}
