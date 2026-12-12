use std::hash::{DefaultHasher, Hash, Hasher};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::parser::{ParsedEvent, Tokens, Usage, count, string};

// Saved with each file offset. Appended records often omit the session and turn.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    session_id: String,
    turn_id: Option<String>,
    total: i64,
    counters: Tokens,
    last_message: Option<(u64, bool)>,
    last_tool_result: Option<String>,
}

fn total_tokens(t: Tokens) -> i64 {
    t.input + t.output + t.cache_read + t.cache_creation
}

fn counters(value: &Value) -> Tokens {
    // Normalize both per-response and cumulative input before taking deltas.
    // Unlike Claude, Codex includes reads and writes in the input count.
    let input = count(&value["input_tokens"]);
    let cached = value
        .get("cached_input_tokens")
        .filter(|v| v.is_number())
        .unwrap_or(&value["input_tokens_details"]["cached_tokens"]);
    let cache_read = count(cached).min(input);
    let uncached = input.saturating_sub(cache_read);
    let cache_creation = count(&value["cache_write_input_tokens"]).min(uncached);
    Tokens {
        input: uncached - cache_creation,
        output: count(&value["output_tokens"]),
        cache_read,
        cache_creation,
    }
}

impl State {
    fn usage(&mut self, payload: &Value, cumulative: &Value, last: &Value) -> Option<Usage> {
        let current = counters(cumulative);
        let reported = count(&cumulative["total_tokens"]);
        let total = if reported > 0 {
            reported
        } else {
            total_tokens(current)
        };
        let mut tokens = counters(last);
        let key = if total > 0 {
            // token_usage_record and token_count can describe the same response.
            // Use the thread watermark even if a response ID is also present.
            if total <= self.total {
                return None;
            }
            let delta = total - self.total;
            // Some snapshots only split out cache reads on the thread total.
            // Recover them only when the entire delta agrees with the last response.
            let reads = current.cache_read - self.counters.cache_read;
            if tokens.cache_read == 0
                && reads > 0
                && reads <= tokens.input
                && total_tokens(tokens) == delta
                && current.input - self.counters.input == tokens.input - reads
                && current.output - self.counters.output == tokens.output
                && current.cache_creation - self.counters.cache_creation == tokens.cache_creation
            {
                tokens.input -= reads;
                tokens.cache_read = reads;
            }
            if tokens == Tokens::default() || total_tokens(tokens) > delta {
                tokens = Tokens {
                    input: (current.input - self.counters.input).max(0),
                    output: (current.output - self.counters.output).max(0),
                    cache_read: (current.cache_read - self.counters.cache_read).max(0),
                    cache_creation: (current.cache_creation - self.counters.cache_creation).max(0),
                };
                if total_tokens(tokens) != delta {
                    // A missing or inconsistent breakdown must never inflate totals.
                    tokens = Tokens {
                        input: delta,
                        ..Default::default()
                    };
                }
            }
            self.total = total;
            self.counters = if current == Tokens::default() {
                Tokens {
                    input: self.counters.input + tokens.input,
                    output: self.counters.output + tokens.output,
                    cache_read: self.counters.cache_read + tokens.cache_read,
                    cache_creation: self.counters.cache_creation + tokens.cache_creation,
                }
            } else {
                current
            };
            format!("total:{total}")
        } else if let Some(response) = string(&payload["response_id"]) {
            format!("response:{response}")
        } else {
            let turn = payload["turn_id"].as_str().or(self.turn_id.as_deref())?;
            format!("turn:{turn}")
        };
        if tokens == Tokens::default() {
            tokens.input = count(&last["total_tokens"]);
        }
        (tokens != Tokens::default()).then(|| Usage {
            message_id: format!("codex:{}:{key}", self.session_id),
            tokens,
        })
    }

    fn message(
        &mut self,
        event: &mut ParsedEvent,
        role: &'static str,
        content: &Value,
        response: bool,
    ) {
        event.text(role, content);
        if event.entries.is_empty() {
            return;
        }
        // A completed item and its response_item can mirror the same text.
        // Keep only a fingerprint, never a second copy of the text in the offset.
        let mut hash = DefaultHasher::new();
        event.entries.hash(&mut hash);
        let id = hash.finish();
        if self.last_message == Some((id, !response)) {
            event.entries.clear();
            self.last_message = None;
        } else {
            self.last_message = Some((id, response));
        }
    }
}

