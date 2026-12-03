use super::crypto::{canonical_dump, canonical_json, sha256_hex};
use crate::json::{parse_json, Json};
use std::collections::HashMap;

const MAX_TOOL_DESC_CHARS: usize = 10_237;
const MAX_TOOL_NAME_LEN: usize = 64;

pub(crate) struct TranslatedKiroRequest {
    pub(crate) body: Json,
    pub(crate) upstream_model: String,
    pub(crate) session_seed: String,
    pub(crate) prefix_hashes: Vec<String>,
    pub(crate) canonical_cache_key: String,
    pub(crate) est_prompt_tokens: i64,
    pub(crate) tool_name_reverse_map: HashMap<String, String>,
}

/// Maps requested Kiro model names (with or without `kr/` prefix) to Kiro upstream `modelId`.
pub(crate) fn resolve_kiro_model(raw: &str) -> (String, bool) {
    let stripped = raw
        .trim()
        .strip_prefix("kr/")
        .or_else(|| raw.trim().strip_prefix("kiro/"))
        .unwrap_or(raw.trim());
    let mut m = stripped.to_lowercase();
    if let Some(base) = m.strip_suffix("-agentic") {
        m = base.to_string();
    }
    let thinking = if let Some(base) = m.strip_suffix("-thinking") {
        m = base.to_string();
        true
    } else {
        false
    };

    let upstream = if m.is_empty() || m == "auto" {
        "auto".to_string()
    } else if m.contains("sonnet") {
        if m.contains("5.5") || m.contains("5-5") {
            "claude-sonnet-5.5".to_string()
        } else if m.contains("4.6") || m.contains("4-6") {
            "claude-sonnet-4.6".to_string()
        } else if m.contains("sonnet-5") || m.contains("sonnet.5") {
            "claude-sonnet-5".to_string()
        } else if m.contains("4.5") || m.contains("4-5") {
            "claude-sonnet-4.5".to_string()
        } else {
            "claude-sonnet-5".to_string()
        }
    } else if m.contains("opus") {
        if m.contains("5.5") || m.contains("5-5") {
            "claude-opus-5.5".to_string()
        } else if m.contains("opus-5") || m.contains("opus.5") {
            "claude-opus-5".to_string()
        } else if m.contains("4.8") || m.contains("4-8") {
            "claude-opus-4.8".to_string()
        } else if m.contains("4.7") || m.contains("4-7") {
            "claude-opus-4.7".to_string()
        } else if m.contains("4.5") || m.contains("4-5") {
            "claude-opus-4.5".to_string()
        } else {
            "claude-opus-5".to_string()
        }
    } else if m.contains("haiku") {
        if m.contains("5.5") || m.contains("5-5") {
            "claude-haiku-5.5".to_string()
        } else {
            "claude-haiku-4.5".to_string()
        }
    } else if m.contains("deepseek") {
        "deepseek-3.2".to_string()
    } else if m.contains("glm") {
        "glm-5".to_string()
    } else if m.contains("qwen") {
        "qwen3-coder-next".to_string()
    } else if m.contains("kimi") {
        "kimi-k3".to_string()
    } else {
        m
    };

    (upstream, thinking)
}

fn extract_text_and_images(content: Option<&Json>) -> (String, Vec<Json>) {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();
    match content {
        None | Some(Json::Null) => {}
        Some(Json::Str(s)) => text_parts.push(s.clone()),
        Some(Json::Arr(items)) => {
            for item in items {
                let t = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if t == "text" {
                    if let Some(txt) = item.get("text").and_then(|v| v.as_str()) {
                        text_parts.push(txt.to_string());
                    }
                } else if t == "image_url" {
                    if let Some(url) = item
                        .get("image_url")
                        .and_then(|u| u.get("url"))
                        .and_then(|v| v.as_str())
                    {
                        if let Some(rest) = url.strip_prefix("data:image/") {
                            if let Some((fmt, b64)) = rest.split_once(";base64,") {
                                images.push(Json::obj(vec![
                                    ("format", Json::Str(fmt.to_lowercase())),
                                    (
                                        "source",
                                        Json::obj(vec![("bytes", Json::Str(b64.to_string()))]),
                                    ),
                                ]));
                            }
                        }
                    }
                }
            }
        }
        Some(other) => text_parts.push(other.dump()),
    }
    (text_parts.join("\n"), images)
}

