pub(crate) mod auth;
pub(crate) mod cache;
pub(crate) mod crypto;
pub(crate) mod eventstream;
pub(crate) mod translate;

use crate::catalog::{is_rate_limit_message, TurnError};
use crate::config::{gen_hex_id, home_dir, is_cancelled, now_f64, now_sec, ActivePidGuard};
use crate::json::{parse_json, Json};
use auth::{KiroCredentials, KiroTokenCache};
use cache::{KiroCache, KiroRequestRecord, ResponseCacheMode, SingleFlightRole};
use crypto::{deterministic_uuid, sha256_hex};
use eventstream::EventStreamParser;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use translate::translate_openai_to_kiro;

#[derive(Clone, Default)]
pub(crate) struct KiroRequestMeta {
    pub(crate) session_id: Option<String>,
    pub(crate) cache_header: Option<String>,
}

struct TempSecretFile {
    path: PathBuf,
}

impl TempSecretFile {
    fn create(content: &str) -> Result<Self, String> {
        let dir = home_dir().join(".cache").join("cligate").join("tmp");
        fs::create_dir_all(&dir).map_err(|e| format!("create tmp dir: {e}"))?;
        let path = dir.join(format!("{}.curl", gen_hex_id("kiro-")));
        fs::write(&path, content).map_err(|e| format!("write curl cfg: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Ok(Self { path })
    }
}

impl Drop for TempSecretFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) struct KiroProvider {
    auth: KiroTokenCache,
    cache: KiroCache,
}

impl KiroProvider {
    pub(crate) fn new() -> Self {
        Self {
            auth: KiroTokenCache::new(),
            cache: KiroCache::new(),
        }
    }

    pub(crate) fn import_credentials(&self) -> Result<String, String> {
        self.auth.import_credentials()
    }

    pub(crate) fn force_refresh_token(&self) -> Result<Json, String> {
        self.auth.get_valid_credentials(true)?;
        Ok(self.auth.status())
    }

    pub(crate) fn purge_response_cache(&self) -> usize {
        self.cache.purge_responses()
    }

    pub(crate) fn stats(&self) -> Json {
        Json::obj(vec![
            ("auth", self.auth.status()),
            ("cache", self.cache.stats_json()),
        ])
    }