pub fn parse(row: &Value, state: &mut State) -> Option<ParsedEvent> {
    let kind = row["type"].as_str()?;
    let p = &row["payload"];
    let subtype = p["type"].as_str().unwrap_or_default();
    if kind == "session_meta" {
        let id = string(&p["id"]).or_else(|| string(&p["session_id"]))?;
        if id != state.session_id {
            *state = State {
                session_id: id,
                ..Default::default()
            };
        }
    } else if state.session_id.is_empty()
        && matches!(
            kind,
            "token_usage_record" | "turn_context" | "event_msg" | "response_item"
        )
    {
        state.session_id = string(&p["session_id"]).or_else(|| string(&p["thread_id"]))?;
    }
    if state.session_id.is_empty() {
        return None;
    }
    let mut event = ParsedEvent {
        harness: "codex",
        session_id: state.session_id.clone(),
        ..Default::default()
    };
    match (kind, subtype) {
        ("session_meta" | "turn_context", _) => {
            event.cwd = string(&p["cwd"]);
            event.git_branch = string(&p["git"]["branch"]).or_else(|| string(&p["git_branch"]));
            event.model = string(&p["model"])
                .or_else(|| string(&p["base_instructions"]["provenance"]["model"]));
            event.parent_session_id =
                string(&p["source"]["subagent"]["thread_spawn"]["parent_thread_id"])
                    .or_else(|| string(&p["forked_from_id"]));
            if p["turn_id"].is_string() {
                state.turn_id = string(&p["turn_id"]);
            }
        }
        ("event_msg", "task_started" | "turn_started") => {
            state.turn_id = string(&p["turn_id"]);
            event.turn(false);
        }
        (
            "event_msg",
            "task_complete" | "task_completed" | "turn_complete" | "turn_completed"
            | "turn_aborted",
        ) => event.turn(true),
        (
            "event_msg",
            "approval_request"
            | "exec_approval_request"
            | "apply_patch_approval_request"
            | "request_user_input",
        ) => {
            event.tool_call(call_id(p), "approval".into(), &p["command"]);
        }
        (
            "event_msg",
            "approval_response"
            | "approval_result"
            | "user_input_response"
            | "request_user_input_response",
        ) => {
            event.tool_result(call_id(p), false, &Value::Null);
        }
        ("event_msg", "thread_settings_applied") => {
            event.model = string(&p["thread_settings"]["model"]);
            event.cwd = string(&p["thread_settings"]["cwd"]);
        }
        ("event_msg", "token_count") => {
            let info = &p["info"];
            event.model = string(&info["model"]).or_else(|| string(&p["model"]));
            event.usage = state.usage(p, &info["total_token_usage"], &info["last_token_usage"]);
            event.usage.as_ref()?;
        }
        ("token_usage_record", _) => {
            event.model = string(&p["model"]);
            event.usage = state.usage(p, &p["thread_token_usage"], &p["usage"]);
            if event.usage.is_none() && event.model.is_none() {
                return None;
            }
        }
        ("response_item", "message") => {
            let role = match p["role"].as_str()? {
                "user" => "user",
                "assistant" => "assistant",
                _ => return None,
            };
            state.message(&mut event, role, &p["content"], true);
        }
        ("event_msg", "user_message") => {
            event.turn(false);
            state.message(&mut event, "user", &p["message"], false);
        }
        ("event_msg", "agent_message") => {
            state.message(&mut event, "assistant", &p["message"], false)
        }
        ("response_item", "function_call" | "custom_tool_call" | "local_shell_call") => {
            let input = p
                .get("arguments")
                .or_else(|| p.get("input"))
                .unwrap_or(&p["action"]);
            event.tool_call(
                call_id(p),
                string(&p["name"]).unwrap_or_else(|| subtype.to_owned()),
                input,
            );
        }
        (
            "response_item",
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output",
        ) => {
            tool_output(state, &mut event, p, &p["output"]);
        }
        ("event_msg", "exec_command_begin") => {
            event.tool_call(call_id(p), "shell".into(), &p["command"]);
        }
        ("event_msg", "item_started") if p["item"]["type"] == "CommandExecution" => {
            event.tool_call(call_id(&p["item"]), "shell".into(), &p["item"]["command"]);
        }
        ("event_msg", "exec_command_end") => {
            tool_output(state, &mut event, p, &p["aggregated_output"]);
        }
        ("event_msg", "item_completed") => {
            let item = &p["item"];
            match item["type"].as_str()? {
                "UserMessage" => state.message(&mut event, "user", &item["content"], false),
                "AgentMessage" => state.message(&mut event, "assistant", &item["content"], false),
                "CommandExecution" => {
                    event.tool = Some("shell".into());
                    event.cwd = string(&item["cwd"]);
                    tool_output(state, &mut event, item, &item["aggregated_output"]);
                }
                _ => return None,
            }
        }
        ("event_msg", "error") => event.text("error", &p["message"]),
        _ => return None,
    }
    Some(event)
}

fn call_id(payload: &Value) -> Option<String> {
    string(&payload["call_id"])
        .or_else(|| string(&payload["id"]))
        .or_else(|| string(&payload["request_id"]))
}

