//! Sends the songs this computer plays to Last.fm and ListenBrainz. Spotify never counts what
//! Spotlight's player plays, so without this those plays are missing from both.
//!
//! Plays that can't be sent, as when offline, wait in `scrobbles-pending.json` and go with the
//! next one. Last.fm needs an API key and secret built into the app; a build without them
//! offers ListenBrainz only.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::config;
use crate::models::FullTrack;

const LASTFM_KEY: Option<&str> = option_env!("SPOTLIGHT_LASTFM_KEY");
const LASTFM_SECRET: Option<&str> = option_env!("SPOTLIGHT_LASTFM_SECRET");
const LASTFM_API: &str = "https://ws.audioscrobbler.com/2.0/";
const LISTENBRAINZ_API: &str = "https://api.listenbrainz.org/1";
/// Kept for each service while it can't be reached: a few weeks of heavy listening.
const MOST_WAITING: usize = 5_000;

/// Signed in to Last.fm: the profile's name and the key that stands for it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LastfmSession {
    pub name: String,
    pub key: String,
}

/// Signed in to ListenBrainz: the profile's name and the user token pasted in.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ListenBrainzUser {
    pub name: String,
    pub token: String,
}

/// Where plays go.
#[derive(Clone, Debug, Default)]
pub struct Accounts {
    pub lastfm: Option<LastfmSession>,
    pub listenbrainz: Option<ListenBrainzUser>,
}

impl Accounts {
    pub fn any(&self) -> bool {
        self.lastfm.is_some() || self.listenbrainz.is_some()
    }
}

/// One play, as both services take it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Listen {
    /// When it began, in seconds since 1970 (UTC).
    pub at_s: i64,
    pub artists: Vec<String>,
    pub track: String,
    pub album: String,
    pub duration_ms: i32,
    pub uri: String,
}

impl Listen {
    pub fn of(track: &FullTrack, at_s: i64) -> Self {
        Self {
            at_s,
            artists: track.artists.iter().map(|artist| artist.name.clone()).filter(|name| !name.is_empty()).collect(),
            track: track.name.clone(),
            album: track.album.name.clone(),
            duration_ms: track.duration_ms,
            uri: track.uri.clone(),
        }
    }

    /// Last.fm matches on the main artist alone; the others are part of the song's page.
    fn main_artist(&self) -> &str {
        self.artists.first().map(String::as_str).unwrap_or("")
    }

    /// Songs without a name or an artist, like local files Spotify knows nothing about,
    /// are turned away by both.
    fn sendable(&self) -> bool {
        !self.track.is_empty() && !self.main_artist().is_empty()
    }
}

/// A service turned down the sign-in it was sent, so it has to be made again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lost {
    Lastfm,
    ListenBrainz,
}

pub fn lastfm_offered() -> bool {
    LASTFM_KEY.is_some_and(|key| !key.is_empty()) && LASTFM_SECRET.is_some_and(|secret| !secret.is_empty())
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("Spotlight/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default()
    })
}

// ── Last.fm ──

/// An error Last.fm answered with: its number and its words.
#[derive(Debug)]
struct LastfmError {
    code: i64,
    message: String,
}

impl std::fmt::Display for LastfmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Last.fm said {} ({})", self.message, self.code)
    }
}

impl std::error::Error for LastfmError {}

/// Last.fm's signature: every parameter but `format`, sorted by name, run together with the
/// secret on the end, through MD5.
fn lastfm_signature(params: &[(String, String)], secret: &str) -> String {
    use md5::Digest;
    let mut sorted: Vec<&(String, String)> = params.iter().filter(|(name, _)| name != "format").collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut text = String::new();
    for (name, value) in sorted {
        text.push_str(name);
        text.push_str(value);
    }
    text.push_str(secret);
    format!("{:x}", md5::Md5::digest(text.as_bytes()))
}

async fn lastfm_call(method: &str, mut params: Vec<(String, String)>) -> Result<serde_json::Value> {
    let (Some(key), Some(secret)) = (LASTFM_KEY, LASTFM_SECRET) else {
        return Err(anyhow!("this copy of Spotlight was built without a Last.fm key"));
    };
    params.push(("method".into(), method.into()));
    params.push(("api_key".into(), key.into()));
    let signature = lastfm_signature(&params, secret);
    params.push(("api_sig".into(), signature));
    params.push(("format".into(), "json".into()));
    let response = client().post(LASTFM_API).form(&params).send().await?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    if let Some(code) = body.get("error").and_then(|code| code.as_i64()) {
        let message = body.get("message").and_then(|text| text.as_str()).unwrap_or("no reason").to_string();
        return Err(LastfmError { code, message }.into());
    }
    if !status.is_success() {
        return Err(anyhow!("Last.fm answered {status}"));
    }
    Ok(body)
}

