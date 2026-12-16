use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use scryer_plugin_pdk::log::{self, LogLevel};
use scryer_plugin_pdk::plugin_error;
use scryer_plugin_pdk::runtime::{self, PluginHttpRequest, PluginHttpResponse};
use scryer_plugin_sdk::command::{PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldType, PluginDescriptor, PluginError, PluginErrorCode, PluginResult,
    ProviderDescriptor, SDK_VERSION, SubtitleCapabilities, SubtitleDescriptor, SubtitleMatchHint,
    SubtitleMatchHintKind, SubtitlePluginCandidate, SubtitlePluginDownloadRequest,
    SubtitlePluginDownloadResponse, SubtitlePluginSearchRequest, SubtitlePluginSearchResponse,
    SubtitlePluginValidateConfigResponse, SubtitleProviderMode, SubtitleQueryMediaKind,
    SubtitleValidateConfigStatus, current_sdk_constraint,
};
use serde::{Deserialize, Serialize};
use std::io::Read;
use url::Url;

wit_bindgen::generate!({
    world: "scryer:subtitle/subtitle-provider@1.1.0",
    path: [
        "wit/host-v1.0.0",
        "wit/runtime-v1.0.0",
        "wit/subtitle-v1.1.0",
    ],
    generate_all,
});

scryer_plugin_pdk::scryer_subtitle_component_main!(
    descriptor = descriptor,
    handler = handle_subtitle_command,
);

const API_BASE: &str = "https://api.opensubtitles.com/api/v1/";
const USER_AGENT: &str = concat!("OpenSubs Community v", env!("CARGO_PKG_VERSION"));
const SESSION_STATE_KEY: &str = "opensubs.session";
const SESSION_CACHE_MS: u64 = 10 * 60 * 1_000;
const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_SUBTITLE_BYTES: usize = 16 * 1024 * 1024;
const MAX_QUERY_BYTES: usize = 400;
const LANGUAGES: &[&str] = &[
    "ara", "bos", "bul", "cat", "chi", "hrv", "cze", "dan", "dut", "eng", "est", "fin", "fre",
    "ger", "gre", "heb", "hin", "hun", "ice", "ind", "ita", "jpn", "kor", "lav", "lit", "mac",
    "may", "nor", "per", "pol", "por", "pob", "rum", "rus", "scc", "sin", "slo", "spa", "swe",
    "tam", "tel", "tha", "tur", "ukr", "urd", "vie",
];

fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "opensubs".into(),
        name: "OpenSubs Community".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        sdk_version: SDK_VERSION.into(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: "opensubs".into(),
            provider_aliases: vec![],
            config_fields: vec![
                ConfigFieldDef {
                    key: "api_key".into(),
                    label: "OpenSubtitles API key".into(),
                    field_type: ConfigFieldType::Password,
                    required: true,
                    ..Default::default()
                },
                ConfigFieldDef {
                    key: "username".into(),
                    label: "OpenSubtitles username".into(),
                    field_type: ConfigFieldType::String,
                    required: true,
                    ..Default::default()
                },
                ConfigFieldDef {
                    key: "password".into(),
                    label: "OpenSubtitles password".into(),
                    field_type: ConfigFieldType::Password,
                    required: true,
                    ..Default::default()
                },
            ],
            default_base_url: None,
            allowed_hosts: [
                "api.opensubtitles.com",
                "dl.opensubtitles.com",
                "www.opensubtitles.com",
                "opensubtitles.com",
            ]
            .map(str::to_owned)
            .to_vec(),
            capabilities: SubtitleCapabilities {
                mode: SubtitleProviderMode::Catalog,
                supported_media_kinds: vec![
                    SubtitleQueryMediaKind::Movie,
                    SubtitleQueryMediaKind::Episode,
                ],
                recommended_facets: vec!["movie".into(), "series".into()],
                supports_hash_lookup: true,
                supports_forced: false,
                supports_hearing_impaired: true,
                supports_ai_translated: false,
                supports_machine_translated: false,
                supported_languages: LANGUAGES
                    .iter()
                    .map(|language| (*language).into())
                    .collect(),
                sync: None,
            },
        }),
    }
}

