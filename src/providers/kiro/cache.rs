use super::crypto::deterministic_uuid;
use crate::config::{now_f64, now_sec, parse_bool_flag};
use crate::json::Json;
use std::collections::HashMap;
use std::env;
use std::sync::{Arc, Condvar, Mutex};

const MAX_SESSIONS: usize = 256;
const MAX_RESPONSE_CACHE: usize = 256;
const MAX_RECENT_REQUESTS: usize = 100;
const SESSION_TTL_SEC: f64 = 3600.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ResponseCacheMode {
    Off,
    On,
    Force,
}

impl ResponseCacheMode {
    pub(crate) fn from_header_and_env(header: Option<&str>) -> Self {
        if let Some(h) = header {
            match h.trim().to_lowercase().as_str() {
                "force" => return Self::Force,
                "on" | "1" | "true" => return Self::On,
                "off" | "0" | "false" | "bypass" => return Self::Off,
                _ => {}
            }
        }
        if let Ok(v) = env::var("CLIGATE_KIRO_RESPONSE_CACHE") {
            if parse_bool_flag(&v) == Some(true) {
                return Self::On;
            }
        }
        Self::Off
    }
}

#[derive(Clone)]
pub(crate) struct CachedResponse {
    pub(crate) output: String,
    pub(crate) usage: Json,
    pub(crate) resolved_model: String,
    pub(crate) has_tool_calls: bool,
    pub(crate) expires_at: f64,
    pub(crate) saved_credits: f64,
}

struct SessionEntry {
    conversation_id: String,
    model: String,
    prefix_hashes: Vec<String>,
    turns: u64,
    prefix_hits: u64,
    prefix_breaks: u64,
    last_break_at: Option<usize>,
    last_credits: f64,
    total_credits: f64,
    total_prompt_tokens: i64,
    total_completion_tokens: i64,
    total_cache_read_tokens: i64,
    total_cache_write_tokens: i64,
    last_seen: f64,
}

#[derive(Clone)]
pub(crate) struct KiroRequestRecord {
    pub(crate) ts: u64,
    pub(crate) model: String,
    pub(crate) endpoint: String,
    pub(crate) conversation_id: String,
    pub(crate) local_cache: String,
    pub(crate) prefix_hit: bool,
    pub(crate) prefix_break_at: Option<usize>,
    pub(crate) credits: f64,
    pub(crate) context_usage_pct: f64,
    pub(crate) prompt_tokens: i64,
    pub(crate) completion_tokens: i64,
    pub(crate) cache_read_tokens: i64,
    pub(crate) cache_write_tokens: i64,
    pub(crate) latency_ms: u64,
    pub(crate) ok: bool,
}

pub(crate) struct PrefixCheck {
    pub(crate) prefix_hit: bool,
    pub(crate) prefix_break_at: Option<usize>,
    pub(crate) matched_blocks: usize,
}

struct CacheState {
    sessions: HashMap<String, SessionEntry>,
    responses: HashMap<String, CachedResponse>,
    recent: Vec<KiroRequestRecord>,
    total_requests: u64,
    upstream_calls: u64,
    local_cache_hits: u64,
    singleflight_hits: u64,
    prefix_hits: u64,
    prefix_breaks: u64,
    total_credits: f64,
    est_credits_saved_local: f64,
    total_prompt_tokens: i64,
    total_completion_tokens: i64,
    total_cache_read_tokens: i64,
    total_cache_write_tokens: i64,
    total_errors: u64,
}

pub(crate) struct InFlightSlot {
    done: bool,
    result: Option<Result<(String, Json, String), String>>,
}

pub(crate) struct KiroCache {
    ttl_sec: f64,
    state: Mutex<CacheState>,
    inflight: Mutex<HashMap<String, Arc<(Mutex<InFlightSlot>, Condvar)>>>,
}

pub(crate) enum SingleFlightRole {
    Leader(Arc<(Mutex<InFlightSlot>, Condvar)>),
    Follower(Arc<(Mutex<InFlightSlot>, Condvar)>),
}