fn lastfm_code(error: &anyhow::Error) -> Option<i64> {
    error.downcast_ref::<LastfmError>().map(|error| error.code)
}

/// The first step of connecting: a token the person approves in their browser.
pub async fn lastfm_token() -> Result<String> {
    let body = lastfm_call("auth.getToken", Vec::new()).await?;
    body.get("token").and_then(|token| token.as_str()).map(str::to_string).ok_or_else(|| anyhow!("Last.fm sent no token"))
}

pub fn lastfm_approve_url(token: &str) -> String {
    format!("https://www.last.fm/api/auth/?api_key={}&token={token}", LASTFM_KEY.unwrap_or(""))
}

/// The sign-in, once the token has been approved. `None` while it hasn't been yet.
pub async fn lastfm_session(token: &str) -> Result<Option<LastfmSession>> {
    match lastfm_call("auth.getSession", vec![("token".into(), token.into())]).await {
        Ok(body) => {
            let session = body.get("session").ok_or_else(|| anyhow!("Last.fm sent no session"))?;
            let name = session.get("name").and_then(|name| name.as_str()).unwrap_or_default().to_string();
            let key = session.get("key").and_then(|key| key.as_str()).unwrap_or_default().to_string();
            if key.is_empty() {
                return Err(anyhow!("Last.fm sent an empty session"));
            }
            Ok(Some(LastfmSession { name, key }))
        }
        // 14: not approved yet.
        Err(error) if lastfm_code(&error) == Some(14) => Ok(None),
        Err(error) => Err(error),
    }
}

/// 9: the session was revoked; 4 and 26: the app's key no longer works for it.
fn lastfm_sign_in_lost(error: &anyhow::Error) -> bool {
    matches!(lastfm_code(error), Some(4 | 9 | 26))
}

async fn lastfm_now_playing(session: &LastfmSession, listen: &Listen) -> Result<()> {
    let mut params = vec![
        ("artist".to_string(), listen.main_artist().to_string()),
        ("track".to_string(), listen.track.clone()),
        ("sk".to_string(), session.key.clone()),
    ];
    if !listen.album.is_empty() {
        params.push(("album".into(), listen.album.clone()));
    }
    if listen.duration_ms > 0 {
        params.push(("duration".into(), (listen.duration_ms / 1000).to_string()));
    }
    lastfm_call("track.updateNowPlaying", params).await.map(|_| ())
}

async fn lastfm_scrobble(session: &LastfmSession, listens: &[Listen]) -> Result<()> {
    let mut params = vec![("sk".to_string(), session.key.clone())];
    for (index, listen) in listens.iter().enumerate() {
        params.push((format!("artist[{index}]"), listen.main_artist().to_string()));
        params.push((format!("track[{index}]"), listen.track.clone()));
        params.push((format!("timestamp[{index}]"), listen.at_s.to_string()));
        if !listen.album.is_empty() {
            params.push((format!("album[{index}]"), listen.album.clone()));
        }
        if listen.duration_ms > 0 {
            params.push((format!("duration[{index}]"), (listen.duration_ms / 1000).to_string()));
        }
    }
    lastfm_call("track.scrobble", params).await.map(|_| ())
}

// ── ListenBrainz ──

/// The profile a user token belongs to, or an error if it isn't one.
pub async fn listenbrainz_user(token: &str) -> Result<String> {
    let response = client()
        .get(format!("{LISTENBRAINZ_API}/validate-token"))
        .header("Authorization", format!("Token {}", token.trim()))
        .send()
        .await?;
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    if body.get("valid").and_then(|valid| valid.as_bool()) == Some(true) {
        if let Some(name) = body.get("user_name").and_then(|name| name.as_str()) {
            return Ok(name.to_string());
        }
    }
    Err(anyhow!("ListenBrainz doesn't know that token"))
}

fn listenbrainz_payload(listen: &Listen, with_time: bool) -> serde_json::Value {
    let mut info = serde_json::json!({
        "media_player": "Spotlight",
        "submission_client": "Spotlight",
        "submission_client_version": env!("CARGO_PKG_VERSION"),
        "music_service": "spotify.com",
        "artist_names": listen.artists,
    });
    if listen.duration_ms > 0 {
        info["duration_ms"] = listen.duration_ms.into();
    }
    if let Some(id) = listen.uri.strip_prefix("spotify:track:") {
        info["spotify_id"] = format!("https://open.spotify.com/track/{id}").into();
        info["origin_url"] = format!("https://open.spotify.com/track/{id}").into();
    }
    let mut metadata = serde_json::json!({
        "artist_name": listen.artists.join(", "),
        "track_name": listen.track,
        "additional_info": info,
    });
    if !listen.album.is_empty() {
        metadata["release_name"] = listen.album.clone().into();
    }
    let mut payload = serde_json::json!({ "track_metadata": metadata });
    if with_time {
        payload["listened_at"] = listen.at_s.into();
    }
    payload
}

