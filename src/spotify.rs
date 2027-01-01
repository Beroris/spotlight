use anyhow::{anyhow, Result};
use reqwest::{header::CONTENT_LENGTH, Client, Method, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;

use crate::models::{Device, DevicesResponse, FullTrack, PlaybackState, PlaylistItem, PlaylistPage, PlaylistTrackItem, PlaylistTracksPage, QueueResponse, SavedTracksPage, SearchTracksResponse, TokenStore};

#[derive(Debug, Clone)]
pub struct RateLimitError {
    pub retry_after_secs: u64,
}

impl std::fmt::Display for RateLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{ASKED_TO_WAIT}, {} to go", wait_in_words(self.retry_after_secs))
    }
}

impl std::error::Error for RateLimitError {}

/// How every message about Spotify's limit begins.
pub const ASKED_TO_WAIT: &str = "Spotify asked Spotlight to wait";

fn wait_in_words(secs: u64) -> String {
    let (count, unit) = match secs {
        0..=89 => (secs.max(1), "second"),
        90..=5_399 => ((secs + 30) / 60, "minute"),
        _ => ((secs + 1_800) / 3_600, "hour"),
    };
    format!("about {count} {unit}{}", if count == 1 { "" } else { "s" })
}

/// The requests made since the time beside them, by what they were for. Spotify counts them
/// over all of an account's copies of Spotlight, and doesn't say how many it allows.
static REQUESTS: std::sync::Mutex<Option<(std::time::Instant, std::collections::BTreeMap<String, u32>)>> = std::sync::Mutex::new(None);

/// Counts a request, and puts the count in the log once an hour, or when Spotify has just asked
/// to wait: which ones use up the allowance shows nowhere else.
fn count_request(url: &str, told_to_wait: Option<u64>) {
    const EVERY: Duration = Duration::from_secs(3_600);
    let mut requests = REQUESTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (since, counts) = requests.get_or_insert_with(|| (std::time::Instant::now(), Default::default()));
    if told_to_wait.is_none() {
        *counts.entry(request_kind(url)).or_default() += 1;
    }
    let to_log = told_to_wait.is_some() || since.elapsed() >= EVERY;
    let note = |day: &mut DayCount, now| match told_to_wait {
        Some(secs) => day.told_to_wait(now, secs),
        None => day.count += 1,
    };
    let today = count_for_the_day(note, to_log);
    if to_log {
        let limit = told_to_wait.map(|secs| format!("Spotify asked Spotlight to wait {secs} s. ")).unwrap_or_default();
        crate::file_log(&format!("{limit}{}", in_the_log(*since, counts, &today)));
        *requests = None;
    }
}

/// Puts what was counted since the last time in the log, and the day's count on disk, as
/// Spotlight closes. The next run counts on from there.
pub fn keep_count() {
    let counted = REQUESTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    let Some((since, counts)) = counted else { return };
    let today = count_for_the_day(|_, _| {}, true);
    crate::file_log(&in_the_log(since, &counts, &today));
}

fn in_the_log(since: std::time::Instant, counts: &std::collections::BTreeMap<String, u32>, today: &DayCount) -> String {
    let list = counts.iter().map(|(kind, count)| format!("{kind} {count}")).collect::<Vec<_>>().join(", ");
    let (minutes, sum) = (since.elapsed().as_secs() / 60, counts.values().sum::<u32>());
    format!("Requests to Spotify in the last {minutes} min: {sum} ({list}). {} since {}", today.count, crate::local_clock(today.since_epoch))
}

const DAY_SECS: u64 = 24 * 3_600;
/// A wait at least this long lasts until Spotify's day is over.
const FOR_THE_DAY_SECS: u64 = 600;

/// This computer's requests in one of Spotify's days, kept between runs. Every long wait has
/// ended at the same time of day, about 12:30, whenever it began: that's when Spotify starts
/// counting again. All of an account's copies of Spotlight share what it allows in a day, and
/// each counts only its own.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct DayCount {
    since_epoch: u64,
    ends_epoch: u64,
    count: u32,
}

impl DayCount {
    /// The first one. `a_wait_ended` is when some long wait ends or ended: Spotify's day ends at
    /// that time. Until one is known, a day is any 24 hours.
    fn starting(now: u64, a_wait_ended: Option<u64>) -> Self {
        let into_the_day = a_wait_ended.map_or(0, |ended| (now % DAY_SECS + DAY_SECS - ended % DAY_SECS) % DAY_SECS);
        Self { since_epoch: now, ends_epoch: now + DAY_SECS - into_the_day, count: 0 }
    }

    /// Starts the next day once this one is over. Returns the one that ended, if anything was
    /// asked for in it.
    fn turn(&mut self, now: u64) -> Option<Self> {
        // The clock was set back, or this comes from a file that says something odd.
        if self.ends_epoch > now + DAY_SECS || self.since_epoch > now {
            *self = Self::starting(now, Some(self.ends_epoch));
            return None;
        }
        if now < self.ends_epoch {
            return None;
        }
        let since_epoch = now - (now - self.ends_epoch) % DAY_SECS;
        let ended = std::mem::replace(self, Self { since_epoch, ends_epoch: since_epoch + DAY_SECS, count: 0 });
        (ended.count > 0).then_some(ended)
    }

    /// Spotify asked for a wait of `secs`. A long one lasts until its day is over.
    fn told_to_wait(&mut self, now: u64, secs: u64) {
        if (FOR_THE_DAY_SECS..=DAY_SECS).contains(&secs) {
            self.ends_epoch = now + secs;
        }
    }
}

