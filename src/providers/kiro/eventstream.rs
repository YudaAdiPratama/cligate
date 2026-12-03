use super::crypto::crc32_ieee;
use crate::json::{parse_json, Json};
use std::collections::HashMap;

const MAX_EVENTSTREAM_BUFFER: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct KiroToolUse {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) input_buf: String,
}

#[derive(Debug, Default)]
pub(crate) struct KiroStreamResult {
    pub(crate) text: String,
    pub(crate) reasoning: String,
    pub(crate) tool_uses: Vec<KiroToolUse>,
    pub(crate) stop_reason: String,
    pub(crate) input_tokens: i64,
    pub(crate) output_tokens: i64,
    pub(crate) cache_read_tokens: i64,
    pub(crate) cache_write_tokens: i64,
    pub(crate) credits: f64,
    pub(crate) context_usage_pct: f64,
}

pub(crate) struct EventStreamParser {
    buf: Vec<u8>,
    tool_index: HashMap<String, usize>,
    pub(crate) result: KiroStreamResult,
}

impl EventStreamParser {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::new(),
            tool_index: HashMap::new(),
            result: KiroStreamResult::default(),
        }
    }

    /// Feeds raw bytes from AWS EventStream, emitting text deltas via `on_delta`.
    pub(crate) fn push(
        &mut self,
        chunk: &[u8],
        on_delta: &mut Option<&mut dyn FnMut(&str)>,
    ) -> Result<(), String> {
        if self.buf.len() + chunk.len() > MAX_EVENTSTREAM_BUFFER {
            return Err("Kiro EventStream buffer exceeded 8MB limit".to_string());
        }
        self.buf.extend_from_slice(chunk);

        while self.buf.len() >= 12 {
            let total_len =
                u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
            let headers_len =
                u32::from_be_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as usize;
            let prelude_crc =
                u32::from_be_bytes([self.buf[8], self.buf[9], self.buf[10], self.buf[11]]);

            if crc32_ieee(&self.buf[0..8]) != prelude_crc {
                return Err("Kiro EventStream prelude CRC mismatch".to_string());
            }
            if total_len < 16 || 12 + headers_len + 4 > total_len {
                return Err(format!("Kiro EventStream invalid frame length: {total_len}"));
            }
            if self.buf.len() < total_len {
                break;
            }

            let msg_crc = u32::from_be_bytes([
                self.buf[total_len - 4],
                self.buf[total_len - 3],
                self.buf[total_len - 2],
                self.buf[total_len - 1],
            ]);
            if crc32_ieee(&self.buf[0..total_len - 4]) != msg_crc {
                return Err("Kiro EventStream message CRC mismatch".to_string());
            }

            let headers = parse_headers(&self.buf[12..12 + headers_len]);
            let payload_slice = &self.buf[12 + headers_len..total_len - 4];
            let payload_str = String::from_utf8_lossy(payload_slice).into_owned();
            self.buf.drain(0..total_len);

            self.handle_frame(&headers, &payload_str, on_delta)?;
        }
        Ok(())
    }

    fn handle_frame(
        &mut self,
        headers: &HashMap<String, String>,
        payload_str: &str,
        on_delta: &mut Option<&mut dyn FnMut(&str)>,
    ) -> Result<(), String> {
        let msg_type = headers
            .get(":message-type")
            .map(|s| s.as_str())
            .unwrap_or("event");
        if msg_type == "exception" || msg_type == "error" {
            let etype = headers
                .get(":exception-type")
                .or_else(|| headers.get(":error-code"))
                .map(|s| s.as_str())
                .unwrap_or("upstream_exception");
            let msg = parse_json(payload_str)
                .ok()
                .and_then(|j| {
                    j.get("message")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or_else(|| payload_str.chars().take(240).collect());
            return Err(format!("Kiro {etype}: {msg}"));
        }

        let event_type = headers
            .get(":event-type")
            .map(|s| s.as_str())
            .unwrap_or("");
        if payload_str.trim().is_empty() {
            return Ok(());
        }
        let Ok(payload) = parse_json(payload_str) else {
            return Ok(());
        };

        match event_type {
            "assistantResponseEvent" | "codeEvent" => {
                if let Some(c) = payload.get("content").and_then(|v| v.as_str()) {
                    if !c.is_empty() {
                        self.result.text.push_str(c);
                        if let Some(cb) = on_delta.as_mut() {
                            cb(c);
                        }
                    }
                }
            }
            "reasoningContentEvent" => {
                let inner = payload.get("reasoningContentEvent").unwrap_or(&payload);
                if let Some(t) = inner
                    .get("text")
                    .or_else(|| inner.get("content"))
                    .and_then(|v| v.as_str())
                {
                    self.result.reasoning.push_str(t);
                }
            }
            "toolUseEvent" => {
                let items: Vec<&Json> = match &payload {
                    Json::Arr(arr) => arr.iter().collect(),
                    other => vec![other],
                };
                for item in items {
                    let Some(name) = item
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let id = item
                        .get("toolUseId")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("call_kiro_{}", self.result.tool_uses.len() + 1));

                    let idx = if let Some(&existing) = self.tool_index.get(&id) {
                        existing
                    } else {
                        let new_idx = self.result.tool_uses.len();
                        self.result.tool_uses.push(KiroToolUse {
                            id: id.clone(),
                            name: name.to_string(),
                            input_buf: String::new(),
                        });
                        self.tool_index.insert(id, new_idx);
                        new_idx
                    };

                    if let Some(inp) = item.get("input") {
                        match inp {
                            Json::Str(s) => self.result.tool_uses[idx].input_buf.push_str(s),
                            Json::Null => {}
                            other => {
                                if self.result.tool_uses[idx].input_buf.is_empty() {
                                    self.result.tool_uses[idx].input_buf = other.dump();
                                }
                            }
                        }
                    }
                }
            }
            "messageStopEvent" | "metadataEvent" | "MetadataEvent" => {
                let inner = payload
                    .get("metadataEvent")
                    .or_else(|| payload.get("metadata"))
                    .unwrap_or(&payload);
                if let Some(sr) = inner
                    .get("stopReason")
                    .or_else(|| inner.get("stop_reason"))
                    .and_then(|v| v.as_str())
                {
                    if !sr.is_empty() {
                        self.result.stop_reason = sr.to_string();
                    }
                }
            }
            "contextUsageEvent" => {
                if let Some(Json::Num(pct)) = payload.get("contextUsagePercentage") {
                    self.result.context_usage_pct = *pct;
                }
            }
            "meteringEvent" => {
                let inner = payload.get("meteringEvent").unwrap_or(&payload);
                if let Some(Json::Num(u)) = inner.get("usage") {
                    self.result.credits += *u;
                }
            }
            "metricsEvent" => {
                let inner = payload.get("metricsEvent").unwrap_or(&payload);
                if let Some(v) = inner.get("inputTokens").and_then(|x| x.as_i64()) {
                    self.result.input_tokens = v;
                }
                if let Some(v) = inner.get("outputTokens").and_then(|x| x.as_i64()) {
                    self.result.output_tokens = v;
                }
                if let Some(v) = inner
                    .get("cacheReadInputTokens")
                    .or_else(|| inner.get("cache_read_input_tokens"))
                    .and_then(|x| x.as_i64())
                {
                    self.result.cache_read_tokens = v;
                }
                if let Some(v) = inner
                    .get("cacheCreationInputTokens")
                    .or_else(|| inner.get("cache_creation_input_tokens"))
                    .and_then(|x| x.as_i64())
                {
                    self.result.cache_write_tokens = v;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn parse_headers(raw: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let name_len = raw[pos] as usize;
        pos += 1;
        if pos + name_len + 1 > raw.len() {
            break;
        }
        let name = String::from_utf8_lossy(&raw[pos..pos + name_len]).into_owned();
        pos += name_len;
        let vtype = raw[pos];
        pos += 1;
        match vtype {
            0 | 1 => {} // bool true/false (0 payload bytes)
            2 => pos += 1,
            3 => pos += 2,
            4 => pos += 4,
            5 | 8 => pos += 8,
            6 => {
                if pos + 2 > raw.len() {
                    break;
                }
                let vlen = u16::from_be_bytes([raw[pos], raw[pos + 1]]) as usize;
                pos += 2 + vlen;
            }
            7 => {
                if pos + 2 > raw.len() {
                    break;
                }
                let vlen = u16::from_be_bytes([raw[pos], raw[pos + 1]]) as usize;
                pos += 2;
                if pos + vlen > raw.len() {
                    break;
                }
                let val = String::from_utf8_lossy(&raw[pos..pos + vlen]).into_owned();
                pos += vlen;
                map.insert(name, val);
            }
            9 => pos += 16,
            _ => break,
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_test_frame(event_type: &str, payload: &str) -> Vec<u8> {
        let mut hdrs = Vec::new();
        for (k, v) in [(":message-type", "event"), (":event-type", event_type)] {
            hdrs.push(k.len() as u8);
            hdrs.extend_from_slice(k.as_bytes());
            hdrs.push(7u8); // string
            hdrs.extend_from_slice(&(v.len() as u16).to_be_bytes());
            hdrs.extend_from_slice(v.as_bytes());
        }
        let payload_bytes = payload.as_bytes();
        let total_len = (12 + hdrs.len() + payload_bytes.len() + 4) as u32;
        let mut frame = Vec::with_capacity(total_len as usize);
        frame.extend_from_slice(&total_len.to_be_bytes());
        frame.extend_from_slice(&(hdrs.len() as u32).to_be_bytes());
        let prelude_crc = crc32_ieee(&frame[0..8]);
        frame.extend_from_slice(&prelude_crc.to_be_bytes());
        frame.extend_from_slice(&hdrs);
        frame.extend_from_slice(payload_bytes);
        let msg_crc = crc32_ieee(&frame);
        frame.extend_from_slice(&msg_crc.to_be_bytes());
        frame
    }

    #[test]
    fn parses_split_text_tool_and_metering_frames() {
        let mut stream = Vec::new();
        stream.extend(build_test_frame(
            "assistantResponseEvent",
            r#"{"content":"Hello "}"#,
        ));
        stream.extend(build_test_frame(
            "assistantResponseEvent",
            r#"{"content":"world"}"#,
        ));
        stream.extend(build_test_frame(
            "toolUseEvent",
            r#"{"toolUseId":"tu_1","name":"get_weather","input":"{\"city\":"}"#,
        ));
        stream.extend(build_test_frame(
            "toolUseEvent",
            r#"{"toolUseId":"tu_1","name":"get_weather","input":"\"Jakarta\"}"}"#,
        ));
        stream.extend(build_test_frame(
            "meteringEvent",
            r#"{"unit":"credit","usage":0.0428}"#,
        ));
        stream.extend(build_test_frame(
            "contextUsageEvent",
            r#"{"contextUsagePercentage":1.93}"#,
        ));

        let mut parser = EventStreamParser::new();
        let mut streamed = String::new();
        // Feed in small 7-byte chunks to verify incremental framing.
        for chunk in stream.chunks(7) {
            let mut cb = |s: &str| streamed.push_str(s);
            let mut opt: Option<&mut dyn FnMut(&str)> = Some(&mut cb);
            parser.push(chunk, &mut opt).unwrap();
        }
        assert_eq!(streamed, "Hello world");
        assert_eq!(parser.result.text, "Hello world");
        assert_eq!(parser.result.tool_uses.len(), 1);
        assert_eq!(parser.result.tool_uses[0].id, "tu_1");
        assert_eq!(parser.result.tool_uses[0].input_buf, r#"{"city":"Jakarta"}"#);
        assert!((parser.result.credits - 0.0428).abs() < 1e-6);
        assert!((parser.result.context_usage_pct - 1.93).abs() < 1e-6);
    }
}
