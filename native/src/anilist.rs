//! AniList OAuth (authorization code grant) and account helpers.
//!
//! Two flows are supported:
//! 1. local callback (`http://localhost:<port>/...`) — fully automatic;
//! 2. AniList "auth pin" redirect — the user pastes the code or token.
//!
//! Tokens are stored in `anilist.json` next to `theme.json` in the config
//! directory. They are long-lived (about one year) and there is no refresh
//! token, so reconnecting is required after expiry.

use crate::locale::{localized_format, text};
use reqwest::{header, Client, Url};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const AUTHORIZE_URL: &str = "https://anilist.co/api/v2/oauth/authorize";
const TOKEN_URL: &str = "https://anilist.co/api/v2/oauth/token";
const GRAPHQL_URL: &str = "https://graphql.anilist.co";

/// Redirect URL to register in the AniList developer application.
pub const DEFAULT_REDIRECT_URI: &str = "http://localhost:53682/anilist/callback";
/// AniList's special redirect that displays a copyable code/token.
pub const PIN_REDIRECT_URI: &str = "https://anilist.co/api/v2/oauth/pin";
/// Where the user creates an AniList developer application.
pub const DEVELOPER_URL: &str = "https://anilist.co/settings/developer";

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(240);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AniListConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub access_token: String,
}

impl Default for AniListConfig {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_owned(),
            access_token: String::new(),
        }
    }
}

impl AniListConfig {
    pub fn load() -> Self {
        fs::read(config_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_path();
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| {
            localized_format!(
                "Impossible d’encoder la configuration AniList : {error}",
                "Could not encode the AniList configuration: {error}"
            )
        })?;
        crate::theme::write_config_file(&path, &bytes).map_err(|error| {
            localized_format!(
                "Impossible d’écrire la configuration AniList dans {} : {error}. Vérifie que le dossier est accessible en écriture (évite un lancement sandboxé).",
                "Could not write the AniList configuration to {}: {error}. Check that the folder is writable (avoid sandboxed launches).",
                path.display()
            )
        })
    }

    pub fn is_connected(&self) -> bool {
        !self.access_token.trim().is_empty()
    }

    /// Trimmed copy used for requests (the UI keeps the raw text).
    pub fn normalized(&self) -> Self {
        Self {
            client_id: self.client_id.trim().to_owned(),
            client_secret: self.client_secret.trim().to_owned(),
            redirect_uri: self.redirect_uri.trim().to_owned(),
            access_token: self.access_token.trim().to_owned(),
        }
    }
}

fn config_path() -> PathBuf {
    crate::theme::config_path().with_file_name("anilist.json")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Viewer {
    pub id: u64,
    pub name: String,
}

pub struct AuthResult {
    pub config: AniListConfig,
    pub viewer: Viewer,
}

pub type AuthReceiver = Receiver<Result<AuthResult, String>>;

fn build_authorize_url(
    config: &AniListConfig,
    response_type: &str,
    state: Option<&str>,
) -> Result<String, String> {
    let client_id = config.client_id.trim();
    if client_id.is_empty() {
        return Err(text(
            "Renseigne le client ID de ton application AniList",
            "Enter your AniList application client ID",
        )
        .to_owned());
    }
    if !client_id.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(text(
            "Le client ID AniList doit être numérique",
            "The AniList client ID must be numeric",
        )
        .to_owned());
    }
    let redirect = config.redirect_uri.trim();
    if redirect.is_empty() {
        return Err(text(
            "Renseigne l’URL de redirection AniList",
            "Enter the AniList redirect URL",
        )
        .to_owned());
    }
    Url::parse(redirect).map_err(|error| {
        localized_format!(
            "URL de redirection AniList invalide : {error}",
            "Invalid AniList redirect URL: {error}"
        )
    })?;
    // AniList's implicit grant (`response_type=token`) only accepts `client_id`
    // and `response_type=token`; passing `redirect_uri` or `state` causes
    // `unsupported_grant_type` and redirects use the client's registered URL.
    let mut parameters = vec![("client_id", client_id)];
    if response_type != "token" {
        parameters.push(("redirect_uri", redirect));
    }
    parameters.push(("response_type", response_type));
    if response_type != "token" {
        if let Some(state) = state {
            parameters.push(("state", state));
        }
    }
    Url::parse_with_params(AUTHORIZE_URL, &parameters)
        .map(|url| url.to_string())
        .map_err(|error| {
            localized_format!(
                "Impossible de construire l’URL AniList : {error}",
                "Could not build the AniList URL: {error}"
            )
        })
}

/// Build the AniList authorization URL for the code grant.
pub fn authorize_url(config: &AniListConfig) -> Result<String, String> {
    build_authorize_url(config, "code", None)
}

