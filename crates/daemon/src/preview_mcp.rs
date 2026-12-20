//! The `preview-mcp` tool server: a stdio MCP server giving Claude Code a `show_in_preview` tool and, with a comment
//! store, `list_comments` and `resolve_comment` for the review comments a user sends from the preview.
//!
//! Newline-delimited JSON-RPC 2.0 on stdin/stdout. Stdout carries protocol messages only, so nothing here logs.
//! The tool result text is read back out of the transcript, so its format is a contract: `Shown in preview:`
//! (`claude_index::sent_files::SHOWN_HEADER`), then lines `- <absolute path>`, then optionally `Rejected:` and its
//! lines. The format is frozen: an older daemon may read transcripts written by a newer `preview-mcp` after a
//! reinstall.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use claude_index::sent_files::SHOWN_HEADER;
use protocol::comments::{Comment, CommentState};
use serde_json::{Value, json};

use crate::comments::{CommentError, CommentStore};

/// The one tool's description, as Claude sees it.
const TOOL_DESCRIPTION: &str = "Show one or more files to the user in Gantry's preview pane beside the terminal.";

/// The most paths one call may show.
const MAX_PATHS: usize = 20;

/// Answer one JSON-RPC message; `None` for a notification (no `id`).
pub fn handle(message: &Value, cwd: &Path, home: Option<&Path>, store: Option<&CommentStore>) -> Option<Value> {
    let id = message.get("id")?.clone();
    let result = match message.get("method").and_then(Value::as_str) {
        Some("initialize") => json!({
            "protocolVersion": message["params"]["protocolVersion"].clone(),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "gantry-preview", "version": protocol::build::VERSION},
        }),
        Some("tools/list") => json!({"tools": [tool(), list_comments_tool(), resolve_comment_tool()]}),
        Some("tools/call") => call(&message["params"], cwd, home, store),
        Some("ping") => json!({}),
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "Method not found"},
            }));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// Read newline-delimited JSON-RPC messages from `input` until EOF and write each answer to `output`.
pub fn run(
    input: impl BufRead,
    mut output: impl Write,
    cwd: &Path,
    home: Option<&Path>,
    store: Option<&CommentStore>,
) -> io::Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(response) = handle(&message, cwd, home, store) {
            writeln!(output, "{response}")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn tool() -> Value {
    json!({
        "name": "show_in_preview",
        "description": TOOL_DESCRIPTION,
        "inputSchema": {
            "type": "object",
            "properties": {
                "paths": {
                    "type": "array",
                    "items": {"type": "string"},
                    "minItems": 1,
                    "maxItems": MAX_PATHS,
                    "description": "File paths, absolute or relative to the session's working directory.",
                },
                "caption": {"type": "string", "description": "Optional short caption."},
            },
            "required": ["paths"],
        },
    })
}

/// The paths a call asks for: `paths` when it is a valid list, else a string `path`, else a string `file_path`.
fn requested_paths(arguments: &Value) -> Option<Vec<&str>> {
    if let Some(list) = arguments.get("paths").and_then(Value::as_array) {
        let strings: Option<Vec<&str>> = list.iter().map(Value::as_str).collect();
        if let Some(strings) = strings.filter(|strings| (1..=MAX_PATHS).contains(&strings.len())) {
            return Some(strings);
        }
    }
    ["path", "file_path"].iter().find_map(|key| arguments.get(*key).and_then(Value::as_str)).map(|path| vec![path])
}

/// `given` as an absolute path: `~` through `home`, a relative path against `cwd`. Nothing is canonicalized.
fn resolve(given: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    let expanded = match (home, given.strip_prefix('~')) {
        (Some(home), Some("")) => home.to_path_buf(),
        (Some(home), Some(rest)) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => PathBuf::from(given),
    };
    cwd.join(expanded)
}

fn call(params: &Value, cwd: &Path, home: Option<&Path>, store: Option<&CommentStore>) -> Value {
    match params["name"].as_str() {
        Some("list_comments") => return list_comments(&params["arguments"], cwd, home, store),
        Some("resolve_comment") => return resolve_comment(&params["arguments"], cwd, home, store),
        _ => {}
    }
    let Some(requested) = requested_paths(&params["arguments"]) else {
        return tool_result("paths must be a list of 1-20 strings", true);
    };
    let mut shown = Vec::new();
    let mut rejected = Vec::new();
    for given in requested {
        let path = resolve(given, cwd, home);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => shown.push(path),
            Ok(_) => rejected.push(format!("- {given}: not a file ({})", path.display())),
            Err(_) => rejected.push(format!("- {given}: not found ({})", path.display())),
        }
    }
    let mut sections = Vec::new();
    if !shown.is_empty() {
        let lines: Vec<String> = shown.iter().map(|path| format!("- {}", path.display())).collect();
        sections.push(format!("{SHOWN_HEADER}\n{}", lines.join("\n")));
    }
    if !rejected.is_empty() {
        sections.push(format!("Rejected:\n{}", rejected.join("\n")));
    }
    tool_result(&sections.join("\n"), shown.is_empty())
}