/// Why a ListenBrainz call failed: the token turned down, or anything else.
enum ListenBrainzFailure {
    TokenTurnedDown,
    Other(anyhow::Error),
}

async fn listenbrainz_submit(user: &ListenBrainzUser, kind: &str, payload: Vec<serde_json::Value>) -> std::result::Result<(), ListenBrainzFailure> {
    let body = serde_json::json!({ "listen_type": kind, "payload": payload });
    let response = client()
        .post(format!("{LISTENBRAINZ_API}/submit-listens"))
        .header("Authorization", format!("Token {}", user.token))
        .json(&body)
        .send()
        .await
        .map_err(|error| ListenBrainzFailure::Other(error.into()))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    // Taken only when ListenBrainz itself says so: a page in front of it, like a browser
    // check, can answer 200 too.
    let said_ok = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|body| body.get("status").and_then(|status| status.as_str()).map(|status| status == "ok"))
        .unwrap_or(false);
    match status {
        status if status.is_success() && said_ok => Ok(()),
        reqwest::StatusCode::UNAUTHORIZED => Err(ListenBrainzFailure::TokenTurnedDown),
        status => {
            let said: String = text.chars().take(160).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
            Err(ListenBrainzFailure::Other(anyhow!("ListenBrainz answered {status}: {said}")))
        }
    }
}

// ── Plays waiting to be sent ──

#[derive(Default, Serialize, Deserialize)]
struct Waiting {
    #[serde(default)]
    lastfm: Vec<Listen>,
    #[serde(default)]
    listenbrainz: Vec<Listen>,
}

fn waiting_path() -> Result<PathBuf> {
    Ok(config::config_dir()?.join("scrobbles-pending.json"))
}

