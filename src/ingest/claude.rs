use serde_json::Value;

use super::parser::{ParsedEvent, Tokens, Usage, count, string};

pub fn parse(row: &Value) -> Option<ParsedEvent> {
    let role = match row["type"].as_str()? {
        "assistant" => "assistant",
        "user" => "user",
        "error" => "error",
        "permission_request" | "approval_request" => "approval",
        "permission_response" | "approval_response" | "approval_result" => "decision",
        "system" if row["subtype"] == "turn_duration" => "complete",
        _ => return None,
    };
    let mut session_id = string(&row["sessionId"])?;
    let mut parent_session_id = string(&row["parentSessionId"]);
    if parent_session_id.is_none()
        && let Some(agent) = string(&row["agentId"])
    {
        parent_session_id = Some(session_id.clone());
        session_id = format!("{session_id}:agent:{agent}");
    }
    let message = &row["message"];
    let mut event = ParsedEvent {
        harness: "claude",
        session_id,
        parent_session_id,
        // parentUuid refers to a message, not necessarily another session.
        parent_uuid: string(&row["parentUuid"]),
        cwd: string(&row["cwd"]),
        git_branch: string(&row["gitBranch"]),
        model: string(&message["model"]),
        ..Default::default()
    };
    let usage = &message["usage"];
    if let Some(message_id) = string(&message["id"]) {
        let tokens = Tokens {
            input: count(&usage["input_tokens"]),
            output: count(&usage["output_tokens"]),
            cache_read: count(&usage["cache_read_input_tokens"]),
            cache_creation: count(&usage["cache_creation_input_tokens"]),
        };
        if tokens != Tokens::default() {
            event.usage = Some(Usage { message_id, tokens });
        }
    }

    let content = &message["content"];
    if matches!(role, "approval" | "decision") {
        let id = string(&row["tool_use_id"])
            .or_else(|| string(&row["request_id"]))
            .or_else(|| string(&row["id"]));
        if role == "approval" {
            event.tool_call(id, "approval".into(), &row["input"]);
        } else {
            event.tool_result(id, false, &Value::Null);
        }
    } else if role == "user"
        && (content.is_string()
            || content.as_array().is_some_and(|blocks| {
                blocks.iter().any(|b| b["type"] == "text")
                    && !blocks.iter().any(|b| b["type"] == "tool_result")
            }))
    {
        event.turn(false);
    }
    if let Some(blocks) = content.as_array() {
        for block in blocks {
            match block["type"].as_str() {
                Some("text") => event.text(role, &block["text"]),
                Some("tool_use" | "approval_request") => event.tool_call(
                    string(&block["id"]),
                    string(&block["name"]).unwrap_or_else(|| "tool".into()),
                    &block["input"],
                ),
                Some("tool_result" | "approval_result") => event.tool_result(
                    string(&block["tool_use_id"]).or_else(|| string(&block["request_id"])),
                    block["is_error"].as_bool().unwrap_or(false),
                    &block["content"],
                ),
                Some("thinking" | "redacted_thinking") => {}
                _ => tracing::debug!("Skipping unknown Claude content block"),
            }
        }
    } else if content.is_string() {
        event.text(role, content);
    } else if role == "error" {
        event.text(role, message);
        event.text(role, &row["error"]["message"]);
    }
    if role == "complete"
        || matches!(
            message["stop_reason"].as_str(),
            Some("end_turn" | "stop_sequence")
        )
    {
        event.turn(true);
    }
    Some(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subagent_and_ordered_tool_outcomes() {
        let event = parse(&json!({
            "sessionId":"main","parentUuid":"prev","agentId":"worker","type":"user",
            "message":{"content":[
                {"type":"tool_result","is_error":true,"content":"failure"},
                {"type":"tool_result","is_error":false},
                {"type":"tool_result","is_error":true,"content":[{"type":"text","text":"retry"}]}
            ]}
        }))
        .unwrap();
        assert_eq!(event.session_id, "main:agent:worker");
        assert_eq!(event.parent_session_id.as_deref(), Some("main"));
        assert_eq!(event.parent_uuid.as_deref(), Some("prev"));
        assert!(event.reset_errors);
        assert_eq!(event.errors, 1);
        assert_eq!(
            event.entries,
            [("error", "failure".into()), ("error", "retry".into())]
        );
    }

    #[test]
    fn never_fabricates_a_message_id() {
        let row =
            json!({"type":"assistant","sessionId":"s","message":{"usage":{"input_tokens":12}}});
        assert!(parse(&row).unwrap().usage.is_none());
    }
}