/// Build the implicit-grant URL; the token comes back in the URL fragment of
/// the client's registered redirect URL and is captured by the local bridge.
pub fn implicit_authorize_url(config: &AniListConfig) -> Result<String, String> {
    build_authorize_url(config, "token", None)
}

/// Unpredictable value echoed back through the browser to prove that a
/// callback belongs to a sign-in this process started (CSRF / login injection).
fn random_state_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let mut token = String::with_capacity(32);
    // `RandomState` is seeded from operating-system entropy, so mixing the
    // clock into two independent hashers yields a value an attacker cannot
    // predict without reading this process's memory.
    for salt in [0u128, 1] {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u128(nanos ^ salt);
        hasher.write_u32(std::process::id());
        token.push_str(&format!("{a:016x}", a = hasher.finish()));
    }
    token
}

/// Heuristic: AniList access tokens are JWTs with three dot-separated parts.
pub fn is_access_token(value: &str) -> bool {
    let parts = value.split('.').collect::<Vec<_>>();
    parts.len() == 3 && parts.iter().all(|part| !part.is_empty())
}

/// A running sign-in attempt: the result channel plus a cancellation flag.
pub struct AuthSession {
    pub receiver: AuthReceiver,
    cancel: Arc<AtomicBool>,
}

impl AuthSession {
    /// Ask the worker to stop waiting for the browser callback.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Start the browser flow with the local callback listener.
pub fn spawn_oauth(config: AniListConfig) -> Result<AuthSession, String> {
    let config = config.normalized();
    if config.client_secret.is_empty() {
        return Err(text(
            "Renseigne le client secret de ton application AniList",
            "Enter your AniList application client secret",
        )
        .to_owned());
    }
    let state = random_state_token();
    let auth_url = build_authorize_url(&config, "code", Some(&state))?;
    let (sender, receiver) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = Arc::clone(&cancel);
    std::thread::spawn(move || {
        let result = block_on_oauth(config, &auth_url, &state, &thread_cancel);
        let _ = sender.send(result);
    });
    Ok(AuthSession { receiver, cancel })
}

/// Start the implicit-grant flow: no client secret is needed, the access token
/// is returned in the URL fragment and captured by a local bridge page.
pub fn spawn_implicit(config: AniListConfig) -> Result<AuthSession, String> {
    let config = config.normalized();
    let state = random_state_token();
    let auth_url = implicit_authorize_url(&config)?;
    let (sender, receiver) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = Arc::clone(&cancel);
    std::thread::spawn(move || {
        let result = block_on_implicit(config, &auth_url, &state, &thread_cancel);
        let _ = sender.send(result);
    });
    Ok(AuthSession { receiver, cancel })
}

/// Validate a pasted authorization code or access token (auth-pin flow).
pub fn spawn_manual(config: AniListConfig, code_or_token: String) -> Result<AuthSession, String> {
    let config = config.normalized();
    let value = code_or_token.trim().to_owned();
    if value.is_empty() {
        return Err(text(
            "Colle le code ou le jeton AniList",
            "Paste the AniList code or token",
        )
        .to_owned());
    }
    if !is_access_token(&value) {
        authorize_url(&config)?;
        if config.client_secret.is_empty() {
            return Err(text(
                "Renseigne le client secret pour échanger le code AniList",
                "Enter the client secret to exchange the AniList code",
            )
            .to_owned());
        }
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    std::thread::spawn(move || {
        let result = block_on_manual(config, value);
        let _ = sender.send(result);
    });
    Ok(AuthSession { receiver, cancel })
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            localized_format!(
                "Impossible de démarrer le client AniList : {error}",
                "Could not start the AniList client: {error}"
            )
        })
}

fn block_on_oauth(
    config: AniListConfig,
    auth_url: &str,
    state: &str,
    cancel: &AtomicBool,
) -> Result<AuthResult, String> {
    let runtime = runtime()?;
    runtime.block_on(async {
        let listener = CallbackListener::bind(&config.redirect_uri).await?;
        open_url(auth_url)?;
        let code = tokio::time::timeout(CALLBACK_TIMEOUT, listener.wait_for_code(cancel, state))
            .await
            .map_err(|_| {
                text(
                    "Délai d’authentification AniList dépassé",
                    "AniList authentication timed out",
                )
                .to_owned()
            })??;
        finish_auth(config, Some(&code), None).await
    })
}

fn block_on_implicit(
    config: AniListConfig,
    auth_url: &str,
    state: &str,
    cancel: &AtomicBool,
) -> Result<AuthResult, String> {
    let runtime = runtime()?;
    runtime.block_on(async {
        let listener = CallbackListener::bind(&config.redirect_uri).await?;
        open_url(auth_url)?;
        let token = tokio::time::timeout(
            CALLBACK_TIMEOUT,
            listener.wait_for_implicit_token(cancel, state),
        )
        .await
        .map_err(|_| {
            text(
                "Délai d’authentification AniList dépassé",
                "AniList authentication timed out",
            )
            .to_owned()
        })??;
        finish_auth(config, None, Some(&token)).await
    })
}