fn read_waiting() -> Waiting {
    waiting_path()
        .ok()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_waiting(waiting: &Waiting) {
    let Ok(path) = waiting_path() else { return };
    if waiting.lastfm.is_empty() && waiting.listenbrainz.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let partial = path.with_extension("json.partial");
    if let Ok(bytes) = serde_json::to_vec(waiting) {
        if std::fs::write(&partial, bytes).is_ok() {
            let _ = std::fs::rename(&partial, &path);
        }
    }
}

/// One send at a time, so a play can't be sent twice or lost between two of them.
fn sending() -> &'static tokio::sync::Mutex<()> {
    static SENDING: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    SENDING.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn keep_newest(list: &mut Vec<Listen>) {
    if list.len() > MOST_WAITING {
        let extra = list.len() - MOST_WAITING;
        list.drain(..extra);
    }
}

/// What sending did: how many plays went, and any service whose sign-in no longer works.
#[derive(Debug, Default)]
pub struct Sent {
    pub sent: usize,
    pub lost: Vec<Lost>,
}

/// Adds `listen`, if any, to what waits for each signed-in service, then sends all that waits.
pub async fn send(accounts: &Accounts, listen: Option<Listen>) -> Sent {
    let _sending = sending().lock().await;
    let mut waiting = tokio::task::spawn_blocking(read_waiting).await.unwrap_or_default();
    if let Some(listen) = listen.filter(Listen::sendable) {
        if accounts.lastfm.is_some() && lastfm_offered() {
            waiting.lastfm.push(listen.clone());
            keep_newest(&mut waiting.lastfm);
        }
        if accounts.listenbrainz.is_some() {
            waiting.listenbrainz.push(listen);
            keep_newest(&mut waiting.listenbrainz);
        }
    }
    let mut outcome = Sent::default();

    if let Some(session) = accounts.lastfm.as_ref().filter(|_| lastfm_offered()) {
        // Last.fm takes up to 50 at a time.
        while !waiting.lastfm.is_empty() {
            let batch = waiting.lastfm.len().min(50);
            match lastfm_scrobble(session, &waiting.lastfm[..batch]).await {
                Ok(()) => {
                    waiting.lastfm.drain(..batch);
                    outcome.sent += batch;
                }
                Err(error) => {
                    if lastfm_sign_in_lost(&error) {
                        outcome.lost.push(Lost::Lastfm);
                    } else if matches!(lastfm_code(&error), Some(6 | 7 | 13)) {
                        // Turned down for what's in it: it never will be taken, so it goes.
                        waiting.lastfm.drain(..batch);
                        continue;
                    }
                    crate::file_log(&format!("Scrobbling to Last.fm failed, kept for later: {error}"));
                    break;
                }
            }
        }
    }

    if let Some(user) = accounts.listenbrainz.as_ref() {
        while !waiting.listenbrainz.is_empty() {
            let batch = waiting.listenbrainz.len().min(100);
            let kind = if batch == 1 { "single" } else { "import" };
            let payload = waiting.listenbrainz[..batch].iter().map(|listen| listenbrainz_payload(listen, true)).collect();
            match listenbrainz_submit(user, kind, payload).await {
                Ok(()) => {
                    let first = &waiting.listenbrainz[0];
                    let what = if batch == 1 { format!("\"{}\"", first.track) } else { format!("{batch} listens") };
                    crate::file_log(&format!("ListenBrainz took {what}."));
                    waiting.listenbrainz.drain(..batch);
                    outcome.sent += batch;
                }
                Err(ListenBrainzFailure::TokenTurnedDown) => {
                    crate::file_log("ListenBrainz turned the token down, so it needs connecting again.");
                    outcome.lost.push(Lost::ListenBrainz);
                    break;
                }
                Err(ListenBrainzFailure::Other(error)) => {
                    crate::file_log(&format!("Sending to ListenBrainz failed, {} kept for later: {error}", waiting.listenbrainz.len()));
                    break;
                }
            }
        }
    }

    let _ = tokio::task::spawn_blocking(move || write_waiting(&waiting)).await;
    outcome
}

/// Tells both services what plays now. Nothing waits if it fails: it only matters right now.
pub async fn now_playing(accounts: &Accounts, listen: Listen) -> Vec<Lost> {
    let mut lost = Vec::new();
    if !listen.sendable() {
        return lost;
    }
    if let Some(session) = accounts.lastfm.as_ref().filter(|_| lastfm_offered()) {
        if let Err(error) = lastfm_now_playing(session, &listen).await {
            if lastfm_sign_in_lost(&error) {
                lost.push(Lost::Lastfm);
            }
        }
    }
    if let Some(user) = accounts.listenbrainz.as_ref() {
        if let Err(ListenBrainzFailure::TokenTurnedDown) = listenbrainz_submit(user, "playing_now", vec![listenbrainz_payload(&listen, false)]).await {
            lost.push(Lost::ListenBrainz);
        }
    }
    lost
}

/// Drops what waits for a service that was disconnected, so it isn't sent to the next one.
pub fn forget_waiting(service: Lost) {
    let mut waiting = read_waiting();
    match service {
        Lost::Lastfm => waiting.lastfm.clear(),
        Lost::ListenBrainz => waiting.listenbrainz.clear(),
    }
    write_waiting(&waiting);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Album, Artist};

    #[test]
    fn last_fm_signs_the_sorted_parameters_without_format() {
        let params = vec![
            ("track".to_string(), "b".to_string()),
            ("artist".to_string(), "a".to_string()),
            ("format".to_string(), "json".to_string()),
        ];
        // md5("artistatrackbsecret")
        use md5::Digest;
        let expected = format!("{:x}", md5::Md5::digest(b"artistatrackbsecret"));
        assert_eq!(lastfm_signature(&params, "secret"), expected);
    }

    #[test]
    fn a_listen_carries_every_artist_and_the_spotify_link() {
        let track = FullTrack {
            name: "Song".into(),
            uri: "spotify:track:abc".into(),
            duration_ms: 200_000,
            album: Album { name: "Album".into(), ..Default::default() },
            artists: vec![
                Artist { name: "One".into(), ..Default::default() },
                Artist { name: "Two".into(), ..Default::default() },
            ],
        };
        let listen = Listen::of(&track, 1_700_000_000);
        assert_eq!(listen.main_artist(), "One");
        assert!(listen.sendable());
        let payload = listenbrainz_payload(&listen, true);
        assert_eq!(payload["listened_at"], 1_700_000_000);
        assert_eq!(payload["track_metadata"]["artist_name"], "One, Two");
        assert_eq!(payload["track_metadata"]["release_name"], "Album");
        assert_eq!(payload["track_metadata"]["additional_info"]["spotify_id"], "https://open.spotify.com/track/abc");
        assert!(listenbrainz_payload(&listen, false).get("listened_at").is_none());

        let nameless = Listen { artists: Vec::new(), ..listen };
        assert!(!nameless.sendable());
    }
}