async fn handle_subtitle_command(command: PluginSubtitleCommand) -> PluginSubtitleCommandResult {
    match command {
        PluginSubtitleCommand::ValidateConfig(_) => {
            let result = validate_config().await;
            if let Err(error) = &result {
                log_error("configuration validation", error);
            }
            let response = match result {
                Ok(()) => SubtitlePluginValidateConfigResponse {
                    status: SubtitleValidateConfigStatus::Valid,
                    message: None,
                    retry_after_seconds: None,
                },
                Err(error) => SubtitlePluginValidateConfigResponse {
                    status: match error.code {
                        PluginErrorCode::InvalidConfig => {
                            SubtitleValidateConfigStatus::InvalidConfig
                        }
                        PluginErrorCode::AuthFailed => SubtitleValidateConfigStatus::AuthFailed,
                        PluginErrorCode::RateLimited => SubtitleValidateConfigStatus::RateLimited,
                        _ => SubtitleValidateConfigStatus::Unreachable,
                    },
                    message: Some(error.public_message),
                    retry_after_seconds: error.retry_after_seconds,
                },
            };
            PluginSubtitleCommandResult::ValidateConfig(PluginResult::Ok(response))
        }
        PluginSubtitleCommand::Search(request) => {
            let result = search(&request).await;
            if let Err(error) = &result {
                log_error("search", error);
            }
            PluginSubtitleCommandResult::Search(in_band(result))
        }
        PluginSubtitleCommand::Download(request) => {
            let result = download(request).await;
            if let Err(error) = &result {
                log_error("download", error);
            }
            PluginSubtitleCommandResult::Download(in_band(result))
        }
        PluginSubtitleCommand::Generate(_) => {
            PluginSubtitleCommandResult::Generate(PluginResult::Err(failure(
                PluginErrorCode::Unsupported,
                "OpenSubtitles does not generate subtitles.",
            )))
        }
        PluginSubtitleCommand::Sync(_) => {
            PluginSubtitleCommandResult::Sync(PluginResult::Err(failure(
                PluginErrorCode::Unsupported,
                "OpenSubtitles does not synchronize subtitles.",
            )))
        }
    }
}

fn in_band<T>(result: Result<T, PluginError>) -> PluginResult<T> {
    match result {
        Ok(value) => PluginResult::Ok(value),
        Err(error) => PluginResult::Err(error),
    }
}

fn failure(code: PluginErrorCode, message: &'static str) -> PluginError {
    plugin_error(code, message).build()
}

fn failure_with_debug(
    code: PluginErrorCode,
    public_message: &'static str,
    debug_message: impl std::fmt::Display,
) -> PluginError {
    plugin_error(code, public_message)
        .debug(debug_message)
        .build()
}

fn log_event(level: LogLevel, message: impl AsRef<str>) {
    log::log(level, &format!("opensubs: {}", message.as_ref()));
}

fn log_error(operation: &str, error: &PluginError) {
    log_event(
        LogLevel::Warn,
        format!(
            "{operation} failed ({:?}): {}",
            error.code, error.public_message
        ),
    );
}

fn required_config(key: &str) -> Result<String, PluginError> {
    match runtime::config_get(key).filter(|value| !value.trim().is_empty()) {
        Some(value) => Ok(value),
        None => {
            log_event(
                LogLevel::Warn,
                format!("required configuration field '{key}' is missing"),
            );
            let message = match key {
                "api_key" => "OpenSubtitles requires an API key.",
                "username" => "OpenSubtitles requires an account username.",
                "password" => "OpenSubtitles requires an account password.",
                _ => "An OpenSubtitles configuration value is missing.",
            };
            Err(failure_with_debug(
                PluginErrorCode::InvalidConfig,
                message,
                format!("required config field '{key}' is missing or blank"),
            ))
        }
    }
}

async fn validate_config() -> Result<(), PluginError> {
    login().await.map(|_| ())
}

#[derive(Deserialize, Serialize)]
struct CachedSession {
    username: String,
    token: String,
    expires_at_ms: u64,
}

fn cached_session(username: &str) -> Option<CachedSession> {
    let bytes = runtime::state_get(SESSION_STATE_KEY)?;
    let session: CachedSession = serde_json::from_slice(&bytes).ok()?;
    (session.username == username
        && session.expires_at_ms > runtime::wall_now_ms().saturating_add(30_000))
    .then_some(session)
}

fn clear_session(token: &str) {
    let Some(previous) = runtime::state_get(SESSION_STATE_KEY) else {
        return;
    };
    if serde_json::from_slice::<CachedSession>(&previous)
        .is_ok_and(|session| session.token == token)
    {
        runtime::state_cas(SESSION_STATE_KEY, Some(previous), None);
    }
}

async fn login() -> Result<String, PluginError> {
    let api_key = required_config("api_key")?;
    let username = required_config("username")?.trim().to_owned();
    let password = required_config("password")?;
    if let Some(session) = cached_session(&username) {
        log_event(LogLevel::Debug, "using cached OpenSubtitles session");
        return Ok(session.token);
    }
    log_event(LogLevel::Debug, "requesting an OpenSubtitles session");
    let body = serde_json::to_vec(&LoginRequest { username, password }).map_err(|_| {
        failure(
            PluginErrorCode::Permanent,
            "The OpenSubtitles login request could not be encoded.",
        )
    })?;
    let response = send_api("POST", api_url("login")?, body, &api_key, None).await?;
    if let Some(error) = login_rejection(response.status) {
        return Err(error);
    }
    let response = require_success(response)?;
    let login: LoginResponse = decode_json(&response.body)?;
    if login.token.trim().is_empty() || login.token.len() > 8_192 {
        return Err(failure(
            PluginErrorCode::AuthFailed,
            "OpenSubtitles returned an invalid sign-in token.",
        ));
    }
    let session = CachedSession {
        username: required_config("username")?.trim().to_owned(),
        token: login.token.clone(),
        expires_at_ms: runtime::wall_now_ms().saturating_add(SESSION_CACHE_MS),
    };
    if let Ok(encoded) = serde_json::to_vec(&session) {
        let previous = runtime::state_get(SESSION_STATE_KEY);
        runtime::state_cas(SESSION_STATE_KEY, previous, Some(encoded));
    }
    Ok(login.token)
}

