use std::{
    process::Stdio,
    time::{Duration, Instant},
};

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};
use url::{Host, Url};

use crate::{
    error::{AppError, Result, body_excerpt},
    model::{ScoredCandidate, YoutubeTrack},
};

const TIMEOUT: Duration = Duration::from_secs(180);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct OpencodeResolver {
    client: OpencodeClient,
    model: Option<Value>,
}

#[derive(Clone)]
struct OpencodeClient {
    http: Client,
    base_url: String,
    password: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpencodeConfig {
    base_url: Option<String>,
    model: Option<String>,
    variant: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpencodeResolution {
    pub candidate: Option<ScoredCandidate>,
    pub reason: Option<String>,
}

impl OpencodeResolution {
    pub fn rejection_reason(&self) -> String {
        self.reason
            .as_ref()
            .filter(|reason| !reason.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| "did not choose a track".to_string())
    }
}

impl OpencodeResolver {
    pub async fn connect(config: OpencodeConfig) -> Result<Self> {
        let model = config.model_ref()?;
        let explicit = config.base_url.is_some();
        let base_url = match config.base_url.as_deref() {
            Some(base_url) => base_url.to_string(),
            None => ensure_service().await?,
        };

        // The environment can belong to a different opencode instance than the
        // local service, so an explicitly configured server prefers it while
        // the discovered service asks opencode for its own credentials. Never
        // send the local service password to a non-loopback server.
        let password = if explicit {
            match env_password() {
                Some(password) => Some(password),
                None if is_loopback(&base_url) => service_password().await,
                None => None,
            }
        } else {
            service_password().await
        };

        let client = OpencodeClient::new(&base_url, password)?;
        client.check().await.map_err(|err| {
            AppError::Opencode(format!("no usable opencode v2 server at {base_url}: {err}"))
        })?;

        Ok(Self { client, model })
    }

    pub async fn resolve(
        &self,
        youtube: &YoutubeTrack,
        candidates: &[ScoredCandidate],
    ) -> Result<OpencodeResolution> {
        if candidates.is_empty() {
            return Ok(no_choice("no Spotify candidates were available"));
        }

        let session_id = self.create_session(youtube).await?;
        let result = self
            .resolve_in_session(&session_id, youtube, candidates)
            .await;
        let _ = self
            .client
            .delete(&format!("/api/session/{session_id}"))
            .await;
        result
    }

    async fn create_session(&self, youtube: &YoutubeTrack) -> Result<String> {
        let directory = std::env::current_dir()?.to_string_lossy().to_string();
        let mut body = json!({
            "title": format!("[y2s] ambiguous match #{}", youtube.index + 1),
            "location": { "directory": directory },
        });
        if let Some(model) = &self.model {
            body["model"] = model.clone();
        }

        let response = self
            .client
            .post("/api/session", &body)
            .await?
            .ok_or_else(|| {
                AppError::Opencode("opencode session create returned no body".to_string())
            })?;
        response
            .pointer("/data/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| AppError::Opencode("opencode session create returned no id".to_string()))
    }

    async fn resolve_in_session(
        &self,
        session_id: &str,
        youtube: &YoutubeTrack,
        candidates: &[ScoredCandidate],
    ) -> Result<OpencodeResolution> {
        let request = json!({ "text": resolver_prompt(youtube, candidates) });
        timeout(
            TIMEOUT,
            self.client
                .post(&format!("/api/session/{session_id}/prompt"), &request),
        )
        .await
        .map_err(|_| AppError::Opencode("opencode resolver timed out".to_string()))??;

        timeout(
            TIMEOUT,
            self.client.post(
                &format!("/api/experimental/session/{session_id}/wait"),
                &json!({}),
            ),
        )
        .await
        .map_err(|_| AppError::Opencode("opencode resolver timed out".to_string()))??;

        let text = self.wait_for_text(session_id).await?;
        let (choice, reason) = parse_resolution(&text, candidates.len())?;

        Ok(OpencodeResolution {
            candidate: choice.map(|index| candidates[index].clone()),
            reason,
        })
    }

    async fn wait_for_text(&self, session_id: &str) -> Result<String> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let messages = self
                .client
                .get(&format!("/api/session/{session_id}/message"))
                .await?
                .ok_or_else(|| {
                    AppError::Opencode("opencode message list returned no body".to_string())
                })?;
            if let Some(outcome) = session_outcome(&messages) {
                if outcome == "succeeded" {
                    return assistant_text(&messages).ok_or_else(|| {
                        AppError::Opencode("opencode produced no assistant text".to_string())
                    });
                }
                return Err(AppError::Opencode(session_failure(&messages, outcome)));
            }
            if Instant::now() >= deadline {
                return Err(AppError::Opencode(
                    "opencode produced no assistant text".to_string(),
                ));
            }
            sleep(Duration::from_millis(250)).await;
        }
    }
}

impl OpencodeConfig {
    pub fn new(base_url: Option<String>, model: Option<String>, variant: Option<String>) -> Self {
        Self {
            base_url,
            model,
            variant,
        }
    }

