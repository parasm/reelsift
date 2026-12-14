//! Minimal Claude Messages API client over plain HTTP (there is no official Rust SDK).

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

const API_URL: &str = "https://api.anthropic.com/v1/messages";
const API_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

enum Auth {
    Key(String),
    /// Short-lived token from `ant auth login`; refreshed by asking `ant` again.
    Bearer(String),
}

pub struct Client {
    agent: ureq::Agent,
    auth: Mutex<Auth>,
}

#[derive(Debug)]
pub struct Reply {
    pub text: String,
    pub model: String,
    pub tokens_in: i64,
    pub tokens_out: i64,
}

fn ant_token() -> Option<String> {
    let out = Command::new("ant")
        .args(["auth", "print-credentials", "--access-token"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!token.is_empty()).then_some(token)
}

impl Client {
    /// Uses ANTHROPIC_API_KEY if set, otherwise the sign-in from `ant auth login`.
    pub fn from_env() -> Result<Self> {
        let auth = match std::env::var("ANTHROPIC_API_KEY") {
            Ok(k) if !k.trim().is_empty() => Auth::Key(k.trim().to_string()),
            _ => match ant_token() {
                Some(t) => Auth::Bearer(t),
                None => bail!(
                    "no Claude credentials found: run `ant auth login`, or set ANTHROPIC_API_KEY"
                ),
            },
        };
        Ok(Self {
            agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(600)).build(),
            auth: Mutex::new(auth),
        })
    }

    pub fn auth_kind(&self) -> &'static str {
        match &*self.auth.lock().unwrap() {
            Auth::Key(_) => "ANTHROPIC_API_KEY",
            Auth::Bearer(_) => "ant auth login",
        }
    }

    /// Sends one Messages request and returns the text of the reply.
    /// `fallbacks` opts into server-side refusal fallbacks where the model has them.
    pub fn send(&self, body: &Value, fallbacks: bool) -> Result<Reply> {
        let model = body["model"].as_str().unwrap_or("");
        let mut use_fallbacks = fallbacks && !model.contains("haiku");
        let mut refreshed = false;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let mut payload = body.clone();
            let mut rq = self
                .agent
                .post(API_URL)
                .set("anthropic-version", API_VERSION)
                .set("content-type", "application/json");
            if use_fallbacks {
                payload["fallbacks"] = json!("default");
                rq = rq.set("anthropic-beta", FALLBACK_BETA);
            }
            rq = match &*self.auth.lock().unwrap() {
                Auth::Key(k) => rq.set("x-api-key", k),
                Auth::Bearer(t) => rq.set("authorization", &format!("Bearer {t}")),
            };
            match rq.send_json(&payload) {
                Ok(resp) => return parse_reply(resp.into_json()?),
                Err(ureq::Error::Status(code, resp)) => {
                    let retry_after = resp.header("retry-after").and_then(|s| s.parse::<u64>().ok());
                    let text = resp.into_string().unwrap_or_default();
                    let msg = serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|v| v["error"]["message"].as_str().map(String::from))
                        .unwrap_or_else(|| text.chars().take(300).collect());
                    if code == 400 && use_fallbacks && msg.to_lowercase().contains("fallback") {
                        // This model or account doesn't take the parameter; go without it.
                        use_fallbacks = false;
                        continue;
                    }
                    if code == 401 && !refreshed {
                        refreshed = true;
                        let mut auth = self.auth.lock().unwrap();
                        if matches!(*auth, Auth::Bearer(_)) {
                            if let Some(t) = ant_token() {
                                *auth = Auth::Bearer(t);
                                continue;
                            }
                        }
                    }
                    if matches!(code, 429 | 500 | 502 | 503 | 504 | 529) && attempt < 5 {
                        let wait = retry_after.unwrap_or(2u64.pow(attempt)).clamp(1, 60);
                        thread::sleep(Duration::from_secs(wait));
                        continue;
                    }
                    bail!("Claude API error {code}: {msg}");
                }
                Err(ureq::Error::Transport(t)) => {
                    if attempt < 3 {
                        thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                    bail!("network error calling the Claude API: {t}");
                }
            }
        }
    }
}

fn parse_reply(v: Value) -> Result<Reply> {
    let stop = v["stop_reason"].as_str().unwrap_or("");
    if stop == "refusal" {
        bail!(
            "the model declined this request (category: {})",
            v["stop_details"]["category"].as_str().unwrap_or("unspecified")
        );
    }
    if stop == "max_tokens" {
        bail!("the reply was cut off at max_tokens");
    }
    let text: String = v["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect();
    if text.trim().is_empty() {
        bail!("the reply had no text (stop_reason: {stop})");
    }
    let usage = &v["usage"];
    let n = |k: &str| usage[k].as_i64().unwrap_or(0);
    Ok(Reply {
        text,
        model: v["model"].as_str().unwrap_or("").to_string(),
        tokens_in: n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens"),
        tokens_out: n("output_tokens"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_text_past_thinking_blocks() {
        let r = parse_reply(json!({
            "model": "claude-opus-5-5",
            "stop_reason": "end_turn",
            "content": [
                {"type": "thinking", "thinking": ""},
                {"type": "text", "text": "{\"a\":"},
                {"type": "text", "text": "1}"}
            ],
            "usage": {"input_tokens": 10, "cache_read_input_tokens": 5, "output_tokens": 7}
        }))
        .unwrap();
        assert_eq!(r.text, "{\"a\":1}");
        assert_eq!((r.tokens_in, r.tokens_out), (15, 7));
    }

    #[test]
    fn refusal_and_truncation_are_errors() {
        let refusal = json!({"stop_reason": "refusal", "stop_details": {"category": "cyber"}, "content": []});
        assert!(parse_reply(refusal).unwrap_err().to_string().contains("cyber"));
        let cut = json!({"stop_reason": "max_tokens", "content": [{"type": "text", "text": "{"}]});
        assert!(parse_reply(cut).is_err());
    }
}