fn block_on_manual(config: AniListConfig, value: String) -> Result<AuthResult, String> {
    let runtime = runtime()?;
    runtime.block_on(async {
        if is_access_token(&value) {
            finish_auth(config, None, Some(&value)).await
        } else {
            finish_auth(config, Some(&value), None).await
        }
    })
}

async fn finish_auth(
    mut config: AniListConfig,
    code: Option<&str>,
    token: Option<&str>,
) -> Result<AuthResult, String> {
    let client = Client::builder()
        .user_agent("RustyNeko/0.1 (native manga client)")
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| {
            localized_format!(
                "Impossible de créer le client HTTP AniList : {error}",
                "Could not create the AniList HTTP client: {error}"
            )
        })?;
    let token = match token {
        Some(token) => token.to_owned(),
        None => exchange_code(&client, &config, code.unwrap_or_default()).await?,
    };
    let viewer = fetch_viewer(&client, &token).await?;
    config.access_token = token;
    config.save()?;
    Ok(AuthResult { config, viewer })
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
}

async fn exchange_code(
    client: &Client,
    config: &AniListConfig,
    code: &str,
) -> Result<String, String> {
    if code.trim().is_empty() {
        return Err(text("Code AniList manquant", "Missing AniList code").to_owned());
    }
    let response = client
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", config.client_id.trim()),
            ("client_secret", config.client_secret.trim()),
            ("redirect_uri", config.redirect_uri.trim()),
            ("code", code.trim()),
        ])
        .send()
        .await
        .map_err(|error| {
            localized_format!(
                "Impossible de joindre AniList : {error}",
                "Could not reach AniList: {error}"
            )
        })?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(localized_format!(
            "AniList a refusé l’échange du code ({status}) : {}",
            "AniList rejected the code exchange ({status}): {}",
            error_detail(&body)
        ));
    }
    let payload: TokenResponse = serde_json::from_str(&body).map_err(|error| {
        localized_format!(
            "Réponse AniList invalide : {error}",
            "Invalid AniList response: {error}"
        )
    })?;
    payload.access_token.ok_or_else(|| {
        text(
            "AniList n’a renvoyé aucun jeton d’accès",
            "AniList returned no access token",
        )
        .to_owned()
    })
}

#[derive(Deserialize)]
struct GraphQlError {
    message: Option<String>,
}

#[derive(Deserialize)]
struct ViewerData {
    #[serde(rename = "Viewer")]
    viewer: Viewer,
}

#[derive(Deserialize)]
struct ViewerEnvelope {
    data: Option<ViewerData>,
    errors: Option<Vec<GraphQlError>>,
}

async fn fetch_viewer(client: &Client, token: &str) -> Result<Viewer, String> {
    let response = client
        .post(GRAPHQL_URL)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .json(&serde_json::json!({
            "query": "query { Viewer { id name } }"
        }))
        .send()
        .await
        .map_err(|error| {
            localized_format!(
                "Impossible de joindre AniList : {error}",
                "Could not reach AniList: {error}"
            )
        })?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let envelope: ViewerEnvelope = serde_json::from_str(&body).unwrap_or(ViewerEnvelope {
        data: None,
        errors: None,
    });
    if let Some(data) = envelope.data {
        return Ok(data.viewer);
    }
    let detail = envelope
        .errors
        .and_then(|errors| {
            errors
                .into_iter()
                .filter_map(|error| error.message)
                .collect::<Vec<_>>()
                .into_iter()
                .next()
        })
        .unwrap_or_else(|| error_detail(&body));
    Err(localized_format!(
        "Connexion AniList refusée ({status}) : {detail}",
        "AniList sign-in failed ({status}): {detail}"
    ))
}

fn error_detail(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            ["error", "message", "error_description"]
                .iter()
                .find_map(|key| {
                    value
                        .get(key)
                        .and_then(|item| item.as_str())
                        .map(str::to_owned)
                })
        })
        .unwrap_or_else(|| body.chars().take(200).collect())
}

// ---------------------------------------------------------------------------
// Media metadata (public GraphQL, optional authenticated token)
// ---------------------------------------------------------------------------

