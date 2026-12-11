//! Observe the first generated output on an ordinary cold streaming request.
//! Network chunks may split SSE events anywhere. Bound the work before a
//! sample, and discard the observer as soon as it has reported one.
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct FirstOutput {
    line: String,
    data: String,
    bytes: usize,
}

const MAX_PREFIX: usize = 64 * 1024;

impl FirstOutput {
    pub(super) fn for_endpoint(path: &str) -> Option<Box<Self>> {
        let path = path.split('?').next()?.trim_end_matches('/');
        matches!(
            path,
            "/v1/chat/completions" | "/v1/completions" | "/v1/responses" | "/v1/messages"
        )
        .then(Box::default)
    }

    /// True exactly once, when a complete SSE event contains generated output.
    pub(super) fn observe(observer: &mut Option<Box<Self>>, chunk: &str) -> bool {
        let Some(state) = observer.as_mut() else {
            return false;
        };
        let remaining = MAX_PREFIX - state.bytes;
        let end = chunk.floor_char_boundary(remaining.min(chunk.len()));
        state.bytes += end;
        for part in chunk[..end].split_inclusive('\n') {
            state.line.push_str(part);
            if !part.ends_with('\n') {
                continue;
            }
            let line = state.line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if serde_json::from_str::<Value>(&state.data).is_ok_and(|event| generated(&event)) {
                    *observer = None;
                    return true;
                }
                state.data.clear();
            } else if let Some(data) = line.strip_prefix("data:") {
                state.data.push_str(data.strip_prefix(' ').unwrap_or(data));
                state.data.push('\n');
            }
            state.line.clear();
        }
        if state.bytes == MAX_PREFIX || end < chunk.len() {
            *observer = None;
        }
        false
    }
}

fn text(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.is_empty())
}

fn generated(event: &Value) -> bool {
    match event["type"].as_str() {
        Some(
            "response.output_text.delta"
            | "response.refusal.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.function_call_arguments.delta",
        ) => text(&event["delta"]),
        Some("content_block_delta") => ["text", "thinking", "partial_json"]
            .iter()
            .any(|field| text(&event["delta"][field])),
        _ => event["choices"].as_array().is_some_and(|choices| {
            choices.iter().any(|choice| {
                let delta = &choice["delta"];
                text(&choice["text"])
                    || ["content", "reasoning", "reasoning_content", "refusal"]
                        .iter()
                        .any(|field| text(&delta[field]))
                    || delta["tool_calls"].as_array().is_some_and(|calls| {
                        calls.iter().any(|call| {
                            text(&call["function"]["name"]) || text(&call["function"]["arguments"])
                        })
                    })
            })
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_first_generated_output_once_across_wire_boundaries() {
        for data in [
            r#"{"choices":[{"delta":{"content":" "}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"x"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"{"}}]}}]}"#,
            r#"{"choices":[{"text":"x"}]}"#,
            r#"{"type":"response.output_text.delta","delta":"x"}"#,
            r#"{"type":"content_block_delta","delta":{"thinking":"x"}}"#,
        ] {
            let mut observer = FirstOutput::for_endpoint("/v1/chat/completions?x=1");
            for prelude in [
                ":keepalive\n\n",
                "data: [DONE]\n\n",
                "event: open\n",
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
            ] {
                assert!(!FirstOutput::observe(&mut observer, prelude));
            }
            let wire = format!("data:{data}\r\n\r\n");
            let mut samples = 0;
            for byte in wire.as_bytes() {
                samples += usize::from(FirstOutput::observe(
                    &mut observer,
                    std::str::from_utf8(std::slice::from_ref(byte)).unwrap(),
                ));
            }
            assert_eq!(samples, 1);
            assert!(observer.is_none());
            assert!(!FirstOutput::observe(&mut observer, &wire));
        }
    }

    #[test]
    fn unsupported_and_oversize_streams_are_left_alone() {
        assert!(FirstOutput::for_endpoint("/v1/embeddings").is_none());
        let mut observer = FirstOutput::for_endpoint("/v1/messages");
        assert!(!FirstOutput::observe(
            &mut observer,
            &"x".repeat(MAX_PREFIX + 1)
        ));
        assert!(observer.is_none());
    }
}