    pub(crate) fn execute_turn(
        &self,
        messages: &[Json],
        tools: Option<&[Json]>,
        requested_model: &str,
        effort: &str,
        meta: &KiroRequestMeta,
        on_delta: &mut Option<&mut dyn FnMut(&str)>,
    ) -> Result<(String, Json, String), TurnError> {
        let t0 = now_f64();
        let cache_mode = ResponseCacheMode::from_header_and_env(meta.cache_header.as_deref());

        let mut creds = self
            .auth
            .get_valid_credentials(false)
            .map_err(TurnError::Runtime)?;

        // Translate once with placeholder conversationId to compute session_seed & canonical cache key.
        let mut translated = translate_openai_to_kiro(
            messages,
            tools,
            requested_model,
            effort,
            "",
            &creds.profile_arn,
        );
        let conv_id = KiroCache::pin_conversation_id(
            meta.session_id.as_deref(),
            &translated.session_seed,
        );
        translated
            .body
            .get_mut_or_insert("conversationState", Json::Obj(Vec::new()))
            .set("conversationId", Json::Str(conv_id.clone()));

        let prefix_check = self.cache.check_prefix(&conv_id, &translated.prefix_hashes);

        // Lapisan 2a: Exact response cache (opt-in, default OFF).
        if let Some(hit) = self
            .cache
            .lookup_response(&translated.canonical_cache_key, cache_mode)
        {
            if let Some(cb) = on_delta.as_mut() {
                if !hit.output.is_empty() && !hit.has_tool_calls {
                    cb(&hit.output);
                }
            }
            let latency_ms = ((now_f64() - t0) * 1000.0).max(0.0) as u64;
            self.cache.record_request(
                KiroRequestRecord {
                    ts: now_sec(),
                    model: hit.resolved_model.clone(),
                    endpoint: "local_cache".to_string(),
                    conversation_id: conv_id,
                    local_cache: "hit".to_string(),
                    prefix_hit: prefix_check.prefix_hit,
                    prefix_break_at: prefix_check.prefix_break_at,
                    credits: 0.0,
                    context_usage_pct: 0.0,
                    prompt_tokens: translated.est_prompt_tokens,
                    completion_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    latency_ms,
                    ok: true,
                },
                translated.prefix_hashes,
                false,
            );
            return Ok((hit.output, hit.usage, hit.resolved_model));
        }

        // Lapisan 2b: Single-flight deduplication for concurrent identical requests.
        let sf_slot = match self.cache.enter_singleflight(&translated.canonical_cache_key) {
            SingleFlightRole::Follower(slot) => {
                let res = self
                    .cache
                    .wait_singleflight(&slot)
                    .map_err(TurnError::Runtime)?;
                if let Some(cb) = on_delta.as_mut() {
                    if !res.0.is_empty() && !res.0.contains("<tool_call>") {
                        cb(&res.0);
                    }
                }
                let latency_ms = ((now_f64() - t0) * 1000.0).max(0.0) as u64;
                self.cache.record_request(
                    KiroRequestRecord {
                        ts: now_sec(),
                        model: res.2.clone(),
                        endpoint: "singleflight".to_string(),
                        conversation_id: conv_id,
                        local_cache: "singleflight".to_string(),
                        prefix_hit: prefix_check.prefix_hit,
                        prefix_break_at: prefix_check.prefix_break_at,
                        credits: 0.0,
                        context_usage_pct: 0.0,
                        prompt_tokens: translated.est_prompt_tokens,
                        completion_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        latency_ms,
                        ok: true,
                    },
                    translated.prefix_hashes,
                    false,
                );
                return Ok(res);
            }
            SingleFlightRole::Leader(slot) => slot,
        };

        let body_str = translated.body.dump();
        let region = if creds.region.is_empty() {
            "us-east-1"
        } else {
            &creds.region
        };
        let endpoints = ordered_endpoints(region);

        let mut refreshed_once = false;
        let mut last_err: Option<TurnError> = None;
        let mut used_endpoint = String::new();
        let mut final_stream: Option<eventstream::KiroStreamResult> = None;

        'ep_loop: for (ep_name, url) in &endpoints {
            if is_cancelled() {
                let err = TurnError::Cancelled;
                self.cache.finish_singleflight(
                    &translated.canonical_cache_key,
                    &sf_slot,
                    Err("Interrupted by user".to_string()),
                );
                return Err(err);
            }
            loop {
                match invoke_kiro_endpoint(url, &creds, &body_str, on_delta) {
                    Ok(stream_res) => {
                        used_endpoint = (*ep_name).to_string();
                        final_stream = Some(stream_res);
                        break 'ep_loop;
                    }
                    Err(EndpointError::Unauthorized(msg)) if !refreshed_once => {
                        refreshed_once = true;
                        match self.auth.get_valid_credentials(true) {
                            Ok(new_creds) => {
                                creds = new_creds;
                                continue;
                            }
                            Err(re) => {
                                last_err = Some(TurnError::Runtime(format!("{msg} (refresh failed: {re})")));
                                break 'ep_loop;
                            }
                        }
                    }
                    Err(EndpointError::Unauthorized(msg)) => {
                        last_err = Some(TurnError::Runtime(msg));
                        break;
                    }
                    Err(EndpointError::RateLimit(msg)) => {
                        last_err = Some(TurnError::RateLimit(msg));
                        break 'ep_loop;
                    }
                    Err(EndpointError::RetryNextEndpoint(msg)) => {
                        last_err = Some(TurnError::Runtime(msg));
                        break;
                    }
                    Err(EndpointError::Fatal(msg)) => {
                        if is_rate_limit_message(&msg) {
                            last_err = Some(TurnError::RateLimit(msg));
                        } else {
                            last_err = Some(TurnError::Runtime(msg));
                        }
                        break 'ep_loop;
                    }
                }
            }
        }