fn list_comments_tool() -> Value {
    json!({
        "name": "list_comments",
        "description": "List the review comments the user wrote in Gantry on a file shown in the preview pane.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file, absolute or relative to the session's working directory."},
                "state": {
                    "type": "string",
                    "enum": ["open", "sent", "resolved", "all"],
                    "description": "Which comments; by default the open and sent ones.",
                },
            },
            "required": ["path"],
        },
    })
}

fn resolve_comment_tool() -> Value {
    json!({
        "name": "resolve_comment",
        "description": "Mark a review comment as addressed, with a one-line note of what you did.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file, absolute or relative to the session's working directory."},
                "id": {"type": "string", "description": "The comment's id, such as c7."},
                "note": {"type": "string", "description": "One line on what you did."},
            },
            "required": ["path", "id", "note"],
        },
    })
}

const NO_STORE: &str = "Comments are not available: this plugin was written by an older Gantry. Restart Gantry.";

/// The file named by the call's `path`, resolved.
fn comment_path(arguments: &Value, cwd: &Path, home: Option<&Path>) -> Option<PathBuf> {
    arguments.get("path").and_then(Value::as_str).filter(|path| !path.is_empty()).map(|path| resolve(path, cwd, home))
}

fn list_comments(arguments: &Value, cwd: &Path, home: Option<&Path>, store: Option<&CommentStore>) -> Value {
    let Some(store) = store else {
        return tool_result(NO_STORE, true);
    };
    let Some(path) = comment_path(arguments, cwd, home) else {
        return tool_result("path must be a string", true);
    };
    let state = arguments.get("state").and_then(Value::as_str).unwrap_or("");
    let comments = match store.load(&path) {
        Ok(comments) => comments,
        Err(err) => return tool_result(&format!("could not read the comments: {err}"), true),
    };
    let wanted = |comment: &Comment| match state {
        "all" => true,
        "open" => comment.state == CommentState::Open,
        "sent" => comment.state == CommentState::Sent,
        "resolved" => comment.state == CommentState::Resolved,
        _ => comment.state != CommentState::Resolved,
    };
    let blocks: Vec<String> = comments.iter().filter(|comment| wanted(comment)).map(comment_block).collect();
    if blocks.is_empty() {
        return tool_result("No comments.", false);
    }
    tool_result(&blocks.join("\n\n"), false)
}

fn comment_block(comment: &Comment) -> String {
    let state = match comment.state {
        CommentState::Open => "open",
        CommentState::Sent => "sent",
        CommentState::Resolved => "resolved",
    };
    let mut block = format!("{} [{state}] on \"{}\"\n{}", comment.id, comment.quote, comment.text);
    if let (CommentState::Resolved, Some(note)) = (comment.state, &comment.note) {
        block.push_str(&format!("\nClaude: {note}"));
    }
    block
}