/// Has `note` count a request towards the day, or what else there is to note at the time it's
/// given. `save` puts it on disk now, rather than when it's next due.
fn count_for_the_day(note: impl FnOnce(&mut DayCount, u64), save: bool) -> DayCount {
    const SAVED_EVERY: Duration = Duration::from_secs(60);
    static TODAY: std::sync::Mutex<Option<(DayCount, std::time::Instant)>> = std::sync::Mutex::new(None);
    let file = crate::config::config_dir().ok().map(|folder| folder.join("requests-today.json"));
    let now = crate::config::now_epoch();
    let mut today = TODAY.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (day, saved_at) = today.get_or_insert_with(|| {
        let kept = file.as_ref().and_then(|path| std::fs::read(path).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok());
        // One that is over may have been a short one, which says nothing of the day.
        let ends = || {
            let wait = serde_json::from_slice::<KeptWait>(&std::fs::read(wait_file()?).ok()?).ok()?;
            (wait.until_epoch > now + FOR_THE_DAY_SECS).then_some(wait.until_epoch)
        };
        (kept.unwrap_or_else(|| DayCount::starting(now, ends())), std::time::Instant::now())
    });
    let ended = day.turn(now);
    note(day, now);
    if save || ended.is_some() || saved_at.elapsed() >= SAVED_EVERY {
        if let (Some(path), Ok(bytes)) = (file, serde_json::to_vec(&*day)) {
            let _ = std::fs::write(path, bytes);
        }
        *saved_at = std::time::Instant::now();
    }
    if let Some(ended) = ended {
        let (from, to) = (crate::local_clock(ended.since_epoch), crate::local_clock(ended.ends_epoch));
        crate::file_log(&format!("Spotify's day is over. Requests from this computer, {from} to {to}: {}", ended.count));
    }
    day.clone()
}

/// What a request is for: its address without the ids in it.
fn request_kind(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    let path = path.split_once("/v1/").map_or(path, |(_, path)| path);
    path.split('/').filter(|part| part.len() < 20).collect::<Vec<_>>().join("/")
}

/// When Spotify last said to wait until, in ms since Spotlight started. Not by the wall clock,
/// which setting back could stretch the wait by. Its limit counts every
/// request the app makes, so background checks hold off for all of them.
static QUIET_UNTIL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// How often Spotify has refused a request that counts since Spotlight started.
static TIMES_REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// [`TIMES_REFUSED`]. More than before means something was refused in between, also if the wait
/// that came with it is over by now.
pub fn times_refused() -> u64 {
    TIMES_REFUSED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The longest one wait lasts before background checks look again. The whole of Spotify's
/// Retry-After is still kept to: asking sooner only makes it longer.
const LONGEST_RATE_LIMIT_WAIT: Duration = Duration::from_secs(600);

fn clock_ms() -> u64 {
    static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    STARTED.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// Added to every wait. Spotify gives it in whole seconds, and refuses what comes a moment too
/// soon: on 28 December 2026 two computers asked as the wait ended, and were told to wait 1 s more.
const A_LITTLE_LONGER: Duration = Duration::from_secs(3);

/// When a wait with `left_secs` to go is over, by [`clock_ms`].
fn over_at(now_ms: u64, left_secs: u64) -> u64 {
    now_ms.saturating_add(left_secs.saturating_mul(1_000)).saturating_add(A_LITTLE_LONGER.as_millis() as u64)
}

/// How long background checks should still wait after Spotify last asked to slow down.
pub fn rate_limit_wait() -> Option<Duration> {
    let left = QUIET_UNTIL_MS.load(std::sync::atomic::Ordering::Relaxed).saturating_sub(clock_ms());
    (left > 0).then(|| Duration::from_millis(left).min(LONGEST_RATE_LIMIT_WAIT))
}

/// The whole of what is left of the wait Spotify asked for, as the error a request would get.
pub fn rate_limited() -> Option<RateLimitError> {
    let left = QUIET_UNTIL_MS.load(std::sync::atomic::Ordering::Relaxed).saturating_sub(clock_ms());
    (left > 0).then(|| RateLimitError { retry_after_secs: left.div_ceil(1000) })
}

/// A wait as it is kept between runs: when it ends by the wall clock, and which Client ID it is
/// for. Spotify counts requests by Client ID.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct KeptWait {
    until_epoch: u64,
    client_id: String,
}

/// The wait there is, and the Client ID requests are made with.
static KEPT_WAIT: std::sync::Mutex<(String, Option<KeptWait>)> = std::sync::Mutex::new((String::new(), None));
/// A shorter wait is over before a restart, so it isn't kept.
const WORTH_KEEPING_SECS: u64 = 60;
/// The longest wait taken from an earlier run. Spotify's have been under a day, and the wall
/// clock can have been set back since.
const LONGEST_KEPT_SECS: u64 = 24 * 3_600;

fn kept_wait() -> std::sync::MutexGuard<'static, (String, Option<KeptWait>)> {
    KEPT_WAIT.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn wait_file() -> Option<std::path::PathBuf> {
    Some(crate::config::config_dir().ok()?.join("asked-to-wait.json"))
}

/// How much of a kept wait is left at `now`, if it was for this Client ID.
fn left_of(kept: &KeptWait, client_id: &str, now: u64) -> Option<u64> {
    let left = kept.until_epoch.saturating_sub(now);
    (kept.client_id == client_id && (1..=LONGEST_KEPT_SECS).contains(&left)).then_some(left)
}

/// Requests are made with this Client ID from now on. A wait Spotify asked of it before is kept
/// to, also one from before a restart: opening Spotlight again used to send a few requests
/// before it was told of the wait again. One asked of another Client ID no longer counts.
pub fn requests_are_for(client_id: &str) {
    let mut kept = kept_wait();
    if kept.0 == client_id {
        return;
    }
    kept.0 = client_id.to_string();
    kept.1 = wait_file()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<KeptWait>(&bytes).ok())
        .filter(|wait| left_of(wait, client_id, crate::config::now_epoch()).is_some());
    let left = kept.1.as_ref().and_then(|wait| left_of(wait, client_id, crate::config::now_epoch()));
    let until = left.map_or(0, |left| over_at(clock_ms(), left));
    QUIET_UNTIL_MS.store(until, std::sync::atomic::Ordering::Relaxed);
    if let Some(left) = left {
        crate::file_log(&format!("Spotify's wait from before still has {left} s to go, so it isn't asked for anything until then"));
    }
}

/// After the computer slept. On a Mac and on Linux the app's own count of time stands still
/// meanwhile, so the wait is counted anew by the wall clock.
pub fn woke() {
    let kept = kept_wait();
    let Some(wait) = &kept.1 else { return };
    let left = left_of(wait, &kept.0, crate::config::now_epoch()).unwrap_or(0);
    QUIET_UNTIL_MS.fetch_min(over_at(clock_ms(), left), std::sync::atomic::Ordering::Relaxed);
}

