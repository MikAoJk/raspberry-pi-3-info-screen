mod log;

use std::{collections::{hash_map::Entry, HashMap}, error,env, fs, path::{Path as FilePath, PathBuf}, sync::Arc, time::{Instant, SystemTime, UNIX_EPOCH}};
use std::fs::File;
use std::io::BufReader;
use aws_lc_rs::digest::{SHA256, digest};
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
    Json, Router,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Oslo;
use ::log::{error, info};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::log::init_log4rs;

const WEATHER_CACHE_TTL: u64 = 1 * 120;
const CALENDAR_CACHE_TTL: u64 = 1 * 120;
const DASHBOARD_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const DEFAULT_SLIDESHOW_DIRECTORY: &str = "static/slideshow";
const DEFAULT_GOOGLE_TOKEN_FILE: &str = "data/google-oauth-token.json";
const GOOGLE_OAUTH_STATE_COOKIE_PREFIX: &str = "google_oauth_state_";
const GOOGLE_OAUTH_STATE_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

#[tokio::main]
async fn main() -> Result<(), Box<dyn error::Error>> {
    init_log4rs();

    let application_state = ApplicationState::new()?;

    let app = Router::new()
        .route("/", get(root))
        .route("/oauth/callback", get(google_oauth_callback))
        .route("/api/oauth/google/config", get(get_google_oauth_config))
        .route("/api/slideshow", get(get_slideshow))
        .route("/api/slideshow/images/{image_index}", get(get_slideshow_image))
        .route("/api/dashboard", get(get_dashboard))
        .with_state(application_state);

    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;

    info!("listening on {}", listener.local_addr()?);

    axum::serve(listener, app).await?;

    Ok(())
}

#[derive(Clone)]
pub struct ApplicationState {
    config: Arc<AppConfig>,
    http_client: reqwest::Client,
    weather_cache: Arc<Mutex<Option<WeatherCache>>>,
    calendar_cache: Arc<Mutex<Option<CalendarCache>>>,
    oauth_tokens: Arc<Mutex<Option<OAuthToken>>>,
    oauth_states: Arc<Mutex<HashMap<String, PendingGoogleOAuth>>>,
}

struct PendingGoogleOAuth {
    code_verifier: String,
    browser_binding: String,
    secure_cookie: bool,
    expires_at: Instant,
}

impl ApplicationState {
    fn new() -> Result<Self, std::io::Error> {
        let config = AppConfig::from_env()?;
        let oauth_tokens = load_oauth_token(&config.google_token_file);
        Ok(Self {
            config: Arc::new(config),
            http_client: reqwest::Client::new(),
            weather_cache: Arc::new(Mutex::new(None)),
            calendar_cache: Arc::new(Mutex::new(None)),
            oauth_tokens: Arc::new(Mutex::new(oauth_tokens)),
            oauth_states: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    async fn create_google_oauth_state(
        &self,
        secure_cookie: bool,
    ) -> Result<(String, String, HeaderValue), (StatusCode, String)> {
        let mut bytes = [0u8; 96];
        getrandom::fill(&mut bytes).map_err(|error| {
            error!("Failed to generate Google OAuth state and verifier: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to start Google authorization. Try again.".to_string(),
            )
        })?;
        let (state_bytes, bytes) = bytes.split_at(32);
        let (verifier_bytes, binding_bytes) = bytes.split_at(32);
        let state: String = state_bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let code_verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
        let code_challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, code_verifier.as_bytes()).as_ref());
        let browser_binding = URL_SAFE_NO_PAD.encode(binding_bytes);
        let cookie = google_oauth_state_cookie_header(
            &state, &browser_binding, GOOGLE_OAUTH_STATE_TTL.as_secs(), secure_cookie,
        );
        let mut states = self.oauth_states.lock().await;
        let now = Instant::now();
        states.retain(|_, attempt| attempt.expires_at > now);
        states.insert(state.clone(), PendingGoogleOAuth {
            code_verifier,
            browser_binding,
            secure_cookie,
            expires_at: now + GOOGLE_OAUTH_STATE_TTL,
        });
        Ok((state, code_challenge, cookie))
    }

    async fn take_google_oauth_attempt(
        &self,
        returned_state: &str,
        headers: &HeaderMap,
    ) -> Result<PendingGoogleOAuth, &'static str> {
        if returned_state.is_empty() {
            return Err("the callback did not include state");
        }
        let browser_binding = google_oauth_state_cookie(headers, returned_state)?;

        let mut states = self.oauth_states.lock().await;
        let now = Instant::now();
        states.retain(|_, attempt| attempt.expires_at > now);
        match states.entry(returned_state.to_owned()) {
            Entry::Occupied(attempt) if attempt.get().browser_binding.as_bytes() == browser_binding => Ok(attempt.remove()),
            Entry::Occupied(_) => Err("the browser cookie did not match"),
            Entry::Vacant(_) => Err("the authorization attempt expired, was already used, or was not found"),
        }
    }

    async fn set_oauth_token(&self, token: OAuthToken) -> Result<(), (StatusCode, String)> {
        let mut guard = self.oauth_tokens.lock().await;
        save_oauth_token(&self.config.google_token_file, &token).map_err(|error| {
            error!(
                "Failed to persist Google OAuth token to {}: {error}",
                self.config.google_token_file.display()
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to persist Google OAuth credentials. Check GOOGLE_TOKEN_FILE and server filesystem permissions, then authorize again.".to_string(),
            )
        })?;
        *guard = Some(token);
        Ok(())
    }

    async fn clear_oauth_token(&self, expected_token: &OAuthToken) {
        let mut guard = self.oauth_tokens.lock().await;
        let is_current_token = guard.as_ref().is_some_and(|token| {
            token.access_token == expected_token.access_token
                && token.refresh_token == expected_token.refresh_token
        });
        if !is_current_token {
            return;
        }

        *guard = None;
        match fs::remove_file(&self.config.google_token_file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => error!(
                "Failed to remove invalid Google OAuth token file {}: {error}",
                self.config.google_token_file.display()
            ),
        }
    }
}

