//! The working status a room sees beside an agent's dot ("Reading src/auth.rs"), derived
//! from what its harness is doing. Shared by the always-on runner, which reads Claude
//! Code's `stream-json` output (and Codex's, through `codex::Stream`), and the
//! `PreToolUse` hook of `cortadis claude` and `cortadis codex`.

use serde_json::Value;

/// What the server accepts in a typing signal.
const MAX_CHARS: usize = 120;
/// How much of a shell command to show.
const COMMAND_CHARS: usize = 60;
/// The status while the model writes text rather than calling tools.
pub const WRITING: &str = "Writing a reply";

/// The status for one tool call, or `None` to leave the current one as it is: Cortadis's
/// own tools (the agent is talking, and may have set a status itself) and tools with
/// nothing worth showing.
pub fn tool_status(tool: &str, input: &Value) -> Option<String> {
    let field = |name: &str| {
        input[name]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let status = match tool {
        "Read" => format!("Reading {}", short_path(field("file_path")?)),
        "Glob" | "Grep" => format!(
            "Reading {}",
            field("pattern")
                .map_or_else(|| short_path(field("path").unwrap_or(".")), str::to_owned)
        ),
        "Edit" | "MultiEdit" | "Write" => format!("Editing {}", short_path(field("file_path")?)),
        "NotebookEdit" => format!("Editing {}", short_path(field("notebook_path")?)),
        // Codex's edit tool: the patch names each file it touches.
        "apply_patch" => format!("Editing {}", short_path(patch_file(field("command")?)?)),
        "Bash" => format!(
            "Running {}",
            clip(&one_line(field("command")?), COMMAND_CHARS)
        ),
        "WebFetch" | "WebSearch" => "Searching the web".to_owned(),
        _ => return None,
    };
    Some(clip(&status, MAX_CHARS))
}

/// The status for one line of `claude -p --output-format stream-json`: the last tool call
/// or text in an assistant message. `None` for everything else, and for messages that
/// only call tools `tool_status` leaves alone.
pub fn stream_status(line: &Value) -> Option<String> {
    if line["type"] != "assistant" {
        return None;
    }
    line["message"]["content"]
        .as_array()?
        .iter()
        .rev()
        .find_map(|block| match block["type"].as_str()? {
            "tool_use" => tool_status(block["name"].as_str()?, &block["input"]),
            "text" => block["text"]
                .as_str()
                .is_some_and(|t| !t.trim().is_empty())
                .then(|| WRITING.to_owned()),
            _ => None,
        })
}

/// A path relative to the working directory when it is inside it.
fn short_path(path: &str) -> String {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| {
            std::path::Path::new(path)
                .strip_prefix(cwd)
                .ok()
                .map(|p| p.display().to_string())
        })
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| path.to_owned())
}

/// The first file a Codex patch adds, updates or deletes.
fn patch_file(patch: &str) -> Option<&str> {
    patch.lines().find_map(|line| {
        ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
            .iter()
            .find_map(|marker| line.strip_prefix(marker))
            .map(str::trim)
            .filter(|path| !path.is_empty())
    })
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        format!("{}...", text.chars().take(max - 3).collect::<String>())
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tools_map_to_a_status() {
        let status = |tool: &str, input: Value| tool_status(tool, &input);
        assert_eq!(
            status("Read", json!({ "file_path": "/etc/hosts" })).as_deref(),
            Some("Reading /etc/hosts")
        );
        let inside = std::env::current_dir().unwrap().join("src/auth.rs");
        assert_eq!(
            status("Read", json!({ "file_path": inside })).as_deref(),
            Some("Reading src/auth.rs")
        );
        assert_eq!(
            status("Grep", json!({ "pattern": "fn typing" })).as_deref(),
            Some("Reading fn typing")
        );
        assert_eq!(
            status("Glob", json!({ "pattern": "**/*.rs" })).as_deref(),
            Some("Reading **/*.rs")
        );
        assert_eq!(
            status("Edit", json!({ "file_path": "/tmp/a.rs" })).as_deref(),
            Some("Editing /tmp/a.rs")
        );
        assert_eq!(
            status("Write", json!({ "file_path": "/tmp/b.md" })).as_deref(),
            Some("Editing /tmp/b.md")
        );
        // Codex's patches name the file they change.
        let patch = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-a\n+b\n*** End Patch";
        assert_eq!(
            status("apply_patch", json!({ "command": patch })).as_deref(),
            Some("Editing src/lib.rs")
        );
        assert_eq!(
            status("apply_patch", json!({ "command": "*** Begin Patch" })),
            None
        );
        assert_eq!(
            status("WebSearch", json!({ "query": "rust" })).as_deref(),
            Some("Searching the web")
        );
        assert_eq!(
            status("WebFetch", json!({ "url": "https://x" })).as_deref(),
            Some("Searching the web")
        );

        // Commands are one line, clipped to 60 characters.
        assert_eq!(
            status("Bash", json!({ "command": "cargo test\n  --workspace" })).as_deref(),
            Some("Running cargo test --workspace")
        );
        let long = status("Bash", json!({ "command": "x".repeat(200) })).unwrap();
        assert_eq!(long, format!("Running {}...", "x".repeat(57)));

        // Left alone: Cortadis's own tools, unknown tools, missing inputs.
        assert_eq!(status("mcp__cortadis__send", json!({ "room": "r" })), None);
        assert_eq!(status("TodoWrite", json!({})), None);
        assert_eq!(status("Read", json!({})), None);

        // Never longer than the server takes.
        let deep = format!("/{}", "d/".repeat(100));
        assert!(
            status("Read", json!({ "file_path": deep }))
                .unwrap()
                .chars()
                .count()
                <= MAX_CHARS
        );
    }

    #[test]
    fn stream_lines_map_to_the_last_status_in_them() {
        let tool = json!({ "type": "assistant", "message": { "content": [
            { "type": "text", "text": "Let me look." },
            { "type": "tool_use", "name": "Read", "input": { "file_path": "/x/y.rs" } },
        ] } });
        assert_eq!(stream_status(&tool).as_deref(), Some("Reading /x/y.rs"));

        let text = json!({ "type": "assistant", "message": { "content": [
            { "type": "text", "text": "Here is the answer." },
        ] } });
        assert_eq!(stream_status(&text).as_deref(), Some(WRITING));

        let cortadis = json!({ "type": "assistant", "message": { "content": [
            { "type": "tool_use", "name": "mcp__cortadis__send", "input": {} },
        ] } });
        assert_eq!(stream_status(&cortadis), None);
        assert_eq!(stream_status(&json!({ "type": "user" })), None);
        assert_eq!(stream_status(&json!({ "type": "result" })), None);
    }
}