    fn model_ref(&self) -> Result<Option<Value>> {
        let Some(model) = self.model.as_deref() else {
            if self.variant.is_some() {
                return Err(AppError::InvalidInput(
                    "--opencode-variant requires --opencode-model".to_string(),
                ));
            }
            return Ok(None);
        };
        model_ref(model, self.variant.as_deref()).map(Some)
    }
}

impl OpencodeClient {
    fn new(base_url: &str, password: Option<String>) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(TIMEOUT)
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            password,
        })
    }

    async fn check(&self) -> Result<()> {
        let info = self
            .get("/api/info")
            .await?
            .ok_or_else(|| AppError::Opencode("empty /api/info response".to_string()))?;
        if info.get("version").and_then(Value::as_str).is_none() {
            return Err(AppError::Opencode(
                "server did not return opencode v2 /api/info".to_string(),
            ));
        }
        Ok(())
    }

    async fn get(&self, path: &str) -> Result<Option<Value>> {
        self.send(Method::GET, path, None).await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Option<Value>> {
        self.send(Method::POST, path, Some(body)).await
    }

    async fn delete(&self, path: &str) -> Result<Option<Value>> {
        self.send(Method::DELETE, path, None).await
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Option<Value>> {
        let url = format!("{}{path}", self.base_url);
        let mut request = self.http.request(method, &url);
        if let Some(password) = &self.password {
            request = request.basic_auth("opencode", Some(password));
        }
        if let Some(body) = body {
            request = request.json(body);
        }

        let response = request
            .send()
            .await
            .map_err(|err| AppError::Opencode(format!("opencode request {path} failed: {err}")))?;
        let status = response.status();
        let text = response.text().await.map_err(|err| {
            AppError::Opencode(format!("opencode response read for {path} failed: {err}"))
        })?;

        if !status.is_success() {
            return Err(api_error(path, status, &text));
        }
        if text.trim().is_empty() {
            return Ok(None);
        }

        serde_json::from_str(&text).map(Some).map_err(|err| {
            AppError::Opencode(format!("opencode returned invalid JSON from {path}: {err}"))
        })
    }
}

async fn ensure_service() -> Result<String> {
    let output = timeout(
        COMMAND_TIMEOUT,
        Command::new("opencode")
            .args(["service", "start"])
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| AppError::Opencode("timed out starting the opencode service".to_string()))?
    .map_err(|err| AppError::Opencode(format!("failed to run `opencode service start`: {err}")))?;

    if !output.status.success() {
        return Err(AppError::Opencode(format!(
            "`opencode service start` failed: {}",
            body_excerpt(&String::from_utf8_lossy(&output.stderr))
        )));
    }

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("http://") || line.starts_with("https://"))
        .map(str::to_owned)
        .ok_or_else(|| {
            AppError::Opencode("`opencode service start` did not report a URL".to_string())
        })
}

fn env_password() -> Option<String> {
    std::env::var("OPENCODE_PASSWORD")
        .ok()
        .filter(|password| !password.is_empty())
}

