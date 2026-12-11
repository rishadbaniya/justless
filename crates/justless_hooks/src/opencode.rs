//! OpenCode v1 and v2 hook handlers (`justless hook-opencode <mode> [--global]`).
//!
//! Keeps shell parsing, read unwrapping, search compaction and observation
//! masking inside the Rust binary so the OpenCode plugin file stays a thin shim.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use justless_core::workspace::Workspace;

static RUN_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\[justless run-[A-Za-z0-9]+(?:\]| · )").expect("run marker regex")
});
static RECALL_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\[justless recall [0-9a-f]{64}(?:\]| · )").expect("recall marker regex")
});
static FOOTER_LINES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\n?\(End of file - total (\d+) lines\)\n?$").expect("footer regex")
});
static NUMBERED_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\d+\| ?(.*)$").expect("numbered line regex"));

pub(crate) fn hook(ws: &Workspace, mode: &str, input: &Value) -> Value {
    match mode {
        "check" => json!({"active": true}),
        "after-tool" => std::panic::catch_unwind(|| after_tool(ws, input))
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({})),
        "mask" => std::panic::catch_unwind(|| mask(ws, input))
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({})),
        _ => json!({}),
    }
}

fn is_compacted(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    text.starts_with("[justless ")
        || text.starts_with("[justless]")
        || (text.contains("[justless run-") && RUN_MARKER.is_match(text))
        || (text.contains("[justless recall ") && RECALL_MARKER.is_match(text))
}

fn has_tool_error(metadata: &Value) -> bool {
    let Some(map) = metadata.as_object() else {
        return false;
    };
    if map.get("error").is_some_and(truthy)
        || map.get("isError").is_some_and(truthy)
        || map.get("truncated") == Some(&Value::Bool(true))
    {
        return true;
    }
    map.get("exit")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_i64() != Some(0),
        _ => true,
    }
}

fn parse_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let s = value.as_str()?.trim();
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    })
}

fn after_tool(ws: &Workspace, input: &Value) -> Option<Value> {
    let tool = input["tool"].as_str()?.trim().to_ascii_lowercase();
    let output = input["output"].as_str()?;
    if output.is_empty() || is_compacted(output) {
        return None;
    }
    let cwd = input["cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(Path::new)
        .unwrap_or(&ws.cwd);
    let args = &input["input"];
    let metadata = &input["metadata"];
    let structured = &input["structured_output"];
    let session_id = input["session_id"].as_str().filter(|s| !s.is_empty());

    let next = match tool.as_str() {
        "bash" | "shell" => after_bash(ws, cwd, args, output, session_id),
        "read" => after_read(ws, cwd, args, output, metadata, structured, session_id),
        "grep" | "glob" => after_search(ws, cwd, &tool, args, output, metadata, session_id),
        _ => None,
    }?;
    (next != output && next.len() < output.len()).then(|| json!({ "output": next }))
}

fn after_bash(
    ws: &Workspace,
    cwd: &Path,
    args: &Value,
    output: &str,
    session_id: Option<&str>,
) -> Option<String> {
    let command = args["command"].as_str()?;
    if runs_configured_justless(command) {
        return None;
    }
    let mut payload = json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "tool_input": { "command": command },
        "tool_response": {
            "stdout": output,
            "stderr": "",
            "interrupted": false,
            "isImage": false,
        },
        "cwd": cwd.display().to_string(),
    });
    if let Some(id) = session_id {
        payload["session_id"] = json!(id);
    }
    let reply = crate::postroute::claude_bash(ws, &payload)?;
    reply["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
        .as_str()
        .map(str::to_owned)
}

/// Skip explicit calls to a custom `JUSTLESS_BIN` binary name as well; standard
/// `justless` calls and `JUSTLESS_DISABLE` are already filtered by `claude_bash`.
fn runs_configured_justless(command: &str) -> bool {
    let Some(bin) = std::env::var_os("JUSTLESS_BIN")
        .filter(|v| !v.is_empty())
        .and_then(|v| v.into_string().ok())
    else {
        return false;
    };
    let configured = bin.rsplit(['/', '\\']).next().unwrap_or(&bin);
    if configured.is_empty() || configured == "justless" || configured == "justless.exe" {
        return false;
    }
    shlex::split(command).is_some_and(|words| {
        words
            .iter()
            .any(|word| word.rsplit(['/', '\\']).next() == Some(configured))
    })
}

struct ReadExtract {
    content: String,
    start_line: u64,
    num_lines: u64,
    total_lines: u64,
}

