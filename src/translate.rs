use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::pin::Pin;

fn blocks_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()).map(|s| s.to_string()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Anthropic /v1/messages body -> OpenAI chat/completions body.
pub fn anthropic_to_openai(body: &Value) -> Value {
    let mut messages: Vec<Value> = vec![];
    if let Some(sys) = body.get("system") {
        let t = blocks_text(sys);
        if !t.is_empty() {
            messages.push(json!({"role": "system", "content": t}));
        }
    }
    if let Some(msgs) = body.get("messages").and_then(|m| m.as_array()) {
        for m in msgs {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let mut texts: Vec<String> = vec![];
            let mut tool_calls: Vec<Value> = vec![];
            let mut tool_results: Vec<Value> = vec![];
            match m.get("content") {
                Some(Value::String(s)) => texts.push(s.clone()),
                Some(Value::Array(blocks)) => {
                    for b in blocks {
                        match b.get("type").and_then(|t| t.as_str()) {
                            Some("text") => {
                                if let Some(t) = b.get("text").and_then(|x| x.as_str()) {
                                    texts.push(t.to_string());
                                }
                            }
                            Some("tool_use") => {
                                let input = b.get("input").cloned().unwrap_or(json!({}));
                                tool_calls.push(json!({
                                    "id": b.get("id").and_then(|x| x.as_str()).unwrap_or(""),
                                    "type": "function",
                                    "function": {
                                        "name": b.get("name").and_then(|x| x.as_str()).unwrap_or(""),
                                        "arguments": input.to_string()
                                    }
                                }));
                            }
                            Some("tool_result") => {
                                let content = b
                                    .get("content")
                                    .map(blocks_text)
                                    .unwrap_or_default();
                                tool_results.push(json!({
                                    "role": "tool",
                                    "tool_call_id": b.get("tool_use_id").and_then(|x| x.as_str()).unwrap_or(""),
                                    "content": content
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            messages.extend(tool_results);
            if !texts.is_empty() || !tool_calls.is_empty() {
                let mut msg = json!({"role": role, "content": texts.join("\n")});
                if !tool_calls.is_empty() {
                    msg["tool_calls"] = json!(tool_calls);
                }
                messages.push(msg);
            }
        }
    }
    let mut out = json!({
        "model": body.get("model").cloned().unwrap_or(json!("")),
        "messages": messages
    });
    for k in ["max_tokens", "temperature", "top_p", "stream"] {
        if let Some(v) = body.get(k) {
            out[k] = v.clone();
        }
    }
    if let Some(v) = body.get("stop_sequences") {
        out["stop"] = v.clone();
    }
    if let Some(tools) = body.get("tools").and_then(|t| t.as_array()) {
        let list: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.get("name").cloned().unwrap_or(json!("")),
                        "description": t.get("description").cloned().unwrap_or(json!("")),
                        "parameters": t.get("input_schema").cloned().unwrap_or(json!({"type":"object","properties":{}}))
                    }
                })
            })
            .collect();
        if !list.is_empty() {
            out["tools"] = json!(list);
        }
    }
    out
}

/// OpenAI chat completion response -> Anthropic message response.
pub fn openai_to_anthropic(resp: &Value, model: &str) -> Value {
    let choice = resp.get("choices").and_then(|c| c.get(0)).cloned().unwrap_or(json!({}));
    let msg = choice.get("message").cloned().unwrap_or(json!({}));
    let mut content: Vec<Value> = vec![];
    if let Some(t) = msg.get("content").and_then(|x| x.as_str()) {
        if !t.is_empty() {
            content.push(json!({"type": "text", "text": t}));
        }
    }
    if let Some(tcs) = msg.get("tool_calls").and_then(|x| x.as_array()) {
        for tc in tcs {
            let args = tc["function"]["arguments"].as_str().unwrap_or("{}");
            let parsed: Value = serde_json::from_str(args).unwrap_or(json!({}));
            content.push(json!({
                "type": "tool_use",
                "id": tc["id"].as_str().unwrap_or("call_r9"),
                "name": tc["function"]["name"].as_str().unwrap_or(""),
                "input": parsed
            }));
        }
    }
    let stop_reason = match choice.get("finish_reason").and_then(|x| x.as_str()) {
        Some("length") => "max_tokens",
        Some("tool_calls") => "tool_use",
        _ => "end_turn",
    };
    json!({
        "id": resp.get("id").and_then(|x| x.as_str()).unwrap_or("msg_r9"),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": {
            "input_tokens": resp["usage"]["prompt_tokens"].as_i64().unwrap_or(0),
            "output_tokens": resp["usage"]["completion_tokens"].as_i64().unwrap_or(0)
        }
    })
}

// ---------- OpenAI SSE -> Anthropic SSE ----------

struct AState<S> {
    inner: Pin<Box<S>>,
    buf: String,
    out: VecDeque<Bytes>,
    started: bool,
    block_open: bool,
    done: bool,
    model: String,
    id: String,
    out_tokens: i64,
    stop_reason: Option<String>,
}

fn ev(event: &str, data: Value) -> Bytes {
    Bytes::from(format!("event: {}\ndata: {}\n\n", event, data))
}

impl<S> AState<S> {
    fn push_start(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        self.out.push_back(ev(
            "message_start",
            json!({"type": "message_start", "message": {
                "id": self.id, "type": "message", "role": "assistant", "model": self.model,
                "content": [], "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0}
            }}),
        ));
        self.out.push_back(ev(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ));
        self.block_open = true;
    }

    fn finalize(&mut self) {
        if self.done {
            return;
        }
        self.push_start();
        if self.block_open {
            self.out.push_back(ev(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ));
            self.block_open = false;
        }
        let stop = self.stop_reason.clone().unwrap_or_else(|| "end_turn".to_string());
        self.out.push_back(ev(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null},
                   "usage": {"output_tokens": self.out_tokens}}),
        ));
        self.out.push_back(ev("message_stop", json!({"type": "message_stop"})));
        self.done = true;
    }

    fn process(&mut self) {
        while let Some(pos) = self.buf.find('\n') {
            let line: String = self.buf[..pos].to_string();
            self.buf.drain(..pos + 1);
            let line = line.trim();
            let Some(rest) = line.strip_prefix("data:") else { continue };
            let rest = rest.trim();
            if rest.is_empty() {
                continue;
            }
            if rest == "[DONE]" {
                self.finalize();
                return;
            }
            let Ok(v) = serde_json::from_str::<Value>(rest) else { continue };
            if let Some(u) = v.get("usage") {
                if let Some(c) = u.get("completion_tokens").and_then(|x| x.as_i64()) {
                    self.out_tokens = c;
                }
            }
            if let Some(fr) = v["choices"][0].get("finish_reason").and_then(|x| x.as_str()) {
                self.stop_reason = Some(
                    match fr {
                        "length" => "max_tokens",
                        "tool_calls" => "tool_use",
                        _ => "end_turn",
                    }
                    .to_string(),
                );
            }
            if let Some(delta) = v["choices"][0].get("delta").cloned() {
                if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
                    if !c.is_empty() {
                        self.push_start();
                        self.out.push_back(ev(
                            "content_block_delta",
                            json!({"type": "content_block_delta", "index": 0,
                                   "delta": {"type": "text_delta", "text": c}}),
                        ));
                    }
                }
            }
        }
    }
}