fn login_rejection(status: u16) -> Option<PluginError> {
    let message = match status {
        401 => {
            "OpenSubtitles returned HTTP 401 during sign-in. Verify the account username and password."
        }
        403 => {
            "OpenSubtitles returned HTTP 403 during sign-in. Verify the API key and User-Agent authorization."
        }
        _ => return None,
    };
    Some(failure_with_debug(
        PluginErrorCode::AuthFailed,
        message,
        format!("OpenSubtitles login returned HTTP {status}"),
    ))
}

#[derive(Serialize)]
struct LoginRequest {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct LoginResponse {
    token: String,
}

fn api_url(path: &str) -> Result<Url, PluginError> {
    Url::parse(API_BASE)
        .and_then(|base| base.join(path))
        .map_err(|_| {
            failure(
                PluginErrorCode::Permanent,
                "The OpenSubtitles API address is invalid.",
            )
        })
}

async fn send_api(
    method: &str,
    url: Url,
    body: Vec<u8>,
    api_key: &str,
    token: Option<&str>,
) -> Result<PluginHttpResponse, PluginError> {
    let mut headers = BTreeMap::from([
        ("accept".into(), "application/json".into()),
        ("api-key".into(), api_key.into()),
        ("user-agent".into(), USER_AGENT.into()),
    ]);
    if !body.is_empty() {
        headers.insert("content-type".into(), "application/json".into());
    }
    if let Some(token) = token {
        headers.insert("authorization".into(), format!("Bearer {token}"));
    }
    let path = url.path().to_owned();
    log_event(LogLevel::Debug, format!("HTTP {method} {path} started"));
    match runtime::http(PluginHttpRequest {
        url: url.into(),
        method: Some(method.into()),
        headers,
        body,
    })
    .await
    {
        Ok(response) => {
            log_event(
                LogLevel::Debug,
                format!(
                    "HTTP {method} {path} completed with status {}",
                    response.status
                ),
            );
            Ok(response)
        }
        Err(error) => {
            let detail = format!("HTTP {method} {path} transport failure: {error}");
            log_event(LogLevel::Warn, &detail);
            Err(failure_with_debug(
                PluginErrorCode::Temporary,
                "The OpenSubtitles HTTPS request failed.",
                detail,
            ))
        }
    }
}

async fn authenticated_api_request(
    method: &str,
    url: Url,
    body: Vec<u8>,
) -> Result<PluginHttpResponse, PluginError> {
    let api_key = required_config("api_key")?;
    let token = login().await?;
    let response = send_api(method, url.clone(), body.clone(), &api_key, Some(&token)).await?;
    if response.status != 401 {
        return Ok(response);
    }
    log_event(
        LogLevel::Warn,
        "OpenSubtitles rejected the cached session; refreshing it once",
    );
    clear_session(&token);
    let refreshed_token = login().await?;
    send_api(method, url, body, &api_key, Some(&refreshed_token)).await
}

async fn send_download(url: Url) -> Result<PluginHttpResponse, PluginError> {
    if !matches!(
        url.host_str(),
        Some("dl.opensubtitles.com" | "www.opensubtitles.com" | "opensubtitles.com")
    ) || url.scheme() != "https"
    {
        return Err(failure(
            PluginErrorCode::Permanent,
            "OpenSubtitles returned an unsupported download URL.",
        ));
    }
    log_event(LogLevel::Debug, "subtitle file download request started");
    match runtime::http(PluginHttpRequest {
        url: url.into(),
        method: Some("GET".into()),
        headers: BTreeMap::from([("user-agent".into(), USER_AGENT.into())]),
        body: Vec::new(),
    })
    .await
    {
        Ok(response) => {
            log_event(
                LogLevel::Debug,
                format!(
                    "subtitle file download request completed with status {}",
                    response.status
                ),
            );
            Ok(response)
        }
        Err(error) => {
            let detail = format!("subtitle file download transport failure: {error}");
            log_event(LogLevel::Warn, &detail);
            Err(failure_with_debug(
                PluginErrorCode::Temporary,
                "The OpenSubtitles download request failed.",
                detail,
            ))
        }
    }
}

fn require_success(response: PluginHttpResponse) -> Result<PluginHttpResponse, PluginError> {
    match response.status {
        200..=299 => Ok(response),
        401 | 403 => {
            log_event(
                LogLevel::Warn,
                format!("OpenSubtitles returned HTTP {}", response.status),
            );
            Err(failure_with_debug(
                PluginErrorCode::AuthFailed,
                "OpenSubtitles rejected the API key or request.",
                format!("OpenSubtitles returned HTTP {}", response.status),
            ))
        }
        429 => {
            let seconds = response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
                .and_then(|(_, value)| value.parse::<i64>().ok())
                .filter(|seconds| *seconds > 0)
                .unwrap_or(60);
            log_event(
                LogLevel::Warn,
                format!("OpenSubtitles rate-limited the request; retry_after_seconds={seconds}"),
            );
            Err(plugin_error(
                PluginErrorCode::RateLimited,
                "OpenSubtitles rate-limited this request.",
            )
            .debug(format!("HTTP 429; retry_after_seconds={seconds}"))
            .retry_after_seconds(seconds)
            .build())
        }
        500..=599 => {
            log_event(
                LogLevel::Warn,
                format!("OpenSubtitles returned HTTP {}", response.status),
            );
            Err(failure_with_debug(
                PluginErrorCode::UpstreamUnavailable,
                "The OpenSubtitles API is temporarily unavailable.",
                format!("OpenSubtitles returned HTTP {}", response.status),
            ))
        }
        _ => {
            log_event(
                LogLevel::Warn,
                format!("OpenSubtitles returned HTTP {}", response.status),
            );
            Err(failure_with_debug(
                PluginErrorCode::Permanent,
                "OpenSubtitles rejected the request or the account allowance is unavailable.",
                format!("OpenSubtitles returned HTTP {}", response.status),
            ))
        }
    }
}

fn decode_json<T: serde::de::DeserializeOwned>(data: &[u8]) -> Result<T, PluginError> {
    if data.len() > MAX_JSON_BYTES {
        return Err(failure_with_debug(
            PluginErrorCode::Permanent,
            "The OpenSubtitles API response was too large.",
            format!(
                "OpenSubtitles response exceeded {MAX_JSON_BYTES} bytes (actual {})",
                data.len()
            ),
        ));
    }
    serde_json::from_slice(data).map_err(|error| {
        failure_with_debug(
            PluginErrorCode::Temporary,
            "OpenSubtitles returned an unexpected response.",
            format!("OpenSubtitles JSON response parse failed: {error}"),
        )
    })
}

fn imdb_id(id: Option<&str>) -> Option<String> {
    let id = id?.trim();
    let digits = id.strip_prefix("tt").unwrap_or(id);
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| digits.to_owned())
}