fn sanitize_tool_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.len() > MAX_TOOL_NAME_LEN {
        let suffix = &sha256_hex(name.as_bytes())[..8];
        out.truncate(MAX_TOOL_NAME_LEN - 9);
        out.push('_');
        out.push_str(suffix);
    }
    if out.is_empty() {
        "tool".to_string()
    } else {
        out
    }
}

fn build_canonical_tools(tools: Option<&[Json]>) -> (Vec<Json>, HashMap<String, String>, HashMap<String, String>) {
    let mut specs: Vec<(String, Json)> = Vec::new();
    let mut fwd_map = HashMap::new();
    let mut rev_map = HashMap::new();

    if let Some(list) = tools {
        for t in list {
            let fn_obj = t.get("function").unwrap_or(t);
            let Some(orig_name) = fn_obj
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let clean_name = sanitize_tool_name(orig_name);
            fwd_map.insert(orig_name.to_string(), clean_name.clone());
            if clean_name != orig_name {
                rev_map.insert(clean_name.clone(), orig_name.to_string());
            }
            let raw_desc = fn_obj
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let desc: String = if raw_desc.chars().count() > MAX_TOOL_DESC_CHARS {
                raw_desc.chars().take(MAX_TOOL_DESC_CHARS).collect()
            } else if raw_desc.is_empty() {
                format!("Tool {clean_name}")
            } else {
                raw_desc.to_string()
            };
            let schema = fn_obj
                .get("parameters")
                .or_else(|| fn_obj.get("input_schema"))
                .map(canonical_json)
                .unwrap_or_else(|| Json::obj(vec![("type", Json::Str("object".to_string()))]));

            let spec = Json::obj(vec![(
                "toolSpecification",
                Json::obj(vec![
                    ("name", Json::Str(clean_name.clone())),
                    ("description", Json::Str(desc)),
                    ("inputSchema", Json::obj(vec![("json", schema)])),
                ]),
            )]);
            specs.push((clean_name, spec));
        }
    }
    // Sort tools alphabetically by name so the tool prefix is 100% byte-stable.
    specs.sort_by(|a, b| a.0.cmp(&b.0));
    let sorted_specs = specs.into_iter().map(|(_, s)| s).collect();
    (sorted_specs, fwd_map, rev_map)
}

#[derive(Clone)]
enum TurnMsg {
    User {
        content: String,
        images: Vec<Json>,
        tool_results: Vec<Json>,
    },
    Assistant {
        content: String,
        tool_uses: Vec<Json>,
    },
}