pub fn anthropic_sse_stream<S>(
    stream: S,
    model: String,
) -> impl Stream<Item = Result<Bytes, std::io::Error>>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    let st = AState {
        inner: Box::pin(stream),
        buf: String::new(),
        out: VecDeque::new(),
        started: false,
        block_open: false,
        done: false,
        model,
        id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
        out_tokens: 0,
        stop_reason: None,
    };
    futures_util::stream::unfold(st, |mut st| async move {
        loop {
            if let Some(b) = st.out.pop_front() {
                return Some((Ok::<Bytes, std::io::Error>(b), st));
            }
            if st.done {
                return None;
            }
            match st.inner.next().await {
                Some(Ok(chunk)) => {
                    st.buf.push_str(&String::from_utf8_lossy(&chunk));
                    st.process();
                }
                Some(Err(e)) => {
                    st.done = true;
                    return Some((
                        Err(std::io::Error::new(std::io::ErrorKind::Other, e)),
                        st,
                    ));
                }
                None => {
                    st.finalize();
                }
            }
        }
    })
}

// ---------- OpenAI Responses API (/v1/responses) ----------

pub fn responses_to_openai(body: &Value) -> Value {
    let mut messages: Vec<Value> = vec![];
    if let Some(instr) = body.get("instructions").and_then(|x| x.as_str()) {
        messages.push(json!({"role": "system", "content": instr}));
    }
    let mut push_text = |role: &str, text: String| {
        if !text.is_empty() {
            messages.push(json!({"role": role, "content": text}));
        }
    };
    match body.get("input") {
        Some(Value::String(s)) => push_text("user", s.clone()),
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push_text("user", s.to_string());
                    continue;
                }
                let role = item.get("role").and_then(|r| r.as_str()).unwrap_or("user");
                let text = item.get("content").map(blocks_text).unwrap_or_default();
                push_text(role, text);
            }
        }
        _ => {}
    }
    let mut out = json!({
        "model": body.get("model").cloned().unwrap_or(json!("")),
        "messages": messages
    });
    if let Some(v) = body.get("max_output_tokens") {
        out["max_tokens"] = v.clone();
    }
    if let Some(v) = body.get("temperature") {
        out["temperature"] = v.clone();
    }
    out
}

