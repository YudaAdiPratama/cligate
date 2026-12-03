use crate::config::{home_dir, now_f64};
use crate::json::{parse_json, Json};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

const REFRESH_BUFFER_SEC: f64 = 300.0;
const SOCIAL_REFRESH_URL: &str = "https://prod.us-east-1.auth.desktop.kiro.dev/refreshToken";

#[derive(Clone, Debug)]
pub(crate) struct KiroCredentials {
    pub(crate) access_token: String,
    pub(crate) refresh_token: String,
    pub(crate) profile_arn: String,
    pub(crate) expires_at: f64,
    pub(crate) auth_method: String,
    pub(crate) region: String,
    pub(crate) client_id: String,
    pub(crate) client_secret: String,
}

impl KiroCredentials {
    fn is_valid(&self, now: f64) -> bool {
        !self.access_token.is_empty() && (self.expires_at <= 0.0 || now + REFRESH_BUFFER_SEC < self.expires_at)
    }

    fn to_json(&self) -> Json {
        Json::obj(vec![
            ("accessToken", Json::Str(self.access_token.clone())),
            ("refreshToken", Json::Str(self.refresh_token.clone())),
            ("profileArn", Json::Str(self.profile_arn.clone())),
            ("expiresAtEpoch", Json::Num(self.expires_at)),
            ("authMethod", Json::Str(self.auth_method.clone())),
            ("region", Json::Str(self.region.clone())),
            ("clientId", Json::Str(self.client_id.clone())),
            ("clientSecret", Json::Str(self.client_secret.clone())),
        ])
    }