/// Translates OpenAI messages & tools into Kiro's `conversationState` WITHOUT injecting timestamps.
pub(crate) fn translate_openai_to_kiro(
    messages: &[Json],
    tools: Option<&[Json]>,
    requested_model: &str,
    effort: &str,
    conversation_id: &str,
    profile_arn: &str,
) -> TranslatedKiroRequest {
    let (upstream_model, explicit_thinking) = resolve_kiro_model(requested_model);
    let (tool_specs, fwd_tool_map, rev_tool_map) = build_canonical_tools(tools);

    // 1. Collect system prompt(s) deterministically.
    let mut system_parts = Vec::new();
    let mut raw_turns: Vec<TurnMsg> = Vec::new();

    for msg in messages {
        let role = msg
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("user")
            .to_lowercase();
        match role.as_str() {
            "system" | "developer" => {
                let (txt, _) = extract_text_and_images(msg.get("content"));
                if !txt.trim().is_empty() {
                    system_parts.push(txt);
                }
            }
            "tool" => {
                let (txt, _) = extract_text_and_images(msg.get("content"));
                let call_id = msg
                    .get("tool_call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("call_unknown")
                    .to_string();
                let tr = Json::obj(vec![
                    ("toolUseId", Json::Str(call_id)),
                    (
                        "content",
                        Json::Arr(vec![Json::obj(vec![("text", Json::Str(txt))])]),
                    ),
                    ("status", Json::Str("success".to_string())),
                ]);
                raw_turns.push(TurnMsg::User {
                    content: String::new(),
                    images: Vec::new(),
                    tool_results: vec![tr],
                });
            }
            "assistant" => {
                let (txt, _) = extract_text_and_images(msg.get("content"));
                let mut tool_uses = Vec::new();
                if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_arr()) {
                    for tc in tcs {
                        let id = tc
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("call_unknown")
                            .to_string();
                        let fn_obj = tc.get("function").unwrap_or(tc);
                        let raw_name = fn_obj
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool");
                        let name = fwd_tool_map
                            .get(raw_name)
                            .cloned()
                            .unwrap_or_else(|| sanitize_tool_name(raw_name));
                        let input = match fn_obj.get("arguments") {
                            Some(Json::Str(s)) => parse_json(s)
                                .map(|j| canonical_json(&j))
                                .unwrap_or_else(|_| Json::Obj(Vec::new())),
                            Some(other) => canonical_json(other),
                            None => Json::Obj(Vec::new()),
                        };
                        tool_uses.push(Json::obj(vec![
                            ("toolUseId", Json::Str(id)),
                            ("name", Json::Str(name)),
                            ("input", input),
                        ]));
                    }
                }
                raw_turns.push(TurnMsg::Assistant {
                    content: txt,
                    tool_uses,
                });
            }
            _ => {
                let (txt, imgs) = extract_text_and_images(msg.get("content"));
                raw_turns.push(TurnMsg::User {
                    content: txt,
                    images: imgs,
                    tool_results: Vec::new(),
                });
            }
        }
    }

    // 2. Merge consecutive same-role turns so history alternates cleanly (required by Kiro).
    let mut merged: Vec<TurnMsg> = Vec::new();
    for turn in raw_turns {
        match (merged.last_mut(), turn) {
            (
                Some(TurnMsg::User {
                    content: prev_c,
                    images: prev_i,
                    tool_results: prev_tr,
                }),
                TurnMsg::User {
                    content,
                    images,
                    tool_results,
                },
            ) => {
                if !content.is_empty() {
                    if !prev_c.is_empty() {
                        prev_c.push_str("\n\n");
                    }
                    prev_c.push_str(&content);
                }
                prev_i.extend(images);
                prev_tr.extend(tool_results);
            }
            (
                Some(TurnMsg::Assistant {
                    content: prev_c,
                    tool_uses: prev_tu,
                }),
                TurnMsg::Assistant { content, tool_uses },
            ) => {
                if !content.is_empty() {
                    if !prev_c.is_empty() {
                        prev_c.push_str("\n\n");
                    }
                    prev_c.push_str(&content);
                }
                prev_tu.extend(tool_uses);
            }
            (_, t) => merged.push(t),
        }
    }

    if merged.is_empty() {
        merged.push(TurnMsg::User {
            content: "Hello".to_string(),
            images: Vec::new(),
            tool_results: Vec::new(),
        });
    }

    // Ensure first message is User (Kiro requires history to start with userInputMessage).
    if matches!(merged.first(), Some(TurnMsg::Assistant { .. })) {
        merged.insert(
            0,
            TurnMsg::User {
                content: "Continue.".to_string(),
                images: Vec::new(),
                tool_results: Vec::new(),
            },
        );
    }

    // Prepend system prompt (and optional explicit thinking tag) to the VERY FIRST user turn.
    // Never inject timestamps or random IDs here so prefix bytes stay 100% stable across turns!
    let mut system_block = system_parts.join("\n\n");
    if explicit_thinking {
        let tag = "<thinking_mode>enabled</thinking_mode>\n<max_thinking_length>16000</max_thinking_length>";
        if system_block.is_empty() {
            system_block = tag.to_string();
        } else {
            system_block = format!("{tag}\n\n{system_block}");
        }
    }
    if !system_block.is_empty() {
        if let Some(TurnMsg::User { content, .. }) = merged.first_mut() {
            if content.is_empty() {
                *content = system_block.clone();
            } else {
                *content = format!("{system_block}\n\n{content}");
            }
        }
    }

    // Build stable session seed from system_block + first user turn content (before later turns).
    let first_user_text = match merged.first() {
        Some(TurnMsg::User { content, .. }) => content.as_str(),
        _ => "",
    };
    let session_seed = format!("kiro:{upstream_model}:{first_user_text}");

    // Ensure last message is User (Kiro requires currentMessage to be userInputMessage).
    if matches!(merged.last(), Some(TurnMsg::Assistant { .. })) {
        merged.push(TurnMsg::User {
            content: "Continue.".to_string(),
            images: Vec::new(),
            tool_results: Vec::new(),
        });
    }

    // Split into history + currentMessage.
    let current_turn = merged.pop().unwrap();
    let mut history_json: Vec<Json> = Vec::with_capacity(merged.len());

    // Prefix block hashes: [0]=system, [1]=tools, [2..]=history turns.
    let mut prefix_hashes = Vec::with_capacity(merged.len() + 2);
    prefix_hashes.push(sha256_hex(system_block.as_bytes()));
    let tools_json_arr = Json::Arr(tool_specs.clone());
    prefix_hashes.push(sha256_hex(canonical_dump(&tools_json_arr).as_bytes()));

    let mut total_bytes = system_block.len() + canonical_dump(&tools_json_arr).len();

    for turn in merged {
        let item = match turn {
            TurnMsg::User {
                content,
                images,
                tool_results,
            } => {
                total_bytes += content.len();
                let mut uim = vec![
                    (
                        "content",
                        Json::Str(if content.is_empty() && !tool_results.is_empty() {
                            "Tool results provided.".to_string()
                        } else {
                            content
                        }),
                    ),
                    ("modelId", Json::Str(upstream_model.clone())),
                    ("origin", Json::Str("AI_EDITOR".to_string())),
                ];
                if !images.is_empty() {
                    uim.push(("images", Json::Arr(images)));
                }
                if !tool_results.is_empty() {
                    uim.push((
                        "userInputMessageContext",
                        Json::obj(vec![("toolResults", Json::Arr(tool_results))]),
                    ));
                }
                Json::obj(vec![("userInputMessage", Json::obj(uim))])
            }
            TurnMsg::Assistant { content, tool_uses } => {
                total_bytes += content.len();
                let mut arm = vec![("content", Json::Str(content))];
                if !tool_uses.is_empty() {
                    arm.push(("toolUses", Json::Arr(tool_uses)));
                }
                Json::obj(vec![("assistantResponseMessage", Json::obj(arm))])
            }
        };
        prefix_hashes.push(sha256_hex(canonical_dump(&item).as_bytes()));
        history_json.push(item);
    }

    // Build currentMessage.
    let (cur_content, cur_images, cur_tool_results) = match current_turn {
        TurnMsg::User {
            content,
            images,
            tool_results,
        } => (content, images, tool_results),
        TurnMsg::Assistant { .. } => ("Continue.".to_string(), Vec::new(), Vec::new()),
    };
    total_bytes += cur_content.len();

    let mut cur_uim = vec![
        (
            "content",
            Json::Str(if cur_content.is_empty() && !cur_tool_results.is_empty() {
                "Continue with the tool results.".to_string()
            } else {
                cur_content
            }),
        ),
        ("modelId", Json::Str(upstream_model.clone())),
        ("origin", Json::Str("AI_EDITOR".to_string())),
    ];
    if !cur_images.is_empty() {
        cur_uim.push(("images", Json::Arr(cur_images)));
    }
    let mut ctx_entries = Vec::new();
    if !tool_specs.is_empty() {
        ctx_entries.push(("tools", Json::Arr(tool_specs)));
    }
    if !cur_tool_results.is_empty() {
        ctx_entries.push(("toolResults", Json::Arr(cur_tool_results)));
    }
    if !ctx_entries.is_empty() {
        cur_uim.push(("userInputMessageContext", Json::obj(ctx_entries)));
    }

    let current_msg_json = Json::obj(vec![("userInputMessage", Json::obj(cur_uim))]);

    // Canonical response-cache key excludes conversationId so identical prompts share cache/single-flight.
    let cache_basis = Json::obj(vec![
        ("model", Json::Str(upstream_model.clone())),
        ("effort", Json::Str(effort.to_string())),
        ("history", Json::Arr(history_json.clone())),
        ("current", current_msg_json.clone()),
    ]);
    let canonical_cache_key = sha256_hex(canonical_dump(&cache_basis).as_bytes());

    let mut root = vec![
        (
            "conversationState",
            Json::obj(vec![
                ("chatTriggerType", Json::Str("MANUAL".to_string())),
                ("conversationId", Json::Str(conversation_id.to_string())),
                ("currentMessage", current_msg_json),
                ("history", Json::Arr(history_json)),
            ]),
        ),
        (
            "inferenceConfig",
            Json::obj(vec![("maxTokens", Json::Num(32000.0))]),
        ),
    ];
    if !profile_arn.is_empty() {
        root.push(("profileArn", Json::Str(profile_arn.to_string())));
    }

    TranslatedKiroRequest {
        body: Json::obj(root),
        upstream_model,
        session_seed,
        prefix_hashes,
        canonical_cache_key,
        est_prompt_tokens: ((total_bytes / 4) as i64).max(1),
        tool_name_reverse_map: rev_tool_map,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_timestamp_and_stable_prefix_across_turns() {
        let sys = Json::obj(vec![
            ("role", Json::Str("system".to_string())),
            ("content", Json::Str("You are helpful.".to_string())),
        ]);
        let u1 = Json::obj(vec![
            ("role", Json::Str("user".to_string())),
            ("content", Json::Str("Hello".to_string())),
        ]);
        let a1 = Json::obj(vec![
            ("role", Json::Str("assistant".to_string())),
            ("content", Json::Str("Hi there!".to_string())),
        ]);
        let u2 = Json::obj(vec![
            ("role", Json::Str("user".to_string())),
            ("content", Json::Str("Next question".to_string())),
        ]);

        let t1 = translate_openai_to_kiro(&[sys.clone(), u1.clone()], None, "kr/claude-sonnet-5", "medium", "cid-1", "");
        let t2 = translate_openai_to_kiro(&[sys, u1, a1, u2], None, "kr/claude-sonnet-5", "medium", "cid-1", "");

        assert!(!t1.body.dump().contains("Current time is"));
        assert_eq!(t1.session_seed, t2.session_seed);
        assert_eq!(t1.prefix_hashes[0], t2.prefix_hashes[0]); // system identical
        assert_eq!(t1.prefix_hashes[1], t2.prefix_hashes[1]); // tools identical
    }

    #[test]
    fn sorts_tools_canonically() {
        let tool_b = Json::obj(vec![(
            "function",
            Json::obj(vec![("name", Json::Str("zeta".to_string()))]),
        )]);
        let tool_a = Json::obj(vec![(
            "function",
            Json::obj(vec![("name", Json::Str("alpha".to_string()))]),
        )]);
        let msgs = vec![Json::obj(vec![
            ("role", Json::Str("user".to_string())),
            ("content", Json::Str("hi".to_string())),
        ])];
        let t1 = translate_openai_to_kiro(&msgs, Some(&[tool_b.clone(), tool_a.clone()]), "kr/claude-opus-5", "medium", "c", "");
        let t2 = translate_openai_to_kiro(&msgs, Some(&[tool_a, tool_b]), "kr/claude-opus-5", "medium", "c", "");
        assert_eq!(t1.prefix_hashes[1], t2.prefix_hashes[1]);
        assert_eq!(t1.canonical_cache_key, t2.canonical_cache_key);
    }
}