        let latency_ms = ((now_f64() - t0) * 1000.0).max(0.0) as u64;

        let Some(sr) = final_stream else {
            let err = last_err.unwrap_or_else(|| TurnError::Runtime("Kiro upstream failed".to_string()));
            let err_msg = match &err {
                TurnError::RateLimit(m) | TurnError::Runtime(m) => m.clone(),
                TurnError::Cancelled => "Interrupted by user".to_string(),
            };
            self.cache.record_request(
                KiroRequestRecord {
                    ts: now_sec(),
                    model: translated.upstream_model.clone(),
                    endpoint: used_endpoint,
                    conversation_id: conv_id,
                    local_cache: "miss".to_string(),
                    prefix_hit: prefix_check.prefix_hit,
                    prefix_break_at: prefix_check.prefix_break_at,
                    credits: 0.0,
                    context_usage_pct: 0.0,
                    prompt_tokens: translated.est_prompt_tokens,
                    completion_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    latency_ms,
                    ok: false,
                },
                Vec::new(),
                true,
            );
            self.cache.finish_singleflight(
                &translated.canonical_cache_key,
                &sf_slot,
                Err(err_msg),
            );
            return Err(err);
        };

        let output = format_output_with_tool_calls(&sr, &translated.tool_name_reverse_map);
        let has_tool_calls = !sr.tool_uses.is_empty();
        let prompt_tok = if sr.input_tokens > 0 {
            sr.input_tokens
        } else {
            translated.est_prompt_tokens
        };
        let comp_tok = if sr.output_tokens > 0 {
            sr.output_tokens
        } else {
            ((output.len() / 4) as i64).max(1)
        };
        let cached_tok = sr.cache_read_tokens;

        let mut usage_entries = vec![
            ("prompt_tokens", Json::Num(prompt_tok as f64)),
            ("completion_tokens", Json::Num(comp_tok as f64)),
            ("total_tokens", Json::Num((prompt_tok + comp_tok) as f64)),
            (
                "prompt_tokens_details",
                Json::obj(vec![("cached_tokens", Json::Num(cached_tok as f64))]),
            ),
            ("kiro_credits", Json::Num(sr.credits)),
            ("context_usage_percentage", Json::Num(sr.context_usage_pct)),
            ("kiro_prefix_hit", Json::Bool(prefix_check.prefix_hit)),
            (
                "kiro_prefix_matched_blocks",
                Json::Num(prefix_check.matched_blocks as f64),
            ),
        ];
        if sr.cache_write_tokens > 0 {
            usage_entries.push((
                "cache_creation_input_tokens",
                Json::Num(sr.cache_write_tokens as f64),
            ));
        }
        let usage = Json::obj(usage_entries);
        let resolved_model = format!("kr/{}", translated.upstream_model);

        self.cache.store_response(
            &translated.canonical_cache_key,
            cache_mode,
            output.clone(),
            usage.clone(),
            resolved_model.clone(),
            has_tool_calls,
            sr.credits,
        );
        self.cache.record_request(
            KiroRequestRecord {
                ts: now_sec(),
                model: translated.upstream_model.clone(),
                endpoint: used_endpoint,
                conversation_id: conv_id,
                local_cache: if cache_mode == ResponseCacheMode::Off {
                    "bypass".to_string()
                } else {
                    "miss".to_string()
                },
                prefix_hit: prefix_check.prefix_hit,
                prefix_break_at: prefix_check.prefix_break_at,
                credits: sr.credits,
                context_usage_pct: sr.context_usage_pct,
                prompt_tokens: prompt_tok,
                completion_tokens: comp_tok,
                cache_read_tokens: cached_tok,
                cache_write_tokens: sr.cache_write_tokens,
                latency_ms,
                ok: true,
            },
            translated.prefix_hashes,
            true,
        );
        self.cache.finish_singleflight(
            &translated.canonical_cache_key,
            &sf_slot,
            Ok((output.clone(), usage.clone(), resolved_model.clone())),
        );

