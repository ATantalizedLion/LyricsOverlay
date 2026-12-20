//! Module for talking with spotify, implements only the parts of the API needed for this app
use oauth2::basic::{BasicClient, BasicErrorResponseType};
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, HttpClientError,
    PkceCodeChallenge, RedirectUrl, RequestTokenError, Scope, StandardErrorResponse, TokenResponse,
    TokenUrl,
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::RwLock as TokioRwLock;
use tracing::{debug, error, info, trace};
use url::Url;
use warp::Filter;

use crate::settings::Settings;

const SPOTIFY_AUTH_URL: &str = "https://accounts.spotify.com/authorize";
const SPOTIFY_TOKEN_URL: &str = "https://accounts.spotify.com/api/token";

type TokenError = RequestTokenError<
    HttpClientError<oauth2::reqwest::Error>,
    StandardErrorResponse<BasicErrorResponseType>,
>;

#[derive(Error, Debug)]
/// Error enum for spotify authentication requests
pub enum SpotifyClientAuthError {
    #[error("Missing client id")]
    MissingClientId,
    #[error("Missing client secret")]
    MissingClientSecret,
    #[error("Missing code in auth callback URL")]
    MissingCodeAuthError,
    #[error("Missing state in auth callback URL")]
    MissingStateAuthError,
    #[error("Missing refresh token")]
    MissingRefreshToken,
    #[error("CRSF token mismatch")]
    CrsfMismatch,
    #[error("Spotify login was refused: {0}")]
    Denied(String),
    #[error("Timed out waiting for the Spotify login in the browser")]
    TimedOut,
    #[error("Can't listen on {0} for the Spotify login ({1}) - is something else using that port?")]
    CallbackServer(String, std::io::Error),
    #[error("The OAuth host/port in the config is not a valid address")]
    BadRedirectAddress,
    #[error("Url Error")]
    UrlParse(#[from] url::ParseError),
    #[error("IO error")]
    IoError(#[from] std::io::Error), // RequestTokenError
    #[error("OAuth token request failed: {0}")]
    TokenRequest(#[from] TokenError),
    #[error("Request failed: {0}")]
    ReqwestError(#[from] reqwest::Error),
}

/// Spotify client state
pub struct SpotifyAuthClient {
    /// Our very important amazing access token
    access_token: Arc<TokioRwLock<Option<String>>>,
    /// Settings!
    settings: Arc<TokioRwLock<Settings>>,
    refresh_token: Arc<TokioRwLock<Option<String>>>,
    token_expiry: Arc<TokioRwLock<Option<std::time::Instant>>>,
}

impl SpotifyAuthClient {
    pub fn new(settings: Arc<TokioRwLock<Settings>>) -> Self {
        Self {
            access_token: Arc::new(TokioRwLock::new(None)),
            settings,
            refresh_token: Arc::new(TokioRwLock::new(None)),
            token_expiry: Arc::new(TokioRwLock::new(None)),
        }
    }

    pub async fn authenticate(&mut self) -> Result<(), SpotifyClientAuthError> {
        let (
            client_id,
            client_secret,
            redirect,
            saved_refresh,
            stored_access_token,
            stored_expiry_time,
        ) = {
            let settings_lock = self.settings.read().await;
            (
                settings_lock.client_id.clone(),
                settings_lock.client_secret.clone(),
                settings_lock.redirect_url(),
                settings_lock.refresh_token.clone(),
                settings_lock.access_token.clone(),
                settings_lock.expiry_time_as_unix,
            )
        };

        if let Some(a_token) = stored_access_token
            && let Some(exp) = stored_expiry_time
        {
            if exp > get_unix_time() {
                info!(
                    "Using stored access token expiring in {} secs",
                    exp - get_unix_time()
                );
                let mut token_guard = self.access_token.write().await;
                *token_guard = Some(a_token);
                return Ok(());
            }
            debug!(
                "Stored access token expired {} secs ago",
                get_unix_time() - exp
            );
        }

        if saved_refresh.clone().is_some_and(|x| !x.is_empty()) {
            let mut guard = self.refresh_token.write().await;
            *guard = saved_refresh;
            drop(guard);
            info!("Getting access token from stored refresh token",);
            return self.refresh_access_token().await;
        }

        if client_id.is_empty() {
            return Err(SpotifyClientAuthError::MissingClientId);
        }
        if client_secret.is_empty() {
            return Err(SpotifyClientAuthError::MissingClientSecret);
        }

        let client = BasicClient::new(ClientId::new(client_id))
            .set_client_secret(ClientSecret::new(client_secret))
            .set_auth_uri(AuthUrl::new(SPOTIFY_AUTH_URL.to_string())?)
            .set_token_uri(TokenUrl::new(SPOTIFY_TOKEN_URL.to_string())?)
            .set_redirect_uri(RedirectUrl::new(format!("{redirect}/callback"))?);

        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

        let (auth_url, csrf_token) = client
            .authorize_url(CsrfToken::new_random)
            .add_scope(Scope::new("user-read-currently-playing".to_string()))
            .add_scope(Scope::new("user-read-playback-state".to_string()))
            .add_scope(Scope::new("user-modify-playback-state".to_string()))
            .set_pkce_challenge(pkce_challenge)
            .url();

        let url = Url::parse(&redirect)?;
        let addr: SocketAddr = url
            .host_str()
            .zip(url.port())
            .and_then(|(host, port)| format!("{host}:{port}").parse().ok())
            .ok_or(SpotifyClientAuthError::BadRedirectAddress)?;
        // Fail with a message rather than a panic inside the server when the port is taken
        drop(
            std::net::TcpListener::bind(addr)
                .map_err(|e| SpotifyClientAuthError::CallbackServer(addr.to_string(), e))?,
        );

        debug!("Opening browser");
        webbrowser::open(auth_url.as_str())?;

        let callback = await_auth_callback(addr).await;
        if let Some(error) = callback.error {
            return Err(SpotifyClientAuthError::Denied(error));
        }
        if callback.timed_out {
            return Err(SpotifyClientAuthError::TimedOut);
        }
        let (code, state) = (callback.code, callback.state);

        let Some(code) = code else {
            return Err(SpotifyClientAuthError::MissingCodeAuthError);
        };
        let Some(state) = state else {
            return Err(SpotifyClientAuthError::MissingStateAuthError);
        };

        if state != *csrf_token.secret() {
            return Err(SpotifyClientAuthError::CrsfMismatch);
        }

        let http_client = oauth2::reqwest::ClientBuilder::new()
            .redirect(oauth2::reqwest::redirect::Policy::none())
            .build()
            .expect("Client should build");

        let token_result = client
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(pkce_verifier)
            .request_async(&http_client)
            .await?;

        self.process_token_result(token_result).await;

        debug!("Successfully authenticated!");
        Ok(())
    }

    pub async fn refresh_access_token(&self) -> Result<(), SpotifyClientAuthError> {
        let (client_id, client_secret, stored_refresh) = {
            let s = self.settings.read().await;
            (
                s.client_id.clone(),
                s.client_secret.clone(),
                s.refresh_token.clone(),
            )
        };
        // Not in memory yet when this session started on a still-valid stored access token
        let refresh_token = self
            .refresh_token
            .read()
            .await
            .clone()
            .or(stored_refresh)
            .filter(|token| !token.is_empty())
            .ok_or(SpotifyClientAuthError::MissingRefreshToken)?;

        let client = BasicClient::new(ClientId::new(client_id))
            .set_client_secret(ClientSecret::new(client_secret))
            .set_auth_uri(AuthUrl::new(SPOTIFY_AUTH_URL.to_string())?)
            .set_token_uri(TokenUrl::new(SPOTIFY_TOKEN_URL.to_string())?);

        let http_client = oauth2::reqwest::ClientBuilder::new()
            .redirect(oauth2::reqwest::redirect::Policy::none())
            .build()
            .expect("Client should build");

        let token_result = client
            .exchange_refresh_token(&oauth2::RefreshToken::new(refresh_token))
            .request_async(&http_client)
            .await?;

        self.process_token_result(token_result).await;

        Ok(())
    }

    /// Refreshes the access token when it's about to expire (or already has). Called
    /// periodically by the runtime, since Spotify's access tokens only last an hour.
    /// Returns whether a refresh happened.
    pub async fn refresh_if_expiring(&self) -> Result<bool, SpotifyClientAuthError> {
        /// Refresh this long before the token actually expires
        const MARGIN_SECS: u64 = 5 * 60;

        if self.access_token.read().await.is_none() {
            return Ok(false); // not connected
        }
        let expiry = self.settings.read().await.expiry_time_as_unix;
        if expiry.is_some_and(|exp| exp > get_unix_time() + MARGIN_SECS) {
            return Ok(false);
        }
        self.refresh_access_token().await?;
        info!("Refreshed Spotify access token");
        Ok(true)
    }

    /// Clears the access token everywhere it's held - in-memory and in the persisted
    /// settings - so a future `authenticate()` can't just keep re-finding and reusing a
    /// token Spotify has already rejected. Without this, a stale-but-not-locally-expired
    /// token (or a refresh token that predates a newly added scope) gets found and reused
    /// forever, silently failing the same way on every call that needs it.
    pub async fn invalidate_token(&self) {
        *self.access_token.write().await = None;
        *self.refresh_token.write().await = None;
        *self.token_expiry.write().await = None;

        let mut settings = self.settings.write().await;
        settings.access_token = None;
        settings.refresh_token = None;
        settings.expiry_time_as_unix = None;
        if let Err(e) = settings.save() {
            error!("Failed to persist cleared token: {e}");
        }
    }

    pub fn retreive_token_handle(&self) -> Arc<TokioRwLock<Option<String>>> {
        self.access_token.clone()
    }

    /// Process the token result,
    /// Grab the access token, refresh tokens, and store the expiry times
    pub async fn process_token_result(
        &self,
        token_result: oauth2::StandardTokenResponse<
            oauth2::EmptyExtraTokenFields,
            oauth2::basic::BasicTokenType,
        >,
    ) {
        let mut rw_settings = self.settings.write().await;

        let mut token_guard = self.access_token.write().await;
        *token_guard = Some(token_result.access_token().secret().clone());
        rw_settings.access_token.clone_from(&token_guard);

        if let Some(new_refresh) = token_result.refresh_token() {
            let mut refresh_guard = self.refresh_token.write().await;
            *refresh_guard = Some(new_refresh.secret().clone());
            rw_settings.refresh_token = Some(new_refresh.secret().clone());
        }

        if let Some(duration) = token_result.expires_in() {
            let mut expiry_guard = self.token_expiry.write().await;
            *expiry_guard = Some(std::time::Instant::now() + duration);
            rw_settings.expiry_time_as_unix =
                Some(get_unix_time() + token_result.expires_in().unwrap().as_secs());
        }

        if let Err(e) = rw_settings.save() {
            error!("Failed to persist Spotify token: {e}");
        }
    }
}

/// How long the user gets to complete the login in the browser.
const AUTH_CALLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

#[derive(Default)]
struct AuthCallback {
    code: Option<String>,
    state: Option<String>,
    /// Spotify's `error` parameter, e.g. `access_denied` when the user clicked Cancel
    error: Option<String>,
    /// Nothing arrived within `AUTH_CALLBACK_TIMEOUT`
    timed_out: bool,
}

/// Runs a local warp server on its own single-threaded runtime, and waits for
/// spotify to redirect back to it with the auth code and CSRF state. Gives up after
/// `AUTH_CALLBACK_TIMEOUT`, so a closed browser tab doesn't leave the server (and the
/// auth lock) hanging around forever.
async fn await_auth_callback(addr: SocketAddr) -> AuthCallback {
    let joined = tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok::<_, std::io::Error>(rt.block_on(async move {
            let (tx_content, rx_content) = oneshot::channel::<AuthCallback>();
            let tx_content_mutex = Arc::new(Mutex::new(Some(tx_content)));
            let (tx_shutdown, rx_shutdown) = oneshot::channel::<()>();
            let tx_shutdown_mutex = Arc::new(Mutex::new(Some(tx_shutdown)));

            let callback_route = warp::path("callback")
                .and(warp::query::<std::collections::HashMap<String, String>>())
                .map(move |params: std::collections::HashMap<String, String>| {
                    let callback = AuthCallback {
                        code: params.get("code").cloned(),
                        state: params.get("state").cloned(),
                        error: params.get("error").cloned(),
                        timed_out: false,
                    };
                    let succeeded = callback.error.is_none() && callback.code.is_some();
                    if let Some(tx_inner) = tx_content_mutex.lock().ok().and_then(|mut tx| tx.take()) {
                        trace!("Sending code and state");
                        let _ = tx_inner.send(callback);
                    }
                    if let Some(tx_shutdown_inner) =
                        tx_shutdown_mutex.lock().ok().and_then(|mut tx| tx.take())
                    {
                        trace!("Sending shutdown!");
                        let _ = tx_shutdown_inner.send(());
                    }
                    let body = if succeeded {
                        "<html><body><h1>Authentication successful!</h1><p>You can close this window.</p></body></html>"
                    } else {
                        "<html><body><h1>Authentication failed</h1><p>Lyrics Overlay was not connected to Spotify. You can close this window and try again from the settings.</p></body></html>"
                    };
                    warp::reply::html(body.to_string())
                });

            warp::serve(callback_route)
                .bind(addr)
                .await
                .graceful(async move {
                    tokio::select! {
                        _ = rx_shutdown => trace!("Server shutdown received"),
                        () = tokio::time::sleep(AUTH_CALLBACK_TIMEOUT) => {
                            debug!("Timed out waiting for the auth callback");
                        }
                    }
                })
                .run()
                .await;

            rx_content.try_recv().unwrap_or(AuthCallback {
                timed_out: true,
                ..AuthCallback::default()
            })
        }))
    })
    .await;

    match joined {
        Ok(Ok(callback)) => callback,
        Ok(Err(e)) => {
            error!("Couldn't start the auth callback server: {e}");
            AuthCallback {
                error: Some(e.to_string()),
                ..AuthCallback::default()
            }
        }
        Err(e) => {
            error!("Auth callback server crashed: {e}");
            AuthCallback {
                error: Some("the local login server crashed".into()),
                ..AuthCallback::default()
            }
        }
    }
}

fn get_unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