fn keep_wait(secs: u64) {
    if secs < WORTH_KEEPING_SECS {
        return;
    }
    let mut kept = kept_wait();
    let wait = KeptWait { until_epoch: crate::config::now_epoch().saturating_add(secs), client_id: kept.0.clone() };
    if let (Some(path), Ok(bytes)) = (wait_file(), serde_json::to_vec(&wait)) {
        let _ = std::fs::write(path, bytes);
    }
    kept.1 = Some(wait);
}

/// Where the player's state and its commands are.
const PLAYER_URL: &str = "https://api.spotify.com/v1/me/player";
/// How long one of them may take. Other requests get the client's longer limit.
const PLAYER_TIMEOUT: Duration = Duration::from_secs(6);

/// How many songs a long list shows at first, and how many more each time more are asked for.
pub const SONGS_PER_PART: usize = 500;
/// The same for the playlists in the library.
pub const PLAYLISTS_PER_PART: usize = 200;

/// Part of a long list on Spotify, from where it was asked for.
pub struct Part<T> {
    pub items: Vec<T>,
    /// How long the whole list is, as Spotify counts it.
    pub total: usize,
    /// Where the next part starts in Spotify's list, while there's more.
    pub more_from: Option<usize>,
}

/// What a search across every kind found.
#[derive(Default)]
pub struct Found {
    pub tracks: Vec<FullTrack>,
    pub artists: Vec<FoundItem>,
    pub albums: Vec<FoundItem>,
    pub playlists: Vec<FoundItem>,
}

/// An artist, album or playlist found: `by` is the album's artists or the playlist's owner.
#[derive(Clone)]
pub struct FoundItem {
    pub name: String,
    pub uri: String,
    pub by: String,
    /// Its picture, the largest Spotify has.
    pub image_url: Option<String>,
    /// When an album came out.
    pub release_date: Option<String>,
}

/// A page of a list as Spotify sends it.
trait Page {
    type Item;
    /// What it holds, how many entries that was before any that can't be shown were left
    /// out, where the next page is, and how long the whole list is.
    fn open(self) -> (Vec<Self::Item>, usize, Option<String>, usize);
}

impl Page for PlaylistPage {
    type Item = PlaylistItem;
    fn open(self) -> (Vec<PlaylistItem>, usize, Option<String>, usize) {
        let read = self.items.len();
        (self.items, read, self.next, self.total.unwrap_or(0) as usize)
    }
}

impl Page for SavedTracksPage {
    type Item = FullTrack;
    fn open(self) -> (Vec<FullTrack>, usize, Option<String>, usize) {
        let read = self.items.len();
        (self.items.into_iter().map(|item| item.track).collect(), read, self.next, self.total.unwrap_or(0) as usize)
    }
}

impl Page for PlaylistTracksPage {
    type Item = FullTrack;
    fn open(self) -> (Vec<FullTrack>, usize, Option<String>, usize) {
        let read = self.items.len();
        // Local files and songs taken off Spotify come without one.
        let tracks = self.items.into_iter().filter_map(|item: PlaylistTrackItem| item.track).collect();
        (tracks, read, self.next, self.total.unwrap_or(0) as usize)
    }
}

/// `url` with `limit` and `offset` added.
fn paged(url: &str, limit: usize, offset: usize) -> String {
    let joiner = if url.contains('?') { '&' } else { '?' };
    format!("{url}{joiner}limit={limit}&offset={offset}")
}

/// Where the pages after the first start, for a part of about `count` entries from `from` on
/// in a list `total` long, when the first page held `first_read` entries and there is more.
fn later_pages(from: usize, first_read: usize, count: usize, total: usize, more: bool) -> Vec<usize> {
    if !more || first_read == 0 {
        return Vec::new();
    }
    // A list Spotify gave no length for is read as far as was asked.
    let end = if total == 0 { from + count } else { (from + count).min(total) };
    (from + first_read..end).step_by(first_read).collect()
}