    fn from_json(j: &Json) -> Option<Self> {
        let access_token = j
            .get("accessToken")
            .or_else(|| j.get("access_token"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let refresh_token = j
            .get("refreshToken")
            .or_else(|| j.get("refresh_token"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if access_token.is_empty() && refresh_token.is_empty() {
            return None;
        }
        let psd = j.get("providerSpecificData");
        let profile_arn = j
            .get("profileArn")
            .or_else(|| j.get("profile_arn"))
            .or_else(|| psd.and_then(|p| p.get("profileArn")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let auth_method = j
            .get("authMethod")
            .or_else(|| j.get("auth_method"))
            .or_else(|| j.get("provider"))
            .or_else(|| psd.and_then(|p| p.get("authMethod")))
            .and_then(|v| v.as_str())
            .unwrap_or("imported")
            .to_string();
        let region = j
            .get("region")
            .or_else(|| psd.and_then(|p| p.get("region")))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("us-east-1")
            .to_string();
        let client_id = j
            .get("clientId")
            .or_else(|| j.get("client_id"))
            .or_else(|| psd.and_then(|p| p.get("clientId")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let client_secret = j
            .get("clientSecret")
            .or_else(|| j.get("client_secret"))
            .or_else(|| psd.and_then(|p| p.get("clientSecret")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let expires_at = j
            .get("expiresAtEpoch")
            .and_then(|v| match v {
                Json::Num(n) => Some(*n),
                _ => None,
            })
            .or_else(|| {
                j.get("expiresAt")
                    .or_else(|| j.get("expires_at"))
                    .and_then(|v| v.as_str())
                    .and_then(parse_iso8601_utc)
            })
            .unwrap_or(0.0);

        Some(Self {
            access_token,
            refresh_token,
            profile_arn,
            expires_at,
            auth_method,
            region,
            client_id,
            client_secret,
        })
    }
}

/// Minimal ISO-8601 UTC parser (`YYYY-MM-DDTHH:MM:SS(.sss)Z`) -> Unix epoch seconds.
pub(crate) fn parse_iso8601_utc(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let m: i64 = s.get(5..7)?.parse().ok()?;
    let d: i64 = s.get(8..10)?.parse().ok()?;
    let hh: i64 = s.get(11..13)?.parse().ok()?;
    let mm: i64 = s.get(14..16)?.parse().ok()?;
    let ss: i64 = s.get(17..19)?.parse().ok()?;
    // Howard Hinnant's civil-to-days algorithm
    let y_adj = y - if m <= 2 { 1 } else { 0 };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let m_adj = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * m_adj + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + hh * 3600 + mm * 60 + ss) as f64)
}

fn default_auth_path() -> PathBuf {
    if let Ok(p) = env::var("CLIGATE_KIRO_AUTH_PATH") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    home_dir().join(".config").join("cligate").join("kiro-auth.json")
}

fn write_secret_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create auth dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, content).map_err(|e| format!("write auth tmp: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|e| format!("rename auth file: {e}"))?;
    Ok(())
}

struct TokenState {
    creds: Option<KiroCredentials>,
    cache_hits: u64,
    refreshes: u64,
    last_refresh_at: f64,
    last_error: String,
    source: String,
}

pub(crate) struct KiroTokenCache {
    auth_path: PathBuf,
    state: Mutex<TokenState>,
    refresh_lock: Mutex<()>,
}

impl KiroTokenCache {
    pub(crate) fn new() -> Self {
        let auth_path = default_auth_path();
        let mut st = TokenState {
            creds: None,
            cache_hits: 0,
            refreshes: 0,
            last_refresh_at: 0.0,
            last_error: String::new(),
            source: "none".to_string(),
        };
        if let Some(c) = load_from_file(&auth_path) {
            st.creds = Some(c);
            st.source = auth_path.to_string_lossy().into_owned();
        }
        Self {
            auth_path,
            state: Mutex::new(st),
            refresh_lock: Mutex::new(()),
        }
    }

    /// Import credentials from kiro-cli sqlite, ~/.aws/sso/cache/kiro-auth-token.json, or ~/.9router/db/data.sqlite.
    pub(crate) fn import_credentials(&self) -> Result<String, String> {
        let aws_path = home_dir()
            .join(".aws")
            .join("sso")
            .join("cache")
            .join("kiro-auth-token.json");
        let (creds, src) = if let Some(c) = load_from_kiro_cli_db() {
            (c, "~/.local/share/kiro-cli/data.sqlite3".to_string())
        } else if let Some(c) = load_from_file(&aws_path) {
            (c, aws_path.to_string_lossy().into_owned())
        } else if let Some(c) = load_from_9router_db() {
            (c, "~/.9router/db/data.sqlite".to_string())
        } else {
            return Err(
                "No Kiro credentials found in ~/.local/share/kiro-cli/data.sqlite3, ~/.aws/sso/cache/kiro-auth-token.json, or ~/.9router/db/data.sqlite"
                    .to_string(),
            );
        };
        write_secret_file(&self.auth_path, &format!("{}\n", creds.to_json().dump_pretty()))?;
        let mut st = self.state.lock().unwrap();
        st.creds = Some(creds);
        st.source = src.clone();
        st.last_error.clear();
        Ok(format!(
            "Imported Kiro credentials from {src} -> {}",
            self.auth_path.display()
        ))
    }

    /// Returns a valid cached access token, refreshing proactively under a single-flight lock.
    pub(crate) fn get_valid_credentials(&self, force_refresh: bool) -> Result<KiroCredentials, String> {
        let now = now_f64();
        if !force_refresh {
            let mut st = self.state.lock().unwrap();
            if let Some(c) = st.creds.as_ref().filter(|c| c.is_valid(now)).cloned() {
                st.cache_hits += 1;
                return Ok(c);
            }
        }

        // Single-flight refresh lock so concurrent requests never refresh in parallel.
        let _refresh_guard = self.refresh_lock.lock().unwrap();
        let now = now_f64();
        let existing = {
            let mut st = self.state.lock().unwrap();
            if !force_refresh {
                if let Some(c) = st.creds.as_ref().filter(|c| c.is_valid(now)).cloned() {
                    st.cache_hits += 1;
                    return Ok(c);
                }
            }
            st.creds.clone()
        };

        let creds = match existing {
            Some(c) => c,
            None => {
                // Auto-import once on first use if local auth file does not exist yet.
                self.import_credentials()?;
                let mut st = self.state.lock().unwrap();
                let c = st
                    .creds
                    .clone()
                    .ok_or_else(|| "Kiro credentials missing after import".to_string())?;
                if !force_refresh && c.is_valid(now) {
                    st.cache_hits += 1;
                    return Ok(c);
                }
                c
            }
        };

        // If kiro-cli was re-authenticated via `kiro-cli login`, adopt its fresh credentials automatically.
        let creds = if let Some(cli_creds) = load_from_kiro_cli_db() {
            let changed = cli_creds.access_token != creds.access_token
                || cli_creds.refresh_token != creds.refresh_token;
            if changed {
                let _ = write_secret_file(
                    &self.auth_path,
                    &format!("{}\n", cli_creds.to_json().dump_pretty()),
                );
                let mut st = self.state.lock().unwrap();
                st.creds = Some(cli_creds.clone());
                st.source = "~/.local/share/kiro-cli/data.sqlite3".to_string();
                st.last_error.clear();
                if cli_creds.is_valid(now) {
                    st.refreshes += 1;
                    st.last_refresh_at = now_f64();
                    return Ok(cli_creds);
                }
                cli_creds
            } else {
                creds
            }
        } else {
            creds
        };

        if creds.refresh_token.is_empty() {
            if !creds.access_token.is_empty() && !force_refresh {
                return Ok(creds);
            }
            return Err("Kiro token expired and no refreshToken available".to_string());
        }

        match refresh_token_upstream(&creds) {
            Ok(updated) => {
                let _ = write_secret_file(
                    &self.auth_path,
                    &format!("{}\n", updated.to_json().dump_pretty()),
                );
                let mut st = self.state.lock().unwrap();
                st.creds = Some(updated.clone());
                st.refreshes += 1;
                st.last_refresh_at = now_f64();
                st.last_error.clear();
                Ok(updated)
            }
            Err(e) => {
                let mut st = self.state.lock().unwrap();
                st.last_error = e.clone();
                // If token is still technically unexpired and this was only a proactive buffer refresh, use it.
                if !force_refresh && !creds.access_token.is_empty() && creds.expires_at > now + 10.0 {
                    return Ok(creds);
                }
                Err(e)
            }
        }
    }

    pub(crate) fn status(&self) -> Json {
        let st = self.state.lock().unwrap();
        let now = now_f64();
        let (has_creds, auth_method, region, expires_in) = match &st.creds {
            Some(c) => (
                true,
                c.auth_method.clone(),
                c.region.clone(),
                if c.expires_at > 0.0 {
                    ((c.expires_at - now).max(0.0)).round()
                } else {
                    0.0
                },
            ),
            None => (false, String::new(), "us-east-1".to_string(), 0.0),
        };
        Json::obj(vec![
            ("has_credentials", Json::Bool(has_creds)),
            ("auth_method", Json::Str(auth_method)),
            ("region", Json::Str(region)),
            ("token_expires_in_sec", Json::Num(expires_in)),
            ("token_cache_hits", Json::Num(st.cache_hits as f64)),
            ("token_refreshes", Json::Num(st.refreshes as f64)),
            ("source", Json::Str(st.source.clone())),
            ("last_error", Json::Str(st.last_error.clone())),
        ])
    }
}

fn load_from_file(path: &Path) -> Option<KiroCredentials> {
    let raw = fs::read_to_string(path).ok()?;
    let j = parse_json(&raw).ok()?;
    KiroCredentials::from_json(&j)
}

fn load_from_kiro_cli_db() -> Option<KiroCredentials> {
    let db_path = home_dir()
        .join(".local")
        .join("share")
        .join("kiro-cli")
        .join("data.sqlite3");
    if !db_path.is_file() {
        return None;
    }
    let out = Command::new("sqlite3")
        .arg("-readonly")
        .arg(&db_path)
        .arg("SELECT value FROM auth_kv WHERE key IN ('kirocli:social:token', 'kirocli:odic:token', 'kirocli:oidc:token') ORDER BY CASE key WHEN 'kirocli:social:token' THEN 0 ELSE 1 END LIMIT 1;")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let j = parse_json(trimmed).ok()?;
    KiroCredentials::from_json(&j)
}

fn load_from_9router_db() -> Option<KiroCredentials> {
    let db_path = home_dir().join(".9router").join("db").join("data.sqlite");
    if !db_path.is_file() {
        return None;
    }
    let out = Command::new("sqlite3")
        .arg("-readonly")
        .arg(&db_path)
        .arg("SELECT data FROM providerConnections WHERE provider='kiro' AND isActive=1 ORDER BY priority ASC LIMIT 1;")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let j = parse_json(trimmed).ok()?;
    KiroCredentials::from_json(&j)
}

fn refresh_token_upstream(creds: &KiroCredentials) -> Result<KiroCredentials, String> {
    let (url, body_json) = if !creds.client_id.is_empty() && !creds.client_secret.is_empty() {
        let region = if creds.region.is_empty() {
            "us-east-1"
        } else {
            &creds.region
        };
        (
            format!("https://oidc.{region}.amazonaws.com/token"),
            Json::obj(vec![
                ("clientId", Json::Str(creds.client_id.clone())),
                ("clientSecret", Json::Str(creds.client_secret.clone())),
                ("refreshToken", Json::Str(creds.refresh_token.clone())),
                ("grantType", Json::Str("refresh_token".to_string())),
            ]),
        )
    } else {
        (
            SOCIAL_REFRESH_URL.to_string(),
            Json::obj(vec![("refreshToken", Json::Str(creds.refresh_token.clone()))]),
        )
    };

    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "20",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
            "-w",
            "\n%{http_code}",
            &url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn curl for kiro refresh: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body_json.dump().as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait curl for kiro refresh: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (resp_body, code_str) = stdout.rsplit_once('\n').unwrap_or((&stdout, "0"));
    let status: u16 = code_str.trim().parse().unwrap_or(0);
    if status < 200 || status >= 300 {
        let snippet: String = resp_body.chars().take(200).collect();
        return Err(format!("Kiro token refresh failed (HTTP {status}): {snippet}"));
    }
    let parsed = parse_json(resp_body.trim())
        .map_err(|e| format!("Kiro token refresh invalid JSON: {e}"))?;
    let access_token = parsed
        .get("accessToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Kiro token refresh response missing accessToken".to_string())?
        .to_string();
    let refresh_token = parsed
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| creds.refresh_token.clone());
    let profile_arn = parsed
        .get("profileArn")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| creds.profile_arn.clone());
    let expires_in = parsed
        .get("expiresIn")
        .and_then(|v| v.as_i64())
        .unwrap_or(3600) as f64;

    Ok(KiroCredentials {
        access_token,
        refresh_token,
        profile_arn,
        expires_at: now_f64() + expires_in,
        auth_method: creds.auth_method.clone(),
        region: creds.region.clone(),
        client_id: creds.client_id.clone(),
        client_secret: creds.client_secret.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso8601_utc() {
        let ts = parse_iso8601_utc("2026-12-03T21:57:58.056Z").unwrap();
        assert_eq!(ts as i64, 1_796_335_078);
    }

    #[test]
    fn parses_kiro_cli_snake_case_token() {
        let raw = r#"{"access_token":"at_123","refresh_token":"rt_456","expires_at":"2026-12-03T22:45:30.526446483Z","profile_arn":"arn:aws:codewhisperer:us-east-1:123:profile/ABC","provider":"google"}"#;
        let j = parse_json(raw).unwrap();
        let c = KiroCredentials::from_json(&j).unwrap();
        assert_eq!(c.access_token, "at_123");
        assert_eq!(c.refresh_token, "rt_456");
        assert_eq!(c.auth_method, "google");
        assert!(c.profile_arn.ends_with("/ABC"));
        assert!(c.expires_at > 1_796_337_000.0);
    }
}