        Ok((output, usage, resolved_model))
    }
}

fn ordered_endpoints(region: &str) -> Vec<(&'static str, String)> {
    let q_region = if matches!(region, "us-east-1" | "eu-central-1") {
        region
    } else {
        "us-east-1"
    };
    vec![
        (
            "q",
            format!("https://q.{q_region}.amazonaws.com/generateAssistantResponse"),
        ),
        (
            "codewhisperer",
            "https://codewhisperer.us-east-1.amazonaws.com/generateAssistantResponse".to_string(),
        ),
        (
            "runtime",
            format!("https://runtime.{q_region}.kiro.dev/generateAssistantResponse"),
        ),
    ]
}

fn format_output_with_tool_calls(
    sr: &eventstream::KiroStreamResult,
    rev_tool_map: &HashMap<String, String>,
) -> String {
    if sr.tool_uses.is_empty() {
        return sr.text.clone();
    }
    let mut out = sr.text.clone();
    for tu in &sr.tool_uses {
        let orig_name = rev_tool_map
            .get(&tu.name)
            .map(|s| s.as_str())
            .unwrap_or(&tu.name);
        let args_val = if tu.input_buf.trim().is_empty() {
            Json::Obj(Vec::new())
        } else {
            parse_json(tu.input_buf.trim())
                .unwrap_or_else(|_| Json::Str(tu.input_buf.clone()))
        };
        let tc = Json::obj(vec![
            ("id", Json::Str(tu.id.clone())),
            ("name", Json::Str(orig_name.to_string())),
            ("arguments", args_val),
        ]);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("<tool_call>");
        out.push_str(&tc.dump());
        out.push_str("</tool_call>");
    }
    out
}

enum EndpointError {
    Unauthorized(String),
    RateLimit(String),
    RetryNextEndpoint(String),
    Fatal(String),
}

fn build_curl_config(url: &str, creds: &KiroCredentials) -> String {
    let seed = if !creds.client_id.is_empty() {
        &creds.client_id
    } else if !creds.refresh_token.is_empty() {
        &creds.refresh_token
    } else if !creds.profile_arn.is_empty() {
        &creds.profile_arn
    } else {
        &creds.access_token
    };
    let kiro_id = format!("KiroIDE-1.4.154-{}", sha256_hex(seed.as_bytes()));
    let inv_id = deterministic_uuid(&format!("inv:{}:{}", now_sec(), gen_hex_id("")));
    let mut lines = vec![
        "header = \"Content-Type: application/json\"".to_string(),
        "header = \"Accept: application/vnd.amazon.eventstream\"".to_string(),
        format!(
            "header = \"User-Agent: aws-sdk-js/1.0.0 ua/2.1 os/windows#10.0.26200 lang/js md/nodejs#22.21.1 api/codewhispererstreaming#1.0.0 m/E {kiro_id}\""
        ),
        format!("header = \"x-amz-user-agent: aws-sdk-js/1.0.0 {kiro_id}\""),
        "header = \"Amz-Sdk-Request: attempt=1; max=3\"".to_string(),
        format!("header = \"Amz-Sdk-Invocation-Id: {inv_id}\""),
        format!("header = \"Authorization: Bearer {}\"", creds.access_token),
        format!("header = \"x-amz-sso-bearer: {}\"", creds.access_token),
        "header = \"x-amzn-kiro-agent-mode: spec\"".to_string(),
        "header = \"x-amzn-codewhisperer-machine-id: kiro-desktop\"".to_string(),
    ];
    if !creds.profile_arn.is_empty() {
        lines.push(format!(
            "header = \"x-amzn-codewhisperer-profile-arn: {}\"",
            creds.profile_arn
        ));
    }
    if url.contains("://codewhisperer.") {
        lines.push(
            "header = \"X-Amz-Target: AmazonCodeWhispererStreamingService.GenerateAssistantResponse\""
                .to_string(),
        );
    }
    lines.join("\n") + "\n"
}