/// Runs `tasks` together and gives their results in the order the tasks came in.
pub(crate) async fn join_in_order<F: std::future::Future>(tasks: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut tasks: Vec<_> = tasks.into_iter().map(|task| (Box::pin(task), None)).collect();
    std::future::poll_fn(|context| {
        let mut waiting = false;
        for (task, result) in tasks.iter_mut() {
            if result.is_none() {
                match task.as_mut().poll(context) {
                    std::task::Poll::Ready(value) => *result = Some(value),
                    std::task::Poll::Pending => waiting = true,
                }
            }
        }
        if waiting { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
    })
    .await;
    tasks.into_iter().filter_map(|(_, result)| result).collect()
}

#[derive(Clone)]
pub struct SpotifyApi {
    http: Client,
}

impl SpotifyApi {
    pub fn new() -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(12))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
            .expect("valid Spotify HTTP client configuration");
        Self { http }
    }

    /// The connection pool, for other requests that would otherwise set up their own.
    pub fn http(&self) -> &Client {
        &self.http
    }

    pub async fn current_playback(&self, token: &TokenStore) -> Result<Option<PlaybackState>> {
        let response = self.request(token, Method::GET, "https://api.spotify.com/v1/me/player", None).await?;
        if response.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        let mut playback: PlaybackState = response.json().await?;
        // Spotify can go on saying a song plays after the device playing it has gone, and
        // then names no device. Nothing can be heard, so it counts as paused.
        if playback.device.is_none() {
            playback.is_playing = false;
        }
        Ok(Some(playback))
    }

    pub async fn queue(&self, token: &TokenStore) -> Result<QueueResponse> {
        let response = self.request(token, Method::GET, "https://api.spotify.com/v1/me/player/queue", None).await?;
        Ok(response.json().await?)
    }

    pub async fn devices(&self, token: &TokenStore) -> Result<Vec<Device>> {
        let response = self.request(token, Method::GET, "https://api.spotify.com/v1/me/player/devices", None).await?;
        Ok(response.json::<DevicesResponse>().await?.devices)
    }

    /// About `count` entries of the list at `list` from `from` on, in pages of `page_size`.
    ///
    /// The first page says how long the list is, and the pages after it are then asked for
    /// together. One after another, with a pause between, 500 songs took around two seconds
    /// to come and 500 liked songs nearer four.
    async fn part<P: Page + serde::de::DeserializeOwned>(&self, token: &TokenStore, list: &str, page_size: usize, from: usize, count: usize) -> Result<Part<P::Item>> {
        let page: P = self.request(token, Method::GET, &paged(list, page_size, from), None).await?.json().await?;
        let (mut items, first_read, mut next, total) = page.open();
        let mut read = first_read;
        let mut last_read = first_read;
        // Spotify may give fewer to a page than asked for. The next page starts where this
        // one ended either way.
        let starts = later_pages(from, first_read, count, total, next.is_some());
        let pages = starts.iter().map(|start| async move {
            let page: P = self.request(token, Method::GET, &paged(list, first_read, *start), None).await?.json().await?;
            Ok::<_, anyhow::Error>(page.open())
        });
        for page in join_in_order(pages).await {
            let (page_items, page_read, page_next, _) = page?;
            items.extend(page_items);
            read += page_read;
            last_read = page_read;
            next = page_next;
            // A page that came short ends the part there, so no songs are skipped over.
            if page_read < first_read {
                break;
            }
        }
        let more_from = next.filter(|_| last_read > 0).map(|_| from + read);
        Ok(Part { items, total: total.max(from + read), more_from })
    }

    /// The playlists in the library, `count` of them from `from` on.
    pub async fn playlists(&self, token: &TokenStore, from: usize, count: usize) -> Result<Part<PlaylistItem>> {
        self.part::<PlaylistPage>(token, "https://api.spotify.com/v1/me/playlists", 50, from, count).await
    }

    pub async fn liked_songs(&self, token: &TokenStore, from: usize, count: usize) -> Result<Part<FullTrack>> {
        self.part::<SavedTracksPage>(token, "https://api.spotify.com/v1/me/tracks", 50, from, count).await
    }

    pub async fn playlist_tracks(&self, token: &TokenStore, playlist_id: &str, from: usize, count: usize) -> Result<Part<FullTrack>> {
        let url = format!("https://api.spotify.com/v1/playlists/{}/items", urlencoding::encode(playlist_id));
        self.part::<PlaylistTracksPage>(token, &url, 100, from, count).await
    }

    pub async fn playlist_tracks_by_href(&self, token: &TokenStore, href: &str, from: usize, count: usize) -> Result<Part<FullTrack>> {
        self.part::<PlaylistTracksPage>(token, href, 100, from, count).await
    }

    pub async fn playlist_image_url(&self, token: &TokenStore, playlist_id: &str) -> Result<Option<String>> {
        let response = self
            .request(
                token,
                Method::GET,
                &format!(
                    "https://api.spotify.com/v1/playlists/{}/images",
                    urlencoding::encode(playlist_id)
                ),
                None,
            )
            .await?;
        let images: Vec<crate::models::AlbumImage> = response.json().await?;
        Ok(images.into_iter().next().map(|image| image.url))
    }

    pub async fn transfer(&self, token: &TokenStore, device_id: &str, play: bool) -> Result<()> {
        self.request(
            token,
            Method::PUT,
            "https://api.spotify.com/v1/me/player",
            Some(json!({ "device_ids": [device_id], "play": play })),
        ).await?;
        Ok(())
    }

    /// Start music on a device. Spotify moves playback there by itself, so we
    /// do not transfer first: a transfer loads the previous session onto the
    /// device, and Spotify can keep reporting that session after the new music
    /// starts. Transfer is only the fallback for a device that refuses.
    async fn start_on_device(&self, token: &TokenStore, device_id: &str, body: Value) -> Result<()> {
        let url = format!("https://api.spotify.com/v1/me/player/play?device_id={}", urlencoding::encode(device_id));
        match self.request(token, Method::PUT, &url, Some(body.clone())).await {
            Ok(_) => Ok(()),
            Err(error) if error.downcast_ref::<RateLimitError>().is_some() => Err(error),
            // A device that doesn't answer won't answer a transfer either. Trying only makes
            // the wait three times as long before the music can start somewhere else.
            Err(error) if error.downcast_ref::<reqwest::Error>().is_some_and(|error| error.is_timeout()) => Err(error),
            // Nor does one Spotify doesn't know.
            Err(error) if error.to_string().to_ascii_lowercase().contains("device not found") => Err(error),
            Err(_) => {
                self.transfer(token, device_id, false).await?;
                tokio::time::sleep(Duration::from_millis(300)).await;
                self.request(token, Method::PUT, &url, Some(body)).await?;
                Ok(())
            }
        }
    }

    pub async fn play_playlist(&self, token: &TokenStore, device_id: &str, context_uri: &str) -> Result<()> {
        self.start_on_device(token, device_id, json!({ "context_uri": context_uri })).await
    }

    pub async fn play_context_from_track(
        &self,
        token: &TokenStore,
        device_id: &str,
        context_uri: &str,
        track_uri: &str,
    ) -> Result<()> {
        self.start_on_device(
            token,
            device_id,
            json!({
                "context_uri": context_uri,
                "offset": { "uri": track_uri },
            }),
        ).await
    }

    pub async fn play_track(&self, token: &TokenStore, device_id: &str, track_uri: &str) -> Result<()> {
        self.start_on_device(token, device_id, json!({ "uris": [track_uri] })).await
    }

    /// Start partway into the first track. A separate seek right after play
    /// can arrive before the track has loaded and get lost.
    pub async fn play_tracks_at(&self, token: &TokenStore, device_id: &str, track_uris: &[String], position_ms: i32) -> Result<()> {
        self.start_on_device(token, device_id, json!({ "uris": track_uris, "position_ms": position_ms.max(0) })).await
    }

    pub async fn play_tracks(&self, token: &TokenStore, device_id: &str, track_uris: &[String]) -> Result<()> {
        self.start_on_device(token, device_id, json!({ "uris": track_uris })).await
    }

    pub async fn add_to_queue(&self, token: &TokenStore, device_id: Option<&str>, track_uri: &str) -> Result<()> {
        let mut url = format!(
            "https://api.spotify.com/v1/me/player/queue?uri={}",
            urlencoding::encode(track_uri)
        );
        if let Some(device_id) = device_id {
            url.push_str("&device_id=");
            url.push_str(&urlencoding::encode(device_id));
        }
        self.request(token, Method::POST, &url, None).await?;
        Ok(())
    }

    /// Whether each of `uris`, 40 at most, is saved.
    pub async fn library_contains(&self, token: &TokenStore, uris: &[String]) -> Result<Vec<bool>> {
        let list = uris.iter().map(|uri| urlencoding::encode(uri)).collect::<Vec<_>>().join(",");
        let url = format!("https://api.spotify.com/v1/me/library/contains?uris={list}");
        let response = self.request(token, Method::GET, &url, None).await?;
        let saved: Vec<bool> = response.json().await?;
        anyhow::ensure!(saved.len() == uris.len(), "asked about {} songs and told about {}", uris.len(), saved.len());
        Ok(saved)
    }

    pub async fn set_in_library(&self, token: &TokenStore, uri: &str, saved: bool) -> Result<()> {
        let url = format!("https://api.spotify.com/v1/me/library?uris={}", urlencoding::encode(uri));
        let method = if saved { Method::PUT } else { Method::DELETE };
        self.request(token, method, &url, None).await?;
        Ok(())
    }

    /// When the liked song at `offset` was liked, if the song there is still `uri`.
    pub async fn liked_added_at(&self, token: &TokenStore, offset: usize, uri: &str) -> Option<String> {
        let url = format!("https://api.spotify.com/v1/me/tracks?limit=1&offset={offset}");
        let page: Value = self.request(token, Method::GET, &url, None).await.ok()?.json().await.ok()?;
        let item = page.get("items")?.get(0)?;
        if item.get("track")?.get("uri")?.as_str()? != uri {
            return None;
        }
        item.get("added_at")?.as_str().map(str::to_string)
    }

    /// Likes a song as of an earlier moment, which puts it back where it was in Liked Songs
    /// rather than at the top.
    pub async fn like_as_of(&self, token: &TokenStore, uri: &str, added_at: &str) -> Result<()> {
        let id = uri.rsplit(':').next().unwrap_or_default();
        let body = json!({ "timestamped_ids": [{ "id": id, "added_at": added_at }] });
        self.request(token, Method::PUT, "https://api.spotify.com/v1/me/tracks", Some(body)).await?;
        Ok(())
    }

    pub async fn add_tracks_to_playlist(&self, token: &TokenStore, playlist_id: &str, track_uris: &[String]) -> Result<Option<String>> {
        let response = self
            .request(
                token,
                Method::POST,
                &format!("https://api.spotify.com/v1/playlists/{}/items", urlencoding::encode(playlist_id)),
                Some(json!({ "uris": track_uris })),
            )
            .await?;
        // They're in, whether or not the answer can be read.
        let answer = response.json::<Value>().await.unwrap_or_default();
        Ok(answer.get("snapshot_id").and_then(Value::as_str).map(str::to_string))
    }

    /// The signed-in account's id.
    pub async fn account_id(&self, token: &TokenStore) -> Result<String> {
        let me: Value = self.request(token, Method::GET, "https://api.spotify.com/v1/me", None).await?.json().await?;
        me.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string).ok_or_else(|| anyhow!("Spotify didn't say which account this is"))
    }

    /// A new private playlist in the account, empty.
    pub async fn create_playlist(&self, token: &TokenStore, name: &str) -> Result<PlaylistItem> {
        let body = json!({ "name": name, "public": false });
        let response = match self.request(token, Method::POST, "https://api.spotify.com/v1/me/playlists", Some(body.clone())).await {
            Ok(response) => response,
            // Any other failure, such as an answer that came too late, can come after Spotify
            // made the playlist. Asking again would make a second one.
            Err(error) if !address_refused(&error) => return Err(error),
            // Where it was before Spotify moved it: under the account's id.
            Err(first) => {
                let Ok(user) = self.account_id(token).await else { return Err(first) };
                let url = format!("https://api.spotify.com/v1/users/{}/playlists", urlencoding::encode(&user));
                self.request(token, Method::POST, &url, Some(body)).await?
            }
        };
        Ok(response.json().await?)
    }

    /// The last 50 songs Spotify has counted on this account, newest first, each with when
    /// it was played in milliseconds since 1970.
    pub async fn recently_played(&self, token: &TokenStore) -> Result<Vec<(i64, FullTrack)>> {
        let response = self.request(token, Method::GET, "https://api.spotify.com/v1/me/player/recently-played?limit=50", None).await?;
        let page: crate::models::RecentlyPlayedPage = response.json().await?;
        // Spotify sends them newest first, so one it gives no readable time keeps its place
        // by taking the time of the one before.
        let mut last_at = i64::MAX;
        Ok(page
            .items
            .into_iter()
            .map(|item| {
                last_at = crate::history::parse_time_ms(&item.played_at).unwrap_or(last_at);
                (last_at, item.track)
            })
            .collect())
    }

    pub async fn track(&self, token: &TokenStore, track_id: &str) -> Result<FullTrack> {
        let response = self
            .request(
                token,
                Method::GET,
                &format!("https://api.spotify.com/v1/tracks/{}", urlencoding::encode(track_id)),
                None,
            )
            .await?;
        Ok(response.json().await?)
    }

    pub async fn search_tracks(&self, token: &TokenStore, query: &str, limit: u8) -> Result<Vec<FullTrack>> {
        let limit = limit.clamp(1, 10);
        let response = self
            .request(
                token,
                Method::GET,
                &format!(
                    "https://api.spotify.com/v1/search?q={}&type=track&limit={}",
                    urlencoding::encode(query),
                    limit
                ),
                None,
            )
            .await?;
        Ok(response.json::<SearchTracksResponse>().await?.tracks.items)
    }

    /// Songs, artists, albums and playlists for `query`, the few best of each `types` names
    /// (Spotify's own words: "track,artist,album,playlist").
    pub async fn search_everything(&self, token: &TokenStore, query: &str, types: &str, limit: u8) -> Result<Found> {
        #[derive(serde::Deserialize)]
        #[serde(bound = "T: serde::Deserialize<'de>")]
        struct Page<T> {
            // Spotify leaves gaps in playlist results: a `null` for each it can't show.
            #[serde(default = "Vec::new")]
            items: Vec<Option<T>>,
        }
        impl<T> Default for Page<T> {
            fn default() -> Self {
                Self { items: Vec::new() }
            }
        }
        #[derive(serde::Deserialize)]
        struct Named {
            name: String,
            uri: String,
            #[serde(default)]
            artists: Vec<crate::models::Artist>,
            #[serde(default)]
            owner: Option<Owner>,
            // A playlist with no picture has `null` here.
            #[serde(default)]
            images: Option<Vec<crate::models::AlbumImage>>,
            #[serde(default)]
            release_date: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Owner {
            #[serde(default)]
            display_name: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Response {
            #[serde(default)]
            tracks: Option<Page<FullTrack>>,
            #[serde(default)]
            artists: Option<Page<Named>>,
            #[serde(default)]
            albums: Option<Page<Named>>,
            #[serde(default)]
            playlists: Option<Page<Named>>,
        }
        let url = format!(
            "https://api.spotify.com/v1/search?q={}&type={}&limit={}",
            urlencoding::encode(query),
            types,
            limit.clamp(1, 10)
        );
        let response = self.request(token, Method::GET, &url, None).await?.json::<Response>().await?;
        let found = |page: Option<Page<Named>>| -> Vec<FoundItem> {
            page.unwrap_or_default()
                .items
                .into_iter()
                .flatten()
                .map(|item| FoundItem {
                    by: if item.artists.is_empty() {
                        item.owner.and_then(|owner| owner.display_name).unwrap_or_default()
                    } else {
                        item.artists.iter().map(|artist| artist.name.as_str()).collect::<Vec<_>>().join(", ")
                    },
                    image_url: item.images.as_ref().and_then(|images| images.first()).map(|image| image.url.clone()),
                    release_date: item.release_date.clone(),
                    name: item.name,
                    uri: item.uri,
                })
                .collect()
        };
        Ok(Found {
            tracks: response.tracks.unwrap_or_default().items.into_iter().flatten().collect(),
            artists: found(response.artists),
            albums: found(response.albums),
            playlists: found(response.playlists),
        })
    }

    /// An artist's name, from their id.
    pub async fn artist_name(&self, token: &TokenStore, artist_id: &str) -> Result<String> {
        #[derive(serde::Deserialize)]
        struct Named {
            name: String,
        }
        let url = format!("https://api.spotify.com/v1/artists/{}", urlencoding::encode(artist_id));
        Ok(self.request(token, Method::GET, &url, None).await?.json::<Named>().await?.name)
    }

    pub async fn artist_image_url(&self, token: &TokenStore, artist_id: &str) -> Result<Option<String>> {
        #[derive(serde::Deserialize)]
        struct ArtistImages {
            #[serde(default)]
            images: Vec<crate::models::AlbumImage>,
        }
        let url = format!("https://api.spotify.com/v1/artists/{}", urlencoding::encode(artist_id));
        let response = self.request(token, Method::GET, &url, None).await?;
        Ok(response.json::<ArtistImages>().await?.images.into_iter().next().map(|image| image.url))
    }

    /// An artist's songs. Spotify no longer offers top tracks to apps like this
    /// one and caps search pages at 10, so this walks a few pages of search: `pages` of them.
    pub async fn artist_tracks(&self, token: &TokenStore, artist: &str, pages: std::ops::Range<usize>) -> Result<Vec<FullTrack>> {
        let query = format!("artist:\"{artist}\"");
        let query = urlencoding::encode(&query);
        let page = |page: usize| {
            let query = &query;
            async move {
                let url = format!("https://api.spotify.com/v1/search?q={query}&type=track&limit=10&offset={}", page * 10);
                let response = self.request(token, Method::GET, &url, None).await?;
                Ok::<_, anyhow::Error>(response.json::<SearchTracksResponse>().await?.tracks.items)
            }
        };
        // Asked for together: one after another, ten pages took about three seconds, which
        // was most of the wait for an artist's page.
        let mut all: Vec<FullTrack> = Vec::new();
        for items in join_in_order(pages.map(page)).await {
            let items = items?;
            // Pages can come back short with more after them, so only an empty one ends it.
            if items.is_empty() {
                break;
            }
            all.extend(items.into_iter().filter(|track| {
                track.artists.iter().any(|candidate| candidate.name.eq_ignore_ascii_case(artist))
            }));
        }
        Ok(all)
    }

    /// Every song on an album. Album listings leave the album off each song, so
    /// it's filled in from the one passed here.
    pub async fn album_tracks(&self, token: &TokenStore, album: &crate::models::Album) -> Result<Vec<FullTrack>> {
        #[derive(serde::Deserialize)]
        struct AlbumTrack {
            name: String,
            uri: String,
            duration_ms: i32,
            artists: Vec<crate::models::Artist>,
        }
        #[derive(serde::Deserialize)]
        struct AlbumTracksPage {
            items: Vec<AlbumTrack>,
            next: Option<String>,
        }
        let id = album.id.as_deref().ok_or_else(|| anyhow!("that song has no album"))?;
        let mut url = format!("https://api.spotify.com/v1/albums/{}/tracks?limit=50", urlencoding::encode(id));
        let mut all = Vec::new();
        loop {
            let response = self.request(token, Method::GET, &url, None).await?;
            let page: AlbumTracksPage = response.json().await?;
            all.extend(page.items.into_iter().map(|track| FullTrack {
                name: track.name,
                uri: track.uri,
                duration_ms: track.duration_ms,
                album: album.clone(),
                artists: track.artists,
            }));
            match page.next {
                Some(next) => url = next,
                None => return Ok(all),
            }
        }
    }

    pub async fn pause(&self, token: &TokenStore, device_id: Option<&str>) -> Result<()> {
        let url = endpoint_with_device("https://api.spotify.com/v1/me/player/pause", device_id);
        self.request(token, Method::PUT, &url, None).await?;
        Ok(())
    }

    pub async fn resume(&self, token: &TokenStore, device_id: Option<&str>) -> Result<()> {
        let url = endpoint_with_device("https://api.spotify.com/v1/me/player/play", device_id);
        self.request(token, Method::PUT, &url, None).await?;
        Ok(())
    }

    pub async fn next(&self, token: &TokenStore, device_id: Option<&str>) -> Result<()> {
        let url = endpoint_with_device("https://api.spotify.com/v1/me/player/next", device_id);
        self.request(token, Method::POST, &url, None).await?;
        Ok(())
    }

    pub async fn previous(&self, token: &TokenStore, device_id: Option<&str>) -> Result<()> {
        let url = endpoint_with_device("https://api.spotify.com/v1/me/player/previous", device_id);
        self.request(token, Method::POST, &url, None).await?;
        Ok(())
    }

    pub async fn seek(&self, token: &TokenStore, device_id: Option<&str>, position_ms: i32) -> Result<()> {
        let mut url = format!("https://api.spotify.com/v1/me/player/seek?position_ms={position_ms}");
        if let Some(device_id) = device_id {
            url.push_str("&device_id=");
            url.push_str(&urlencoding::encode(device_id));
        }
        self.request(token, Method::PUT, &url, None).await?;
        Ok(())
    }

    pub async fn volume(&self, token: &TokenStore, device_id: Option<&str>, volume_percent: i32) -> Result<()> {
        let mut url = format!("https://api.spotify.com/v1/me/player/volume?volume_percent={volume_percent}");
        if let Some(device_id) = device_id {
            url.push_str("&device_id=");
            url.push_str(&urlencoding::encode(device_id));
        }
        self.request(token, Method::PUT, &url, None).await?;
        Ok(())
    }

    pub async fn shuffle(&self, token: &TokenStore, device_id: Option<&str>, enabled: bool) -> Result<()> {
        let mut url = format!(
            "https://api.spotify.com/v1/me/player/shuffle?state={}",
            if enabled { "true" } else { "false" }
        );
        if let Some(device_id) = device_id {
            url.push_str("&device_id=");
            url.push_str(&urlencoding::encode(device_id));
        }
        self.request(token, Method::PUT, &url, None).await?;
        Ok(())
    }

    pub async fn repeat(&self, token: &TokenStore, device_id: Option<&str>, state: &str) -> Result<()> {
        let mut url = format!(
            "https://api.spotify.com/v1/me/player/repeat?state={}",
            urlencoding::encode(state)
        );
        if let Some(device_id) = device_id {
            url.push_str("&device_id=");
            url.push_str(&urlencoding::encode(device_id));
        }
        self.request(token, Method::PUT, &url, None).await?;
        Ok(())
    }

    async fn request(&self, token: &TokenStore, method: Method, url: &str, body: Option<Value>) -> Result<reqwest::Response> {
        // The player's own sign-in goes by another Client ID, with a limit of its own. It comes
        // without a refresh token.
        let counts = !token.refresh_token.is_empty();
        if counts {
            // Whatever asks: Spotify refuses everything until the wait is over.
            if let Some(limit) = rate_limited() {
                return Err(limit.into());
            }
            count_request(url, None);
        }
        let requires_empty_body = body.is_none() && (method == Method::POST || method == Method::PUT);
        let mut builder = self.http.request(method, url).bearer_auth(&token.access_token);
        // Spotify holds a player command until the device answers. One that has closed or
        // gone to sleep never does, and the button pressed shouldn't hang on it for long.
        if url.starts_with(PLAYER_URL) {
            builder = builder.timeout(PLAYER_TIMEOUT);
        }
        if let Some(body) = body {
            builder = builder.json(&body);
        } else if requires_empty_body {
            builder = builder.header(CONTENT_LENGTH, "0").body(Vec::<u8>::new());
        }

        let response = builder.send().await?;
        if response.status().is_success() || response.status() == StatusCode::NO_CONTENT {
            return Ok(response);
        }

        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            let retry_after_secs = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(5);
            if counts {
                TIMES_REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if rate_limited().is_none() {
                    count_request(url, Some(retry_after_secs));
                    keep_wait(retry_after_secs);
                }
                QUIET_UNTIL_MS.fetch_max(over_at(clock_ms(), retry_after_secs), std::sync::atomic::Ordering::Relaxed);
            }
            // Return immediately. Sleeping here used to hold the caller's
            // playback-refresh permit for the full Retry-After duration.
            return Err(RateLimitError { retry_after_secs }.into());
        }

        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let message = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| value.pointer("/error/message").and_then(Value::as_str).map(str::to_string))
            .unwrap_or(body);
        if status == StatusCode::FORBIDDEN && message.to_ascii_lowercase().contains("scope") {
            return Err(anyhow!(
                "Spotify denied this action ({message}). Reconnect Spotify in Settings → Account to grant the new permissions."
            ));
        }
        if status == StatusCode::NOT_FOUND && message.to_ascii_lowercase().contains("device") {
            return Err(anyhow!("no active device: {message}"));
        }
        Err(RequestRefused { status, message }.into())
    }
}