fn is_loopback(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url) else {
        return false;
    };
    match url.host() {
        Some(Host::Domain(domain)) => domain == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

async fn service_password() -> Option<String> {
    let output = timeout(
        COMMAND_TIMEOUT,
        Command::new("opencode")
            .args(["service", "get", "password"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }

    let password = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!password.is_empty()).then_some(password)
}

fn api_error(path: &str, status: StatusCode, body: &str) -> AppError {
    if status == StatusCode::UNAUTHORIZED {
        return AppError::Opencode(format!(
            "opencode API {path} requires authentication; set OPENCODE_PASSWORD"
        ));
    }

    AppError::Opencode(format!(
        "opencode API {path} returned {status}: {}",
        body_excerpt(body)
    ))
}

fn no_choice(reason: impl Into<String>) -> OpencodeResolution {
    OpencodeResolution {
        candidate: None,
        reason: Some(reason.into()),
    }
}

fn assistant_text(messages: &Value) -> Option<String> {
    let message = messages_data(messages)
        .iter()
        .find(|message| message.get("type").and_then(Value::as_str) == Some("assistant"))?;
    let text = message
        .get("content")?
        .as_array()?
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("");
    (!text.trim().is_empty()).then_some(text)
}

fn session_outcome(messages: &Value) -> Option<&str> {
    messages_data(messages)
        .iter()
        .find(|message| message.get("type").and_then(Value::as_str) == Some("idle"))
        .and_then(|message| message.get("outcome").and_then(Value::as_str))
}

fn session_failure(messages: &Value, outcome: &str) -> String {
    let error = messages_data(messages)
        .iter()
        .find_map(|message| message.get("error"));
    let Some(error) = error else {
        return format!("opencode session {outcome} without an error");
    };

    let error_type = error.get("type").and_then(Value::as_str).unwrap_or("error");
    let error_message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    format!("opencode session {outcome} ({error_type}): {error_message}")
}

fn messages_data(messages: &Value) -> &[Value] {
    messages
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn model_ref(value: &str, variant: Option<&str>) -> Result<Value> {
    let (provider_id, model_id) = value.split_once('/').ok_or_else(|| {
        AppError::InvalidInput(format!(
            "--opencode-model must be provider/model (got {value:?})"
        ))
    })?;
    if provider_id.is_empty() || model_id.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "--opencode-model must be provider/model (got {value:?})"
        )));
    }

    let mut model = json!({ "providerID": provider_id, "id": model_id });
    if let Some(variant) = variant {
        model["variant"] = json!(variant);
    }
    Ok(model)
}

fn resolver_prompt(youtube: &YoutubeTrack, candidates: &[ScoredCandidate]) -> String {
    let youtube_duration = youtube
        .duration_ms
        .map(duration)
        .unwrap_or("unknown".into());
    let album = youtube.album.as_deref().unwrap_or("unknown");
    let mut prompt = format!(
        "You are resolving an ambiguous YouTube to Spotify track match.\n\
Choose the Spotify candidate that is most likely the same song/release a human would want in a synced playlist. Avoid false positives, but do not return null just because YouTube duration/title metadata looks like an upload edit when there is one clear official Spotify version by the same artist/title.\n\
Prefer exact artist/title, same release/album when known, and closest duration. Never choose covers or tribute versions over the original artist. Do not choose live/acoustic/radio/edit/remix/slowed/sped variants unless the YouTube metadata indicates that variant, but if the exact YouTube-only edit is unavailable, choose the closest official original by the same artist/title instead of null. A remastered original by the exact artist is acceptable when no non-remastered original candidate is present. If multiple candidates are duplicate releases of the same recording, prefer the album/LP release over a single unless YouTube metadata indicates the single.\n\
Treat official audio, visualizer, visualette, lyric video, from-album/video labels, braces, emojis, and punctuation differences as non-musical presentation noise.\n\
Return a candidate number when the candidate is the best available Spotify equivalent. Return null only when choosing would risk a wrong artist, cover, tribute, wrong song, unrelated classical recording, or multi-track YouTube upload that cannot map to one Spotify track.\n\n\
Return only one JSON object with this schema:\n\
{{\"choice\": <1-based candidate number or null>, \"reason\": \"short reason\"}}\n\n\
YouTube track:\n\
Index: {}\n\
Title: {}\n\
Artists: {}\n\
Album: {}\n\
Duration: {}\n\
Video ID: {}\n\n\
Spotify candidates:\n",
        youtube.index + 1,
        youtube.title,
        youtube.artist_display(),
        album,
        youtube_duration,
        youtube.video_id
    );

    for (index, candidate) in candidates.iter().enumerate() {
        prompt.push_str(&format!(
            "{}. {} - {} | album: {} | duration: {} | score: {:.1} | uri: {} | scoring: {}\n",
            index + 1,
            candidate.track.artist_display(),
            candidate.track.title,
            candidate.track.album.as_deref().unwrap_or("unknown"),
            candidate
                .track
                .duration_ms
                .map(duration)
                .unwrap_or("unknown".into()),
            candidate.score,
            candidate.track.uri,
            candidate.reason
        ));
    }

    prompt
}