impl KiroCache {
    pub(crate) fn new() -> Self {
        let ttl_sec = env::var("CLIGATE_KIRO_CACHE_TTL_SEC")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(600.0);
        Self {
            ttl_sec,
            state: Mutex::new(CacheState {
                sessions: HashMap::new(),
                responses: HashMap::new(),
                recent: Vec::new(),
                total_requests: 0,
                upstream_calls: 0,
                local_cache_hits: 0,
                singleflight_hits: 0,
                prefix_hits: 0,
                prefix_breaks: 0,
                total_credits: 0.0,
                est_credits_saved_local: 0.0,
                total_prompt_tokens: 0,
                total_completion_tokens: 0,
                total_cache_read_tokens: 0,
                total_cache_write_tokens: 0,
                total_errors: 0,
            }),
            inflight: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn pin_conversation_id(explicit_session_id: Option<&str>, session_seed: &str) -> String {
        if let Some(sid) = explicit_session_id {
            let trimmed = sid.trim();
            if !trimmed.is_empty() {
                return deterministic_uuid(&format!("explicit:{trimmed}"));
            }
        }
        deterministic_uuid(session_seed)
    }

    /// Checks whether the incoming prefix hashes match the previous turn of this session.
    pub(crate) fn check_prefix(&self, conv_id: &str, prefix_hashes: &[String]) -> PrefixCheck {
        let mut st = self.state.lock().unwrap();
        let now = now_f64();
        st.sessions.retain(|_, s| now - s.last_seen <= SESSION_TTL_SEC);

        if let Some(existing) = st.sessions.get(conv_id) {
            let prev = &existing.prefix_hashes;
            let mut matched = 0usize;
            let cmp_len = prev.len().min(prefix_hashes.len());
            while matched < cmp_len && prev[matched] == prefix_hashes[matched] {
                matched += 1;
            }
            if matched == prev.len() && !prev.is_empty() {
                return PrefixCheck {
                    prefix_hit: true,
                    prefix_break_at: None,
                    matched_blocks: matched,
                };
            }
            return PrefixCheck {
                prefix_hit: false,
                prefix_break_at: Some(matched),
                matched_blocks: matched,
            };
        }

        PrefixCheck {
            prefix_hit: false,
            prefix_break_at: None,
            matched_blocks: 0,
        }
    }

    pub(crate) fn lookup_response(
        &self,
        cache_key: &str,
        mode: ResponseCacheMode,
    ) -> Option<CachedResponse> {
        if mode == ResponseCacheMode::Off {
            return None;
        }
        let mut st = self.state.lock().unwrap();
        let now = now_f64();
        st.responses.retain(|_, v| v.expires_at > now);
        let entry = st.responses.get(cache_key)?.clone();
        if entry.has_tool_calls && mode != ResponseCacheMode::Force {
            return None;
        }
        st.local_cache_hits += 1;
        st.est_credits_saved_local += entry.saved_credits;
        Some(entry)
    }

    pub(crate) fn store_response(
        &self,
        cache_key: &str,
        mode: ResponseCacheMode,
        output: String,
        usage: Json,
        resolved_model: String,
        has_tool_calls: bool,
        credits: f64,
    ) {
        if mode == ResponseCacheMode::Off {
            return;
        }
        if has_tool_calls && mode != ResponseCacheMode::Force {
            return;
        }
        let mut st = self.state.lock().unwrap();
        let now = now_f64();
        st.responses.retain(|_, v| v.expires_at > now);
        if st.responses.len() >= MAX_RESPONSE_CACHE {
            if let Some(oldest_k) = st
                .responses
                .iter()
                .min_by(|a, b| a.1.expires_at.partial_cmp(&b.1.expires_at).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(k, _)| k.clone())
            {
                st.responses.remove(&oldest_k);
            }
        }
        st.responses.insert(
            cache_key.to_string(),
            CachedResponse {
                output,
                usage,
                resolved_model,
                has_tool_calls,
                expires_at: now + self.ttl_sec,
                saved_credits: credits,
            },
        );
    }

    pub(crate) fn enter_singleflight(&self, key: &str) -> SingleFlightRole {
        let mut map = self.inflight.lock().unwrap();
        if let Some(existing) = map.get(key) {
            return SingleFlightRole::Follower(Arc::clone(existing));
        }
        let slot = Arc::new((
            Mutex::new(InFlightSlot {
                done: false,
                result: None,
            }),
            Condvar::new(),
        ));
        map.insert(key.to_string(), Arc::clone(&slot));
        SingleFlightRole::Leader(slot)
    }

    pub(crate) fn finish_singleflight(
        &self,
        key: &str,
        slot: &Arc<(Mutex<InFlightSlot>, Condvar)>,
        res: Result<(String, Json, String), String>,
    ) {
        {
            let mut map = self.inflight.lock().unwrap();
            map.remove(key);
        }
        let (lock, cvar) = &**slot;
        let mut guard = lock.lock().unwrap();
        guard.done = true;
        guard.result = Some(res);
        cvar.notify_all();
    }

    pub(crate) fn wait_singleflight(
        &self,
        slot: &Arc<(Mutex<InFlightSlot>, Condvar)>,
    ) -> Result<(String, Json, String), String> {
        let (lock, cvar) = &**slot;
        let mut guard = lock.lock().unwrap();
        while !guard.done {
            guard = cvar.wait(guard).unwrap();
        }
        let mut st = self.state.lock().unwrap();
        st.singleflight_hits += 1;
        guard
            .result
            .clone()
            .unwrap_or_else(|| Err("single-flight leader dropped without result".to_string()))
    }

    pub(crate) fn record_request(
        &self,
        rec: KiroRequestRecord,
        prefix_hashes: Vec<String>,
        was_upstream: bool,
    ) {
        let mut st = self.state.lock().unwrap();
        st.total_requests += 1;
        if was_upstream {
            st.upstream_calls += 1;
            st.total_credits += rec.credits;
        }
        st.total_prompt_tokens += rec.prompt_tokens.max(0);
        st.total_completion_tokens += rec.completion_tokens.max(0);
        st.total_cache_read_tokens += rec.cache_read_tokens.max(0);
        st.total_cache_write_tokens += rec.cache_write_tokens.max(0);
        if !rec.ok {
            st.total_errors += 1;
        }
        if rec.prefix_hit {
            st.prefix_hits += 1;
        } else if rec.prefix_break_at.is_some() {
            st.prefix_breaks += 1;
        }

        if rec.ok && !prefix_hashes.is_empty() {
            let now = now_f64();
            let entry = st
                .sessions
                .entry(rec.conversation_id.clone())
                .or_insert_with(|| SessionEntry {
                    conversation_id: rec.conversation_id.clone(),
                    model: rec.model.clone(),
                    prefix_hashes: Vec::new(),
                    turns: 0,
                    prefix_hits: 0,
                    prefix_breaks: 0,
                    last_break_at: None,
                    last_credits: 0.0,
                    total_credits: 0.0,
                    total_prompt_tokens: 0,
                    total_completion_tokens: 0,
                    total_cache_read_tokens: 0,
                    total_cache_write_tokens: 0,
                    last_seen: now,
                });
            entry.model = rec.model.clone();
            entry.prefix_hashes = prefix_hashes;
            entry.turns += 1;
            if rec.prefix_hit {
                entry.prefix_hits += 1;
            }
            if let Some(brk) = rec.prefix_break_at {
                entry.prefix_breaks += 1;
                entry.last_break_at = Some(brk);
            }
            entry.last_credits = rec.credits;
            entry.total_credits += rec.credits;
            entry.total_prompt_tokens += rec.prompt_tokens.max(0);
            entry.total_completion_tokens += rec.completion_tokens.max(0);
            entry.total_cache_read_tokens += rec.cache_read_tokens.max(0);
            entry.total_cache_write_tokens += rec.cache_write_tokens.max(0);
            entry.last_seen = now;

            if st.sessions.len() > MAX_SESSIONS {
                if let Some(oldest) = st
                    .sessions
                    .iter()
                    .min_by(|a, b| a.1.last_seen.partial_cmp(&b.1.last_seen).unwrap_or(std::cmp::Ordering::Equal))
                    .map(|(k, _)| k.clone())
                {
                    st.sessions.remove(&oldest);
                }
            }
        }

        st.recent.push(rec);
        if st.recent.len() > MAX_RECENT_REQUESTS {
            let drain = st.recent.len() - MAX_RECENT_REQUESTS;
            st.recent.drain(0..drain);
        }
    }

    pub(crate) fn purge_responses(&self) -> usize {
        let mut st = self.state.lock().unwrap();
        let n = st.responses.len();
        st.responses.clear();
        n
    }

    pub(crate) fn stats_json(&self) -> Json {
        let mut st = self.state.lock().unwrap();
        let now = now_f64();
        st.responses.retain(|_, v| v.expires_at > now);
        st.sessions.retain(|_, s| now - s.last_seen <= SESSION_TTL_SEC);

        let prefix_total = st.prefix_hits + st.prefix_breaks;
        let prefix_hit_rate = if prefix_total > 0 {
            ((st.prefix_hits as f64 / prefix_total as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };

        let sessions: Vec<Json> = st
            .sessions
            .values()
            .map(|s| {
                Json::obj(vec![
                    ("conversation_id", Json::Str(s.conversation_id.clone())),
                    ("model", Json::Str(s.model.clone())),
                    ("turns", Json::Num(s.turns as f64)),
                    ("prefix_blocks", Json::Num(s.prefix_hashes.len() as f64)),
                    ("prefix_hits", Json::Num(s.prefix_hits as f64)),
                    ("prefix_breaks", Json::Num(s.prefix_breaks as f64)),
                    (
                        "last_break_at",
                        s.last_break_at
                            .map(|b| Json::Num(b as f64))
                            .unwrap_or(Json::Null),
                    ),
                    ("last_credits", Json::Num(s.last_credits)),
                    ("total_credits", Json::Num(s.total_credits)),
                    ("total_prompt_tokens", Json::Num(s.total_prompt_tokens as f64)),
                    (
                        "total_completion_tokens",
                        Json::Num(s.total_completion_tokens as f64),
                    ),
                    (
                        "total_cache_read_tokens",
                        Json::Num(s.total_cache_read_tokens as f64),
                    ),
                    (
                        "total_cache_write_tokens",
                        Json::Num(s.total_cache_write_tokens as f64),
                    ),
                    ("idle_sec", Json::Num(((now - s.last_seen) * 10.0).round() / 10.0)),
                ])
            })
            .collect();

        let recent: Vec<Json> = st
            .recent
            .iter()
            .rev()
            .take(30)
            .map(|r| {
                Json::obj(vec![
                    ("ts", Json::Num(r.ts as f64)),
                    ("model", Json::Str(r.model.clone())),
                    ("endpoint", Json::Str(r.endpoint.clone())),
                    ("conversation_id", Json::Str(r.conversation_id.clone())),
                    ("local_cache", Json::Str(r.local_cache.clone())),
                    ("prefix_hit", Json::Bool(r.prefix_hit)),
                    (
                        "prefix_break_at",
                        r.prefix_break_at
                            .map(|b| Json::Num(b as f64))
                            .unwrap_or(Json::Null),
                    ),
                    ("credits", Json::Num(r.credits)),
                    ("context_usage_pct", Json::Num(r.context_usage_pct)),
                    ("prompt_tokens", Json::Num(r.prompt_tokens as f64)),
                    ("completion_tokens", Json::Num(r.completion_tokens as f64)),
                    ("cache_read_tokens", Json::Num(r.cache_read_tokens as f64)),
                    ("cache_write_tokens", Json::Num(r.cache_write_tokens as f64)),
                    ("latency_ms", Json::Num(r.latency_ms as f64)),
                    ("ok", Json::Bool(r.ok)),
                ])
            })
            .collect();

        Json::obj(vec![
            ("ts", Json::Num(now_sec() as f64)),
            ("total_requests", Json::Num(st.total_requests as f64)),
            ("upstream_calls", Json::Num(st.upstream_calls as f64)),
            ("local_cache_hits", Json::Num(st.local_cache_hits as f64)),
            ("singleflight_hits", Json::Num(st.singleflight_hits as f64)),
            ("prefix_hits", Json::Num(st.prefix_hits as f64)),
            ("prefix_breaks", Json::Num(st.prefix_breaks as f64)),
            ("prefix_hit_rate_pct", Json::Num(prefix_hit_rate)),
            ("total_credits", Json::Num(st.total_credits)),
            (
                "est_credits_saved_local",
                Json::Num(st.est_credits_saved_local),
            ),
            ("total_prompt_tokens", Json::Num(st.total_prompt_tokens as f64)),
            (
                "total_completion_tokens",
                Json::Num(st.total_completion_tokens as f64),
            ),
            (
                "total_cache_read_tokens",
                Json::Num(st.total_cache_read_tokens as f64),
            ),
            (
                "total_cache_write_tokens",
                Json::Num(st.total_cache_write_tokens as f64),
            ),
            ("total_errors", Json::Num(st.total_errors as f64)),
            ("response_cache_entries", Json::Num(st.responses.len() as f64)),
            ("response_cache_ttl_sec", Json::Num(self.ttl_sec)),
            ("active_sessions", Json::Num(sessions.len() as f64)),
            ("sessions", Json::Arr(sessions)),
            ("recent_requests", Json::Arr(recent)),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_prefix_hit_and_exact_break_index() {
        let cache = KiroCache::new();
        let h1 = vec!["sys".to_string(), "tools".to_string()];
        let c1 = cache.check_prefix("conv-1", &h1);
        assert!(!c1.prefix_hit);
        assert_eq!(c1.prefix_break_at, None);

        cache.record_request(
            KiroRequestRecord {
                ts: 1,
                model: "claude-sonnet-5".to_string(),
                endpoint: "q".to_string(),
                conversation_id: "conv-1".to_string(),
                local_cache: "miss".to_string(),
                prefix_hit: false,
                prefix_break_at: None,
                credits: 0.08,
                context_usage_pct: 1.9,
                prompt_tokens: 8000,
                completion_tokens: 10,
                cache_read_tokens: 6400,
                cache_write_tokens: 1600,
                latency_ms: 4000,
                ok: true,
            },
            h1,
            true,
        );

        let stats = cache.stats_json();
        assert_eq!(stats.get("total_prompt_tokens").and_then(|v| v.as_i64()), Some(8000));
        assert_eq!(stats.get("total_completion_tokens").and_then(|v| v.as_i64()), Some(10));
        assert_eq!(stats.get("total_cache_read_tokens").and_then(|v| v.as_i64()), Some(6400));
        assert_eq!(stats.get("total_cache_write_tokens").and_then(|v| v.as_i64()), Some(1600));

        // Turn 2 appends history[0] -> prefix hit!
        let h2 = vec!["sys".to_string(), "tools".to_string(), "turn0".to_string()];
        let c2 = cache.check_prefix("conv-1", &h2);
        assert!(c2.prefix_hit);
        assert_eq!(c2.prefix_break_at, None);

        // Mutated tools block -> breaks at index 1!
        let h3 = vec!["sys".to_string(), "tools-changed".to_string(), "turn0".to_string()];
        let c3 = cache.check_prefix("conv-1", &h3);
        assert!(!c3.prefix_hit);
        assert_eq!(c3.prefix_break_at, Some(1));
    }

    #[test]
    fn response_cache_is_off_by_default_and_works_when_opted_in() {
        let cache = KiroCache::new();
        cache.store_response(
            "k1",
            ResponseCacheMode::On,
            "hello".to_string(),
            Json::Obj(Vec::new()),
            "claude-sonnet-5".to_string(),
            false,
            0.04,
        );
        assert!(cache.lookup_response("k1", ResponseCacheMode::Off).is_none());
        let hit = cache.lookup_response("k1", ResponseCacheMode::On).unwrap();
        assert_eq!(hit.output, "hello");
    }
}