fn tool_output(state: &mut State, event: &mut ParsedEvent, payload: &Value, output: &Value) {
    let id = call_id(payload);
    if id.is_some() && id == state.last_tool_result {
        return;
    }
    state.last_tool_result = id.clone();
    let decoded = output
        .as_str()
        .filter(|s| s.trim_start().starts_with('{'))
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let body = decoded.as_ref().unwrap_or(output);
    let code = payload["exit_code"]
        .as_i64()
        .or_else(|| body["metadata"]["exit_code"].as_i64())
        .or_else(|| body["exit_code"].as_i64())
        .or_else(|| {
            output
                .as_str()?
                .strip_prefix("Exit code: ")?
                .lines()
                .next()?
                .trim()
                .parse()
                .ok()
        });
    let failed = code.is_some_and(|n| n != 0)
        || payload["is_error"] == true
        || body["is_error"] == true
        || matches!(payload["status"].as_str(), Some("failed" | "error"));
    event.tool_result(id, failed, body.get("output").unwrap_or(output));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_cache_reads_are_counted_once_and_bounded_by_input() {
        let tokens = counters(&json!({
            "input_tokens":100, "input_tokens_details":{"cached_tokens":75}
        }));
        assert_eq!((tokens.input, tokens.cache_read), (25, 75));
        let tokens = counters(&json!({
            "input_tokens":100, "cached_input_tokens":110, "cache_write_input_tokens":5,
            "input_tokens_details":{"cached_tokens":75}
        }));
        assert_eq!(
            (tokens.input, tokens.cache_read, tokens.cache_creation),
            (0, 100, 0)
        );
    }

    #[test]
    fn cumulative_cache_reads_fill_an_unsplit_last_response() {
        let mut state = State::default();
        let mut snapshot = |input, cached| {
            state.usage(
                &Value::Null,
                &json!({"input_tokens":input, "cached_input_tokens":cached}),
                &json!({"input_tokens":100}),
            )
        };
        let first = snapshot(100, 80).unwrap().tokens;
        assert_eq!((first.input, first.cache_read), (20, 80));
        let next = snapshot(200, 110).unwrap().tokens;
        assert_eq!((next.input, next.cache_read), (70, 30));
        assert!(snapshot(200, 110).is_none());
    }

    #[test]
    fn mixed_counter_formats_cannot_rebill_a_previous_snapshot() {
        let mut state = State::default();
        let first = state
            .usage(
                &Value::Null,
                &json!({"total_tokens":100}),
                &json!({"input_tokens":80,"output_tokens":20}),
            )
            .unwrap();
        assert_eq!(total_tokens(first.tokens), 100);
        let next = state
            .usage(
                &Value::Null,
                &json!({"input_tokens":85,"output_tokens":22}),
                &Value::Null,
            )
            .unwrap();
        assert_eq!((next.tokens.input, next.tokens.output), (5, 2));
        let last = state
            .usage(
                &Value::Null,
                &json!({"total_tokens":110}),
                &json!({"input_tokens":85,"output_tokens":25}),
            )
            .unwrap();
        assert_eq!(total_tokens(last.tokens), 3);
    }

    #[test]
    fn fallback_keys_are_stable_without_cumulative_counters() {
        let mut state = State {
            session_id: "s".into(),
            turn_id: Some("turn".into()),
            ..Default::default()
        };
        let mut key = |payload| {
            state
                .usage(&payload, &Value::Null, &json!({"input_tokens":10}))
                .unwrap()
                .message_id
        };
        assert_eq!(key(Value::Null), key(Value::Null));
        assert_ne!(
            key(json!({"response_id":"a"})),
            key(json!({"response_id":"b"}))
        );
    }

    #[test]
    fn cumulative_only_uses_deltas_and_ignores_older_snapshots() {
        let mut state = State::default();
        let mut snapshot = |n| {
            state.usage(
                &Value::Null,
                &json!({"input_tokens":n,"cached_input_tokens":3,"output_tokens":4}),
                &Value::Null,
            )
        };
        assert_eq!(snapshot(10).unwrap().tokens.input, 7);
        assert_eq!(
            snapshot(15).unwrap().tokens,
            Tokens {
                input: 5,
                ..Default::default()
            }
        );
        assert!(snapshot(10).is_none());
    }

    #[test]
    fn completed_items_and_custom_tools() {
        let mut state = State::default();
        let mut parse_row = |row| parse(&row, &mut state).unwrap();
        parse_row(json!({"type":"session_meta","payload":{"session_id":"example"}}));
        let settings = parse_row(
            json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"model":"model-a","cwd":"demo"}}}),
        );
        assert_eq!(settings.model.as_deref(), Some("model-a"));
        let item = parse_row(
            json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","content":[{"type":"Text","text":"example"}]}}}),
        );
        assert_eq!(item.entries[0].1, "example");
        let mirror = parse_row(
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"example"}]}}),
        );
        assert!(mirror.entries.is_empty());
        let tool = parse_row(
            json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"test_tool"}}),
        );
        assert_eq!(tool.tool.as_deref(), Some("test_tool"));
        let result = parse_row(
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","output":"Exit code: 1\nexample"}}),
        );
        assert_eq!(result.errors, 1);
        assert_eq!(result.entries[0].0, "error");
    }
}
