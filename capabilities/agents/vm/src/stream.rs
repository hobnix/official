//! What is read from Claude Code's `stream-json` output (ADR 0053 R12). It comes from the VM: anything may be in it, and only
//! closed values and limited text leave this file.

use agents_runtime::{Activity, Error, Event};
use serde_json::Value;

/// How the last turn ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// No `result` line: the process was killed or is still writing.
    None,
    Success,
    Failed(Error),
}

pub(crate) fn lines(data: &[u8]) -> impl Iterator<Item = Value> + '_ {
    data.split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
}

fn subagent(name: &str) -> Option<String> {
    let plain = !name.is_empty()
        && name.len() <= 40
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    plain.then(|| name.to_string())
}

fn activity(tool: &str, input: &Value) -> Activity {
    match tool {
        "Read" | "Glob" | "Grep" => Activity::Reading,
        "Edit" | "Write" | "NotebookEdit" => Activity::Editing,
        "Bash"
            if input["command"]
                .as_str()
                .is_some_and(|c| c.contains("test") || c.contains("scripts/dev/t ")) =>
        {
            Activity::Testing
        }
        _ => Activity::Working,
    }
}

pub(crate) fn events(data: &[u8]) -> Vec<Event> {
    let mut events = Vec::new();
    for line in lines(data) {
        if line["type"] != "assistant" {
            continue;
        }
        for block in line["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_use" {
                continue;
            }
            let tool = block["name"].as_str().unwrap_or_default();
            events.push(Event {
                activity: activity(tool, &block["input"]),
                subagent: matches!(tool, "Task" | "Agent")
                    .then(|| block["input"]["subagent_type"].as_str().and_then(subagent))
                    .flatten(),
            });
        }
    }
    events
}

pub(crate) fn end(data: &[u8]) -> End {
    let (mut category, mut reset_at, mut result) = (String::new(), None, None);
    for line in lines(data) {
        if line["type"] == "system" && line["subtype"] == "api_retry" {
            category = line["error"].as_str().unwrap_or_default().to_string();
            reset_at = line["usage_limit"]["resets_at"].as_i64().or(reset_at);
        }
        // not in the documentation; seen from version 2.1.358
        let info = &line["rate_limit_info"];
        if line["type"] == "rate_limit_event" && info["status"] == "rejected" {
            category = "rate_limit".into();
            reset_at = info["resetsAt"].as_i64().or(reset_at);
        }
        if line["type"] == "result" {
            result = Some(line);
        }
    }
    let Some(result) = result else {
        return End::None;
    };
    // an API error still says subtype "success": `is_error` decides
    if result["is_error"].as_bool() != Some(true) && result["subtype"] == "success" {
        return End::Success;
    }
    let status = result["api_error_status"].as_i64();
    End::Failed(match status {
        Some(429) => Error::Limit { reset_at },
        Some(401 | 403) => Error::Auth,
        _ if category == "rate_limit" => Error::Limit { reset_at },
        _ if category == "authentication_failed" => Error::Auth,
        _ => Error::Crashed(
            result["subtype"]
                .as_str()
                .unwrap_or("error")
                .chars()
                .take(60)
                .collect(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_become_a_closed_set() {
        let data = br#"{"type":"system","subtype":"init"}
{"type":"assistant","message":{"content":[{"type":"text","text":"x"},{"type":"tool_use","name":"Read","input":{}}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Task","input":{"subagent_type":"reviewer"}}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Agent","input":{"subagent_type":"<b>"}}]}}
not json
"#;
        let found = events(data);
        assert_eq!(
            found.iter().map(|e| e.activity).collect::<Vec<_>>(),
            vec![
                Activity::Reading,
                Activity::Testing,
                Activity::Working,
                Activity::Working
            ]
        );
        assert_eq!(found[2].subagent.as_deref(), Some("reviewer"));
        assert_eq!(found[3].subagent, None);
    }

    #[test]
    fn a_limit_and_a_missing_sign_in_are_told_apart() {
        let limit = br#"{"type":"system","subtype":"api_retry","error":"rate_limit","usage_limit":{"resets_at":77}}
{"type":"result","subtype":"success","is_error":true,"api_error_status":429}"#;
        assert_eq!(end(limit), End::Failed(Error::Limit { reset_at: Some(77) }));
        let seen =
            br#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":99}}
{"type":"result","subtype":"success","is_error":true}"#;
        assert_eq!(end(seen), End::Failed(Error::Limit { reset_at: Some(99) }));
        let auth =
            br#"{"type":"result","subtype":"success","is_error":true,"api_error_status":401}"#;
        assert_eq!(end(auth), End::Failed(Error::Auth));
        assert_eq!(
            end(br#"{"type":"result","subtype":"success","is_error":false}"#),
            End::Success
        );
        assert_eq!(end(b"{\"type\":\"assistant\"}"), End::None);
    }
}