/// A manga entry returned by the AniList GraphQL API.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AniListMedia {
    pub id: u64,
    pub id_mal: Option<u64>,
    pub site_url: Option<String>,
    pub title: AniListTitle,
    pub synonyms: Vec<String>,
    pub description: Option<String>,
    pub format: Option<String>,
    pub status: Option<String>,
    pub source: Option<String>,
    pub country_of_origin: Option<String>,
    pub start_date: AniListDate,
    pub end_date: AniListDate,
    pub chapters: Option<u32>,
    pub volumes: Option<u32>,
    pub average_score: Option<u32>,
    pub mean_score: Option<u32>,
    pub popularity: Option<u32>,
    pub favourites: Option<u32>,
    pub is_adult: bool,
    pub genres: Vec<String>,
    pub tags: Vec<AniListTag>,
    pub cover_image: AniListCover,
    pub banner_image: Option<String>,
    pub staff: AniListStaff,
    pub characters: AniListCharacters,
    pub relations: AniListRelations,
    pub external_links: Vec<AniListLink>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AniListTitle {
    pub romaji: Option<String>,
    pub english: Option<String>,
    pub native: Option<String>,
    pub user_preferred: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AniListDate {
    pub year: Option<i32>,
    pub month: Option<u32>,
    pub day: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AniListTag {
    pub name: Option<String>,
    pub rank: Option<u32>,
    pub is_media_spoiler: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AniListCover {
    pub extra_large: Option<String>,
    pub large: Option<String>,
    pub color: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AniListStaff {
    pub edges: Vec<AniListStaffEdge>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AniListStaffEdge {
    pub role: Option<String>,
    pub node: Option<AniListNamedNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AniListNamedNode {
    pub name: AniListName,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AniListName {
    pub full: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AniListCharacters {
    pub edges: Vec<AniListCharacterEdge>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AniListCharacterEdge {
    pub role: Option<String>,
    pub node: Option<AniListNamedNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AniListRelations {
    pub edges: Vec<AniListRelationEdge>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AniListRelationEdge {
    pub relation_type: Option<String>,
    pub node: Option<AniListRelationNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AniListRelationNode {
    pub id: u64,
    pub title: AniListTitle,
    pub media_type: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AniListLink {
    pub site: Option<String>,
    pub url: Option<String>,
}

impl AniListMedia {
    /// Preferred human-readable title (English first, then user preference).
    pub fn display_title(&self) -> String {
        title_candidates(&self.title)
            .find(|title| !title.trim().is_empty())
            .unwrap_or("Manga")
            .trim()
            .to_owned()
    }

    /// Every localized title AniList exposes, used for exact title matching.
    pub fn title_candidates(&self) -> impl Iterator<Item = &str> {
        title_candidates(&self.title)
            .chain(self.synonyms.iter().map(String::as_str))
            .filter(|title| !title.trim().is_empty())
    }
}

fn title_candidates(title: &AniListTitle) -> impl Iterator<Item = &str> {
    [
        title.english.as_deref(),
        title.user_preferred.as_deref(),
        title.romaji.as_deref(),
        title.native.as_deref(),
    ]
    .into_iter()
    .flatten()
}

const MEDIA_QUERY: &str = r#"
query ($search: String) {
  Page(perPage: 5) {
    media(search: $search, type: MANGA, sort: SEARCH_MATCH) {
      id
      idMal
      siteUrl
      title { romaji english native userPreferred }
      synonyms
      description(asHtml: false)
      format
      status
      source
      countryOfOrigin
      startDate { year month day }
      endDate { year month day }
      chapters
      volumes
      averageScore
      meanScore
      popularity
      favourites
      isAdult
      genres
      tags { name rank isMediaSpoiler }
      coverImage { extraLarge large color }
      bannerImage
      staff(perPage: 25) { edges { role node { name { full } } } }
      characters(perPage: 25) { edges { role node { name { full } } } }
      relations { edges { relationType node { id title { romaji english native userPreferred } type } } }
      externalLinks { site url }
    }
  }
}
"#;

#[derive(Deserialize)]
struct MediaPage {
    media: Vec<AniListMedia>,
}

#[derive(Deserialize)]
struct MediaPageData {
    #[serde(rename = "Page")]
    page: Option<MediaPage>,
}

#[derive(Deserialize)]
struct MediaEnvelope {
    data: Option<MediaPageData>,
    errors: Option<Vec<GraphQlError>>,
}

/// Search AniList for a manga and return its full metadata.
///
/// Public fields do not require a token, but an authenticated request raises
/// AniList's rate limit. A missing or expired token still returns public data.
pub async fn search_media(
    client: &Client,
    title: &str,
    token: Option<&str>,
) -> Result<Option<AniListMedia>, String> {
    let title = title.trim();
    if title.is_empty() {
        return Ok(None);
    }
    let payload = serde_json::json!({
        "query": MEDIA_QUERY,
        "variables": { "search": title }
    });
    let mut last_error = None;
    for _ in 0..3 {
        let mut request = client
            .post(GRAPHQL_URL)
            .header(header::ACCEPT, "application/json")
            .json(&payload);
        if let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = request.send().await.map_err(|error| {
            localized_format!(
                "Impossible de joindre AniList : {error}",
                "Could not reach AniList: {error}"
            )
        })?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let wait_secs = rate_limit_wait(&response);
            crate::logger::info(format!(
                "Rate limit AniList (HTTP 429) sur '{title}', attente de {wait_secs}s avant nouvel essai"
            ));
            tokio::time::sleep(Duration::from_secs(wait_secs)).await;
            last_error = Some("Rate limit AniList (HTTP 429)".to_owned());
            continue;
        }
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let envelope: MediaEnvelope = serde_json::from_str(&body)
            .map_err(|error| format!("Réponse AniList invalide : {error}"))?;
        if let Some(errors) = envelope.errors.filter(|errors| !errors.is_empty()) {
            let detail = errors
                .into_iter()
                .filter_map(|error| error.message)
                .collect::<Vec<_>>()
                .join("; ");
            return Err(localized_format!(
                "AniList a refusé la recherche ({status}) : {detail}",
                "AniList rejected the search ({status}): {detail}"
            ));
        }
        if !status.is_success() {
            return Err(localized_format!(
                "AniList a renvoyé une erreur ({status}) : {}",
                "AniList returned an error ({status}): {}",
                error_detail(&body)
            ));
        }
        let media = envelope
            .data
            .and_then(|data| data.page)
            .map(|page| page.media)
            .unwrap_or_default();
        return Ok(pick_media(media, title));
    }
    Err(last_error.unwrap_or_else(|| "Rate limit AniList (HTTP 429)".to_owned()))
}

fn rate_limit_wait(response: &reqwest::Response) -> u64 {
    response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .or_else(|| {
            response
                .headers()
                .get("x-ratelimit-reset")
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| raw.trim().parse::<u64>().ok())
                .and_then(|reset| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .map(|now| reset.saturating_sub(now.as_secs()))
                })
        })
        .unwrap_or(60)
        .clamp(1, 90)
}

fn pick_media(media: Vec<AniListMedia>, wanted: &str) -> Option<AniListMedia> {
    let wanted = normalized_media_title(wanted);
    let exact = media.iter().position(|candidate| {
        candidate
            .title_candidates()
            .any(|title| normalized_media_title(title) == wanted)
    });
    match exact {
        Some(index) => media.into_iter().nth(index),
        None => media.into_iter().next(),
    }
}

fn normalized_media_title(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

struct CallbackListener {
    listeners: Vec<tokio::net::TcpListener>,
    path: String,
}

enum CallbackOutcome {
    Code(String),
    Error(String),
    Ignore,
}

impl CallbackListener {
    async fn bind(redirect_uri: &str) -> Result<Self, String> {
        let url = Url::parse(redirect_uri).map_err(|error| {
            localized_format!(
                "URL de redirection AniList invalide : {error}",
                "Invalid AniList redirect URL: {error}"
            )
        })?;
        let host = url.host_str().unwrap_or_default();
        if url.scheme() != "http" || !matches!(host, "localhost" | "127.0.0.1" | "::1") {
            return Err(localized_format!(
                "La connexion automatique exige une URL http://localhost/… (reçue : {redirect_uri}). Utilise la connexion manuelle avec l’URL AniList pin.",
                "Automatic sign-in requires an http://localhost/… URL (got: {redirect_uri}). Use manual sign-in with the AniList pin URL."
            ));
        }
        let port = url.port_or_known_default().unwrap_or(80);
        // Bind both loopback families: browsers may resolve "localhost" to
        // either 127.0.0.1 or ::1.
        let mut listeners = Vec::new();
        let mut last_error = None;
        for address in ["127.0.0.1", "::1"] {
            match tokio::net::TcpListener::bind((address, port)).await {
                Ok(listener) => listeners.push(listener),
                Err(error) => last_error = Some(error),
            }
        }
        if listeners.is_empty() {
            return Err(localized_format!(
                "Impossible d’écouter sur le port {port} pour AniList : {}",
                "Could not listen on port {port} for AniList: {}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "unknown error".to_owned())
            ));
        }
        Ok(Self {
            listeners,
            path: url.path().to_owned(),
        })
    }

    async fn wait_for_code(
        &self,
        cancel: &AtomicBool,
        expected_state: &str,
    ) -> Result<String, String> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(
                    text("Connexion AniList annulée", "AniList sign-in cancelled").to_owned(),
                );
            }
            let accept = async {
                if self.listeners.len() > 1 {
                    tokio::select! {
                        result = self.listeners[0].accept() => result,
                        result = self.listeners[1].accept() => result,
                    }
                } else {
                    self.listeners[0].accept().await
                }
            };
            let accepted = match tokio::time::timeout(Duration::from_millis(400), accept).await {
                Ok(result) => result,
                Err(_) => continue,
            };
            let (mut socket, _) = accepted.map_err(|error| {
                localized_format!(
                    "Erreur du serveur de callback AniList : {error}",
                    "AniList callback server error: {error}"
                )
            })?;
            let mut buffer = vec![0u8; 8192];
            let read = match tokio::time::timeout(Duration::from_secs(10), socket.read(&mut buffer))
                .await
            {
                Ok(Ok(count)) => count,
                _ => 0,
            };
            let request = String::from_utf8_lossy(&buffer[..read]);
            let first_line = request.lines().next().unwrap_or_default();
            match parse_callback_line(first_line, &self.path, expected_state) {
                CallbackOutcome::Code(code) => {
                    let _ = write_response(&mut socket, 200, "OK", &success_page()).await;
                    return Ok(code);
                }
                CallbackOutcome::Error(error) => {
                    let _ =
                        write_response(&mut socket, 400, "Bad Request", &error_page(&error)).await;
                    return Err(error);
                }
                CallbackOutcome::Ignore => {
                    let _ = write_response(&mut socket, 404, "Not Found", "Not found").await;
                }
            }
        }
    }

    async fn wait_for_implicit_token(
        &self,
        cancel: &AtomicBool,
        expected_state: &str,
    ) -> Result<String, String> {
        let token_path = format!("{}/token", self.path.trim_end_matches('/'));
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(
                    text("Connexion AniList annulée", "AniList sign-in cancelled").to_owned(),
                );
            }
            let accept = async {
                if self.listeners.len() > 1 {
                    tokio::select! {
                        result = self.listeners[0].accept() => result,
                        result = self.listeners[1].accept() => result,
                    }
                } else {
                    self.listeners[0].accept().await
                }
            };
            let accepted = match tokio::time::timeout(Duration::from_millis(400), accept).await {
                Ok(result) => result,
                Err(_) => continue,
            };
            let (mut socket, _) = accepted.map_err(|error| {
                localized_format!(
                    "Erreur du serveur de callback AniList : {error}",
                    "AniList callback server error: {error}"
                )
            })?;
            let mut buffer = vec![0u8; 8192];
            let read = match tokio::time::timeout(Duration::from_secs(10), socket.read(&mut buffer))
                .await
            {
                Ok(Ok(count)) => count,
                _ => 0,
            };
            let request = String::from_utf8_lossy(&buffer[..read]);
            let first_line = request.lines().next().unwrap_or_default();
            match parse_implicit_line(first_line, &self.path, &token_path, expected_state) {
                ImplicitOutcome::Bridge => {
                    let page = implicit_bridge_page(&token_path, expected_state);
                    let _ = write_response(&mut socket, 200, "OK", &page).await;
                }
                ImplicitOutcome::Token(token) => {
                    let _ = write_response(&mut socket, 200, "OK", &success_page()).await;
                    return Ok(token);
                }
                ImplicitOutcome::Error(error) => {
                    let _ =
                        write_response(&mut socket, 400, "Bad Request", &error_page(&error)).await;
                    return Err(error);
                }
                ImplicitOutcome::Ignore => {
                    let _ = write_response(&mut socket, 404, "Not Found", "Not found").await;
                }
            }
        }
    }
}

enum ImplicitOutcome {
    Token(String),
    Bridge,
    Error(String),
    Ignore,
}

fn parse_implicit_line(
    line: &str,
    base_path: &str,
    token_path: &str,
    expected_state: &str,
) -> ImplicitOutcome {
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" || target.is_empty() {
        return ImplicitOutcome::Ignore;
    }
    let path = target
        .split_once('?')
        .map(|(path, _)| path)
        .unwrap_or(target);
    if path == base_path {
        return ImplicitOutcome::Bridge;
    }
    if path != token_path {
        return ImplicitOutcome::Ignore;
    }
    let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
        return ImplicitOutcome::Error(
            text("Requête de callback invalide", "Invalid callback request").to_owned(),
        );
    };
    // The local bridge page embeds `expected_state` when forwarding the token
    // fragment to `token_path`, so direct forged hits without it are rejected.
    if !state_matches(&url, expected_state) {
        return ImplicitOutcome::Error(
            text(
                "Réponse AniList rejetée : jeton d’état invalide",
                "AniList response rejected: invalid state token",
            )
            .to_owned(),
        );
    }
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "access_token" if !value.is_empty() => {
                return ImplicitOutcome::Token(value.into_owned())
            }
            "error" => {
                let description = url
                    .query_pairs()
                    .find(|(key, _)| key == "error_description")
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_else(|| value.into_owned());
                return ImplicitOutcome::Error(description);
            }
            _ => {}
        }
    }
    ImplicitOutcome::Error(
        text(
            "AniList n’a renvoyé aucun jeton d’accès",
            "AniList returned no access token",
        )
        .to_owned(),
    )
}

/// Check the `state` echoed back by AniList against the value this process sent.
fn state_matches(url: &Url, expected: &str) -> bool {
    if expected.is_empty() {
        return true;
    }
    url.query_pairs()
        .find(|(key, _)| key == "state")
        .is_some_and(|(_, value)| value == expected)
}

fn escape_js_single_quoted(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('<', "\\x3c")
}

fn implicit_bridge_page(token_path: &str, expected_state: &str) -> String {
    // The fragment is never sent to the server, so a tiny page forwards the
    // token to the local listener along with the local session `state`.
    let token_path = escape_js_single_quoted(token_path);
    let expected_state = escape_js_single_quoted(expected_state);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta http-equiv=\"cache-control\" content=\"no-store\"><title>RustyNeko</title></head>\
<body style=\"font-family:system-ui,sans-serif;background:#11151d;color:#f1f4fa;display:flex;\
align-items:center;justify-content:center;height:100vh;margin:0\"><div style=\"max-width:520px;\
text-align:center\"><h1>RustyNeko</h1><p>Connexion AniList…</p></div><script>\
(function(){{const h=new URLSearchParams(window.location.hash.slice(1));const p=new URLSearchParams();\
const e=h.get('error');if(e){{p.set('error',h.get('error_description')||e);}}\
else{{p.set('access_token',h.get('access_token')||'');}}\
p.set('state',h.get('state')||'{expected_state}');\
window.location.replace('{token_path}?'+p.toString());}})();</script></body></html>"
    )
}

async fn write_response(
    socket: &mut tokio::net::TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Security-Policy: frame-ancestors 'none'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await?;
    socket.flush().await
}

fn parse_callback_line(line: &str, expected_path: &str, expected_state: &str) -> CallbackOutcome {
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" || target.is_empty() {
        return CallbackOutcome::Ignore;
    }
    let path = target
        .split_once('?')
        .map(|(path, _)| path)
        .unwrap_or(target);
    if path != expected_path {
        return CallbackOutcome::Ignore;
    }
    let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
        return CallbackOutcome::Error(
            text("Requête de callback invalide", "Invalid callback request").to_owned(),
        );
    };
    if !state_matches(&url, expected_state) {
        return CallbackOutcome::Error(
            text(
                "Réponse AniList rejetée : jeton d’état invalide ou absent",
                "AniList response rejected: missing or invalid state token",
            )
            .to_owned(),
        );
    }
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" if !value.is_empty() => return CallbackOutcome::Code(value.into_owned()),
            "error" => {
                let description = url
                    .query_pairs()
                    .find(|(key, _)| key == "error_description")
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_else(|| value.into_owned());
                return CallbackOutcome::Error(description);
            }
            _ => {}
        }
    }
    CallbackOutcome::Error(
        text(
            "AniList n’a renvoyé aucun code d’autorisation",
            "AniList returned no authorization code",
        )
        .to_owned(),
    )
}

