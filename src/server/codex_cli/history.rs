//! Connection-local replay input. Never send a previous_response_id to a
//! different login and never share history across downstream WebSockets.
use serde_json::{Value, json};

use super::{MAX_OPENAI_REQUEST_BYTES, RelayError};

#[derive(Default)]
pub(super) struct History {
    id: Option<String>,
    input: Option<Vec<Value>>,
    // A newly connected peer cannot resolve IDs from the previous peer,
    // even if the first turn on the new connection failed.
    detached: bool,
}

#[derive(Default)]
pub(super) struct Output {
    items: Vec<Value>,
    bytes: usize,
    incomplete: bool,
}

impl Output {
    pub fn observe(&mut self, event: &Value, bytes: usize) {
        match event["type"].as_str() {
            Some("response.output_item.done") if event["item"].is_object() => {
                self.bytes = self.bytes.saturating_add(bytes);
                if self.bytes <= MAX_OPENAI_REQUEST_BYTES {
                    self.items.push(event["item"].clone());
                }
            }
            Some("response.output_text.delta" | "response.function_call_arguments.delta") => {
                self.incomplete = true;
            }
            _ => (),
        }
    }
}

impl History {
    fn full_input(&self, request: &Value, previous: Option<Vec<Value>>) -> Option<Vec<Value>> {
        let mut input = match request["previous_response_id"].as_str() {
            Some(id) if self.id.as_deref() == Some(id) => previous?,
            Some(_) => return None,
            None => Vec::new(),
        };
        match &request["input"] {
            Value::Array(items) => input.extend(items.iter().cloned()),
            Value::String(text) => input.push(json!({"role":"user","content":text})),
            Value::Null => (),
            _ => return None,
        }
        Some(input)
    }

    pub fn complete(&mut self, request: &Value, event: &Value, output: Output) {
        let previous = self.input.take();
        let mut input = self.full_input(request, previous);
        self.detached = false;
        self.id = event
            .pointer("/response/id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(items) = &mut input else { return };
        items.retain(|item| item["type"] != "compaction_trigger");
        if let Some(full) = event
            .pointer("/response/output")
            .and_then(Value::as_array)
            .filter(|v| !v.is_empty())
        {
            items.extend(full.iter().cloned());
        } else if output.bytes > MAX_OPENAI_REQUEST_BYTES
            || (output.incomplete && output.items.is_empty())
        {
            return;
        } else {
            items.extend(output.items);
        }
        if serde_json::to_vec(items).is_ok_and(|v| v.len() <= MAX_OPENAI_REQUEST_BYTES) {
            self.input = input;
        }
    }

    pub fn frame(&mut self, request: &Value, reconnect: bool) -> Result<String, RelayError> {
        self.detached |= reconnect;
        if !self.detached || request["previous_response_id"].is_null() {
            return Ok(request.to_string());
        }
        let missing = (
            400,
            "Previous response is unavailable. Resend the full conversation.",
        );
        let mut input = self
            .full_input(request, self.input.clone())
            .ok_or(missing)?;
        for item in &mut input {
            if item["type"] == "item_reference" {
                return Err(missing);
            }
            // The server owns item IDs. Tool call IDs must survive the handoff.
            if let Some(obj) = item.as_object_mut() {
                obj.remove("id");
            }
        }
        let mut full = request.clone();
        full.as_object_mut().unwrap().remove("previous_response_id");
        full["input"] = Value::Array(input);
        let frame = full.to_string();
        if frame.len() > MAX_OPENAI_REQUEST_BYTES {
            return Err((413, "Conversation exceeds the WebSocket request size limit"));
        }
        Ok(frame)
    }
}