async fn search(
    request: &SubtitlePluginSearchRequest,
) -> Result<SubtitlePluginSearchResponse, PluginError> {
    let Some(url) = search_url(request)? else {
        log_event(
            LogLevel::Debug,
            "search skipped: no usable title or exact identifiers were supplied",
        );
        return Ok(SubtitlePluginSearchResponse::default());
    };
    log_event(
        LogLevel::Debug,
        format!("search request: {}", search_log_summary(&url)),
    );
    let response = authenticated_api_request("GET", url, Vec::new()).await?;
    let response = require_success(response)?;
    let found: SearchResponse = decode_json(&response.body)?;
    let api_entries = found.data.len();
    let results: Vec<SubtitlePluginCandidate> = found
        .data
        .into_iter()
        .flat_map(|subtitle| candidates(subtitle, request))
        .collect();
    log_event(
        LogLevel::Debug,
        format!(
            "search completed: api_entries={api_entries}, candidates={}",
            results.len()
        ),
    );
    Ok(SubtitlePluginSearchResponse { results })
}

fn search_log_summary(url: &Url) -> String {
    let criteria = url
        .query_pairs()
        .map(|(name, value)| match name.as_ref() {
            "query" => format!("query=<redacted:{} bytes>", value.len()),
            "languages" | "type" | "season_number" | "episode_number" | "year" => {
                format!("{name}={value}")
            }
            "moviehash" | "imdb_id" | "parent_imdb_id" => format!("{name}=present"),
            _ => format!("{name}=present"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("{}?{criteria}", url.path())
}

fn search_url(request: &SubtitlePluginSearchRequest) -> Result<Option<Url>, PluginError> {
    let title = std::iter::once(request.title.as_str())
        .chain(request.title_candidates.iter().map(String::as_str))
        .chain(request.title_aliases.iter().map(String::as_str))
        .map(str::trim)
        .find(|title| !title.is_empty() && title.len() <= MAX_QUERY_BYTES);
    let has_title = title.is_some();
    let movie_hash = if has_title {
        None
    } else {
        request
            .file_hash
            .as_deref()
            .map(str::trim)
            .filter(|hash| hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .map(str::to_ascii_lowercase)
    };
    let imdb = if has_title {
        None
    } else {
        match request.media_kind {
            SubtitleQueryMediaKind::Movie => imdb_id(request.imdb_id.as_deref()),
            SubtitleQueryMediaKind::Episode => imdb_id(request.series_imdb_id.as_deref()),
        }
    };
    let mut languages = request
        .languages
        .iter()
        .filter_map(|language| normalize_language(language))
        .collect::<Vec<_>>();
    if languages.iter().any(|language| language == "por") {
        languages.push("pob".into());
    }
    if languages.iter().any(|language| language == "pob") {
        languages.push("por".into());
    }
    languages.sort_unstable();
    languages.dedup();
    let languages = languages.join(",");
    let has_episode_number = request.media_kind == SubtitleQueryMediaKind::Episode
        && (request.season.is_some() || request.episode.is_some());
    if title.is_none() && movie_hash.is_none() && imdb.is_none() && !has_episode_number {
        return Ok(None);
    }
    let mut url = api_url("subtitles")?;
    let mut parameters = Vec::new();
    if !languages.is_empty() {
        parameters.push(("languages", languages));
    }
    if let Some(title) = title {
        parameters.push(("query", title.to_lowercase()));
    }
    if let Some(hash) = movie_hash {
        parameters.push(("moviehash", hash));
    }
    match request.media_kind {
        SubtitleQueryMediaKind::Movie => {
            if let Some(id) = imdb {
                parameters.push(("imdb_id", id));
            }
            parameters.push(("type", "movie".into()));
        }
        SubtitleQueryMediaKind::Episode => {
            if let Some(id) = imdb {
                parameters.push(("parent_imdb_id", id));
            }
            if let Some(season) = request.season {
                parameters.push(("season_number", season.to_string()));
            }
            if let Some(episode) = request.episode {
                parameters.push(("episode_number", episode.to_string()));
            }
            parameters.push(("type", "episode".into()));
        }
    }
    if !has_title && let Some(year) = request.year.filter(|year| *year > 0) {
        parameters.push(("year", year.to_string()));
    }
    parameters.sort_unstable_by(|left, right| left.0.cmp(right.0));
    {
        let mut query = url.query_pairs_mut();
        for (name, value) in parameters {
            query.append_pair(name, &value);
        }
    }
    Ok(Some(url))
}

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    data: Vec<SearchEntry>,
}

#[derive(Deserialize)]
struct SearchEntry {
    #[serde(default)]
    attributes: SearchAttributes,
}

#[derive(Default, Deserialize)]
struct SearchAttributes {
    #[serde(default)]
    language: String,
    release: Option<String>,
    download_count: Option<i64>,
    hearing_impaired: Option<bool>,
    #[serde(default)]
    files: Vec<SearchFile>,
    feature_details: Option<FeatureDetails>,
    uploader: Option<Uploader>,
}

#[derive(Deserialize)]
struct SearchFile {
    file_id: u64,
    file_name: String,
}

#[derive(Deserialize)]
struct FeatureDetails {
    feature_type: Option<String>,
    imdb_id: Option<serde_json::Value>,
    parent_imdb_id: Option<serde_json::Value>,
    season_number: Option<i32>,
    episode_number: Option<i32>,
}

#[derive(Deserialize)]
struct Uploader {
    name: Option<String>,
}

fn candidates(
    entry: SearchEntry,
    request: &SubtitlePluginSearchRequest,
) -> Vec<SubtitlePluginCandidate> {
    let attributes = entry.attributes;
    let detail = attributes.feature_details.as_ref();
    let is_episode = request.media_kind == SubtitleQueryMediaKind::Episode;
    if let Some(detail) = detail {
        if is_episode
            && detail
                .feature_type
                .as_deref()
                .is_some_and(|kind| !kind.to_ascii_lowercase().contains("episode"))
        {
            return Vec::new();
        }
        if let Some(season) = request.season
            && detail
                .season_number
                .is_some_and(|found| i32::from(season) != found)
        {
            return Vec::new();
        }
        if let Some(episode) = request.episode
            && detail
                .episode_number
                .is_some_and(|found| i32::from(episode) != found)
        {
            return Vec::new();
        }
    }
    let Some(language) = normalize_language(&attributes.language) else {
        return Vec::new();
    };
    let mut match_hints = Vec::new();
    if let Some(detail) = detail {
        let wanted_id = if is_episode {
            imdb_id(request.series_imdb_id.as_deref())
        } else {
            imdb_id(request.imdb_id.as_deref())
        };
        let found_id = if is_episode {
            detail.parent_imdb_id.as_ref().or(detail.imdb_id.as_ref())
        } else {
            detail.imdb_id.as_ref()
        };
        if wanted_id
            .as_deref()
            .zip(found_id)
            .is_some_and(|(wanted, found)| numeric_id(found).as_deref() == Some(wanted))
        {
            match_hints.push(SubtitleMatchHint {
                kind: if is_episode {
                    SubtitleMatchHintKind::SeriesImdbId
                } else {
                    SubtitleMatchHintKind::ImdbId
                },
                value: None,
            });
        }
        if is_episode
            && let (Some(season), Some(episode)) = (detail.season_number, detail.episode_number)
        {
            match_hints.push(SubtitleMatchHint {
                kind: SubtitleMatchHintKind::SeasonEpisode,
                value: Some(format!("S{season:02}E{episode:02}")),
            });
        }
    }
    let uploader = attributes.uploader.and_then(|uploader| uploader.name);
    attributes
        .files
        .into_iter()
        .filter(|file| file.file_id > 0)
        .filter_map(|file| {
            Some(SubtitlePluginCandidate {
                provider_file_id: serde_json::to_string(&file.file_id).ok()?,
                language: language.clone(),
                release_info: attributes.release.clone().or(Some(file.file_name)),
                hearing_impaired: attributes.hearing_impaired.unwrap_or(false),
                forced: false,
                ai_translated: false,
                machine_translated: false,
                uploader: uploader.clone(),
                download_count: attributes.download_count,
                match_hints: match_hints.clone(),
            })
        })
        .collect()
}

fn numeric_id(value: &serde_json::Value) -> Option<String> {
    value
        .as_u64()
        .map(|id| id.to_string())
        .or_else(|| value.as_str().and_then(|id| imdb_id(Some(id))))
}

fn normalize_language(language: &str) -> Option<String> {
    let language = language.trim().to_ascii_lowercase();
    let normalized = match language.as_str() {
        "ar" => "ara",
        "bs" => "bos",
        "bg" => "bul",
        "ca" => "cat",
        "zh" | "zho" => "chi",
        "hr" => "hrv",
        "cs" | "ces" => "cze",
        "da" => "dan",
        "nl" | "nld" => "dut",
        "en" => "eng",
        "et" => "est",
        "fi" => "fin",
        "fr" | "fra" => "fre",
        "de" | "deu" => "ger",
        "el" | "ell" => "gre",
        "he" => "heb",
        "hi" => "hin",
        "hu" => "hun",
        "is" => "ice",
        "id" => "ind",
        "it" => "ita",
        "ja" => "jpn",
        "ko" => "kor",
        "lv" => "lav",
        "lt" => "lit",
        "mk" => "mac",
        "ms" => "may",
        "no" => "nor",
        "fa" | "fas" => "per",
        "pl" => "pol",
        "pt" => "por",
        "pt-br" => "pob",
        "ro" | "ron" => "rum",
        "ru" => "rus",
        "sr" | "srp" => "scc",
        "si" => "sin",
        "sk" | "slk" => "slo",
        "es" => "spa",
        "sv" => "swe",
        "ta" => "tam",
        "te" => "tel",
        "th" => "tha",
        "tr" => "tur",
        "uk" => "ukr",
        "ur" => "urd",
        "vi" => "vie",
        _ => language.as_str(),
    };
    LANGUAGES
        .contains(&normalized)
        .then(|| normalized.to_owned())
}

async fn download(
    request: SubtitlePluginDownloadRequest,
) -> Result<SubtitlePluginDownloadResponse, PluginError> {
    let file_id: u64 = serde_json::from_str(&request.provider_file_id).map_err(|_| {
        failure(
            PluginErrorCode::Permanent,
            "The OpenSubtitles file identifier is invalid.",
        )
    })?;
    if file_id == 0 {
        return Err(failure(
            PluginErrorCode::Permanent,
            "The OpenSubtitles file identifier is invalid.",
        ));
    }
    let body = serde_json::to_vec(&DownloadRequest { file_id }).map_err(|_| {
        failure(
            PluginErrorCode::Permanent,
            "The OpenSubtitles download request could not be encoded.",
        )
    })?;
    let response = authenticated_api_request("POST", api_url("download")?, body).await?;
    let response = require_success(response)?;
    let link: DownloadLink = decode_json(&response.body)?;
    let url = Url::parse(&link.link).map_err(|_| {
        failure(
            PluginErrorCode::Permanent,
            "OpenSubtitles returned an invalid download link.",
        )
    })?;
    let response = require_success(send_download(url).await?)?;
    let content = decode_download(&response)?;
    if content.is_empty() {
        return Err(failure(
            PluginErrorCode::Permanent,
            "The OpenSubtitles subtitle file is empty or too large.",
        ));
    }
    let filename = safe_filename(&link.file_name).ok_or_else(|| {
        failure(
            PluginErrorCode::Permanent,
            "OpenSubtitles returned an invalid subtitle filename.",
        )
    })?;
    let format = file_format(&filename).ok_or_else(|| {
        failure(
            PluginErrorCode::Permanent,
            "OpenSubtitles returned an unsupported subtitle format.",
        )
    })?;
    log_event(
        LogLevel::Debug,
        format!(
            "subtitle download completed: format={format}, bytes={}",
            content.len()
        ),
    );
    Ok(SubtitlePluginDownloadResponse {
        content_base64: STANDARD.encode(content),
        format,
        filename: Some(filename),
        content_type: None,
    })
}

fn decode_download(response: &PluginHttpResponse) -> Result<Vec<u8>, PluginError> {
    let encoding = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-encoding"))
        .map_or("", |(_, value)| value.trim());
    if !matches!(
        encoding.to_ascii_lowercase().as_str(),
        "" | "identity" | "gzip"
    ) {
        return Err(failure(
            PluginErrorCode::Permanent,
            "OpenSubtitles returned an unsupported compressed subtitle.",
        ));
    }
    if response.body.starts_with(&[0x1f, 0x8b]) {
        let mut content = Vec::new();
        GzDecoder::new(response.body.as_slice())
            .take(MAX_SUBTITLE_BYTES as u64 + 1)
            .read_to_end(&mut content)
            .map_err(|_| {
                failure(
                    PluginErrorCode::Permanent,
                    "OpenSubtitles returned an invalid gzip subtitle.",
                )
            })?;
        if content.len() > MAX_SUBTITLE_BYTES {
            return Err(failure(
                PluginErrorCode::Permanent,
                "The OpenSubtitles subtitle file was too large.",
            ));
        }
        Ok(content)
    } else if response.body.starts_with(b"PK\x03\x04") {
        Err(failure(
            PluginErrorCode::Permanent,
            "OpenSubtitles returned an unsupported ZIP subtitle archive.",
        ))
    } else if response.body.len() > MAX_SUBTITLE_BYTES {
        Err(failure(
            PluginErrorCode::Permanent,
            "The OpenSubtitles subtitle file was too large.",
        ))
    } else {
        Ok(response.body.clone())
    }
}

#[derive(Serialize)]
struct DownloadRequest {
    file_id: u64,
}

#[derive(Deserialize)]
struct DownloadLink {
    link: String,
    file_name: String,
}

fn safe_filename(file_name: &str) -> Option<String> {
    let basename = file_name
        .rsplit(|character| matches!(character, '/' | '\\'))
        .next()?;
    let filename = basename
        .chars()
        .filter(|character| !character.is_control())
        .take(255)
        .collect::<String>();
    (!filename.trim().is_empty()).then_some(filename)
}

fn file_format(file_name: &str) -> Option<String> {
    file_name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .filter(|extension| matches!(extension.as_str(), "srt" | "ass" | "ssa" | "vtt" | "sub"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    #[test]
    fn normalizes_opensubtitles_imdb_ids() {
        assert_eq!(imdb_id(Some("tt1234567")).as_deref(), Some("1234567"));
        assert_eq!(imdb_id(Some("1234567")).as_deref(), Some("1234567"));
        assert_eq!(imdb_id(Some("ttinvalid")), None);
        assert_eq!(imdb_id(None), None);
    }

    #[test]
    fn parses_the_authenticated_login_token_response() {
        let response: LoginResponse =
            serde_json::from_str(r#"{"token":"test-token","user":{"user_id":42},"status":200}"#)
                .unwrap();
        assert_eq!(response.token, "test-token");
    }

    #[test]
    fn reports_login_authentication_and_api_authorization_separately() {
        let unauthorized = login_rejection(401).unwrap();
        assert!(unauthorized.public_message.contains("HTTP 401"));
        assert_eq!(
            unauthorized.debug_message.as_deref(),
            Some("OpenSubtitles login returned HTTP 401")
        );
        assert!(
            unauthorized
                .public_message
                .contains("username and password")
        );

        let forbidden = login_rejection(403).unwrap();
        assert!(forbidden.public_message.contains("HTTP 403"));
        assert!(forbidden.public_message.contains("API key and User-Agent"));

        assert!(login_rejection(500).is_none());
    }

    #[test]
    fn includes_retry_timing_in_rate_limit_debug_details() {
        let response = PluginHttpResponse {
            status: 429,
            headers: BTreeMap::from([("retry-after".into(), "17".into())]),
            body: Vec::new(),
        };
        let error = require_success(response).unwrap_err();

        assert_eq!(error.retry_after_seconds, Some(17));
        assert_eq!(
            error.debug_message.as_deref(),
            Some("HTTP 429; retry_after_seconds=17")
        );
    }

    #[test]
    fn selects_only_supported_subtitle_formats() {
        assert_eq!(file_format("movie.SRT").as_deref(), Some("srt"));
        assert_eq!(file_format("episode.ass").as_deref(), Some("ass"));
        assert_eq!(file_format("download.bin"), None);
    }

    #[test]
    fn strips_paths_and_control_characters_from_download_names() {
        assert_eq!(
            safe_filename(r"..\folder/movie.srt").as_deref(),
            Some("movie.srt")
        );
        assert_eq!(safe_filename("  \n"), None);
    }

    #[test]
    fn maps_api_search_entries_to_scryer_candidates() {
        let entry: SearchEntry = serde_json::from_str(
            r#"{
                "attributes": {
                    "language": "eng",
                    "release": "WEB-1080p",
                    "download_count": 42,
                    "hearing_impaired": true,
                    "files": [{"file_id": 1234, "file_name": "movie.srt"}],
                    "feature_details": {"imdb_id": 1234567}
                }
            }"#,
        )
        .unwrap();
        let request: SubtitlePluginSearchRequest = serde_json::from_value(serde_json::json!({
            "title": "Movie",
            "title_aliases": [],
            "year": 2024,
            "imdb_id": "tt1234567",
            "series_imdb_id": null,
            "season": null,
            "episode": null,
            "media_kind": "movie",
            "languages": ["eng"]
        }))
        .unwrap();
        let candidates = candidates(entry, &request);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].provider_file_id, "1234");
        assert_eq!(candidates[0].language, "eng");
        assert!(candidates[0].hearing_impaired);
        assert_eq!(candidates[0].download_count, Some(42));
        assert_eq!(
            candidates[0].match_hints[0].kind,
            SubtitleMatchHintKind::ImdbId
        );
    }

    #[test]
    fn maps_every_file_in_a_multi_file_search_result() {
        let entry: SearchEntry = serde_json::from_str(
            r#"{
                "attributes": {
                    "language": "en",
                    "files": [
                        {"file_id": 11, "file_name": "movie.srt"},
                        {"file_id": 12, "file_name": "movie.ass"}
                    ]
                }
            }"#,
        )
        .unwrap();
        let request: SubtitlePluginSearchRequest = serde_json::from_value(serde_json::json!({
            "title": "Movie",
            "media_kind": "movie"
        }))
        .unwrap();
        let candidates = candidates(entry, &request);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].provider_file_id, "11");
        assert_eq!(candidates[1].provider_file_id, "12");
        assert_eq!(candidates[0].language, "eng");
    }

    #[test]
    fn builds_hash_and_episode_search_parameters() {
        let request: SubtitlePluginSearchRequest = serde_json::from_value(serde_json::json!({
            "title": "",
            "media_kind": "episode",
            "file_hash": "0011223344556677",
            "series_imdb_id": "tt1234567",
            "season": 2,
            "episode": 5,
            "languages": ["eng", "spa"]
        }))
        .unwrap();
        let url = search_url(&request).unwrap().unwrap();
        let parameters = url.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(parameters.get("moviehash").unwrap(), "0011223344556677");
        assert_eq!(parameters.get("parent_imdb_id").unwrap(), "1234567");
        assert_eq!(parameters.get("season_number").unwrap(), "2");
        assert_eq!(parameters.get("episode_number").unwrap(), "5");
        assert_eq!(parameters.get("languages").unwrap(), "eng,spa");
        assert!(!parameters.contains_key("query"));
    }

    #[test]
    fn uses_title_query_when_an_imdb_id_is_unavailable() {
        let request: SubtitlePluginSearchRequest = serde_json::from_value(serde_json::json!({
            "title": "The Matrix",
            "media_kind": "movie",
            "languages": ["eng"]
        }))
        .unwrap();
        let url = search_url(&request).unwrap().unwrap();
        let parameters = url.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(parameters.get("query").unwrap(), "the matrix");
    }

    #[test]
    fn prefers_title_search_over_exact_identifiers_and_year() {
        let request: SubtitlePluginSearchRequest = serde_json::from_value(serde_json::json!({
            "title": "The Only Living Pickpocket In New York",
            "media_kind": "movie",
            "file_hash": "0011223344556677",
            "imdb_id": "tt1234567",
            "year": 2026,
            "languages": ["por"]
        }))
        .unwrap();
        let url = search_url(&request).unwrap().unwrap();
        let parameters = url.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(
            parameters.get("query").unwrap(),
            "the only living pickpocket in new york"
        );
        assert_eq!(parameters.get("languages").unwrap(), "pob,por");
        assert!(!parameters.contains_key("moviehash"));
        assert!(!parameters.contains_key("imdb_id"));
        assert!(!parameters.contains_key("year"));
    }

    #[test]
    fn search_debug_summary_redacts_title_and_exact_identifier_values() {
        let url = Url::parse(
            "https://api.opensubtitles.com/api/v1/subtitles?query=private%20title&languages=por%2Cpob&imdb_id=1234567",
        )
        .unwrap();
        let summary = search_log_summary(&url);

        assert!(summary.contains("query=<redacted:13 bytes>"));
        assert!(summary.contains("languages=por,pob"));
        assert!(summary.contains("imdb_id=present"));
        assert!(!summary.contains("private"));
        assert!(!summary.contains("1234567"));
    }

    #[test]
    fn uses_a_title_candidate_when_the_primary_title_is_empty() {
        let request: SubtitlePluginSearchRequest = serde_json::from_value(serde_json::json!({
            "title": "",
            "title_candidates": ["The Only Living Pickpocket in New York"],
            "title_aliases": ["Alternate title"],
            "media_kind": "movie",
            "languages": ["pob"]
        }))
        .unwrap();
        let url = search_url(&request).unwrap().unwrap();
        assert_eq!(
            url.query_pairs()
                .find(|(name, _)| name == "query")
                .unwrap()
                .1,
            "the only living pickpocket in new york"
        );
    }

    #[test]
    fn normalizes_common_two_letter_language_codes() {
        assert_eq!(normalize_language("en").as_deref(), Some("eng"));
        assert_eq!(normalize_language("pt-BR").as_deref(), Some("pob"));
        assert_eq!(normalize_language("unknown"), None);
    }

    #[test]
    fn decodes_gzip_subtitle_responses() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(b"1\n00:00:01,000 --> 00:00:02,000\nHello\n")
            .unwrap();
        let response = PluginHttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: encoder.finish().unwrap(),
        };
        assert_eq!(
            decode_download(&response).unwrap(),
            b"1\n00:00:01,000 --> 00:00:02,000\nHello\n"
        );
    }
}