fn parse_resolution(text: &str, candidate_count: usize) -> Result<(Option<usize>, Option<String>)> {
    let Some(json) = extract_json_object(text) else {
        return Ok((None, Some("response did not contain a JSON object".into())));
    };
    let value: Value = serde_json::from_str(json)?;
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_string);

    let Some(choice) = value.get("choice") else {
        return Ok((None, reason));
    };
    if choice.is_null() {
        return Ok((None, reason));
    }
    let Some(choice) = choice.as_u64() else {
        return Ok((
            None,
            reason.or_else(|| Some("choice was not a number".into())),
        ));
    };
    if choice == 0 || choice as usize > candidate_count {
        return Ok((
            None,
            reason.or_else(|| Some(format!("choice {choice} was out of range"))),
        ));
    }

    Ok((Some(choice as usize - 1), reason))
}

fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (start <= end).then_some(&text[start..=end])
}

fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use crate::matching::normalize;

    use super::*;

    #[test]
    fn model_ref_sets_provider_model_and_variant() {
        let model = model_ref("opencode/minimax-m2.5-free", Some("max")).unwrap();
        assert_eq!(model["providerID"], "opencode");
        assert_eq!(model["id"], "minimax-m2.5-free");
        assert_eq!(model["variant"], "max");
    }

    #[test]
    fn model_ref_requires_provider() {
        let err = model_ref("minimax-m2.5-free", None).unwrap_err();
        assert!(err.to_string().contains("provider/model"));
    }

    #[test]
    fn variant_requires_model() {
        let config = OpencodeConfig::new(None, None, Some("max".to_string()));
        let err = config.model_ref().unwrap_err();
        assert!(err.to_string().contains("requires --opencode-model"));
    }

    #[test]
    fn parses_choice() {
        let parsed = parse_resolution(r#"{"choice":2,"reason":"exact"}"#, 3).unwrap();
        assert_eq!(parsed, (Some(1), Some("exact".into())));
    }

    #[test]
    fn parses_null_choice_reason() {
        let parsed = parse_resolution(r#"{"choice":null,"reason":"unsafe variant"}"#, 3).unwrap();
        assert_eq!(parsed, (None, Some("unsafe variant".into())));
    }

    #[test]
    fn extracts_assistant_text_from_message_content() {
        let messages = serde_json::json!({
            "data": [
                {"type": "idle", "outcome": "succeeded"},
                {
                    "type": "assistant",
                    "content": [
                        {"type": "text", "text": "{\"choice\":1,"},
                        {"type": "text", "text": "\"reason\":\"ok\"}"}
                    ]
                },
                {"type": "user", "text": "prompt"}
            ]
        });
        assert_eq!(
            assistant_text(&messages).unwrap(),
            r#"{"choice":1,"reason":"ok"}"#
        );
    }

    #[test]
    fn reports_failed_idle_outcome() {
        let messages = serde_json::json!({
            "data": [
                {
                    "type": "idle",
                    "outcome": "failed",
                    "error": {"type": "provider.quota", "message": "Insufficient account funds"}
                }
            ]
        });
        assert_eq!(session_outcome(&messages), Some("failed"));
        assert_eq!(
            session_failure(&messages, "failed"),
            "opencode session failed (provider.quota): Insufficient account funds"
        );
    }

    #[test]
    fn ignores_errors_from_recovered_attempts() {
        let messages = serde_json::json!({
            "data": [
                {"type": "idle", "outcome": "succeeded"},
                {
                    "type": "assistant",
                    "error": {"type": "provider.quota", "message": "Insufficient account funds"},
                    "content": [{"type": "text", "text": "ok"}]
                }
            ]
        });
        assert_eq!(session_outcome(&messages), Some("succeeded"));
        assert_eq!(assistant_text(&messages).as_deref(), Some("ok"));
    }

    #[test]
    fn ignores_text_from_earlier_attempts() {
        let messages = serde_json::json!({
            "data": [
                {"type": "assistant", "content": [{"type": "tool"}]},
                {"type": "assistant", "content": [{"type": "text", "text": "stale"}]}
            ]
        });
        assert_eq!(assistant_text(&messages), None);
    }

    #[test]
    fn loopback_detection_covers_local_hosts() {
        assert!(is_loopback("http://127.0.0.1:4096"));
        assert!(is_loopback("http://localhost:4096"));
        assert!(is_loopback("http://[::1]:4096"));
        assert!(!is_loopback("https://opencode.example.com"));
    }

    #[test]
    fn normalize_import_stays_public_for_prompt_context() {
        assert_eq!(normalize("Café"), "cafe");
    }
}