fn load_oauth_token(path: &FilePath) -> Option<OAuthToken> {
    match fs::read_to_string(path) {
        Ok(contents) => match serde_json::from_str::<OAuthToken>(&contents).and_then(|token| {
            if token.access_token.trim().is_empty() || token.token_type.trim().is_empty() {
                return Err(<serde_json::Error as serde::de::Error>::custom("empty OAuth token credentials"));
            }
            Ok(token)
        }) {
            Ok(token) => {
                info!("Loaded persisted Google OAuth token from {}", path.display());
                Some(token)
            }
            Err(error) => {
                error!("Invalid Google OAuth token file {}: {error}. Removing it and requiring fresh Google authorization.", path.display());
                if let Err(error) = fs::remove_file(path) {
                    error!("Failed to remove invalid Google OAuth token file {}: {error}. A successful authorization will attempt to overwrite it.", path.display());
                }
                None
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            info!("No persisted Google OAuth token found at {}", path.display());
            None
        }
        Err(error) => {
            error!("Failed to read Google OAuth token file {}: {error}", path.display());
            None
        }
    }
}

fn save_oauth_token(path: &FilePath, token: &OAuthToken) -> Result<(), std::io::Error> {
    use std::io::Write;

    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }

    let mut temp_name = path.file_name().unwrap_or_default().to_os_string();
    temp_name.push(".tmp");
    let temp_path = path.with_file_name(temp_name);
    let _ = fs::remove_file(&temp_path);

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options.open(&temp_path)?;
        file.write_all(&serde_json::to_vec(token)?)?;
        file.sync_all()?;
        fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AppConfig {
    weather_latitude: f64,
    weather_longitude: f64,
    calendar_id: String,
    google_client_id: String,
    google_client_secret: String,
    google_redirect_uri: String,
    google_token_file: PathBuf,
    slideshow_directory: String,
    slideshow_interval_seconds: u64,
    dev_mode: bool,
}

impl AppConfig {
    fn from_env() -> Result<Self, std::io::Error> {
        Ok(Self {
            weather_latitude: Self::weather_coordinate(
                "WEATHER_LATITUDE", env::var("WEATHER_LATITUDE"), 58.14574000943632, 90.0,
            )?,
            weather_longitude: Self::weather_coordinate(
                "WEATHER_LONGITUDE", env::var("WEATHER_LONGITUDE"), 8.06137337891726, 180.0,
            )?,
            calendar_id: env::var("CALENDAR_ID").unwrap_or_else(|_| "f2469c230e7c5d747c481a395b71f16b70f6b4c8d20d2bcb4348bc4e34eb814f@group.calendar.google.com".to_string()),
            google_client_id: env::var("GOOGLE_CLIENT_ID").unwrap_or_default(),
            google_client_secret: env::var("GOOGLE_CLIENT_SECRET").unwrap_or_default(),
            google_redirect_uri: env::var("GOOGLE_REDIRECT_URI").unwrap_or_else(|_| "http://localhost:8080/oauth/callback".to_string()),
            google_token_file: Self::google_token_file(env::var("GOOGLE_TOKEN_FILE")),
            slideshow_directory: Self::slideshow_directory_from_env(),
            slideshow_interval_seconds: env::var("SLIDESHOW_INTERVAL_SECONDS")
                .ok()
                .and_then(|value| value.parse().ok())
                .filter(|seconds| *seconds > 0)
                .unwrap_or(30),
            dev_mode: env::var("DEV_MODE").unwrap_or_default() == "true",
        })
    }

    fn weather_coordinate(
        name: &str,
        value: Result<String, env::VarError>,
        default: f64,
        limit: f64,
    ) -> Result<f64, std::io::Error> {
        let invalid_value = || std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{name} must be a finite number between -{limit} and {limit}"),
        );
        match value {
            Ok(value) => {
                let coordinate = value.trim().parse::<f64>().map_err(|_| invalid_value())?;
                if !coordinate.is_finite() || !(-limit..=limit).contains(&coordinate) {
                    return Err(invalid_value());
                }
                Ok(coordinate)
            }
            Err(env::VarError::NotPresent) => Ok(default),
            Err(env::VarError::NotUnicode(_)) => Err(invalid_value()),
        }
    }

    fn slideshow_directory_from_env() -> String {
        match env::var("SLIDESHOW_DIRECTORY") {
            Ok(directory) if !directory.trim().is_empty() => {
                info!("Using configured slideshow directory from SLIDESHOW_DIRECTORY: {directory}");
                directory
            }
            Ok(_) => {
                info!("SLIDESHOW_DIRECTORY is set but empty; using default slideshow directory: {DEFAULT_SLIDESHOW_DIRECTORY}");
                DEFAULT_SLIDESHOW_DIRECTORY.to_string()
            }
            Err(_) => {
                info!("SLIDESHOW_DIRECTORY is not set; using default slideshow directory: {DEFAULT_SLIDESHOW_DIRECTORY}");
                DEFAULT_SLIDESHOW_DIRECTORY.to_string()
            }
        }
    }

    fn google_token_file(value: Result<String, env::VarError>) -> PathBuf {
        match value {
            Ok(path) if !path.trim().is_empty() => {
                info!("Using configured Google OAuth token file from GOOGLE_TOKEN_FILE: {path}");
                PathBuf::from(path)
            }
            Ok(_) => {
                info!("GOOGLE_TOKEN_FILE is set but empty; using default Google OAuth token file: {DEFAULT_GOOGLE_TOKEN_FILE}");
                PathBuf::from(DEFAULT_GOOGLE_TOKEN_FILE)
            }
            Err(_) => {
                info!("GOOGLE_TOKEN_FILE is not set; using default Google OAuth token file: {DEFAULT_GOOGLE_TOKEN_FILE}");
                PathBuf::from(DEFAULT_GOOGLE_TOKEN_FILE)
            }
        }
    }

    fn has_google_oauth_config(&self) -> bool {
        !self.google_client_id.trim().is_empty() && !self.google_client_secret.trim().is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WeatherCache {
    cached_at_unix: u64,
    payload: WeatherSnapshot,
}

impl WeatherCache {
    fn is_fresh(&self, ttl_seconds: u64) -> bool {
        is_cache_fresh(self.cached_at_unix, ttl_seconds)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CalendarCache {
    cached_at_unix: u64,
    payload: CalendarAggregation,
}

impl CalendarCache {
    fn is_fresh(&self, ttl_seconds: u64) -> bool {
        is_cache_fresh(self.cached_at_unix, ttl_seconds)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WeatherSnapshot {
    description: String,
    icon: String,
    current_temperature_c: f64,
    hourly: Vec<HourlyWeather>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HourlyWeather {
    time: String,
    temperature_c: f64,
    icon: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CalendarAggregation {
    auth_required: bool,
    message: Option<String>,
    days: Vec<CalendarDay>,
    fetched_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CalendarDay {
    date: String,
    events: Vec<CalendarEvent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CalendarEvent {
    title: String,
    start: String,
    end: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DashboardResponse {
    weather: Option<WeatherSnapshot>,
    calendar: Option<CalendarAggregation>,
    #[serde(default)]
    weather_status: DashboardDataStatus,
    #[serde(default)]
    calendar_status: DashboardDataStatus,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DashboardDataStatus {
    #[default]
    Fresh,
    Stale,
    Unavailable,
}

#[derive(Clone, Debug, Serialize)]
struct SlideshowResponse {
    images: Vec<String>,
    interval_seconds: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct OAuthToken {
    access_token: String,
    refresh_token: Option<String>,
    token_type: String,
    expires_at_unix: u64,
}

impl OAuthToken {
    fn is_expired(&self) -> bool {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        now >= self.expires_at_unix
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct GoogleOAuthConfigResponse {
    client_id: String,
    redirect_uri: String,
    scope: String,
    state: String,
    authorization_url: String,
}

#[derive(Clone, Debug, Deserialize)]
struct GoogleOAuthCallbackQuery {
    code: Option<String>,
    error: Option<String>,
    state: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct OAuthExchangeResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    token_type: String,
}

async fn root() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

fn slideshow_content_type(filename: &str) -> Option<&'static str> {
    match FilePath::new(filename).extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "avif" => Some("image/avif"),
        "gif" => Some("image/gif"),
        "jpeg" | "jpg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

async fn get_slideshow(State(state): State<ApplicationState>) -> Result<Json<SlideshowResponse>, (StatusCode, String)> {
    let files = slideshow_files(FilePath::new(&state.config.slideshow_directory)).await?;
    let images = files
        .iter()
        .filter_map(|path| path.file_name()?.to_str().map(str::to_string))
        .collect();

    Ok(Json(SlideshowResponse {
        images,
        interval_seconds: state.config.slideshow_interval_seconds,
    }))
}

fn slideshow_path_is_within(directory: &FilePath, path: &FilePath) -> bool {
    path.starts_with(directory)
}

async fn slideshow_files(directory: &FilePath) -> Result<Vec<PathBuf>, (StatusCode, String)> {
    info!("Resolving slideshow directory path: {}", directory.display());
    let directory = match tokio::fs::canonicalize(directory).await {
        Ok(directory) => {
            info!("Resolved slideshow directory path: {}", directory.display());
            directory
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            info!("Slideshow directory not found; no slideshow images will be served.");
            return Ok(vec![]);
        }
        Err(error) => {
            error!("Unable to resolve slideshow directory: {error}");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "Unable to read slideshow directory.".to_string()));
        }
    };

    let mut entries = match tokio::fs::read_dir(&directory).await {
        Ok(entries) => entries,
        Err(error) => {
            error!("Unable to read slideshow directory: {error}");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "Unable to read slideshow directory.".to_string()));
        }
    };

    let mut images = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(|error| {
        error!("Unable to read slideshow directory entry: {error}");
        (StatusCode::INTERNAL_SERVER_ERROR, "Unable to read slideshow directory.".to_string())
    })? {
        let file_type = entry.file_type().await.map_err(|error| {
            error!("Unable to inspect slideshow file: {error}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Unable to inspect slideshow directory.".to_string())
        })?;
        let Some(filename) = entry.file_name().to_str().map(str::to_string) else { continue; };

        if file_type.is_file() && slideshow_content_type(&filename).is_some() {
            let path = tokio::fs::canonicalize(entry.path()).await.map_err(|error| {
                error!("Unable to resolve slideshow file: {error}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Unable to inspect slideshow directory.".to_string())
            })?;

            if slideshow_path_is_within(&directory, &path) {
                images.push(path);
            } else {
                error!("Rejected slideshow file outside the configured directory: {filename}");
            }
        }
    }
    images.sort_by_key(|path| path.file_name().map(|name| name.to_string_lossy().to_ascii_lowercase()));
    info!(
        "Found {} slideshow image(s) in {}",
        images.len(),
        directory.display()
    );
    Ok(images)
}

async fn get_slideshow_image(
    State(state): State<ApplicationState>,
    Path(image_index): Path<usize>,
) -> Result<Response, (StatusCode, String)> {
    let files = slideshow_files(FilePath::new(&state.config.slideshow_directory)).await?;
    let path = files
        .get(image_index)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Slideshow image not found.".to_string()))?;
    let filename = path.file_name().and_then(|name| name.to_str())
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Slideshow image not found.".to_string()))?;
    let content_type = slideshow_content_type(&filename)
        .ok_or_else(|| (StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported slideshow image type.".to_string()))?;

    let image = tokio::fs::read(path)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "Slideshow image not found.".to_string()))?;
    Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .body(Body::from(image))
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("Unable to build image response: {error}")))
}


fn google_oauth_state_cookie_header(state: &str, value: &str, max_age: u64, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    let mut cookie = HeaderValue::from_str(&format!(
        "{GOOGLE_OAUTH_STATE_COOKIE_PREFIX}{state}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}",
    )).expect("generated Google OAuth state and binding must be valid in a cookie");
    cookie.set_sensitive(true);
    cookie
}

fn google_oauth_state_cookie<'a>(headers: &'a HeaderMap, oauth_state: &str) -> Result<&'a [u8], &'static str> {
    let cookie_name = format!("{GOOGLE_OAUTH_STATE_COOKIE_PREFIX}{oauth_state}");
    let mut binding = None;
    for header in headers.get_all(header::COOKIE) {
        for cookie in header.as_bytes().split(|&byte| byte == b';') {
            let mut pair = cookie.trim_ascii().splitn(2, |&byte| byte == b'=');
            let (Some(name), Some(value)) = (pair.next(), pair.next()) else {
                continue;
            };
            if name == cookie_name.as_bytes() && binding.replace(value).is_some() {
                return Err("the browser cookie was duplicated");
            }
        }
    }
    binding.ok_or("the browser cookie was missing")
}

async fn get_google_oauth_config(
    State(state): State<ApplicationState>,
) -> Result<(HeaderMap, Json<GoogleOAuthConfigResponse>), (StatusCode, String)> {
    if !state.config.has_google_oauth_config() {
        let mut missing_variables = Vec::new();

        if state.config.google_client_id.trim().is_empty() {
            missing_variables.push("GOOGLE_CLIENT_ID");
        }
        if state.config.google_client_secret.trim().is_empty() {
            missing_variables.push("GOOGLE_CLIENT_SECRET");
        }

        let missing_variables = missing_variables.join(", ");
        error!(
            "Google OAuth configuration is incomplete: missing {missing_variables}. \
             Configure the variable(s) in the service environment and restart the service. \
             redirect_uri={}",
            state.config.google_redirect_uri
        );
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "Google OAuth is unavailable because the server is missing {missing_variables}. \
                 Configure the variable(s) and restart the service."
            ),
        ));
    }

    let client_id = state.config.google_client_id.clone();
    let redirect_uri = state.config.google_redirect_uri.clone();
    let redirect_url = reqwest::Url::parse(&redirect_uri).ok().filter(|url| {
        let is_loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https" || (url.scheme() == "http" && is_loopback))
    });
    let Some(redirect_url) = redirect_url else {
        let message = "GOOGLE_REDIRECT_URI must be an HTTPS URL or a loopback HTTP URL, without credentials or a fragment.";
        error!("{message}");
        return Err((StatusCode::SERVICE_UNAVAILABLE, message.to_string()));
    };
    let scope = "https://www.googleapis.com/auth/calendar.readonly";
    info!("Providing Google OAuth configuration. redirect_uri={redirect_uri}");

    let (oauth_state, code_challenge, cookie) = state.create_google_oauth_state(redirect_url.scheme() == "https").await?;
    let mut headers = HeaderMap::new();
    headers.insert(header::SET_COOKIE, cookie);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

    let authorization_url = reqwest::Url::parse_with_params(
        "https://accounts.google.com/o/oauth2/v2/auth",
        [
            ("client_id", client_id.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("response_type", "code"),
            ("scope", scope),
            ("state", oauth_state.as_str()),
            ("code_challenge", code_challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("include_granted_scopes", "true"),
        ],
    ).expect("Google OAuth authorization endpoint must be a valid URL");

    Ok((headers, Json(GoogleOAuthConfigResponse {
        client_id,
        redirect_uri,
        scope: scope.to_string(),
        state: oauth_state,
        authorization_url: authorization_url.to_string(),
    })))
}

async fn google_oauth_callback(
    State(state): State<ApplicationState>,
    headers: HeaderMap,
    Query(query): Query<GoogleOAuthCallbackQuery>,
) -> Response {
    let oauth_state = query.state.as_deref().unwrap_or_default();
    let mut response = match state.take_google_oauth_attempt(oauth_state, &headers).await {
        Ok(attempt) => {
            let mut response = complete_google_oauth(&state, &query, &attempt.code_verifier).await
                .map_or_else(IntoResponse::into_response, |()| Redirect::to("/").into_response());
            response.headers_mut().insert(
                header::SET_COOKIE,
                google_oauth_state_cookie_header(oauth_state, "", 0, attempt.secure_cookie),
            );
            response
        }
        Err(reason) => {
            error!("Google OAuth state rejected: {reason}.");
            (
                StatusCode::BAD_REQUEST,
                Html(concat!(
                    "<!doctype html><meta charset=\"utf-8\"><title>Google Calendar authorization</title>",
                    "<p>Invalid or expired Google OAuth state.</p>",
                    "<p><a href=\"/\">Return to the dashboard to start authorization again</a>.</p>",
                )),
            ).into_response()
        }
    };
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

async fn complete_google_oauth(
    state: &ApplicationState,
    query: &GoogleOAuthCallbackQuery,
    code_verifier: &str,
) -> Result<(), (StatusCode, String)> {
    if let Some(error) = &query.error {
        error!("Google OAuth denied: {}", log::single_line(error));
        return Err((StatusCode::BAD_REQUEST, format!("Google OAuth denied: {error}")));
    }

    let code = query.code.as_deref().filter(|code| !code.is_empty()).ok_or_else(|| {
        error!("Google OAuth callback is missing an authorization code.");
        (StatusCode::BAD_REQUEST, "Missing Google OAuth code.".to_string())
    })?;
    let token = exchange_google_code_for_token(state, code, code_verifier).await?;
    state.set_oauth_token(token).await
}

async fn get_dashboard(State(state): State<ApplicationState>) -> Result<Json<DashboardResponse>, (StatusCode, String)> {
    info!("Received GET /api/dashboard request");
    if state.config.dev_mode {
        let file = File::open("test-data/dashboard-response.json")
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
        let reader = BufReader::new(file);
        let mut dashboard_response: DashboardResponse = serde_json::from_reader(reader)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
        if let Some(weather) = &mut dashboard_response.weather {
            rebase_hourly_forecast_dates(weather, Utc::now().date_naive())
                .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;
        }

        Ok(Json(dashboard_response))
    } else {
        let cached_weather = state.weather_cache.lock().await.as_ref().map(|entry| entry.payload.clone());
        let cached_calendar = state.calendar_cache.lock().await.as_ref().map(|entry| entry.payload.clone());
        let ((weather, weather_status), (calendar, calendar_status)) = tokio::join!(
            fetch_dashboard_section(fetch_weather_snapshot(&state), cached_weather, "Weather"),
            fetch_dashboard_section(fetch_calendar_aggregation(&state), cached_calendar, "Calendar"),
        );

        Ok(Json(DashboardResponse { weather, calendar, weather_status, calendar_status }))
    }
}

async fn fetch_dashboard_section<T>(
    fetch: impl std::future::Future<Output = Result<T, String>>,
    cached: Option<T>,
    section: &str,
) -> (Option<T>, DashboardDataStatus) {
    match tokio::time::timeout(DASHBOARD_FETCH_TIMEOUT, fetch).await {
        Ok(Ok(payload)) => (Some(payload), DashboardDataStatus::Fresh),
        Ok(Err(reason)) => {
            let status = if cached.is_some() { DashboardDataStatus::Stale } else { DashboardDataStatus::Unavailable };
            error!("{section} fetch failed: {}; dashboard data is {status:?}.", log::single_line(&reason));
            (cached, status)
        }
        Err(error) => {
            let status = if cached.is_some() { DashboardDataStatus::Stale } else { DashboardDataStatus::Unavailable };
            error!(
                "{section} fetch timed out after {:?}: {error}; dashboard data is {status:?}.",
                DASHBOARD_FETCH_TIMEOUT
            );
            (cached, status)
        }
    }
}

fn rebase_hourly_forecast_dates(weather: &mut WeatherSnapshot, target_date: NaiveDate) -> Result<(), String> {
    let Some(first) = weather.hourly.first() else {
        return Ok(());
    };
    let first_time = DateTime::parse_from_rfc3339(&first.time)
        .map_err(|error| format!("Invalid hourly forecast time '{}': {error}", first.time))?
        .with_timezone(&Utc);
    let day_offset = target_date.signed_duration_since(first_time.date_naive());

    for (index, forecast) in weather.hourly.iter_mut().enumerate() {
        let time = DateTime::parse_from_rfc3339(&forecast.time)
            .map_err(|error| format!("Invalid hourly forecast time at index {index} ('{}'): {error}", forecast.time))?
            .with_timezone(&Utc);
        forecast.time = time
            .checked_add_signed(day_offset)
            .ok_or_else(|| format!("Hourly forecast time at index {index} is out of range"))?
            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    }

    Ok(())
}

async fn fetch_weather_snapshot(state: &ApplicationState) -> Result<WeatherSnapshot, String> {
    if let Some(cached) = state.weather_cache.lock().await.clone().filter(|entry| entry.is_fresh(WEATHER_CACHE_TTL)) {
        return Ok(cached.payload);
    }

    let fresh = fetch_weather_from_met(state).await?;
    *state.weather_cache.lock().await = Some(WeatherCache { cached_at_unix: now_unix_seconds(), payload: fresh.clone() });
    Ok(fresh)
}

async fn fetch_calendar_aggregation(state: &ApplicationState) -> Result<CalendarAggregation, String> {
    if let Some(cached) = state.calendar_cache.lock().await.clone().filter(|entry| entry.is_fresh(CALENDAR_CACHE_TTL)) {
        return Ok(cached.payload);
    }

    let token = {
        let guard = state.oauth_tokens.lock().await;
        guard.clone()
    };

    let tokens = match token {
        Some(token) => token,
        None => {
            return Ok(calendar_authorization_required("Google Calendar authorization required."));
        }
    };

    let access_token = if tokens.is_expired() {
        let Some(refresh_token) = tokens.refresh_token.as_deref().filter(|value| !value.trim().is_empty()) else {
            state.clear_oauth_token(&tokens).await;
            return Ok(calendar_authorization_required("Google Calendar authorization expired. Please authorize again."));
        };
        let refreshed = match refresh_google_access_token(state, refresh_token).await {
            Ok(token) => token,
            Err(RefreshTokenError::ReauthorizationRequired(reason)) => {
                error!("Google OAuth refresh token was rejected: {}. Requiring fresh authorization.", log::single_line(&reason));
                state.clear_oauth_token(&tokens).await;
                return Ok(calendar_authorization_required("Google Calendar authorization expired. Please authorize again."));
            }
            Err(RefreshTokenError::Failed(reason)) => return Err(reason),
        };
        state.set_oauth_token(refreshed.clone()).await.map_err(|(_, message)| message)?;
        refreshed.access_token
    } else {
        tokens.access_token
    };

    let calendar_id = state.config.calendar_id.clone();
    let display_start = Utc::now().with_timezone(&Oslo).date_naive();
    let start = Oslo.from_local_datetime(&display_start.and_hms_opt(0, 0, 0).unwrap()).single().unwrap().with_timezone(&Utc);
    let display_end = display_start + chrono::Duration::days(7);
    let end = Oslo.from_local_datetime(&display_end.and_hms_opt(0, 0, 0).unwrap()).single().unwrap().with_timezone(&Utc);
    let response = state.http_client
        .get(&format!("https://www.googleapis.com/calendar/v3/calendars/{calendar_id}/events"))
        .query(&[
            ("timeMin", start.to_rfc3339().to_string()),
            ("timeMax", end.to_rfc3339().to_string()),
            ("singleEvents", "true".to_string()),
            ("orderBy", "startTime".to_string()),
            ("maxResults", "100".to_string()),
            ("showDeleted", "false".to_string()),
        ])
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|error| format!("calendar API request failed: {error}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(format!("calendar API returned {status}: {body}"));
    }

    let payload: GoogleCalendarApiResponse = response.json().await.map_err(|error| format!("calendar API parse failed: {error}"))?;
    let days = build_calendar_days(payload.items, display_start);
    let output = CalendarAggregation {
        auth_required: false,
        message: None,
        days,
        fetched_at: DateTime::<Utc>::from_timestamp(now_unix_seconds() as i64, 0).unwrap_or_else(Utc::now).to_rfc3339(),
    };

    *state.calendar_cache.lock().await = Some(CalendarCache { cached_at_unix: now_unix_seconds(), payload: output.clone() });
    Ok(output)
}

fn calendar_authorization_required(message: &str) -> CalendarAggregation {
    CalendarAggregation {
        auth_required: true,
        message: Some(message.to_string()),
        days: vec![],
        fetched_at: DateTime::<Utc>::from_timestamp(now_unix_seconds() as i64, 0).unwrap_or_else(Utc::now).to_rfc3339(),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct GoogleCalendarApiResponse {
    #[serde(default)] items: Vec<GoogleCalendarItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct GoogleCalendarItem {
    #[serde(default)] summary: Option<String>,
    #[serde(default)] start: GoogleEventTime,
    #[serde(default)] end: Option<GoogleEventTime>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct GoogleEventTime {
    #[serde(default)] date: Option<String>,
    #[serde(default, rename = "dateTime")] date_time: Option<String>,
}

fn event_date(value: &GoogleEventTime) -> Option<NaiveDate> {
    value
        .date
        .as_deref()
        .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        .or_else(|| {
            value
                .date_time
                .as_deref()
                .and_then(|date_time| DateTime::parse_from_rfc3339(date_time).ok())
                .map(|date_time| date_time.with_timezone(&Oslo).date_naive())
        })
}

fn event_date_span(item: &GoogleCalendarItem) -> Option<(NaiveDate, NaiveDate)> {
    let start = event_date(&item.start)?;
    let Some(end) = item.end.as_ref() else {
        return Some((start, start));
    };

    let inclusive_end = if item.start.date.is_some() {
        event_date(end).and_then(|date| date.pred_opt())
    } else {
        end.date_time
            .as_deref()
            .and_then(|date_time| DateTime::parse_from_rfc3339(date_time).ok())
            .and_then(|date_time| date_time.checked_sub_signed(chrono::Duration::nanoseconds(1)))
            .map(|date_time| date_time.with_timezone(&Oslo).date_naive())
    }
        .unwrap_or(start);

    Some((start, inclusive_end.max(start)))
}

fn build_calendar_days(items: Vec<GoogleCalendarItem>, display_start: NaiveDate) -> Vec<CalendarDay> {
    let mut events_by_day: std::collections::BTreeMap<String, Vec<CalendarEvent>> = std::collections::BTreeMap::new();
    let display_end = display_start + chrono::Duration::days(6);

    for item in items {
        let Some((event_start, event_end)) = event_date_span(&item) else { continue; };

        let start_text = if item.start.date_time.is_some() {
            item.start.date_time.clone().unwrap_or_default()
        } else {
            item.start.date.clone().unwrap_or_default()
        };

        let end_text = item.end.and_then(|value| value.date_time.or(value.date));
        let event = CalendarEvent {
            title: item.summary.unwrap_or_else(|| "Untitled event".to_string()),
            start: start_text,
            end: end_text,
        };

        let first_visible_date = event_start.max(display_start);
        let last_visible_date = event_end.min(display_end);
        if first_visible_date > last_visible_date {
            continue;
        }

        for offset in 0..=(last_visible_date - first_visible_date).num_days() {
            let date = first_visible_date + chrono::Duration::days(offset);
            events_by_day.entry(date.to_string()).or_default().push(event.clone());
        }
    }

    let mut days = Vec::new();
    for offset in 0..7 {
        let date = display_start + chrono::Duration::days(offset);
        let key = date.to_string();
        let events = events_by_day.remove(&key).unwrap_or_default();
        days.push(CalendarDay {
            date: key,
            events,
        });
    }
    days
}

#[derive(Clone, Debug, Deserialize)]
struct MetNoLocationForecastResponse {
    properties: MetNoProperties,
}

#[derive(Clone, Debug, Deserialize)]
struct MetNoProperties {
    timeseries: Vec<MetNoTimeSeries>,
}

#[derive(Clone, Debug, Deserialize)]
struct MetNoTimeSeries {
    time: String,
    data: MetNoData,
}

#[derive(Clone, Debug, Deserialize)]
struct MetNoData {
    instant: MetNoInstant,
    next_1_hours: Option<MetNoNextHourSummary>,
}

#[derive(Clone, Debug, Deserialize)]
struct MetNoInstant {
    details: MetNoDetails,
}

#[derive(Clone, Debug, Deserialize)]
struct MetNoDetails {
    air_temperature: f64,
}

#[derive(Clone, Debug, Deserialize)]
struct MetNoNextHourSummary {
    summary: MetNoSummary,
}

#[derive(Clone, Debug, Deserialize)]
struct MetNoSummary {
    symbol_code: Option<String>,
}

async fn fetch_weather_from_met(state: &ApplicationState) -> Result<WeatherSnapshot, String> {
    let url = format!(
        "https://api.met.no/weatherapi/locationforecast/2.0/compact?lat={}&lon={}",
        state.config.weather_latitude,
        state.config.weather_longitude
    );

    let response = state.http_client
        .get(url)
        .header("User-Agent", "raspberry-pi-info-screen/1.0")
        .send()
        .await
        .map_err(|error| format!("weather request failed: {error}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(format!("weather API returned {status}: {body}"));
    }

    let payload: MetNoLocationForecastResponse = response.json().await.map_err(|error| format!("weather JSON decode failed: {error}"))?;
    let timeseries = payload.properties.timeseries;

    let current = timeseries.first().cloned().ok_or_else(|| "weather data was empty".to_string())?;
    let temperature = current.data.instant.details.air_temperature;
    let symbol = current.data.next_1_hours.as_ref().and_then(|summary| summary.summary.symbol_code.as_deref()).unwrap_or("clearsky_day");

    let hourly = timeseries
        .into_iter()
        .take(48)
        .map(|entry| HourlyWeather {
            time: entry.time,
            temperature_c: entry.data.instant.details.air_temperature,
            icon: resolve_weather_icon(entry.data.next_1_hours.as_ref().and_then(|summary| summary.summary.symbol_code.as_deref()).unwrap_or("clearsky_day")),
        })
        .collect();

    Ok(WeatherSnapshot {
        description: format!("Nå: {temperature}°C"),
        icon: resolve_weather_icon(symbol),
        current_temperature_c: temperature,
        hourly,
    })
}

pub fn resolve_weather_icon(symbol_code: &str) -> String {
    let icons = std::collections::HashMap::from([
        ("clearsky_day", "☀️"),
        ("clearsky_night", "🌙"),
        ("fair_day", "🌤️"),
        ("fair_night", "🌤️"),
        ("partlycloudy_day", "⛅"),
        ("partlycloudy_night", "⛅"),
        ("cloudy", "☁️"),
        ("fog", "🌫️"),
        ("lightrain", "🌦️"),
        ("rain", "🌧️"),
        ("heavyrain", "🌧️"),
        ("rainshowers_day", "🌦️"),
        ("rainshowers_night", "🌦️"),
        ("heavyrainshowers_day", "⛈️"),
        ("heavyrainshowers_night", "⛈️"),
        ("lightsnow", "🌨️"),
        ("snow", "❄️"),
        ("heavysnow", "❄️"),
        ("sleet", "🌧️"),
        ("thunderstorms", "⛈️"),
    ]);

    icons.get(symbol_code).copied().unwrap_or("🌤️").to_string()
}

fn google_oauth_token_request(
    state: &ApplicationState,
    code: &str,
    code_verifier: &str,
) -> reqwest::Result<reqwest::Request> {
    state.http_client.post("https://oauth2.googleapis.com/token").form(&[
        ("code", code),
        ("client_id", state.config.google_client_id.as_str()),
        ("client_secret", state.config.google_client_secret.as_str()),
        ("redirect_uri", state.config.google_redirect_uri.as_str()),
        ("grant_type", "authorization_code"),
        ("code_verifier", code_verifier),
    ]).build()
}

async fn exchange_google_code_for_token(
    state: &ApplicationState,
    code: &str,
    code_verifier: &str,
) -> Result<OAuthToken, (StatusCode, String)> {
    if !state.config.has_google_oauth_config() {
        error!("Google OAuth tokens are not configured on the server.");
        return Err((StatusCode::BAD_REQUEST, "Google OAuth is not configured on the server.".to_string()));
    }

    let exchange_failed = |reason: &'static str| {
        error!("Google OAuth token exchange failed: {reason}.");
        (
            StatusCode::BAD_GATEWAY,
            "Google OAuth token exchange failed. Start authorization again.".to_string(),
        )
    };
    let request = google_oauth_token_request(state, code, code_verifier)
        .map_err(|_| exchange_failed("could not build the request"))?;
    let response = state.http_client.execute(request).await
        .map_err(|_| exchange_failed("could not send the request"))?;

    if !response.status().is_success() {
        return Err(exchange_failed("the token endpoint returned a non-success status"));
    }

    let oauth_response: OAuthExchangeResponse = response.json().await
        .map_err(|_| exchange_failed("could not parse the response"))?;

    let expires_in = oauth_response.expires_in.unwrap_or(3600);
    Ok(OAuthToken {
        access_token: oauth_response.access_token,
        refresh_token: oauth_response.refresh_token,
        token_type: oauth_response.token_type,
        expires_at_unix: now_unix_seconds().saturating_add(expires_in),
    })
}

enum RefreshTokenError {
    ReauthorizationRequired(String),
    Failed(String),
}

#[derive(Deserialize)]
struct GoogleOAuthErrorResponse {
    error: String,
}

fn is_invalid_grant_response(body: &str) -> bool {
    serde_json::from_str::<GoogleOAuthErrorResponse>(body)
        .is_ok_and(|response| response.error == "invalid_grant")
}

async fn refresh_google_access_token(state: &ApplicationState, refresh_token: &str) -> Result<OAuthToken, RefreshTokenError> {
    let client_id = state.config.google_client_id.clone();
    let client_secret = state.config.google_client_secret.clone();

    if !state.config.has_google_oauth_config() {
        error!("Google OAuth tokens are not configured on the server.");
        return Err(RefreshTokenError::Failed("Google OAuth is not configured on the server.".to_string()));
    }

    let payload = vec![
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];

    let response = state.http_client
        .post("https://oauth2.googleapis.com/token")
        .form(&payload)
        .send()
        .await
        .map_err(|error| RefreshTokenError::Failed(format!("token refresh failed: {error}")))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let reason = format!("token refresh returned {status}: {body}");
        return Err(if is_invalid_grant_response(&body) {
            RefreshTokenError::ReauthorizationRequired(reason)
        } else {
            RefreshTokenError::Failed(reason)
        });
    }

    let oauth_response: OAuthExchangeResponse = response.json().await.map_err(|error| {
        RefreshTokenError::Failed(format!("refresh response could not be parsed: {error}"))
    })?;

    Ok(OAuthToken {
        access_token: oauth_response.access_token,
        refresh_token: Some(refresh_token.to_string()),
        token_type: oauth_response.token_type,
        expires_at_unix: now_unix_seconds().saturating_add(oauth_response.expires_in.unwrap_or(3600)),
    })
}

fn now_unix_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn is_cache_fresh(cached_at_unix: u64, ttl_seconds: u64) -> bool {
    now_unix_seconds().saturating_sub(cached_at_unix) < ttl_seconds
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dashboard_fixture() -> DashboardResponse {
        serde_json::from_str(include_str!("../test-data/dashboard-response.json")).unwrap()
    }

    async fn dashboard_test_state(
        barrier: Option<Arc<tokio::sync::Barrier>>,
    ) -> (ApplicationState, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(move || {
            let barrier = barrier.clone();
            async move {
                if let Some(barrier) = barrier {
                    barrier.wait().await;
                }
                StatusCode::BAD_GATEWAY
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = ApplicationState {
            config: Arc::new(AppConfig {
                weather_latitude: 58.0,
                weather_longitude: 8.0,
                calendar_id: "test".to_string(),
                google_client_id: String::new(),
                google_client_secret: String::new(),
                google_redirect_uri: String::new(),
                google_token_file: PathBuf::new(),
                slideshow_directory: String::new(),
                slideshow_interval_seconds: 30,
                dev_mode: false,
            }),
            http_client: reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(proxy_url).unwrap())
                .build().unwrap(),
            weather_cache: Arc::new(Mutex::new(None)),
            calendar_cache: Arc::new(Mutex::new(None)),
            oauth_tokens: Arc::new(Mutex::new(Some(OAuthToken {
                access_token: "test".to_string(),
                refresh_token: None,
                token_type: "Bearer".to_string(),
                expires_at_unix: u64::MAX,
            }))),
            oauth_states: Arc::new(Mutex::new(HashMap::new())),
        };
        (state, server)
    }

    #[tokio::test]
    async fn dashboard_returns_each_healthy_section_when_the_other_fails() {
        for weather_is_healthy in [true, false] {
            let (state, server) = dashboard_test_state(None).await;
            let fixture = dashboard_fixture();
            if weather_is_healthy {
                *state.weather_cache.lock().await = Some(WeatherCache {
                    cached_at_unix: now_unix_seconds(),
                    payload: fixture.weather.clone().unwrap(),
                });
                // Token refresh failures must not prevent weather from being returned.
                let mut tokens = state.oauth_tokens.lock().await;
                let token = tokens.as_mut().unwrap();
                token.refresh_token = Some("refresh".to_string());
                token.expires_at_unix = 0;
            } else {
                *state.calendar_cache.lock().await = Some(CalendarCache {
                    cached_at_unix: now_unix_seconds(),
                    payload: fixture.calendar.clone().unwrap(),
                });
            }

            let Json(response) = get_dashboard(State(state)).await.unwrap();
            let json = serde_json::to_value(response).unwrap();
            let expected = serde_json::to_value(fixture).unwrap();
            let (healthy, failed) = if weather_is_healthy { ("weather", "calendar") } else { ("calendar", "weather") };
            assert_eq!(json[healthy], expected[healthy]);
            assert_eq!(json[format!("{healthy}_status")], "fresh");
            assert!(json[failed].is_null());
            assert_eq!(json[format!("{failed}_status")], "unavailable");
            server.abort();
        }
    }

    #[tokio::test]
    async fn dashboard_fetches_both_upstreams_concurrently_and_survives_both_failures() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let (state, server) = dashboard_test_state(Some(barrier)).await;
        let Json(response) = tokio::time::timeout(
            std::time::Duration::from_secs(2), get_dashboard(State(state)),
        ).await.expect("Both upstream requests must run concurrently").unwrap();
        assert!(response.weather.is_none());
        assert!(response.calendar.is_none());
        assert_eq!(response.weather_status, DashboardDataStatus::Unavailable);
        assert_eq!(response.calendar_status, DashboardDataStatus::Unavailable);
        server.abort();
    }

    #[tokio::test]
    async fn dashboard_reuses_expired_caches_without_marking_them_fresh() {
        let (state, server) = dashboard_test_state(None).await;
        let fixture = dashboard_fixture();
        *state.weather_cache.lock().await = Some(WeatherCache {
            cached_at_unix: 1,
            payload: fixture.weather.clone().unwrap(),
        });
        *state.calendar_cache.lock().await = Some(CalendarCache {
            cached_at_unix: 1,
            payload: fixture.calendar.clone().unwrap(),
        });
        for _ in 0..2 {
            let Json(response) = get_dashboard(State(state.clone())).await.unwrap();
            assert_eq!(response.weather_status, DashboardDataStatus::Stale);
            assert_eq!(response.calendar_status, DashboardDataStatus::Stale);
            let json = serde_json::to_value(response).unwrap();
            let expected = serde_json::to_value(&fixture).unwrap();
            assert_eq!(json["weather"], expected["weather"]);
            assert_eq!(json["calendar"], expected["calendar"]);
            assert_eq!(state.weather_cache.lock().await.as_ref().unwrap().cached_at_unix, 1);
            assert_eq!(state.calendar_cache.lock().await.as_ref().unwrap().cached_at_unix, 1);
        }
        server.abort();
    }

    #[tokio::test]
    async fn dashboard_preserves_calendar_authorization_prompt() {
        let (state, server) = dashboard_test_state(None).await;
        *state.oauth_tokens.lock().await = None;
        let Json(response) = get_dashboard(State(state)).await.unwrap();
        assert!(response.calendar.unwrap().auth_required);
        assert_eq!(response.calendar_status, DashboardDataStatus::Fresh);
        assert_eq!(response.weather_status, DashboardDataStatus::Unavailable);
        server.abort();
    }

    #[tokio::test]
    async fn expired_oauth_token_without_refresh_token_requires_authorization() {
        let directory = env::temp_dir().join(format!("infoscreen-refresh-test-{}-{}", std::process::id(), now_unix_seconds()));
        let path = directory.join("token.json");
        let token = OAuthToken {
            access_token: "expired".to_string(),
            refresh_token: None,
            token_type: "Bearer".to_string(),
            expires_at_unix: 0,
        };
        let (mut state, server) = dashboard_test_state(None).await;
        Arc::make_mut(&mut state.config).google_token_file = path.clone();
        save_oauth_token(&path, &token).unwrap();
        *state.oauth_tokens.lock().await = Some(token);

        let calendar = fetch_calendar_aggregation(&state).await.unwrap();
        assert!(calendar.auth_required);
        assert!(state.oauth_tokens.lock().await.is_none());
        assert!(!path.exists());

        fs::remove_dir_all(&directory).unwrap();
        server.abort();
    }

    #[test]
    fn only_invalid_grant_refresh_errors_require_reauthorization() {
        assert!(is_invalid_grant_response(r#"{"error":"invalid_grant"}"#));
        assert!(!is_invalid_grant_response(r#"{"error":"temporarily_unavailable"}"#));
        assert!(!is_invalid_grant_response("not json"));
    }

    #[tokio::test]
    async fn dashboard_section_prefers_success_and_bounds_hanging_fetches() {
        let (payload, status) = fetch_dashboard_section(async { Ok(2) }, Some(1), "Test").await;
        assert_eq!(payload, Some(2));
        assert_eq!(status, DashboardDataStatus::Fresh);

        let ((cached, cached_status), (missing, missing_status)) = tokio::join!(
            fetch_dashboard_section(std::future::pending::<Result<i32, String>>(), Some(1), "Test"),
            fetch_dashboard_section(std::future::pending::<Result<i32, String>>(), None, "Test"),
        );
        assert_eq!(cached, Some(1));
        assert_eq!(cached_status, DashboardDataStatus::Stale);
        assert_eq!(missing, None);
        assert_eq!(missing_status, DashboardDataStatus::Unavailable);
    }

    async fn google_oauth_test_state() -> (ApplicationState, tokio::task::JoinHandle<()>) {
        let (mut state, server) = dashboard_test_state(None).await;
        let config = Arc::make_mut(&mut state.config);
        config.google_client_id = "test-client".to_string();
        config.google_client_secret = "test-secret".to_string();
        config.google_redirect_uri = "http://localhost:8080/oauth/callback".to_string();
        (state, server)
    }

    fn google_oauth_cookie_pair(headers: &HeaderMap) -> &str {
        headers[header::SET_COOKIE].to_str().unwrap().split_once(';').unwrap().0
    }

    fn google_oauth_cookie_headers(cookie: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("other=value; {cookie}")).unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn google_oauth_pairs_the_authorization_challenge_with_the_token_request_verifier() {
        let (mut state, server) = google_oauth_test_state().await;
        let redirect_uri = "http://localhost:8080/oauth/callback?source=kiosk&name=screen%20one";
        Arc::make_mut(&mut state.config).google_redirect_uri = redirect_uri.to_string();

        let (headers, Json(config)) = get_google_oauth_config(State(state.clone())).await.unwrap();
        let url = reqwest::Url::parse(&config.authorization_url).unwrap();
        assert_eq!(url.origin().ascii_serialization(), "https://accounts.google.com");
        assert_eq!(url.path(), "/o/oauth2/v2/auth");

        let code_verifier = state.take_google_oauth_attempt(
            &config.state, &google_oauth_cookie_headers(google_oauth_cookie_pair(&headers)),
        ).await.unwrap().code_verifier;
        assert_eq!(URL_SAFE_NO_PAD.decode(&code_verifier).unwrap().len(), 32);
        assert!(!serde_json::to_string(&config).unwrap().contains(&code_verifier));
        assert!(!headers[header::SET_COOKIE].to_str().unwrap().contains(&code_verifier));

        let request = google_oauth_token_request(&state, "test-code", &code_verifier).unwrap();
        assert!(request.url().query().is_none());
        let mut form_url = request.url().clone();
        let body = request.body().unwrap().as_bytes().unwrap();
        form_url.set_query(Some(std::str::from_utf8(body).unwrap()));
        let form: HashMap<_, _> = form_url.query_pairs().collect();
        assert_eq!(form["code"], "test-code");
        assert_eq!(form["client_secret"], state.config.google_client_secret);
        assert_eq!(form["code_verifier"], code_verifier);
        assert_eq!(form["redirect_uri"], redirect_uri);
        assert_eq!(form["grant_type"], "authorization_code");
        let code_challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, form["code_verifier"].as_bytes()).as_ref());

        let expected = [
            ("client_id", "test-client"),
            ("redirect_uri", redirect_uri),
            ("response_type", "code"),
            ("scope", "https://www.googleapis.com/auth/calendar.readonly"),
            ("state", config.state.as_str()),
            ("code_challenge", code_challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("include_granted_scopes", "true"),
        ];
        assert_eq!(url.query_pairs().count(), expected.len());
        let params: HashMap<_, _> = url.query_pairs().collect();
        for (name, value) in expected {
            assert_eq!(params.get(name).map(|value| value.as_ref()), Some(value), "{name}");
        }
        server.abort();
    }

    #[tokio::test]
    async fn google_oauth_config_rejects_insecure_redirect_uris_before_issuing_state() {
        let (mut state, server) = google_oauth_test_state().await;
        for redirect_uri in [
            "http://example.com/oauth/callback",
            "http://localhost.example.com/oauth/callback",
            "urn:ietf:wg:oauth:2.0:oob",
            "https://user@example.com/oauth/callback",
            "https://example.com/oauth/callback#fragment",
        ] {
            Arc::make_mut(&mut state.config).google_redirect_uri = redirect_uri.to_string();
            let (status, message) = get_google_oauth_config(State(state.clone())).await.unwrap_err();
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(message.contains("GOOGLE_REDIRECT_URI"));
            assert!(state.oauth_states.lock().await.is_empty());
        }
        server.abort();
    }

    #[tokio::test]
    async fn google_oauth_config_keeps_overlapping_browser_attempts_independent() {
        let (mut state, server) = google_oauth_test_state().await;
        let expected_lifetime = std::time::Duration::from_secs(30 * 60);
        let before = Instant::now();
        let (first_headers, Json(first)) = get_google_oauth_config(State(state.clone())).await.unwrap();
        let first_cookie = google_oauth_cookie_pair(&first_headers);
        assert_eq!(first_headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            first_headers[header::SET_COOKIE],
            format!("{first_cookie}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}", expected_lifetime.as_secs()),
        );
        assert_eq!(first.state.len(), 64);
        assert!(first.state.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let expires_at = state.oauth_states.lock().await[&first.state].expires_at;
        assert!(expires_at >= before + expected_lifetime);
        assert!(expires_at <= Instant::now() + expected_lifetime);

        let (second_headers, Json(second)) = get_google_oauth_config(State(state.clone())).await.unwrap();
        let second_cookie = google_oauth_cookie_pair(&second_headers);
        let (first_name, first_binding) = first_cookie.split_once('=').unwrap();
        let (second_name, second_binding) = second_cookie.split_once('=').unwrap();
        assert_ne!(first.state, second.state);
        assert_ne!(first_name, second_name);
        assert!(!serde_json::to_string(&first).unwrap().contains(first_binding));

        for cookie in [second_cookie, &format!("{first_name}={second_binding}")] {
            let wrong_browser = google_oauth_cookie_headers(cookie);
            assert!(state.take_google_oauth_attempt(&first.state, &wrong_browser).await.is_err());
        }

        let browser = google_oauth_cookie_headers(&format!("{first_cookie}; {second_cookie}"));
        let first_attempt = state.take_google_oauth_attempt(&first.state, &browser).await.unwrap();
        let second_attempt = state.take_google_oauth_attempt(&second.state, &browser).await.unwrap();
        assert_ne!(first_attempt.code_verifier, second_attempt.code_verifier);

        Arc::make_mut(&mut state.config).google_redirect_uri = "https://example.com/oauth/callback".to_string();
        let (headers, _) = get_google_oauth_config(State(state.clone())).await.unwrap();
        assert!(headers[header::SET_COOKIE].to_str().unwrap().ends_with("; Secure"));
        server.abort();
    }

    #[tokio::test]
    async fn google_oauth_state_ignores_unrelated_non_ascii_cookies() {
        let (state, server) = google_oauth_test_state().await;
        let (headers, Json(config)) = get_google_oauth_config(State(state.clone())).await.unwrap();
        let cookie_pair = google_oauth_cookie_pair(&headers);
        let mut browser = HeaderMap::new();
        browser.append(
            header::COOKIE,
            HeaderValue::from_bytes(format!("label=caf\u{e9}; {cookie_pair}").as_bytes()).unwrap(),
        );
        browser.append(header::COOKIE, HeaderValue::from_bytes(b"name=caf\xc3\xa9").unwrap());

        state.take_google_oauth_attempt(&config.state, &browser).await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn google_oauth_state_rejects_missing_unknown_expired_and_replayed_values() {
        let (state, server) = google_oauth_test_state().await;
        let (headers, Json(config)) = get_google_oauth_config(State(state.clone())).await.unwrap();
        let cookie_pair = google_oauth_cookie_pair(&headers);
        let cookie = google_oauth_cookie_headers(cookie_pair);
        for returned_state in ["", "incorrect-state"] {
            assert!(state.take_google_oauth_attempt(returned_state, &cookie).await.is_err());
            assert!(state.oauth_states.lock().await.contains_key(&config.state));
        }
        let mut duplicate_cookie = cookie.clone();
        duplicate_cookie.append(
            header::COOKIE,
            HeaderValue::from_bytes(format!("label=caf\u{e9}; {cookie_pair}").as_bytes()).unwrap(),
        );
        for (headers, reason) in [
            (HeaderMap::new(), "the browser cookie was missing"),
            (duplicate_cookie, "the browser cookie was duplicated"),
        ] {
            assert_eq!(state.take_google_oauth_attempt(&config.state, &headers).await.err(), Some(reason));
        }
        let unknown_cookie = google_oauth_cookie_headers(&format!("{GOOGLE_OAUTH_STATE_COOKIE_PREFIX}unknown-state=unknown-binding"));
        assert!(state.take_google_oauth_attempt("unknown-state", &unknown_cookie).await.is_err());

        state.oauth_states.lock().await.get_mut(&config.state).unwrap().expires_at = Instant::now();
        assert!(state.take_google_oauth_attempt(&config.state, &cookie).await.is_err());
        assert!(!state.oauth_states.lock().await.contains_key(&config.state));

        let (headers, Json(config)) = get_google_oauth_config(State(state.clone())).await.unwrap();
        let cookie = google_oauth_cookie_headers(google_oauth_cookie_pair(&headers));
        state.take_google_oauth_attempt(&config.state, &cookie).await.unwrap();
        assert!(state.take_google_oauth_attempt(&config.state, &cookie).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn google_oauth_callback_consumes_valid_state_before_processing_codes() {
        let (state, server) = google_oauth_test_state().await;
        let previous_token = serde_json::to_value(&*state.oauth_tokens.lock().await).unwrap();
        let (headers, Json(config)) = get_google_oauth_config(State(state.clone())).await.unwrap();
        let cookie_pair = google_oauth_cookie_pair(&headers);
        let cookie = google_oauth_cookie_headers(cookie_pair);

        for (returned_state, headers) in [
            (None, cookie.clone()),
            (Some(""), cookie.clone()),
            (Some("incorrect-state"), cookie.clone()),
            (Some(config.state.as_str()), HeaderMap::new()),
        ] {
            for error in [None, Some("access_denied".to_string())] {
                let response = google_oauth_callback(
                    State(state.clone()),
                    headers.clone(),
                    Query(GoogleOAuthCallbackQuery {
                        code: Some("untrusted-code".to_string()),
                        error,
                        state: returned_state.map(str::to_string),
                    }),
                ).await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
                assert!(!response.headers().contains_key(header::SET_COOKIE));
                let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
                let message = std::str::from_utf8(&body).unwrap();
                assert!(message.contains("Invalid or expired Google OAuth state"));
                assert!(message.contains("href=\"/\""));
            }
        }

        let response = google_oauth_callback(
            State(state.clone()),
            cookie.clone(),
            Query(GoogleOAuthCallbackQuery {
                code: None,
                error: Some("access_denied".to_string()),
                state: Some(config.state.clone()),
            }),
        ).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let cookie_name = cookie_pair.split_once('=').unwrap().0;
        assert_eq!(
            response.headers()[header::SET_COOKIE],
            format!("{cookie_name}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"),
        );
        let message = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(message, "Google OAuth denied: access_denied");
        let response = google_oauth_callback(
            State(state.clone()),
            cookie,
            Query(GoogleOAuthCallbackQuery {
                code: Some("replayed-code".to_string()),
                error: None,
                state: Some(config.state),
            }),
        ).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("Google OAuth state"));

        let (headers, Json(config)) = get_google_oauth_config(State(state.clone())).await.unwrap();
        let response = google_oauth_callback(
            State(state.clone()),
            google_oauth_cookie_headers(google_oauth_cookie_pair(&headers)),
            Query(GoogleOAuthCallbackQuery {
                code: Some("test-code".to_string()),
                error: None,
                state: Some(config.state.clone()),
            }),
        ).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("token exchange"));
        assert!(!state.oauth_states.lock().await.contains_key(&config.state));
        assert_eq!(serde_json::to_value(&*state.oauth_tokens.lock().await).unwrap(), previous_token);
        server.abort();
    }

    #[test]
    fn oauth_token_is_persisted_and_reloaded_with_owner_only_permissions() {
        let directory = env::temp_dir().join(format!("infoscreen-token-test-{}-{}", std::process::id(), now_unix_seconds()));
        let path = directory.join("nested").join("token.json");
        assert!(load_oauth_token(&path).is_none());

        let token = OAuthToken {
            access_token: "access".to_string(),
            refresh_token: Some("refresh".to_string()),
            token_type: "Bearer".to_string(),
            expires_at_unix: 42,
        };
        save_oauth_token(&path, &token).unwrap();
        save_oauth_token(&path, &token).unwrap();

        let loaded = load_oauth_token(&path).unwrap();
        assert_eq!(loaded.access_token, "access");
        assert_eq!(loaded.refresh_token.as_deref(), Some("refresh"));
        assert_eq!(loaded.expires_at_unix, 42);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }

        for invalid in [
            "not json",
            "{}",
            r#"{"refresh_token":"refresh"}"#,
            r#"{"access_token":"","token_type":"Bearer","expires_at_unix":42}"#,
            r#"{"access_token":"access","token_type":" ","expires_at_unix":42}"#,
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(load_oauth_token(&path).is_none());
            assert!(!path.exists());

            save_oauth_token(&path, &token).unwrap();
            let replacement = load_oauth_token(&path).unwrap();
            assert_eq!(replacement.access_token, token.access_token);
            assert_eq!(replacement.refresh_token, token.refresh_token);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            }
        }

        fs::remove_dir_all(&directory).unwrap();
    }

    #[tokio::test]
    async fn oauth_token_persistence_failure_preserves_existing_state() {
        let directory = env::temp_dir().join(format!("infoscreen-token-failure-test-{}-{}", std::process::id(), now_unix_seconds()));
        fs::create_dir_all(&directory).unwrap();
        let blocked_parent = directory.join("not-a-directory");
        fs::write(&blocked_parent, "blocked").unwrap();
        let (mut state, server) = dashboard_test_state(None).await;
        let token = OAuthToken {
            access_token: "new-access".to_string(),
            refresh_token: Some("new-refresh".to_string()),
            token_type: "Bearer".to_string(),
            expires_at_unix: 42,
        };

        for path in [blocked_parent.join("token.json"), directory.clone()] {
            Arc::make_mut(&mut state.config).google_token_file = path;
            for previous_token in [None, Some(token.clone())] {
                *state.oauth_tokens.lock().await = previous_token.clone();
                let replacement = OAuthToken { access_token: "replacement".to_string(), ..token.clone() };
                let (status, message) = state.set_oauth_token(replacement).await.unwrap_err();
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert!(message.contains("Unable to persist Google OAuth credentials"));
                assert!(message.contains("GOOGLE_TOKEN_FILE"));
                assert_eq!(
                    serde_json::to_value(&*state.oauth_tokens.lock().await).unwrap(),
                    serde_json::to_value(&previous_token).unwrap(),
                );
            }
        }

        fs::remove_dir_all(&directory).unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn setting_oauth_token_persists_before_updating_state() {
        let directory = env::temp_dir().join(format!("infoscreen-token-state-test-{}-{}", std::process::id(), now_unix_seconds()));
        let path = directory.join("token.json");
        let (mut state, server) = dashboard_test_state(None).await;
        Arc::make_mut(&mut state.config).google_token_file = path.clone();
        let token = OAuthToken {
            access_token: "new-access".to_string(),
            refresh_token: Some("new-refresh".to_string()),
            token_type: "Bearer".to_string(),
            expires_at_unix: 42,
        };

        state.set_oauth_token(token.clone()).await.unwrap();
        let expected = serde_json::to_value(&token).unwrap();
        assert_eq!(serde_json::to_value(load_oauth_token(&path).unwrap()).unwrap(), expected);
        assert_eq!(serde_json::to_value(&*state.oauth_tokens.lock().await).unwrap(), expected);

        fs::remove_dir_all(&directory).unwrap();
        server.abort();
    }

    #[test]
    fn google_token_file_uses_configured_path_or_default() {
        assert_eq!(
            AppConfig::google_token_file(Ok("/tmp/custom-token.json".to_string())),
            PathBuf::from("/tmp/custom-token.json"),
        );
        for value in [
            Ok(String::new()),
            Ok("  ".to_string()),
            Err(env::VarError::NotPresent),
        ] {
            assert_eq!(
                AppConfig::google_token_file(value),
                PathBuf::from(DEFAULT_GOOGLE_TOKEN_FILE),
            );
        }
    }

    #[tokio::test]
    async fn clearing_oauth_token_preserves_replacement_credentials() {
        let directory = env::temp_dir().join(format!(
            "infoscreen-token-clear-replacement-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let path = directory.join("token.json");
        let (mut state, server) = dashboard_test_state(None).await;
        Arc::make_mut(&mut state.config).google_token_file = path.clone();
        let rejected = OAuthToken {
            access_token: "rejected-access".to_string(),
            refresh_token: Some("rejected-refresh".to_string()),
            token_type: "Bearer".to_string(),
            expires_at_unix: 0,
        };

        for replacement in [
            OAuthToken { access_token: "replacement-access".to_string(), ..rejected.clone() },
            OAuthToken { refresh_token: Some("replacement-refresh".to_string()), ..rejected.clone() },
            OAuthToken { refresh_token: None, ..rejected.clone() },
        ] {
            state.set_oauth_token(replacement.clone()).await.unwrap();
            let persisted = fs::read(&path).unwrap();

            state.clear_oauth_token(&rejected).await;

            assert_eq!(
                serde_json::to_value(&*state.oauth_tokens.lock().await).unwrap(),
                serde_json::to_value(&replacement).unwrap(),
            );
            assert_eq!(fs::read(&path).unwrap(), persisted);
        }

        fs::remove_dir_all(&directory).unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn clearing_oauth_token_removes_matching_credentials_even_if_file_is_missing() {
        let directory = env::temp_dir().join(format!(
            "infoscreen-token-clear-matching-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let path = directory.join("token.json");
        let (mut state, server) = dashboard_test_state(None).await;
        Arc::make_mut(&mut state.config).google_token_file = path.clone();
        let token = OAuthToken {
            access_token: "rejected-access".to_string(),
            refresh_token: Some("rejected-refresh".to_string()),
            token_type: "Bearer".to_string(),
            expires_at_unix: 0,
        };

        for file_exists in [true, false] {
            state.set_oauth_token(token.clone()).await.unwrap();
            if !file_exists {
                fs::remove_file(&path).unwrap();
            }

            state.clear_oauth_token(&token).await;

            assert!(state.oauth_tokens.lock().await.is_none());
            assert!(!path.exists());
        }

        fs::remove_dir_all(&directory).unwrap();
        server.abort();
    }

    #[test]
    fn weather_coordinates_use_defaults_only_when_unset() {
        for (name, default, limit) in [
            ("WEATHER_LATITUDE", 58.14574000943632, 90.0),
            ("WEATHER_LONGITUDE", 8.06137337891726, 180.0),
        ] {
            assert_eq!(
                AppConfig::weather_coordinate(name, Err(env::VarError::NotPresent), default, limit).unwrap(),
                default,
            );
            assert!(AppConfig::weather_coordinate(
                name, Err(env::VarError::NotUnicode(std::ffi::OsString::new())), default, limit,
            ).is_err());
        }
    }

    #[test]
    fn weather_coordinates_accept_numbers_and_inclusive_bounds() {
        for (name, limit) in [("WEATHER_LATITUDE", 90.0), ("WEATHER_LONGITUDE", 180.0)] {
            for coordinate in [-limit, -8.5, 0.0, 58.14574000943632, limit] {
                assert_eq!(
                    AppConfig::weather_coordinate(name, Ok(coordinate.to_string()), 0.0, limit).unwrap(),
                    coordinate,
                );
            }
            assert_eq!(
                AppConfig::weather_coordinate(name, Ok(" 8.5 ".to_string()), 0.0, limit).unwrap(),
                8.5,
            );
        }
    }

    #[test]
    fn weather_coordinates_reject_invalid_values_with_clear_errors() {
        for (name, limit) in [("WEATHER_LATITUDE", 90.0), ("WEATHER_LONGITUDE", 180.0)] {
            for value in ["", " ", "invalid", "NaN", "inf", "-inf", "1e999", "181", "-181"] {
                let error = AppConfig::weather_coordinate(name, Ok(value.to_string()), 0.0, limit).unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
                assert_eq!(
                    error.to_string(),
                    format!("{name} must be a finite number between -{limit} and {limit}"),
                );
            }
        }
        for value in ["90.1", "-90.1"] {
            assert!(AppConfig::weather_coordinate("WEATHER_LATITUDE", Ok(value.to_string()), 0.0, 90.0).is_err());
        }
    }

    fn event(title: &str, start: GoogleEventTime, end: GoogleEventTime) -> GoogleCalendarItem {
        GoogleCalendarItem {
            summary: Some(title.to_string()),
            start,
            end: Some(end),
        }
    }

    fn all_day(date: &str) -> GoogleEventTime {
        GoogleEventTime {
            date: Some(date.to_string()),
            date_time: None,
        }
    }

    fn timed(date_time: &str) -> GoogleEventTime {
        GoogleEventTime {
            date: None,
            date_time: Some(date_time.to_string()),
        }
    }

    #[test]
    fn rebases_fixture_forecast_dates_without_changing_hourly_data() {
        let original: DashboardResponse =
            serde_json::from_str(include_str!("../test-data/dashboard-response.json")).unwrap();
        let mut rebased = original.clone();
        let target_date = NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();

        rebase_hourly_forecast_dates(rebased.weather.as_mut().unwrap(), target_date).unwrap();

        let original_hourly = &original.weather.as_ref().unwrap().hourly;
        let rebased_hourly = &rebased.weather.as_ref().unwrap().hourly;
        assert_eq!(rebased_hourly.len(), 48);
        assert_eq!(
            DateTime::parse_from_rfc3339(&rebased_hourly[0].time)
                .unwrap()
                .date_naive(),
            target_date
        );
        for (original, rebased) in original_hourly.iter().zip(rebased_hourly) {
            assert_eq!(original.temperature_c, rebased.temperature_c);
            assert_eq!(original.icon, rebased.icon);
        }
        for pair in rebased_hourly.windows(2) {
            let previous = DateTime::parse_from_rfc3339(&pair[0].time).unwrap();
            let next = DateTime::parse_from_rfc3339(&pair[1].time).unwrap();
            assert_eq!(next - previous, chrono::Duration::hours(1));
        }
    }

    #[test]
    fn rebases_offset_forecasts_across_utc_midnight() {
        let mut weather = dashboard_fixture().weather.unwrap();
        weather.hourly.truncate(2);
        weather.hourly[0].time = "2026-09-23T01:00:00+02:00".to_string();
        weather.hourly[1].time = "2026-09-23T02:00:00+02:00".to_string();
        let target_date = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();

        rebase_hourly_forecast_dates(&mut weather, target_date).unwrap();

        let times = weather.hourly.iter().map(|hour| hour.time.as_str()).collect::<Vec<_>>();
        assert_eq!(times, ["2024-02-29T23:00:00Z", "2024-03-01T00:00:00Z"]);
    }

    #[test]
    fn rejects_malformed_hourly_forecast_times() {
        let target_date = NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();
        for (index, expected_context) in [
            (0, "Invalid hourly forecast time 'not-a-timestamp'"),
            (1, "Invalid hourly forecast time at index 1 ('not-a-timestamp')"),
        ] {
            let mut weather = dashboard_fixture().weather.unwrap();
            weather.hourly[index].time = "not-a-timestamp".to_string();

            let error = rebase_hourly_forecast_dates(&mut weather, target_date).unwrap_err();

            assert!(error.starts_with(expected_context), "{error}");
        }
    }

    #[test]
    fn accepts_only_browser_safe_slideshow_image_types() {
        assert_eq!(slideshow_content_type("photo.JPG"), Some("image/jpeg"));
        assert_eq!(slideshow_content_type("photo.webp"), Some("image/webp"));
        assert_eq!(slideshow_content_type("photo.svg"), None);
        assert_eq!(slideshow_content_type("photo.txt"), None);
    }

    #[test]
    fn accepts_only_paths_within_the_slideshow_directory() {
        let directory = FilePath::new("/srv/slideshow");

        assert!(slideshow_path_is_within(directory, FilePath::new("/srv/slideshow/photo.jpg")));
        assert!(!slideshow_path_is_within(directory, FilePath::new("/srv/slideshow-backup/photo.jpg")));
        assert!(!slideshow_path_is_within(directory, FilePath::new("/etc/passwd")));
    }

    #[tokio::test]
    async fn slideshow_distinguishes_missing_directory_from_file() {
        let directory = env::temp_dir().join(format!(
            "infoscreen-slideshow-path-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        fs::create_dir(&directory).unwrap();
        let file = directory.join("not-a-directory");
        fs::write(&file, b"file").unwrap();

        let missing = slideshow_files(&directory.join("missing")).await;
        let misconfigured = slideshow_files(&file).await;

        fs::remove_file(&file).unwrap();
        fs::remove_dir(&directory).unwrap();
        assert!(missing.unwrap().is_empty());
        assert_eq!(misconfigured.unwrap_err().0, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slideshow_files_sort_supported_images_and_ignore_symlinks() {
        use std::os::unix::fs::symlink;

        let directory = env::temp_dir().join(format!(
            "infoscreen-slideshow-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let slideshow_directory = directory.join("slideshow");
        let outside_image = directory.join("outside.jpg");
        fs::create_dir_all(&slideshow_directory).unwrap();
        fs::write(slideshow_directory.join("B.JPG"), b"image").unwrap();
        fs::write(slideshow_directory.join("a.png"), b"image").unwrap();
        fs::write(slideshow_directory.join("ignored.txt"), b"text").unwrap();
        fs::create_dir(slideshow_directory.join("nested.jpg")).unwrap();
        fs::write(&outside_image, b"outside").unwrap();
        symlink(&outside_image, slideshow_directory.join("linked.jpg")).unwrap();

        let files = slideshow_files(&slideshow_directory).await.unwrap();
        let filenames = files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert_eq!(filenames, vec!["a.png", "B.JPG"]);

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn displays_events_on_every_day_they_span() {
        let display_start = NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
        let days = build_calendar_days(
            vec![
                event("Holiday", all_day("2026-09-22"), all_day("2026-09-26")),
                event(
                    "Overnight",
                    timed("2026-09-23T23:00:00+02:00"),
                    timed("2026-09-24T01:00:00+02:00"),
                ),
            ],
            display_start,
        );

        assert_eq!(
            days.iter()
                .map(|day| day.events.iter().map(|event| event.title.as_str()).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            vec![
                vec!["Holiday", "Overnight"],
                vec!["Holiday", "Overnight"],
                vec!["Holiday"],
                vec![],
                vec![],
                vec![],
                vec![],
            ]
        );
    }

    #[test]
    fn clips_calendar_events_to_the_display_week() {
        let display_start = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        let days = build_calendar_days(
            vec![
                event("Before window", all_day("2026-12-27"), all_day("2026-12-28")),
                event("Spans window end", all_day("2027-01-03"), all_day("2027-01-06")),
                event("After window", all_day("2027-01-04"), all_day("2027-01-05")),
            ],
            display_start,
        );

        assert_eq!(days.len(), 7);
        assert_eq!(days[0].date, "2026-12-28");
        assert!(days[..6].iter().all(|day| day.events.is_empty()));
        assert_eq!(days[6].date, "2027-01-03");
        assert_eq!(days[6].events.len(), 1);
        assert_eq!(days[6].events[0].title, "Spans window end");
    }

    #[test]
    fn skips_calendar_events_without_valid_starts() {
        let response: GoogleCalendarApiResponse = serde_json::from_str(
            r#"{"items":[
                {"summary":"Missing start"},
                {"summary":"Invalid start","start":{"dateTime":"not-a-timestamp"}},
                {"start":{"date":"2026-09-23"}}
            ]}"#,
        )
        .unwrap();
        let display_start = NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();

        let days = build_calendar_days(response.items, display_start);

        assert_eq!(days[0].events.len(), 1);
        let event = &days[0].events[0];
        assert_eq!(event.title, "Untitled event");
        assert_eq!(event.start, "2026-09-23");
        assert_eq!(event.end, None);
        assert!(days[1..].iter().all(|day| day.events.is_empty()));
    }

    #[test]
    fn treats_google_end_dates_and_midnight_as_exclusive() {
        let display_start = NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
        let days = build_calendar_days(
            vec![
                event("All day", all_day("2026-09-23"), all_day("2026-09-24")),
                event(
                    "Until midnight",
                    timed("2026-09-23T20:00:00+02:00"),
                    timed("2026-09-24T00:00:00+02:00"),
                ),
            ],
            display_start,
        );

        assert_eq!(days[0].events.len(), 2);
        assert!(days[1].events.is_empty());
    }

    #[test]
    fn assigns_timed_events_by_oslo_date_across_daylight_saving_transition() {
        let display_start = NaiveDate::from_ymd_opt(2026, 10, 24).unwrap();
        let days = build_calendar_days(
            vec![event(
                "DST transition",
                timed("2026-10-24T22:30:00Z"),
                timed("2026-10-25T01:30:00Z"),
            )],
            display_start,
        );

        assert!(days[0].events.is_empty());
        assert_eq!(days[1].events.len(), 1);
        assert_eq!(days[1].events[0].title, "DST transition");
        assert!(days[2..].iter().all(|day| day.events.is_empty()));
    }
}