pub fn openai_to_responses(resp: &Value, model: &str) -> Value {
    let choice = resp.get("choices").and_then(|c| c.get(0)).cloned().unwrap_or(json!({}));
    let text = choice["message"]["content"].as_str().unwrap_or("").to_string();
    json!({
        "id": format!("resp_{}", uuid::Uuid::new_v4().simple()),
        "object": "response",
        "created_at": 0,
        "model": model,
        "status": "completed",
        "output": [{
            "id": format!("msg_{}", uuid::Uuid::new_v4().simple()),
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        }],
        "output_text": text,
        "usage": {
            "input_tokens": resp["usage"]["prompt_tokens"].as_i64().unwrap_or(0),
            "output_tokens": resp["usage"]["completion_tokens"].as_i64().unwrap_or(0),
            "total_tokens": resp["usage"]["total_tokens"].as_i64().unwrap_or(0)
        }
    })
}

// ---------- Gemini (/v1beta) ----------

pub fn gemini_to_openai(body: &Value, model: &str) -> Value {
    let mut messages: Vec<Value> = vec![];
    if let Some(si) = body.get("systemInstruction") {
        let t = blocks_text(si.get("parts").unwrap_or(&Value::Null));
        if !t.is_empty() {
            messages.push(json!({"role": "system", "content": t}));
        }
    }
    if let Some(contents) = body.get("contents").and_then(|c| c.as_array()) {
        for c in contents {
            let role = match c.get("role").and_then(|r| r.as_str()) {
                Some("model") => "assistant",
                _ => "user",
            };
            let text = blocks_text(c.get("parts").unwrap_or(&Value::Null));
            if !text.is_empty() {
                messages.push(json!({"role": role, "content": text}));
            }
        }
    }
    let mut out = json!({"model": model, "messages": messages});
    if let Some(gc) = body.get("generationConfig") {
        if let Some(v) = gc.get("maxOutputTokens") {
            out["max_tokens"] = v.clone();
        }
        if let Some(v) = gc.get("temperature") {
            out["temperature"] = v.clone();
        }
        if let Some(v) = gc.get("topP") {
            out["top_p"] = v.clone();
        }
    }
    out
}

pub fn openai_to_gemini(resp: &Value, model: &str) -> Value {
    let choice = resp.get("choices").and_then(|c| c.get(0)).cloned().unwrap_or(json!({}));
    let text = choice["message"]["content"].as_str().unwrap_or("").to_string();
    json!({
        "candidates": [{
            "content": {"parts": [{"text": text}], "role": "model"},
            "finishReason": "STOP",
            "index": 0
        }],
        "usageMetadata": {
            "promptTokenCount": resp["usage"]["prompt_tokens"].as_i64().unwrap_or(0),
            "candidatesTokenCount": resp["usage"]["completion_tokens"].as_i64().unwrap_or(0),
            "totalTokenCount": resp["usage"]["total_tokens"].as_i64().unwrap_or(0)
        },
        "modelVersion": model
    })
}
