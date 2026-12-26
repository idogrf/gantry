//! Pin a comment to a passage of a rendered document and find the passage again after edits.

use std::ops::Range;

/// How many characters of context are kept on each side of a quote.
pub const CONTEXT_CHARS: usize = 40;

/// Where a comment points: the quoted text, the text around it and the block it was in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    /// The selected text.
    pub quote: String,
    /// Up to `CONTEXT_CHARS` characters before the quote, within its block.
    pub before: String,
    /// Up to `CONTEXT_CHARS` characters after the quote, within its block.
    pub after: String,
    /// Index of the block the quote was in, a hint for later searches.
    pub block: usize,
}

/// The result of looking an anchor up in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// The passage: its block and the byte range of the quote in that block's text.
    At {
        /// Index of the block.
        block: usize,
        /// Byte range of the quote in the block's text.
        range: Range<usize>,
    },
    /// The passage is no longer in the document.
    Lost,
}

/// Build the anchor for `range` (byte offsets on char boundaries) of `blocks[block]`.
pub fn anchor_for(blocks: &[&str], block: usize, range: Range<usize>) -> Anchor {
    let text = blocks[block];
    let before_text = &text[..range.start];
    let before_start = before_text.char_indices().rev().nth(CONTEXT_CHARS - 1).map_or(0, |(i, _)| i);
    let after_text = &text[range.end..];
    let after_end = after_text.char_indices().nth(CONTEXT_CHARS).map_or(after_text.len(), |(i, _)| i);
    Anchor {
        quote: text[range.clone()].to_string(),
        before: before_text[before_start..].to_string(),
        after: after_text[..after_end].to_string(),
        block,
    }
}

/// Every place `needle` occurs: (block, byte offset).
fn find_all(blocks: &[&str], needle: &str) -> Vec<(usize, usize)> {
    blocks.iter().enumerate().flat_map(|(b, text)| text.match_indices(needle).map(move |(i, _)| (b, i))).collect()
}

/// The occurrence in the block nearest `hint` (the first one on a tie).
fn nearest(found: &[(usize, usize)], hint: usize) -> Option<(usize, usize)> {
    found.iter().copied().min_by_key(|(b, _)| b.abs_diff(hint))
}

/// Find the passage `anchor` points to: the quote with both sides of context, then with one side,
/// then the quote alone (the only match, else the one in the block nearest the old one).
pub fn locate(blocks: &[&str], anchor: &Anchor) -> Found {
    if anchor.quote.is_empty() {
        return Found::Lost;
    }
    let quote = anchor.quote.as_str();
    let full = format!("{}{}{}", anchor.before, quote, anchor.after);
    let left = format!("{}{}", anchor.before, quote);
    let right = format!("{}{}", quote, anchor.after);
    let tiers = [(full, anchor.before.len()), (left, anchor.before.len()), (right, 0)];
    for (needle, skip) in tiers {
        if let Some((block, at)) = nearest(&find_all(blocks, &needle), anchor.block) {
            let start = at + skip;
            return Found::At { block, range: start..start + quote.len() };
        }
    }
    match nearest(&find_all(blocks, quote), anchor.block) {
        Some((block, start)) => Found::At { block, range: start..start + quote.len() },
        None => Found::Lost,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(blocks: &[&str], block: usize, quote: &str) -> Anchor {
        let start = blocks[block].find(quote).unwrap();
        anchor_for(blocks, block, start..start + quote.len())
    }

    fn at(block: usize, range: Range<usize>) -> Found {
        Found::At { block, range }
    }

    #[test]
    fn same_doc_finds_same_place() {
        let blocks = ["Intro text", "The quick brown fox jumps", "End"];
        let a = pin(&blocks, 1, "brown fox");
        assert_eq!(locate(&blocks, &a), at(1, 10..19));
    }

    #[test]
    fn block_moved_down_found_by_context() {
        let old = ["Intro", "The quick brown fox jumps"];
        let a = pin(&old, 1, "brown fox");
        let new = ["New one", "New two", "Intro", "The quick brown fox jumps"];
        assert_eq!(locate(&new, &a), at(3, 10..19));
    }

    #[test]
    fn quote_twice_picks_the_one_with_context() {
        let old = ["red apple here", "green apple there"];
        let a = pin(&old, 1, "apple");
        let new = ["green apple there", "red apple here"];
        assert_eq!(locate(&new, &a), at(0, 6..11));
    }

    #[test]
    fn context_changed_falls_back_to_unique_quote() {
        let old = ["alpha beta gamma"];
        let a = pin(&old, 0, "beta");
        let new = ["totally different words: beta, again"];
        assert_eq!(locate(&new, &a), at(0, 25..29));
    }

    #[test]
    fn quote_twice_without_context_prefers_nearest_block_hint() {
        let old = ["x", "y", "z one z", "w"];
        let mut a = pin(&old, 2, "one");
        a.before.clear();
        a.after.clear();
        let new = ["one", "q", "r", "s", "one"];
        // Hint block 2 is as far from 0 as from 4: the first wins. Move the hint to pick the other.
        assert_eq!(locate(&new, &a), at(0, 0..3));
        a.block = 4;
        assert_eq!(locate(&new, &a), at(4, 0..3));
    }

    #[test]
    fn quote_gone_is_lost() {
        let old = ["alpha beta gamma"];
        let a = pin(&old, 0, "beta");
        assert_eq!(locate(&["nothing here"], &a), Found::Lost);
    }

    #[test]
    fn rtl_and_emoji_cut_on_char_boundaries() {
        let before = "שלום עולם ".repeat(6);
        let text = format!("{before}😀quote😀{}", "מילה ".repeat(20));
        let blocks = [text.as_str()];
        let start = text.find("quote").unwrap();
        let a = anchor_for(&blocks, 0, start..start + 5);
        assert_eq!(a.before.chars().count(), CONTEXT_CHARS);
        assert_eq!(a.after.chars().count(), CONTEXT_CHARS);
        assert!(a.before.ends_with('😀'));
        assert!(a.after.starts_with('😀'));
        assert_eq!(locate(&blocks, &a), at(0, start..start + 5));

        // A 4-byte emoji exactly at the edge of the context is kept whole, the next one is cut off.
        let edge = format!("😀{}quote", "x".repeat(CONTEXT_CHARS - 1));
        let blocks = [edge.as_str()];
        let a = pin(&blocks, 0, "quote");
        assert_eq!(a.before, edge[..edge.len() - 5]);
        let longer = format!("😀😀{}quote", "x".repeat(CONTEXT_CHARS - 1));
        let blocks = [longer.as_str()];
        let a = pin(&blocks, 0, "quote");
        assert_eq!(a.before.chars().count(), CONTEXT_CHARS);
        assert!(a.before.starts_with('😀'));
    }

    #[test]
    fn code_block_quote_with_newlines() {
        let code = "fn main() {\n    println!(\"hi\");\n}\n";
        let old = ["intro", code];
        let a = pin(&old, 1, "{\n    println!");
        let new = ["added", "intro", code];
        let start = code.find('{').unwrap();
        assert_eq!(locate(&new, &a), at(2, start..start + "{\n    println!".len()));
    }
}