fn success_page() -> String {
    html_page(
        "Connexion AniList réussie",
        "AniList sign-in successful",
        "Tu peux fermer cet onglet et revenir dans RustyNeko.",
        "You can close this tab and return to RustyNeko.",
    )
}

fn error_page(message: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>RustyNeko</title></head>\
<body style=\"font-family:system-ui,sans-serif;background:#11151d;color:#f1f4fa;display:flex;\
align-items:center;justify-content:center;height:100vh;margin:0\"><div style=\"max-width:520px;\
text-align:center\"><h1>RustyNeko</h1><p>{}</p></div></body></html>",
        escape_html(message)
    )
}

fn html_page(title_fr: &str, title_en: &str, fr: &str, en: &str) -> String {
    format!(
        "<!doctype html><html lang=\"fr\"><head><meta charset=\"utf-8\"><title>RustyNeko</title>\
</head><body style=\"font-family:system-ui,sans-serif;background:#11151d;color:#f1f4fa;\
display:flex;align-items:center;justify-content:center;height:100vh;margin:0\">\
<div style=\"max-width:520px;text-align:center\"><h1>RustyNeko</h1><p><strong>{}</strong><br>{}</p>\
<p style=\"color:#9aa8ba\">{}</p></div></body></html>",
        escape_html(title_fr),
        escape_html(fr),
        escape_html(&format!("{title_en} — {en}"))
    )
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        // `cmd /C start` re-parses the command line and truncates URLs at the
        // first `&`. ShellExecuteW hands the URL to the shell verbatim.
        let operation: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let file: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        return if result as isize <= 32 {
            Err(localized_format!(
                "Impossible d’ouvrir le navigateur (code {})",
                "Could not open the browser (code {})",
                result as isize
            ))
        } else {
            Ok(())
        };
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        return command.spawn().map(|_| ()).map_err(|error| {
            localized_format!(
                "Impossible d’ouvrir le navigateur : {error}",
                "Could not open the browser: {error}"
            )
        });
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        return command.spawn().map(|_| ()).map_err(|error| {
            localized_format!(
                "Impossible d’ouvrir le navigateur : {error}",
                "Could not open the browser: {error}"
            )
        });
    }
    #[allow(unreachable_code)]
    Err(text(
        "Impossible d’ouvrir le navigateur sur cette plateforme",
        "Could not open the browser on this platform",
    )
    .to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_url_contains_client_id_and_encoded_redirect() {
        let config = AniListConfig {
            client_id: "1234".to_owned(),
            client_secret: "secret".to_owned(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_owned(),
            access_token: String::new(),
        };
        let url = authorize_url(&config).unwrap();
        assert!(url.starts_with(AUTHORIZE_URL));
        assert!(url.contains("client_id=1234"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A53682%2Fanilist%2Fcallback"));
    }

    #[test]
    fn authorize_url_rejects_non_numeric_client_id() {
        let config = AniListConfig {
            client_id: "abc".to_owned(),
            ..AniListConfig::default()
        };
        assert!(authorize_url(&config).is_err());
    }

    #[test]
    fn implicit_url_omits_redirect_uri_and_state() {
        let config = AniListConfig {
            client_id: "59230".to_owned(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_owned(),
            ..AniListConfig::default()
        };
        let url = implicit_authorize_url(&config).unwrap();
        assert_eq!(
            url,
            format!("{AUTHORIZE_URL}?client_id=59230&response_type=token")
        );
        let with_ignored_state = build_authorize_url(&config, "token", Some("state-1")).unwrap();
        assert_eq!(with_ignored_state, url);
    }

    #[test]
    fn implicit_bridge_embeds_local_state() {
        let page = implicit_bridge_page("/anilist/callback/token", "state-1");
        assert!(page.contains("'/anilist/callback/token?'"));
        assert!(page.contains("'state-1'"));
    }

    #[test]
    fn implicit_callback_uses_a_bridge_then_a_token_path() {
        assert!(matches!(
            parse_implicit_line(
                "GET /anilist/callback HTTP/1.1",
                "/anilist/callback",
                "/anilist/callback/token",
                "state-1"
            ),
            ImplicitOutcome::Bridge
        ));
        assert!(matches!(
            parse_implicit_line(
                "GET /anilist/callback/token?access_token=abc123&state=state-1 HTTP/1.1",
                "/anilist/callback",
                "/anilist/callback/token",
                "state-1"
            ),
            ImplicitOutcome::Token(token) if token == "abc123"
        ));
    }

    #[test]
    fn implicit_callback_requires_matching_state() {
        for target in [
            "GET /anilist/callback/token?access_token=abc123&state=other HTTP/1.1",
            "GET /anilist/callback/token?access_token=abc123 HTTP/1.1",
        ] {
            assert!(matches!(
                parse_implicit_line(
                    target,
                    "/anilist/callback",
                    "/anilist/callback/token",
                    "state-1"
                ),
                ImplicitOutcome::Error(_)
            ));
        }
    }

    #[test]
    fn parses_callback_code_and_error() {
        assert!(matches!(
            parse_callback_line(
                "GET /anilist/callback?code=abc123&state=state-1 HTTP/1.1",
                "/anilist/callback",
                "state-1"
            ),
            CallbackOutcome::Code(code) if code == "abc123"
        ));
        assert!(matches!(
            parse_callback_line(
                "GET /anilist/callback?error=access_denied&error_description=Nope&state=state-1 HTTP/1.1",
                "/anilist/callback",
                "state-1"
            ),
            CallbackOutcome::Error(message) if message == "access_denied"
                || message == "Nope"
        ));
        assert!(matches!(
            parse_callback_line("GET /favicon.ico HTTP/1.1", "/anilist/callback", "state-1"),
            CallbackOutcome::Ignore
        ));
    }

    #[test]
    fn callback_rejects_an_injected_code() {
        // A callback that carries someone else's code, or no state at all, must
        // never be turned into a session for the local user.
        for target in [
            "GET /anilist/callback?code=attacker-code HTTP/1.1",
            "GET /anilist/callback?code=attacker-code&state=guess HTTP/1.1",
        ] {
            assert!(matches!(
                parse_callback_line(target, "/anilist/callback", "state-1"),
                CallbackOutcome::Error(_)
            ));
        }
    }

    #[test]
    fn authorize_url_carries_a_state_when_provided() {
        let config = AniListConfig {
            client_id: "1234".to_owned(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_owned(),
            ..AniListConfig::default()
        };
        let url = build_authorize_url(&config, "code", Some("state-abc")).unwrap();
        assert!(url.contains("state=state-abc"));
        assert!(!authorize_url(&config).unwrap().contains("state="));
    }

    #[test]
    fn generated_state_tokens_are_32_hex_chars_and_unique() {
        let first = random_state_token();
        let second = random_state_token();
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    #[test]
    fn detects_access_tokens_but_not_codes() {
        assert!(is_access_token("aaa.bbb.ccc"));
        assert!(!is_access_token("plain-code"));
        assert!(!is_access_token("aaa.bbb"));
    }
}