fn invoke_kiro_endpoint(
    url: &str,
    creds: &KiroCredentials,
    body_str: &str,
    on_delta: &mut Option<&mut dyn FnMut(&str)>,
) -> Result<eventstream::KiroStreamResult, EndpointError> {
    let cfg_file = TempSecretFile::create(&build_curl_config(url, creds))
        .map_err(EndpointError::Fatal)?;

    let mut child = Command::new("curl")
        .args([
            "-sS",
            "-i",
            "-N",
            "--max-time",
            "180",
            "-X",
            "POST",
            "-K",
            &cfg_file.path.to_string_lossy(),
            "--data-binary",
            "@-",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| EndpointError::Fatal(format!("failed to spawn curl: {e}")))?;

    let _pid_guard = ActivePidGuard::set(child.id());
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body_str.as_bytes());
    }
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| EndpointError::Fatal("missing curl stdout".to_string()))?;

    // Read HTTP response header block(s) (skipping any 100 Continue) before streaming EventStream.
    let mut head_buf: Vec<u8> = Vec::new();
    let mut status_code: u16 = 0;
    let mut body_prefix: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];

    loop {
        let n = stdout
            .read(&mut tmp)
            .map_err(|e| EndpointError::RetryNextEndpoint(format!("read curl header: {e}")))?;
        if n == 0 {
            break;
        }
        head_buf.extend_from_slice(&tmp[..n]);
        while let Some(pos) = find_header_end(&head_buf) {
            let hdr_text = String::from_utf8_lossy(&head_buf[..pos]);
            let first_line = hdr_text.lines().next().unwrap_or("");
            let code = first_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            let rest = head_buf[pos + 4..].to_vec();
            if code == 100 {
                head_buf = rest;
                continue;
            }
            status_code = code;
            body_prefix = rest;
            break;
        }
        if status_code != 0 {
            break;
        }
    }

    if status_code == 0 {
        let out = child.wait_with_output().ok();
        let stderr = out
            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
            .unwrap_or_default();
        return Err(EndpointError::RetryNextEndpoint(format!(
            "Kiro empty HTTP response: {stderr}"
        )));
    }

    if status_code != 200 {
        let mut err_bytes = body_prefix;
        let _ = stdout.read_to_end(&mut err_bytes);
        let _ = child.wait();
        let err_text = String::from_utf8_lossy(&err_bytes);
        let snippet: String = err_text.trim().chars().take(300).collect();
        return match status_code {
            401 | 403 => Err(EndpointError::Unauthorized(format!(
                "Kiro HTTP {status_code}: {snippet}"
            ))),
            429 => Err(EndpointError::RateLimit(format!(
                "Kiro HTTP 429: {snippet}"
            ))),
            404 | 500..=599 => Err(EndpointError::RetryNextEndpoint(format!(
                "Kiro HTTP {status_code}: {snippet}"
            ))),
            _ => Err(EndpointError::Fatal(format!(
                "Kiro HTTP {status_code}: {snippet}"
            ))),
        };
    }

    let mut parser = EventStreamParser::new();
    if !body_prefix.is_empty() {
        parser
            .push(&body_prefix, on_delta)
            .map_err(EndpointError::Fatal)?;
    }
    loop {
        let n = stdout
            .read(&mut tmp)
            .map_err(|e| EndpointError::Fatal(format!("read kiro stream: {e}")))?;
        if n == 0 {
            break;
        }
        parser
            .push(&tmp[..n], on_delta)
            .map_err(EndpointError::Fatal)?;
    }
    let _ = child.wait();
    Ok(parser.result)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}
