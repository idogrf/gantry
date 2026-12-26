//! Find a URL at a position in a line of terminal text.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s<>"'`]+"#).expect("valid URL regex"));

/// A path starting the line or after a space, bracket, quote, `=` or `,` (so `and/or` is not one).
static PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:^|[\s(\[{<"'`=,])(~?/[^\s<>"'`()\[\]{}]+)"#).expect("valid path regex"));

/// A `:line` or `:line:col` suffix.
static LINE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r":\d+(?::\d+)?$").expect("valid suffix regex"));

const TRAILING: [char; 8] = ['.', ',', ')', ']', ';', ':', '!', '?'];

/// A link found in a line of terminal text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// Columns (char indices) the link covers.
    pub cols: Range<usize>,
    /// What it points at.
    pub target: Target,
}

/// What a link points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A web address, without trailing punctuation.
    Url(String),
    /// An absolute file path (`/…` or `~/…`) as written, without a `:line` / `:line:col` suffix.
    Path(String),
}

/// Return the link covering char index `col` of `line`.
/// A clicked path on this machine: `~/` is `home`; `None` without one.
pub fn local_path(written: &str, home: Option<&Path>) -> Option<PathBuf> {
    match written.strip_prefix("~/") {
        Some(rest) => Some(home?.join(rest)),
        None => Some(PathBuf::from(written)),
    }
}

/// A path clicked in a dev container pane, on this machine: under the session's folder in the container (`inside`)
/// it is the same path under its folder here (`outside`); anything else, `~/` included, is unknown.
pub fn container_path(written: &str, inside: &Path, outside: &Path) -> Option<PathBuf> {
    let rest = Path::new(written).strip_prefix(inside).ok()?;
    Some(if rest.as_os_str().is_empty() { outside.to_path_buf() } else { outside.join(rest) })
}

/// A URL wins over a path inside it.
pub fn link_at(line: &str, col: usize) -> Option<Link> {
    url_at(line, col).or_else(|| path_at(line, col))
}

fn url_at(line: &str, col: usize) -> Option<Link> {
    URL.find_iter(line).find_map(|found| {
        let url = found.as_str().trim_end_matches(TRAILING);
        let start = line[..found.start()].chars().count();
        let cols = start..start + url.chars().count();
        cols.contains(&col).then(|| Link { cols, target: Target::Url(url.to_string()) })
    })
}

fn path_at(line: &str, col: usize) -> Option<Link> {
    PATH.captures_iter(line).find_map(|caps| {
        let found = caps.get(1)?;
        let written = found.as_str().trim_end_matches(TRAILING);
        let path = LINE_SUFFIX.find(written).map_or(written, |suffix| &written[..suffix.start()]);
        if !plausible(path) {
            return None;
        }
        let start = line[..found.start()].chars().count();
        let cols = start..start + path.chars().count();
        cols.contains(&col).then(|| Link { cols, target: Target::Path(path.to_string()) })
    })
}