fn extract_v1_read(raw: &str) -> Option<(String, u64, Option<u64>)> {
    if raw.contains("(File has more lines")
        || raw.contains("(Output truncated")
        || raw.contains("Use 'offset' to read beyond")
    {
        return None;
    }
    let trimmed = raw.trim_end();
    let mut footer_total = None;
    let body = if trimmed.starts_with("<file>\n") && trimmed.ends_with("</file>") {
        let mut inner = &trimmed["<file>\n".len()..trimmed.len() - "</file>".len()];
        if let Some(caps) = FOOTER_LINES.captures(inner) {
            footer_total = caps.get(1).and_then(|m| m.as_str().parse::<u64>().ok());
            if let Some(whole) = caps.get(0) {
                inner = &inner[..whole.start()];
            }
        }
        inner = inner.strip_suffix('\n').unwrap_or(inner);
        let mut unwrapped = Vec::new();
        if !inner.is_empty() {
            for line in inner.split('\n') {
                let caps = NUMBERED_LINE.captures(line)?;
                unwrapped.push(caps.get(1)?.as_str());
            }
        }
        unwrapped.join("\n")
    } else {
        raw.strip_suffix('\n').unwrap_or(raw).to_owned()
    };
    let num_lines = if body.is_empty() {
        0
    } else {
        body.split('\n').count() as u64
    };
    Some((body, num_lines, footer_total))
}

fn extract_v2_read(file_path: &Path, args: &Value, structured: &Value) -> Option<ReadExtract> {
    if structured["type"] != "text" {
        return None;
    }
    let content = structured["content"].as_str()?;
    let has_next = !structured["next"].is_null();
    let has_window = !args["offset"].is_null() || !args["limit"].is_null();
    if has_next && !has_window {
        return None;
    }
    if !has_window {
        let body = content.strip_suffix('\n').unwrap_or(content);
        if body.is_empty() {
            return None;
        }
        let num_lines = body.split('\n').count() as u64;
        return Some(ReadExtract {
            content: body.to_owned(),
            start_line: 1,
            num_lines,
            total_lines: num_lines,
        });
    }
    let num_lines = content.split('\n').count() as u64;
    if num_lines <= 150 {
        return None;
    }
    let start_line = structured["offset"].as_u64().unwrap_or(1);
    let total_lines = crate::global::read_regular_file(file_path)
        .ok()
        .map(|text| text.replace("\r\n", "\n").split('\n').count() as u64)?;
    Some(ReadExtract {
        content: content.to_owned(),
        start_line,
        num_lines,
        total_lines,
    })
}

fn after_read(
    ws: &Workspace,
    cwd: &Path,
    args: &Value,
    output: &str,
    metadata: &Value,
    structured: &Value,
    session_id: Option<&str>,
) -> Option<String> {
    let has_offset = !args["offset"].is_null();
    let has_limit = !args["limit"].is_null();
    if output.len() < 512 {
        return None;
    }
    if structured.is_object() {
        // OpenCode v2 sets `metadata.truncated = true` whenever `output.next` is
        // present, including explicit windowed reads; `extract_v2_read` gates
        // unbounded truncated reads via `structured["next"]`.
        if metadata["error"].as_bool() == Some(true) || metadata["isError"].as_bool() == Some(true)
        {
            return None;
        }
    } else if has_tool_error(metadata) {
        return None;
    }
    if args["allow_large"] == true || args["allow_large"] == "true" || !args["pages"].is_null() {
        return None;
    }
    let raw_path = args["filePath"]
        .as_str()
        .or_else(|| args["file_path"].as_str())
        .or_else(|| args["path"].as_str())?
        .trim();
    if raw_path.is_empty() {
        return None;
    }
    let file_path = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        cwd.join(raw_path)
    };

    let extracted = if structured.is_object() {
        extract_v2_read(&file_path, args, structured)?
    } else {
        let (content, num_lines, footer_total) = extract_v1_read(output)?;
        if num_lines == 0 {
            return None;
        }
        if has_offset || has_limit {
            if num_lines <= 150 {
                return None;
            }
            let offset = if has_offset {
                parse_u64(&args["offset"])?
            } else {
                1
            };
            if has_limit && parse_u64(&args["limit"]).is_none() {
                return None;
            }
            let total_lines = footer_total.or_else(|| parse_u64(&metadata["totalLines"]))?;
            ReadExtract {
                content,
                start_line: offset,
                num_lines,
                total_lines,
            }
        } else {
            ReadExtract {
                content,
                start_line: 1,
                num_lines,
                total_lines: footer_total.unwrap_or(num_lines),
            }
        }
    };

    let file_path_str = file_path.display().to_string();
    let mut tool_input = json!({ "file_path": file_path_str });
    if has_offset {
        tool_input["offset"] = json!(parse_u64(&args["offset"])?);
    }
    if has_limit {
        tool_input["limit"] = json!(parse_u64(&args["limit"])?);
    }
    let mut payload = json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Read",
        "cwd": cwd.display().to_string(),
        "tool_input": tool_input,
        "tool_response": {
            "type": "text",
            "file": {
                "filePath": file_path_str,
                "content": extracted.content,
                "startLine": extracted.start_line,
                "numLines": extracted.num_lines,
                "totalLines": extracted.total_lines,
            }
        }
    });
    if let Some(id) = session_id {
        payload["session_id"] = json!(id);
    }
    let reply = crate::agents::claude_read(ws, &payload);
    crate::agents::saw_claude_read(ws, &payload, reply.is_some());
    let reply = reply?;
    let content = reply["hookSpecificOutput"]["updatedToolOutput"]["file"]["content"]
        .as_str()
        .filter(|s| !s.is_empty())?;
    let note = reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .filter(|s| !s.is_empty());
    Some(match note {
        Some(note) => format!("{content}\n\n{note}"),
        None => content.to_owned(),
    })
}

