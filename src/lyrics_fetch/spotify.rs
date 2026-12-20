use crate::lyrics_fetch::{LyricsFetcher, LyricsFetcherErr};

use tracing::{debug, error};

use serde::Deserialize;
use tracing::trace;

use crate::lyrics_parser::{SongLyrics, parse_lrc};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use std::time::{SystemTime, UNIX_EPOCH};

const TOKEN_URL: &str = "https://open.spotify.com/api/token";
const SERVER_TIME_URL: &str = "https://open.spotify.com/api/server-time";
const SECRET_KEY_URL: &str =
    "https://github.com/xyloflake/spot-secrets-go/blob/main/secrets/secretDict.json?raw=true";
const SPOTIFY_LYRICS_URL: &str = "https://spclient.wg.spotify.com/color-lyrics/v2/track";

#[derive(Deserialize, Debug)]
struct SpotifyLyricsResponse {
    lyrics: SpotifyLyricsBody,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct SpotifyLyricsBody {
    lines: Vec<SpotifyLyricsLine>,
    sync_type: String,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct SpotifyLyricsLine {
    start_time_ms: String,
    words: String,
}

/// A Spotify web player access token, see `LyricsFetcher::sp_token`.
pub(super) struct SpToken {
    token: String,
    expires_at_ms: u64,
    /// The cookie it was issued for, so changing the cookie in settings gets a new token
    sp_dc: String,
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl LyricsFetcher {
    #[allow(clippy::cast_possible_truncation)]
    async fn get_secret_key(
        client: &reqwest::Client,
    ) -> Result<(String, String), LyricsFetcherErr> {
        let resp: serde_json::Value = client.get(SECRET_KEY_URL).send().await?.json().await?;

        let obj = resp
            .as_object()
            .ok_or(LyricsFetcherErr::SongLyricsNotFound())?;
        // The newest version is the highest number; as text, "100" would sort before "99"
        let (version, secret_raw) = obj
            .iter()
            .max_by_key(|(version, _)| version.parse::<u64>().unwrap_or(0))
            .ok_or(LyricsFetcherErr::SongLyricsNotFound())?;
        let arr = secret_raw
            .as_array()
            .ok_or(LyricsFetcherErr::SongLyricsNotFound())?;

        let secret = arr
            .iter()
            .enumerate()
            .filter_map(|(i, v)| Some((v.as_u64()? as u8 ^ ((i % 33) + 9) as u8).to_string()))
            .collect::<String>();
        Ok((secret, version.clone()))
    }

    fn generate_totp(server_time_secs: u64, secret: &str) -> String {
        let counter = (server_time_secs / 30).to_be_bytes();

        let result = Hmac::<Sha1>::new_from_slice(secret.as_bytes())
            .map(|mut mac| {
                mac.update(&counter);
                mac.finalize().into_bytes()
            })
            .unwrap();

        let offset = (result.last().unwrap() & 0x0F) as usize;
        let code = u32::from_be_bytes(result[offset..offset + 4].try_into().unwrap()) & 0x7FFF_FFFF;

        format!("{:06}", code % 1_000_000)
    }

    async fn get_sp_token(
        client: &reqwest::Client,
        sp_dc: &str,
    ) -> Result<SpToken, LyricsFetcherErr> {
        debug!("Fetching server time from {SERVER_TIME_URL}");
        let time_resp: serde_json::Value = client.get(SERVER_TIME_URL).send().await?.json().await?;

        let server_time = time_resp["serverTime"].as_u64().ok_or_else(|| {
            error!(
                "Missing or invalid 'serverTime' in response: {:?}",
                time_resp
            );
            LyricsFetcherErr::SongLyricsNotFound()
        })?;
        debug!("Server time: {server_time}");

        let (secret, version) = Self::get_secret_key(client).await?;
        debug!("Got secret key version: {version}");

        let totp = Self::generate_totp(server_time, &secret);

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let url = format!(
            "{TOKEN_URL}?reason=transport&productType=web-player&totp={totp}&totpVer={version}&ts={ts}"
        );
        debug!("Fetching token from {TOKEN_URL}");

        let response = client
            .get(&url)
            .header("Cookie", format!("sp_dc={sp_dc}"))
            .header("User-Agent", "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36")
            .header("Accept", "application/json")
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Referer", "https://open.spotify.com/")
            .header("Origin", "https://open.spotify.com")
            .send()
            .await?;

        debug!("Token response status: {}", response.status());

        // Not logged: the body holds the access token
        let token_resp: serde_json::Value = response.json().await?;

        if let Some(is_anon) = token_resp["isAnonymous"].as_bool()
            && is_anon
        {
            error!("Token is anonymous — sp_dc is likely invalid or expired");
            return Err(LyricsFetcherErr::SongLyricsNotFound());
        }

        let token = token_resp["accessToken"].as_str().ok_or_else(|| {
            error!("No 'accessToken' in token response");
            LyricsFetcherErr::SongLyricsNotFound()
        })?;
        Ok(SpToken {
            token: token.to_owned(),
            // Without an expiry in the response, assume a short life
            expires_at_ms: token_resp["accessTokenExpirationTimestampMs"]
                .as_u64()
                .unwrap_or_else(|| unix_time_ms() + 5 * 60 * 1000),
            sp_dc: sp_dc.to_owned(),
        })
    }

    /// The web player token for `sp_dc`, fetched only when there's no unexpired one from
    /// an earlier song.
    async fn sp_token(&self, sp_dc: &str) -> Result<String, LyricsFetcherErr> {
        const MARGIN_MS: u64 = 60_000;
        let mut cached = self.sp_token.lock().await;
        if let Some(token) = cached.as_ref()
            && token.sp_dc == sp_dc
            && token.expires_at_ms > unix_time_ms() + MARGIN_MS
        {
            return Ok(token.token.clone());
        }
        let token = Self::get_sp_token(&self.client, sp_dc).await?;
        let value = token.token.clone();
        *cached = Some(token);
        Ok(value)
    }

    pub(super) async fn request_track_spotify(
        &self,
        spotify_id: &str,
    ) -> Result<SongLyrics, LyricsFetcherErr> {
        let sp_dc = self.settings.read().await.sp_dc.trim().to_owned();

        let token = self.sp_token(&sp_dc).await?;

        let url = format!("{SPOTIFY_LYRICS_URL}/{spotify_id}?format=json&market=from_token");
        debug!("Fetching lyrics from: {url}");

        let response = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("App-Platform", "WebPlayer")
            .header("Cookie", format!("sp_dc={sp_dc}"))
            .header("Spotify-App-Version", "1.2.46.25.g7f189073")
            .send()
            .await?;

        debug!("Lyrics response status: {}", response.status());

        if !response.status().is_success() {
            let status = response.status();
            if status.as_u16() == 401 {
                // Rejected before its stated expiry: don't reuse it for the next song
                *self.sp_token.lock().await = None;
            }
            // 404 just means Spotify has no lyrics for this track
            debug!("Lyrics request failed with status {status}");
            return Err(LyricsFetcherErr::SongLyricsNotFound());
        }

        let body: SpotifyLyricsResponse = response.json().await?;
        trace!("Response body for spotify track request: {:?}", body);

        if body.lyrics.sync_type != "LINE_SYNCED" {
            debug!(
                "Sync type is '{}', not LINE_SYNCED — skipping",
                body.lyrics.sync_type
            );
            return Err(LyricsFetcherErr::SongLyricsNotFound());
        }

        #[allow(clippy::cast_precision_loss)]
        let lrc_string: String = body
            .lyrics
            .lines
            .iter()
            .filter_map(|line| {
                let ms: u64 = line.start_time_ms.parse().ok()?;
                let minutes = ms / 60_000;
                let seconds = (ms % 60_000) as f64 / 1000.0;
                Some(format!("[{minutes:02}:{seconds:05.2}] {}", line.words))
            })
            .collect::<Vec<_>>()
            .join("\n");

        Ok(parse_lrc(&lrc_string, false))
    }
}