/// Whether a matched path looks like a file path: `~/` and something, two segments, or one with an extension
/// (so `/s` is not one).
fn plausible(path: &str) -> bool {
    if let Some(rest) = path.strip_prefix("~/") {
        return !rest.is_empty();
    }
    let rest = &path[1..];
    let last = rest.rsplit('/').next().unwrap_or(rest);
    let extension = last.rfind('.').is_some_and(|dot| dot > 0 && last[dot + 1..].starts_with(char::is_alphanumeric));
    rest.trim_end_matches('/').contains('/') || extension
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn url_at(line: &str, col: usize) -> Option<String> {
        match link_at(line, col)?.target {
            Target::Url(url) => Some(url),
            Target::Path(_) => None,
        }
    }

    fn path_at(line: &str, col: usize) -> Option<String> {
        match link_at(line, col)?.target {
            Target::Path(path) => Some(path),
            Target::Url(_) => None,
        }
    }

    #[test]
    fn finds_url_under_column() {
        let line = "see https://example.com/a?b=1 now";
        assert_eq!(url_at(line, 4).as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(url_at(line, 28).as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(url_at(line, 2), None);
        assert_eq!(url_at(line, 30), None);
    }

    #[test]
    fn trailing_punctuation_is_not_part_of_url() {
        assert_eq!(url_at("(https://x.io/p).", 5).as_deref(), Some("https://x.io/p"));
    }

    #[test]
    fn link_reports_its_column_range() {
        let link = link_at("see https://x.io/p now", 6).unwrap();
        assert_eq!((link.cols, link.target), (4..18, Target::Url("https://x.io/p".into())));
    }

    #[test]
    fn columns_count_chars_not_bytes() {
        let line = "שלום http://a.b";
        assert_eq!(url_at(line, 5).as_deref(), Some("http://a.b"));
    }

    #[test]
    fn finds_absolute_path_under_column() {
        let line = "wrote /home/me/proj/report.md today";
        assert_eq!(path_at(line, 6).as_deref(), Some("/home/me/proj/report.md"));
        assert_eq!(path_at(line, 28).as_deref(), Some("/home/me/proj/report.md"));
        assert_eq!(path_at(line, 4), None);
        assert_eq!(path_at(line, 30), None);
    }

    #[test]
    fn finds_home_relative_path() {
        assert_eq!(path_at("see ~/notes.md", 5).as_deref(), Some("~/notes.md"));
    }

    #[test]
    fn line_and_column_suffix_is_dropped() {
        assert_eq!(path_at("at /src/main.rs:42 here", 5).as_deref(), Some("/src/main.rs"));
        assert_eq!(path_at("at /src/main.rs:42:7.", 5).as_deref(), Some("/src/main.rs"));
        let link = link_at("at /src/main.rs:42", 5).unwrap();
        assert_eq!(link.cols, 3..15);
    }

    #[test]
    fn path_in_backticks_or_parens_drops_the_marks() {
        assert_eq!(path_at("`/a/b.py`", 2).as_deref(), Some("/a/b.py"));
        assert_eq!(path_at("(see /a/b.py).", 6).as_deref(), Some("/a/b.py"));
        assert_eq!(path_at("'/a/b.py',", 2).as_deref(), Some("/a/b.py"));
    }

    #[test]
    fn single_segment_needs_an_extension() {
        assert_eq!(path_at("/report.md", 1).as_deref(), Some("/report.md"));
        assert_eq!(path_at("see /s now", 4), None);
        assert_eq!(path_at("a / b", 2), None);
        assert_eq!(path_at("/.", 0), None);
    }

    #[test]
    fn slash_inside_a_word_is_not_a_path() {
        assert_eq!(path_at("and/or", 3), None);
        assert_eq!(path_at("src/main.rs", 4), None);
        assert_eq!(path_at("1/2/3", 1), None);
    }

    #[test]
    fn url_wins_over_its_path_part() {
        assert_eq!(url_at("https://x.io/a/b.md", 14).as_deref(), Some("https://x.io/a/b.md"));
    }

    #[test]
    fn path_columns_count_chars_not_bytes() {
        let line = "קובץ /a/b.md";
        assert_eq!(path_at(line, 6).as_deref(), Some("/a/b.md"));
        assert_eq!(link_at(line, 6).unwrap().cols, 5..12);
    }

    #[test]
    fn local_path_expands_home() {
        let home = Path::new("/home/me");
        assert_eq!(local_path("~/a.md", Some(home)), Some(PathBuf::from("/home/me/a.md")));
        assert_eq!(local_path("/etc/x.conf", Some(home)), Some(PathBuf::from("/etc/x.conf")));
        assert_eq!(local_path("~/a.md", None), None);
    }

    #[test]
    fn container_path_maps_through_the_session_folders() {
        let (inside, outside) = (Path::new("/workspaces/proj"), Path::new("/home/me/proj"));
        let map = |written| container_path(written, inside, outside);
        assert_eq!(map("/workspaces/proj/src/a.py"), Some(PathBuf::from("/home/me/proj/src/a.py")));
        assert_eq!(map("/workspaces/proj"), Some(PathBuf::from("/home/me/proj")));
        assert_eq!(map("/workspaces/project2/a.py"), None);
        assert_eq!(map("/etc/hosts.txt"), None);
        assert_eq!(map("~/a.md"), None);
    }
}