fn after_search(
    ws: &Workspace,
    cwd: &Path,
    tool: &str,
    args: &Value,
    output: &str,
    metadata: &Value,
    session_id: Option<&str>,
) -> Option<String> {
    if output.len() < 1024 || has_tool_error(metadata) {
        return None;
    }
    let mut tool_input = serde_json::Map::new();
    if let Some(pattern) = args["pattern"].as_str() {
        tool_input.insert("pattern".into(), json!(pattern));
    }
    if let Some(path) = args["path"].as_str() {
        tool_input.insert("path".into(), json!(path));
    }
    if let Some(glob) = args["glob"].as_str().or_else(|| args["include"].as_str()) {
        tool_input.insert("glob".into(), json!(glob));
    }

    let (tool_name, tool_response) = if tool == "grep" {
        let num_lines = output.split('\n').count();
        (
            "Grep",
            json!({
                "mode": "content",
                "content": output,
                "numLines": num_lines,
                "numFiles": 1,
            }),
        )
    } else {
        let trimmed = output
            .strip_suffix("\r\n")
            .or_else(|| output.strip_suffix('\n'))
            .unwrap_or(output);
        let filenames: Vec<&str> = trimmed
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .filter(|line| !line.is_empty())
            .collect();
        if filenames.len() < 10
            || filenames
                .iter()
                .any(|f| f.starts_with('(') || f.starts_with("No ") || f.starts_with("Found "))
        {
            return None;
        }
        (
            "Glob",
            json!({
                "filenames": filenames,
                "numFiles": filenames.len(),
                "truncated": false,
            }),
        )
    };

    let mut payload = json!({
        "hook_event_name": "PostToolUse",
        "tool_name": tool_name,
        "cwd": cwd.display().to_string(),
        "tool_input": Value::Object(tool_input),
        "tool_response": tool_response,
    });
    if let Some(id) = session_id {
        payload["session_id"] = json!(id);
    }
    let reply = justless_reports::search::claude_tool_output(
        ws,
        &payload,
        justless_state::observations::archive,
    )?;
    let updated = &reply["hookSpecificOutput"]["updatedToolOutput"];
    let compact = if tool == "grep" {
        updated["content"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else {
        let list = updated["filenames"].as_array()?;
        let lines: Option<Vec<&str>> = list.iter().map(Value::as_str).collect();
        let lines = lines?;
        (!lines.is_empty()).then(|| lines.join("\n"))
    }?;
    let note = reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .filter(|s| !s.is_empty());
    Some(match note {
        Some(note) => format!("{compact}\n{note}"),
        None => compact,
    })
}

fn mask(ws: &Workspace, input: &Value) -> Option<Value> {
    let model = input["model"].as_str().filter(|s| !s.is_empty())?;
    let messages = input.get("messages")?.as_array()?;
    let mut req = json!({ "messages": messages });
    let changed = justless_state::observations::mask_opencode(ws, &mut req, Some(model)).ok()?;
    (changed > 0).then(|| json!({ "messages": req["messages"] }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::fs;
    use tempfile::TempDir;

    fn test_ws() -> (TempDir, Workspace) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let ws = Workspace::for_hook(Some(&root), None).unwrap();
        (dir, ws)
    }

    #[test]
    fn v2_shell_and_read_after_tool_compact_and_respect_kill_switches() {
        let (_dir, ws) = test_ws();

        // Large Rust file (>600 lines) for v2 read outlining.
        let mut src = String::new();
        for i in 0..700 {
            let _ = writeln!(src, "pub fn helper_{i:03}(x: u64) -> u64 {{ x + {i} }}");
        }
        let file = ws.root.join("src/big.rs");
        fs::write(&file, &src).unwrap();

        let rendered_read = format!("Read file src/big.rs, lines 1-700\n{src}");
        let read_reply = hook(
            &ws,
            "after-tool",
            &json!({
                "cwd": ws.root,
                "tool": "read",
                "input": { "path": "src/big.rs" },
                "output": rendered_read,
                "metadata": { "truncated": false },
                "structured_output": { "type": "text", "offset": 1, "content": src },
            }),
        );
        let outlined = read_reply["output"]
            .as_str()
            .expect("expected v2 read outline");
        assert!(outlined.len() < rendered_read.len());
        assert!(outlined.contains("helper_000"), "{outlined}");

        // Unbounded truncated v2 read (`next` present, no offset/limit) passes through.
        let truncated_reply = hook(
            &ws,
            "after-tool",
            &json!({
                "cwd": ws.root,
                "tool": "read",
                "input": { "path": "src/big.rs" },
                "output": rendered_read,
                "metadata": { "truncated": true },
                "structured_output": { "type": "text", "offset": 1, "next": 701, "content": src },
            }),
        );
        assert_eq!(truncated_reply, json!({}));

        // v2 `shell` output compacts verbose search results, while inline
        // `JUSTLESS_DISABLE=1` and explicit `justless` calls stay untouched.
        let mut matches = String::new();
        for i in 1..=250 {
            let _ = writeln!(
                matches,
                "src/big.rs:{i}:pub fn helper_{i:03}(x: u64) -> u64 {{ x + {i} }}"
            );
        }
        let shell_reply = hook(
            &ws,
            "after-tool",
            &json!({
                "cwd": ws.root,
                "tool": "shell",
                "input": { "command": "rg -n helper src" },
                "output": matches,
            }),
        );
        let compacted = shell_reply["output"]
            .as_str()
            .expect("expected v2 shell compaction");
        assert!(compacted.len() < matches.len());
        assert!(compacted.contains("[justless run-"), "{compacted}");

        let disabled_reply = hook(
            &ws,
            "after-tool",
            &json!({
                "cwd": ws.root,
                "tool": "shell",
                "input": { "command": "JUSTLESS_DISABLE=1 rg -n helper src" },
                "output": matches,
            }),
        );
        assert_eq!(disabled_reply, json!({}));

        let explicit_justless = hook(
            &ws,
            "after-tool",
            &json!({
                "cwd": ws.root,
                "tool": "shell",
                "input": { "command": "justless map" },
                "output": matches,
            }),
        );
        assert_eq!(explicit_justless, json!({}));
    }

    #[test]
    fn v2_mask_retires_superseded_and_content_block_results_and_holds_thinking_models() {
        let (_dir, ws) = test_ws();
        let body_a = "shell stdout line alpha\n".repeat(80);
        let body_b = "shell stdout line beta\n".repeat(80);
        let payload = json!({
            "cwd": ws.root,
            "model": "openai/gpt-5.5",
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        { "type": "tool-call", "id": "c1", "name": "shell", "input": { "command": "cargo test" } },
                        { "type": "tool-call", "id": "c2", "name": "shell", "input": { "command": "cargo test" } },
                        { "type": "tool-call", "id": "c3", "name": "read", "input": { "path": "img.png" } },
                    ]
                },
                {
                    "role": "tool",
                    "content": [
                        { "type": "tool-result", "id": "c1", "name": "shell", "result": { "type": "content", "value": [{ "type": "text", "text": body_a }] } },
                        { "type": "tool-result", "id": "c2", "name": "shell", "result": { "type": "content", "value": [{ "type": "text", "text": body_b }] } },
                        { "type": "tool-result", "id": "c3", "name": "read", "result": { "type": "content", "value": [{ "type": "text", "text": "Image read" }, { "type": "file", "uri": "data:image/png;base64,AA==", "mime": "image/png" }] } },
                    ]
                }
            ]
        });
        let masked = hook(&ws, "mask", &payload);
        let retired = masked["messages"][1]["content"][0]["result"]["value"][0]["text"]
            .as_str()
            .expect("superseded v2 shell result should be retired");
        assert!(retired.starts_with("[justless recall "), "{retired}");
        assert!(retired.contains("superseded Bash cargo test"), "{retired}");
        assert_eq!(
            masked["messages"][1]["content"][1]["result"]["value"][0]["text"],
            body_b
        );
        // Media attachment stays protected.
        assert_eq!(
            masked["messages"][1]["content"][2]["result"]["value"][1]["type"],
            "file"
        );

        // Models with preserved thinking stay untouched.
        let mut held = payload;
        held["model"] = json!("anthropic/claude-opus-5-5");
        assert_eq!(hook(&ws, "mask", &held), json!({}));
    }
}