/// Spotify turned a request down, for a reason of its own.
#[derive(Debug)]
struct RequestRefused {
    status: StatusCode,
    message: String,
}

impl std::fmt::Display for RequestRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "spotify request failed ({}): {}", self.status, self.message)
    }
}

impl std::error::Error for RequestRefused {}

/// Whether Spotify refuses because the account that made the developer app has no Premium. It then
/// takes nothing at all from that app.
pub fn wants_premium(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<RequestRefused>()
        .is_some_and(|refused| refused.status == StatusCode::FORBIDDEN && refused.message.to_ascii_lowercase().contains("premium"))
}

/// Whether Spotify said that what was asked for isn't to be had at this address, and so did
/// nothing.
fn address_refused(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<RequestRefused>()
        .is_some_and(|refused| matches!(refused.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::GONE))
}

fn endpoint_with_device(base: &str, device_id: Option<&str>) -> String {
    match device_id {
        Some(device_id) => format!("{base}?device_id={}", urlencoding::encode(device_id)),
        None => base.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{address_refused, join_in_order, later_pages, left_of, over_at, request_kind, wants_premium, DayCount, KeptWait, RateLimitError, RequestRefused, DAY_SECS};

    #[test]
    fn a_developer_app_without_premium_is_told_from_other_refusals() {
        let refused = |status, message: &str| RequestRefused { status, message: message.into() }.into();
        assert!(wants_premium(&refused(reqwest::StatusCode::FORBIDDEN, "Active premium subscription required for the owner of the app.")));
        assert!(!wants_premium(&refused(reqwest::StatusCode::FORBIDDEN, "User not registered in the Developer Dashboard")));
        assert!(!wants_premium(&anyhow::anyhow!("premium")));
    }

    #[test]
    fn a_wait_from_before_counts_for_the_same_client_id_while_it_lasts() {
        let kept = KeptWait { until_epoch: 10_000, client_id: "mine".into() };
        assert_eq!(left_of(&kept, "mine", 9_000), Some(1_000));
        assert_eq!(left_of(&kept, "mine", 10_000), None);
        assert_eq!(left_of(&kept, "another", 9_000), None);
        // The clock was set back by days: a wait that long was never asked for.
        let kept = KeptWait { until_epoch: 1_000_000, client_id: "mine".into() };
        assert_eq!(left_of(&kept, "mine", 1_000), None);
    }

    #[test]
    fn a_wait_ends_a_little_later_than_spotify_says() {
        assert_eq!(over_at(5_000, 1), 9_000);
        assert_eq!(over_at(5_000, 61_933), 61_941_000);
        assert_eq!(over_at(5_000, u64::MAX), u64::MAX);
    }

    #[test]
    fn a_playlist_is_only_made_elsewhere_when_the_address_was_refused() {
        let refused = |status| RequestRefused { status, message: String::new() }.into();
        assert!(address_refused(&refused(reqwest::StatusCode::NOT_FOUND)));
        assert!(!address_refused(&refused(reqwest::StatusCode::BAD_GATEWAY)));
        assert!(!address_refused(&anyhow::anyhow!("it took too long")));
    }

    #[test]
    fn a_wait_is_told_in_plain_words() {
        let told = |retry_after_secs| RateLimitError { retry_after_secs }.to_string();
        assert_eq!(told(53_428), "Spotify asked Spotlight to wait, about 15 hours to go");
        assert_eq!(told(5), "Spotify asked Spotlight to wait, about 5 seconds to go");
        assert_eq!(told(90), "Spotify asked Spotlight to wait, about 2 minutes to go");
    }

    #[test]
    fn a_day_of_requests_ends_when_spotifys_waits_do() {
        // A wait ended at 12:30 some days ago. It's 20:00 now, so 16 and a half hours are left.
        let (at, day) = (|days: u64, clock: u64| days * DAY_SECS + clock, 1_000);
        let (half_past_twelve, eight) = (12 * 3_600 + 1_800, 20 * 3_600);
        let mut count = DayCount::starting(at(day, eight), Some(at(day - 3, half_past_twelve)));
        assert_eq!(count.ends_epoch, at(day + 1, half_past_twelve));
        count.count = 700;
        assert_eq!(count.turn(at(day + 1, half_past_twelve) - 1), None);
        // Two days later: the one before is told of, and the new one began today.
        let ended = count.turn(at(day + 3, eight)).unwrap();
        assert_eq!((ended.since_epoch, ended.count), (at(day, eight), 700));
        assert_eq!(count, DayCount { since_epoch: at(day + 3, half_past_twelve), ends_epoch: at(day + 4, half_past_twelve), count: 0 });
        // Nothing was asked for in this one, so there's nothing to tell.
        assert_eq!(count.turn(at(day + 5, eight)), None);
    }

    #[test]
    fn a_long_wait_says_when_spotifys_day_ends() {
        let now = 1_000 * DAY_SECS;
        let mut count = DayCount::starting(now, None);
        assert_eq!(count.ends_epoch, now + DAY_SECS);
        count.count = 40;
        count.told_to_wait(now + 60, 5);
        assert_eq!(count.ends_epoch, now + DAY_SECS, "a short one says nothing about the day");
        count.told_to_wait(now + 60, 61_933);
        assert_eq!((count.ends_epoch, count.count), (now + 60 + 61_933, 40));
        // The clock is set back by a week: the count starts again, and the time of day stays.
        let ends = count.ends_epoch;
        assert_eq!(count.turn(now - 7 * DAY_SECS), None);
        assert_eq!((count.count, count.ends_epoch % DAY_SECS), (0, ends % DAY_SECS));
    }

    #[test]
    fn requests_are_counted_by_what_they_are_for() {
        assert_eq!(request_kind("https://api.spotify.com/v1/me/player/play?device_id=abc"), "me/player/play");
        assert_eq!(request_kind("https://api.spotify.com/v1/playlists/0aBcDeFgHiJkLmNoPqRsTu/items?offset=100"), "playlists/items");
    }

    #[test]
    fn the_pages_after_the_first_cover_the_part_asked_for_and_no_more() {
        // 500 songs of a long playlist, 100 to a page.
        assert_eq!(later_pages(0, 100, 500, 1_240, true), [100, 200, 300, 400]);
        // The next part carries on where that one ended.
        assert_eq!(later_pages(500, 100, 500, 1_240, true), [600, 700, 800, 900]);
        // A list shorter than what was asked for ends where it ends.
        assert_eq!(later_pages(0, 50, 500, 120, true), [50, 100]);
        // Spotify gave fewer to a page than asked for: the pages follow what it gave.
        assert_eq!(later_pages(0, 50, 200, 1_000, true), [50, 100, 150]);
    }

    #[test]
    fn a_list_that_fits_one_page_asks_for_no_more() {
        assert!(later_pages(0, 37, 500, 37, false).is_empty());
        assert!(later_pages(0, 100, 100, 1_000, true).is_empty());
        // An empty page says nothing about how far apart pages are.
        assert!(later_pages(0, 0, 500, 1_000, true).is_empty());
    }

    #[test]
    fn a_list_of_unknown_length_is_read_as_far_as_asked() {
        assert_eq!(later_pages(0, 50, 150, 0, true), [50, 100]);
    }

    #[tokio::test]
    async fn pages_asked_for_together_come_back_in_the_order_asked() {
        // The first takes longest, the last comes at once.
        let pages = [30u64, 10, 0].map(|wait| async move {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            wait
        });
        let started = std::time::Instant::now();
        assert_eq!(join_in_order(pages).await, [30, 10, 0]);
        // Together, not one after another: all three in about the time of the longest.
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
        assert!(join_in_order(Vec::<std::future::Ready<u8>>::new()).await.is_empty());
    }
}