fn resolve_comment(arguments: &Value, cwd: &Path, home: Option<&Path>, store: Option<&CommentStore>) -> Value {
    let Some(store) = store else {
        return tool_result(NO_STORE, true);
    };
    let Some(path) = comment_path(arguments, cwd, home) else {
        return tool_result("path must be a string", true);
    };
    let id = arguments.get("id").and_then(Value::as_str).unwrap_or("");
    let note = arguments.get("note").and_then(Value::as_str).unwrap_or("").trim();
    if note.is_empty() {
        return tool_result("note must say in one line what you did", true);
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    match store.resolve(&path, id, note, now_ms) {
        Ok(comment) => tool_result(&format!("Resolved {}.", comment.id), false),
        Err(CommentError::Io(err)) => tool_result(&format!("could not save the comment: {err}"), true),
        // `resolve` never answers `NotOpen`; the only other failure is an unknown id.
        Err(_) => tool_result(&format!("no comment {id} on {}", path.display()), true),
    }
}

fn tool_result(text: &str, is_error: bool) -> Value {
    if is_error {
        json!({"content": [{"type": "text", "text": text}], "isError": true})
    } else {
        json!({"content": [{"type": "text", "text": text}]})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Env {
        cwd: tempfile::TempDir,
        home: tempfile::TempDir,
    }

    fn env() -> Env {
        let cwd = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::write(cwd.path().join("a.md"), "a").unwrap();
        fs::create_dir(cwd.path().join("sub dir")).unwrap();
        fs::write(cwd.path().join("sub dir/ü.png"), "p").unwrap();
        fs::create_dir(cwd.path().join("d")).unwrap();
        fs::write(home.path().join("x.md"), "x").unwrap();
        Env { cwd, home }
    }

    fn call(env: &Env, arguments: Value) -> Value {
        call_tool(env, "show_in_preview", arguments, None)
    }

    fn call_tool(env: &Env, name: &str, arguments: Value, store: Option<&CommentStore>) -> Value {
        let message = json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}});
        handle(&message, env.cwd.path(), Some(env.home.path()), store).unwrap()
    }

    fn store() -> (tempfile::TempDir, CommentStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = CommentStore::new(dir.path().to_path_buf());
        (dir, store)
    }

    fn add(store: &CommentStore, path: &Path, text: &str) {
        let new = protocol::comments::NewComment {
            quote: "the quote".into(),
            before: String::new(),
            after: String::new(),
            block: 0,
            text: text.into(),
        };
        store.add(path, new, 1).unwrap();
    }

    fn text(response: &Value) -> String {
        response["result"]["content"][0]["text"].as_str().unwrap().to_string()
    }

    fn is_error(response: &Value) -> bool {
        response["result"]["isError"].as_bool().unwrap_or(false)
    }

    #[test]
    fn initialize_echoes_the_protocol_version() {
        let env = env();
        let message = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}});
        let response = handle(&message, env.cwd.path(), None, None).unwrap();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(response["result"]["capabilities"], json!({"tools": {}}));
        assert_eq!(response["result"]["serverInfo"]["name"], "gantry-preview");
        assert_eq!(response["result"]["serverInfo"]["version"], protocol::build::VERSION);
    }

    #[test]
    fn tools_list_has_three_tools() {
        let env = env();
        let message = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
        let response = handle(&message, env.cwd.path(), None, None).unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        assert_eq!(tools[1]["name"], "list_comments");
        assert_eq!(tools[2]["name"], "resolve_comment");
        assert_eq!(tools[0]["name"], "show_in_preview");
        assert_eq!(
            tools[0]["description"],
            "Show one or more files to the user in Gantry's preview pane beside the terminal."
        );
        assert_eq!(tools[0]["inputSchema"]["required"], json!(["paths"]));
        assert_eq!(tools[0]["inputSchema"]["properties"]["paths"]["maxItems"], 20);
    }

    #[test]
    fn relative_and_home_paths_resolve() {
        let env = env();
        let response = call(&env, json!({"paths": ["a.md", "~/x.md"]}));
        assert!(!is_error(&response));
        let expected = format!(
            "Shown in preview:\n- {}\n- {}",
            env.cwd.path().join("a.md").display(),
            env.home.path().join("x.md").display()
        );
        assert_eq!(text(&response), expected);
    }

    #[test]
    fn missing_and_folder_paths_are_rejected_with_reasons() {
        let env = env();
        let response = call(&env, json!({"paths": ["a.md", "nope.md", "d"]}));
        assert!(!is_error(&response));
        let cwd = env.cwd.path().display();
        let expected = format!(
            "Shown in preview:\n- {cwd}/a.md\nRejected:\n- nope.md: not found ({cwd}/nope.md)\n- d: not a file ({cwd}/d)"
        );
        assert_eq!(text(&response), expected);
    }

    #[test]
    fn all_missing_is_an_error() {
        let env = env();
        let response = call(&env, json!({"paths": ["nope.md"]}));
        assert!(is_error(&response));
        assert!(text(&response).contains("Rejected:\n- nope.md: not found"));
        assert!(!text(&response).contains("Shown in preview:"));
    }

    #[test]
    fn path_and_file_path_aliases_are_accepted() {
        let env = env();
        let response = call(&env, json!({"path": "a.md"}));
        assert!(!is_error(&response));
        assert!(text(&response).contains(&format!("- {}", env.cwd.path().join("a.md").display())));
        let abs = env.cwd.path().join("sub dir/ü.png");
        let response = call(&env, json!({"file_path": abs.to_str().unwrap()}));
        assert!(!is_error(&response));
        assert!(text(&response).contains(&format!("- {}", abs.display())));
    }

    #[test]
    fn bad_paths_argument_is_an_error() {
        let env = env();
        for arguments in [json!({"paths": []}), json!({"paths": "a.md"}), json!({})] {
            let response = call(&env, arguments);
            assert!(is_error(&response));
            assert_eq!(text(&response), "paths must be a list of 1-20 strings");
        }
    }

    #[test]
    fn list_comments_returns_open_and_sent_by_default() {
        let env = env();
        let (_dir, store) = store();
        let path = env.cwd.path().join("a.md");
        add(&store, &path, "one");
        add(&store, &path, "two");
        add(&store, &path, "three");
        store.mark_sent(&path, &["c2".to_string()], None, 2).unwrap();
        store.resolve(&path, "c3", "fixed", 3).unwrap();
        let response = call_tool(&env, "list_comments", json!({"path": "a.md"}), Some(&store));
        assert!(!is_error(&response));
        assert_eq!(text(&response), "c1 [open] on \"the quote\"\none\n\nc2 [sent] on \"the quote\"\ntwo");
        for state in ["resolved", "all"] {
            let response = call_tool(&env, "list_comments", json!({"path": "a.md", "state": state}), Some(&store));
            assert!(text(&response).contains("c3 [resolved] on \"the quote\"\nthree\nClaude: fixed"));
        }
        let response = call_tool(&env, "list_comments", json!({"path": "a.md", "state": "resolved"}), Some(&store));
        assert!(!text(&response).contains("c1"));
    }

    #[test]
    fn resolve_comment_needs_a_note() {
        let env = env();
        let (_dir, store) = store();
        let path = env.cwd.path().join("a.md");
        add(&store, &path, "one");
        let response =
            call_tool(&env, "resolve_comment", json!({"path": "a.md", "id": "c1", "note": "  "}), Some(&store));
        assert!(is_error(&response));
        let response =
            call_tool(&env, "resolve_comment", json!({"path": "a.md", "id": "c1", "note": "done"}), Some(&store));
        assert!(!is_error(&response));
        assert_eq!(store.load(&path).unwrap()[0].note.as_deref(), Some("done"));
    }

    #[test]
    fn resolve_comment_unknown_id_is_an_error() {
        let env = env();
        let (_dir, store) = store();
        let response =
            call_tool(&env, "resolve_comment", json!({"path": "a.md", "id": "c9", "note": "x"}), Some(&store));
        assert!(is_error(&response));
        assert!(text(&response).contains("no comment c9"));
    }

    #[test]
    fn relative_and_home_paths_reach_the_comments_added_by_absolute_path() {
        let env = env();
        let (_dir, store) = store();
        // The GUI adds by absolute path; Claude names the same file three ways.
        add(&store, &env.cwd.path().join("a.md"), "in cwd");
        add(&store, &env.home.path().join("x.md"), "in home");
        for (given, expected) in [("a.md", "in cwd"), ("~/x.md", "in home")] {
            let response = call_tool(&env, "list_comments", json!({"path": given}), Some(&store));
            assert_eq!(text(&response), format!("c1 [open] on \"the quote\"\n{expected}"), "{given}");
        }
        let absolute = env.cwd.path().join("a.md");
        let response = call_tool(&env, "list_comments", json!({"path": absolute.to_str().unwrap()}), Some(&store));
        assert!(text(&response).ends_with("in cwd"));
        for (given, file) in [("a.md", env.cwd.path().join("a.md")), ("~/x.md", env.home.path().join("x.md"))] {
            let arguments = json!({"path": given, "id": "c1", "note": "done"});
            let response = call_tool(&env, "resolve_comment", arguments, Some(&store));
            assert!(!is_error(&response), "{given}");
            assert_eq!(store.load(&file).unwrap()[0].note.as_deref(), Some("done"), "{given}");
        }
        let response = call_tool(&env, "list_comments", json!({"path": "~/other.md"}), Some(&store));
        assert_eq!(text(&response), "No comments.");
    }

    #[test]
    fn no_store_means_comment_tools_error() {
        let env = env();
        for (name, arguments) in [
            ("list_comments", json!({"path": "a.md"})),
            ("resolve_comment", json!({"path": "a.md", "id": "c1", "note": "x"})),
        ] {
            let response = call_tool(&env, name, arguments, None);
            assert!(is_error(&response));
            assert!(text(&response).contains("older Gantry"));
        }
    }

    #[test]
    fn notifications_get_no_answer() {
        let env = env();
        let message = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        assert!(handle(&message, env.cwd.path(), None, None).is_none());
    }

    #[test]
    fn unknown_method_with_an_id_is_an_error() {
        let env = env();
        let message = json!({"jsonrpc":"2.0","id":3,"method":"nope/nope"});
        let response = handle(&message, env.cwd.path(), None, None).unwrap();
        assert_eq!(response["error"]["code"], -32601);
        assert_eq!(response["id"], 3);
    }

    #[test]
    fn run_answers_each_line() {
        let env = env();
        let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n\
                     {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\
                     {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"x\"}}\n";
        let mut output = Vec::new();
        run(input.as_bytes(), &mut output, env.cwd.path(), None, None).unwrap();
        let lines: Vec<Value> =
            String::from_utf8(output).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[1]["id"], 2);
    }
}
