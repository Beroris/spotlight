#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod art_tilt;
#[cfg(target_os = "linux")]
mod audio_devices_linux;
mod audio_output;
mod auth;
mod config;
#[cfg(not(target_os = "windows"))]
mod cpal_stream;
mod crash_restart;
mod history;
mod home;
mod hub;
mod left_off;
mod listening;
mod lyrics;
mod media_controls;
mod media_keys;
mod memory_trim;
mod mix;
mod models;
mod playback;
mod remote;
mod saved_mixes;
mod scrobble;
mod spotify;
mod startup_entry;
mod state_lock;
mod taskbar;
mod tray;
mod updates;
#[cfg(target_os = "windows")]
mod wasapi;
mod window_chrome;

use std::{cell::{Cell, RefCell}, collections::{HashMap, HashSet}, path::PathBuf, rc::Rc, sync::{atomic::{AtomicBool, AtomicU64, Ordering}, Arc, Mutex, OnceLock}, time::{Duration, Instant}};

use anyhow::{anyhow, Context, Result};
use media_keys::{MediaCommand, MediaKeyGuard};
use models::{AppConfig, CachedLikedSong, CachedPlaylist, FullTrack, LIKED_SONGS_PLAYLIST_URI, Modes, PlaybackState, QueueResponse, TokenStore};
use rand::Rng;
use state_lock::StateMutex;
use single_instance::SingleInstance;
use slint::{CloseRequestResponse, Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::{runtime::Runtime, sync::mpsc};

slint::include_modules!();

const SEARCH_RESULTS_URI: &str = "spotlight:search-results";
/// Recently played as the right column shows it.
const RECENT_URI: &str = "spotlight:recent";
/// A song another app asked for, played on its own like one picked from search.
const ASKED_URI: &str = "spotlight:asked";
/// The whole of Recently played, of which the right column shows the first `recent_limit`.
const RECENT_ALL_URI: &str = "spotlight:recent-all";
/// Counts the times the right column has asked for Recently played, so only the newest answer
/// is shown.
static RECENT_ASKS: AtomicU64 = AtomicU64::new(0);

/// The same for "Your year" and its numbers.
static YEAR_ASKS: AtomicU64 = AtomicU64::new(0);

/// What "Your year" shows, kept so it can be painted again as its covers arrive.
static YEAR_SHOWN: Mutex<Option<YearShown>> = Mutex::new(None);

struct YearShown {
    /// The years with listening in them, newest first, then "All time" if there are several.
    choices: Vec<String>,
    choice: usize,
    summary: listening::Summary,
    /// The first play ever counted, in seconds since 1970.
    since_s: Option<i64>,
    /// Whether a hub joins in the other devices' plays.
    every_device: bool,
}

/// A song from search, from the right column's Recently played or asked for by another app
/// starts that song, not the rest of its list.
fn plays_alone(list_uri: &str) -> bool {
    list_uri == SEARCH_RESULTS_URI || list_uri == RECENT_URI || list_uri == ASKED_URI
}
const MAX_EAGER_PLAYLIST_ARTWORK_ROWS: usize = 500;
const PLAYLIST_ARTWORK_WARM_LIMIT: usize = 100;
const QUEUE_ARTWORK_WARM_LIMIT: usize = 40;
const MAX_LOCAL_QUEUE_TRACKS: usize = 50;
/// Sending the queue to the player restarts the song's stream, so several edits in a row go as one.
/// How long after an edit a queue from Spotify can be from before Spotify heard about it.
const QUEUE_EDIT_SETTLE: Duration = Duration::from_secs(8);
const OPTIMISTIC_TRACK_TTL: Duration = Duration::from_secs(6);
const MISSING_PLAYBACK_GRACE: Duration = Duration::from_secs(3);
// Row thumbnails are 64px, so a large cache is only a few MB.
const MAX_DECODED_ALBUM_ART_IMAGES: usize = 256;
// The largest a playlist cover is drawn, the page header's 120px, in logical px.
const PLAYLIST_COVER_PX: f32 = 128.0;

thread_local! {
    static SPOTLIGHT_LOGO_IMAGE: RefCell<Option<slint::Image>> = RefCell::new(None);
    static STATIC_ICON_IMAGES: RefCell<HashMap<String, slint::Image>> = RefCell::new(HashMap::new());
    static ALBUM_ART_IMAGES: RefCell<HashMap<PathBuf, slint::Image>> = RefCell::new(HashMap::new());
    static PLAYLIST_COVERS: RefCell<HashMap<PathBuf, slint::Image>> = RefCell::new(HashMap::new());
}

static ALBUM_ART_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static RUNTIME_HANDLE: OnceLock<tokio::runtime::Handle> = OnceLock::new();
static ALBUM_ART_CACHE_DIR: OnceLock<PathBuf> = OnceLock::new();
/// A newer release, once a check has found one.
static UPDATE_FOUND: Mutex<Option<updates::Release>> = Mutex::new(None);
/// Whether the daily check runs. Follows the setting.
static UPDATE_AUTO_CHECK: AtomicBool = AtomicBool::new(true);
/// A check or download is under way, so another waits.
static UPDATE_BUSY: AtomicBool = AtomicBool::new(false);

struct AppState {
    config: AppConfig,
    token: Option<TokenStore>,
    local_playback_token: Option<TokenStore>,
    /// Device that playback commands target. Follows whatever device Spotify
    /// reports as active; falls back to the user's pick, then this PC.
    device_id: Option<String>,
    local_device_id: Option<String>,
    /// Device Spotify currently reports as active (may be another app).
    active_device_id: Option<String>,
    preferred_device_id: Option<String>,
    /// Devices that didn't answer when music was sent to them, and when. Spotify can go on
    /// listing, even as active, a device that has closed or gone to sleep. New music skips
    /// these for a while and plays on this PC, unless one is picked again.
    unanswered_devices: HashMap<String, Unanswered>,
    available_device_ids: Vec<String>,
    available_device_names: Vec<String>,
    /// The devices as the rows on screen have them: their ids and names. A click goes by these,
    /// as the list above changes a moment before the rows do.
    shown_devices: Vec<(String, String)>,
    playlist_uris: Vec<String>,
    playlist_track_hrefs: Vec<String>,
    playlist_track_counts: Vec<Option<u32>>,
    track_uris: Vec<String>,
    playlist_track_cache: HashMap<String, Vec<FullTrack>>,
    /// The version of each library playlist its cached songs came from, so a playlist
    /// changed elsewhere is fetched again rather than shown as it was.
    playlist_cache_versions: HashMap<String, String>,
    /// When the songs of a Home card that isn't in the library were fetched. Mixes change
    /// under the same link, so they're fetched again once Home is.
    home_songs_at: HashMap<String, Instant>,
    /// Mixes kept for later, which Home shows in a row.
    saved_mixes: Vec<saved_mixes::SavedMix>,
    selected_playlist_uri: String,
    active_queue_playlist_uri: String,
    /// A list played whole, and its songs in the order they were started in. Its page can deal
    /// or fetch them anew meanwhile, and in shuffle they start part way in.
    played_whole: Option<(String, Vec<FullTrack>)>,
    /// The lists shuffled together while `active_queue_playlist_uri` is the mix, the one that
    /// plays most first.
    mix: Vec<mix::MixSource>,
    /// The list the music last started from, which a new mix starts with.
    playing_source: Option<mix::MixSource>,
    /// What the page open in place of a playlist is, when it can go in a mix: the
    /// `track_view_generation` it was opened as, its key and its title.
    detail_page: Option<(u64, String, String)>,
    current_track_uri: Option<String>,
    latest_local_track_uri: Option<String>,
    /// Whether the song this PC is playing has played long enough for Recently played.
    play_watch: history::Watch,
    /// The song in the player bar, whichever device is playing it.
    now_playing: Option<FullTrack>,
    /// Where the music was when Spotlight last closed, shown paused until it plays or something
    /// else does.
    parked: Option<left_off::LeftOff>,
    /// When play was last pressed on that song, while it's starting.
    picking_up_since: Option<Instant>,
    /// Shuffle and repeat as the player bar last showed them.
    left_off_modes: (bool, String),
    missing_playback_since: Option<Instant>,
    /// When Spotify last said what plays where.
    playback_reported_at: Option<Instant>,
    playback_clock: PlaybackClock,
    optimistic_playback_until: Option<Instant>,
    optimistic_is_playing: Option<bool>,
    optimistic_track_uri: Option<String>,
    optimistic_track_until: Option<Instant>,
    optimistic_shuffle_until: Option<Instant>,
    optimistic_shuffle_enabled: Option<bool>,
    optimistic_repeat_until: Option<Instant>,
    optimistic_repeat_mode: Option<String>,
    fast_playback_refresh_until: Option<Instant>,
    playback_engine: Option<playback::PlaybackEngine>,
    playback_engine_generation: u64,
    local_playback_start_lock: Arc<tokio::sync::Mutex<()>>,
    track_start_generation: u64,
    track_start_lock: Arc<tokio::sync::Mutex<()>>,
    /// The session whose library refresh is under way. One left over from an account that
    /// signed out doesn't hold up the next.
    library_refresh_in_flight: Option<u64>,
    /// How much of each long list of songs is loaded, by the list's link. Liked Songs too.
    loaded: HashMap<String, Loaded>,
    /// Numbers each `loaded` entry, so a part fetched for an older copy of a list isn't added
    /// to a newer one.
    load_stamp: u64,
    /// Goes up whenever the library's playlists change, so a refresh or a "Load more" that
    /// began before another change doesn't undo it.
    playlists_revision: u64,
    /// When the signed-in account was last asked for, while it isn't known yet.
    account_asked_at: Option<Instant>,
    next_allowed_library_refresh_at_epoch: u64,
    last_device_display: Vec<String>,
    last_queue_display: Vec<String>,
    last_queue_summary: String,
    queue_override_tracks: Vec<FullTrack>,
    queue_override_active: bool,
    /// The rows on screen, which is what a drag or a remove refers to.
    queue_painted_uris: Vec<String>,
    queue_edited_at: Option<Instant>,
    /// The last change made by hand to the songs coming up.
    queue_edit: Option<QueueEdit>,
    spotify_queue_tracks: Option<Vec<FullTrack>>,
    playback_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    spotify_queue_current_uri: Option<String>,
    last_spotify_queue_refresh: Option<Instant>,
    device_switch_generation: u64,
    /// Counts the times play, pause, next or previous was pressed, so that work begun before
    /// one can tell.
    pressed_generation: u64,
    current_album_art_url: Option<String>,
    current_album_art_path: Option<PathBuf>,
    last_album_art_ui_path: Option<PathBuf>,
    previous_volume_percent: i32,
    muted: bool,
    last_volume_change: Option<Instant>,
    /// This PC's own volume. Other devices keep theirs, so controlling one never changes it.
    local_volume_percent: i32,
    /// Whether this PC's player is playing right now, from its own events. Spotify's
    /// report of the active device lags behind, and can still name the one before.
    local_playing: bool,
    /// Whether this PC's player is the active Spotify device, by its own word. Commands sent
    /// straight to it are dropped without an error while it isn't, and Spotify's report of the
    /// active device can lag behind or name a device that has gone.
    local_connect_active: bool,
    track_view_generation: u64,
    /// Goes up at each sign-out, so what was asked for the account that left can tell when it
    /// comes back.
    session: u64,
}

/// How much of a long list of songs is loaded. Spotify sends a list a part at a time, and
/// Spotlight loads the rest of a long one only when asked.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Loaded {
    /// How long the whole list is, as Spotify counts it.
    total: usize,
    /// How far into Spotify's list was asked for.
    wanted: usize,
    /// Where the next part starts in Spotify's list, while there's more.
    more_from: Option<usize>,
    /// Which loading this was, so two copies of a list that look alike can be told apart.
    stamp: u64,
}

/// Notes how much of a list is now loaded, numbered afresh.
fn mark_loaded(guard: &mut AppState, list_uri: &str, mut loaded: Loaded) {
    guard.load_stamp = guard.load_stamp.wrapping_add(1);
    loaded.stamp = guard.load_stamp;
    guard.loaded.insert(list_uri.to_string(), loaded);
}

/// How far into a list of songs to load: as far as was asked for, and at least the first part.
fn songs_wanted(guard: &AppState, list_uri: &str) -> usize {
    guard.loaded.get(list_uri).map_or(0, |loaded| loaded.wanted).max(spotify::SONGS_PER_PART)
}

/// How many songs Liked Songs has, though only the first are kept between runs.
fn liked_count(snapshot: &models::LibrarySnapshot) -> usize {
    snapshot.liked_songs_total.max(snapshot.liked_songs.len())
}

fn cached_playlist(item: &models::PlaylistItem) -> CachedPlaylist {
    CachedPlaylist {
        name: item.name.clone(),
        uri: item.uri.clone(),
        image_url: item.images.first().map(|image| image.url.clone()),
        track_count: item.tracks.total,
        snapshot_id: item.snapshot_id.clone(),
    }
}

impl AppState {
    /// True when this PC's librespot player is the active Spotify device, so
    /// commands can go straight to it. librespot silently ignores commands
    /// while it is not active, so anything else must use the Web API.
    /// True when the volume slider acts on this PC: it's playing here, or nothing is
    /// playing anywhere, so the next play starts here.
    fn local_volume_is_target(&self) -> bool {
        self.local_playing || self.local_is_active() || self.active_device_id.is_none()
    }

    fn local_is_active(&self) -> bool {
        self.local_connect_active && self.playback_engine.as_ref().is_some_and(|engine| !engine.is_finished())
    }

    /// The id this PC's player goes by at Spotify, while there is a player. Known from the
    /// moment the player starts, before Spotify lists it.
    fn own_device_id(&self) -> Option<String> {
        self.playback_engine.as_ref().map(|engine| engine.device_id())
    }

    /// True when the selected target is this PC (active or idle).
    fn local_is_selected(&self) -> bool {
        self.device_id.is_some() && self.device_id == self.local_device_id
    }

    /// The device new music goes to, leaving out one that didn't answer a moment ago.
    fn start_device(&self) -> Option<String> {
        pick_start_device(self.active_device_id.as_ref(), self.preferred_device_id.as_ref(), &self.available_device_ids)
            .filter(|id| !self.unanswered_devices.get(id).is_some_and(Unanswered::still_left_out))
    }

    /// `device_id` didn't take the music sent to it, so the next music plays on this PC.
    /// `had_on` is the song Spotify had it on, when that's known.
    fn forget_unanswered_device(&mut self, device_id: &str, had_on: Option<Option<String>>) {
        self.unanswered_devices.retain(|_, left_out| left_out.still_left_out());
        self.unanswered_devices.insert(device_id.to_string(), Unanswered { at: Instant::now(), had_on });
        if self.active_device_id.as_deref() == Some(device_id) {
            self.active_device_id = None;
        }
        if self.preferred_device_id.as_deref() == Some(device_id) {
            self.preferred_device_id = None;
        }
        if self.device_id.as_deref() == Some(device_id) {
            self.device_id = self.local_device_id.clone();
        }
    }
}

/// A device left out of new music because it didn't answer.
#[derive(Clone, Debug)]
struct Unanswered {
    at: Instant,
    /// The song Spotify had it on then: `Some(None)` for none, `None` when that isn't known.
    had_on: Option<Option<String>>,
}

impl Unanswered {
    fn still_left_out(&self) -> bool {
        self.at.elapsed() < UNANSWERED_DEVICE_SKIP
    }

    /// Whether Spotify's report of the device as the one playing shows it's back. A device
    /// that has gone can go on being reported as playing what it had on, and for a moment
    /// after it's left out Spotify may still describe things as they were. After that, another
    /// song on it, or its taking the music from another device, is something only a device
    /// that's there can do.
    fn answers_again(&self, song_now: Option<&str>, took_over: bool) -> bool {
        if self.at.elapsed() <= UNANSWERED_DEVICE_SETTLE {
            return false;
        }
        took_over || self.had_on.as_ref().is_some_and(|had_on| had_on.as_deref() != song_now)
    }
}

/// How long new music leaves out a device that didn't answer. Picking it from the list again
/// sends music to it at once.
const UNANSWERED_DEVICE_SKIP: Duration = Duration::from_secs(10 * 60);
/// How long after a device was left out Spotify may still report it as it was before.
const UNANSWERED_DEVICE_SETTLE: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
struct PlaybackClock {
    progress_ms: i32,
    duration_ms: i32,
    is_playing: bool,
    last_sync: Instant,
}

#[derive(Clone, Copy)]
enum LocalPlayerAction {
    Play,
    Pause,
    /// With the number of the skip the sound went quiet for (`audio_output::begin_skip`).
    Next(u64),
    /// Next, playing even if it was paused. Sent together so nothing can come between.
    NextAndPlay(u64),
    Previous,
}

#[derive(Clone, Copy)]
enum NowPlayingUpdate {
    Optimistic,
    Enrichment,
    Authoritative,
}

impl LocalPlayerAction {
    fn run(self, engine: &playback::PlaybackEngine) -> Result<()> {
        match self {
            Self::Play => engine.play(),
            Self::Pause => engine.pause(),
            Self::Next(skip) => engine.next(skip),
            Self::NextAndPlay(skip) => engine.next(skip).and_then(|()| engine.play()),
            Self::Previous => engine.previous(),
        }
    }
}

impl Default for PlaybackClock {
    fn default() -> Self {
        Self {
            progress_ms: 0,
            duration_ms: 0,
            is_playing: false,
            last_sync: Instant::now(),
        }
    }
}

impl PlaybackClock {
    fn displayed_progress_ms(&self) -> i32 {
        if !self.is_playing {
            return self.progress_ms.clamp(0, self.duration_ms.max(0));
        }
        let elapsed = self.last_sync.elapsed().as_millis() as i32;
        (self.progress_ms + elapsed).clamp(0, self.duration_ms.max(0))
    }

    fn sync(&mut self, progress_ms: i32, duration_ms: i32, is_playing: bool) {
        self.progress_ms = progress_ms.max(0);
        self.duration_ms = duration_ms.max(0);
        self.is_playing = is_playing;
        self.last_sync = Instant::now();
    }
}

/// Writes what went wrong to `crash.log` in the settings folder when Spotlight panics, then
/// opens it again. Most panics happen inside Windows' callbacks, which can't unwind, so they end
/// the app with nothing on screen to say why.
fn keep_crash_log() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        append_crash_log(&format!("thread {}:\n{info}", thread.name().unwrap_or("unnamed")));
        // Release builds abort after any panic, so this copy is going whatever happens next.
        if cfg!(panic = "abort") {
            crash_restart::restart();
        }
        previous(info);
    }));
}

/// Adds an entry to `crash.log`. Only the last few entries are kept.
pub(crate) fn append_crash_log(entry: &str) {
    let Ok(dir) = config::config_dir() else { return };
    let path = dir.join("crash.log");
    let mut log = std::fs::read_to_string(&path).unwrap_or_default();
    if log.len() > 24 * 1024 {
        let mut cut = log.len() - 12 * 1024;
        // Song titles in other languages take several bytes a letter.
        while !log.is_char_boundary(cut) {
            cut += 1;
        }
        let start = log[cut..].find("\n\n").map_or(cut, |at| cut + at + 2);
        log.drain(..start.min(log.len()));
    }
    log.push_str(&format!(
        "{} UTC, Spotlight {}, {entry}\n\n",
        utc_timestamp(std::time::SystemTime::now()),
        updates::CURRENT_VERSION,
    ));
    let _ = std::fs::write(&path, log);
}

/// "2026-11-09 19:08:08", in UTC.
fn utc_timestamp(time: std::time::SystemTime) -> String {
    let seconds = time.duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs());
    let (days, rest) = ((seconds / 86_400) as i64, seconds % 86_400);
    // Days since 1970 to a calendar date (Howard Hinnant's method).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}", rest / 3_600, rest / 60 % 60, rest % 60)
}

fn main() -> Result<()> {
    // Before anything starts a thread.
    #[cfg(target_os = "linux")]
    window_chrome::choose_graphics_setup();
    keep_crash_log();
    if std::env::args().skip(1).any(|arg| arg == "--quit") {
        // The installer asks a running Spotlight to quit before it replaces or removes it.
        window_chrome::quit_running();
        return Ok(());
    }
    // Nothing else listens to the player, so this can't fail.
    let _ = log::set_logger(&PlayerLog);
    log::set_max_level(log::LevelFilter::Info);
    let args = std::env::args().collect::<Vec<_>>();
    // After a crash, the new copy waits here for the old one to be gone.
    let after_crash = crash_restart::start(&args);
    // After a portable update, the new version waits here for the old one to quit.
    updates::finish_update(&args);
    // The portable copy leaves Windows as it found it.
    if !config::is_portable() {
        startup_entry::register();
    }
    let at_sign_in = std::env::args().skip(1).any(|arg| arg == startup_entry::AT_SIGN_IN_ARG);
    let instance = SingleInstance::new(&single_instance_name()).context("single-instance init failed")?;
    if !instance.is_single() {
        // Opening it again brings back the copy that's running, even from the tray. Windows
        // starting it at sign-in hasn't been asked to show anything.
        if !at_sign_in {
            window_chrome::show_running();
        }
        return Ok(());
    }
    memory_trim::start();

    let runtime = Arc::new(tokio::runtime::Builder::new_multi_thread().worker_threads(3).enable_all().build()?);
    let _ = RUNTIME_HANDLE.set(runtime.handle().clone());
    let config = config::load_config()?;
    let next_allowed_library_refresh_at_epoch = config.library_snapshot.next_allowed_refresh_at_epoch;
    let cached_playlist_uris = config
        .library_snapshot
        .playlists
        .iter()
        .map(|item| item.uri.clone())
        .collect::<Vec<_>>();
    // Not saved between runs. Blank until the library is fetched, as the list's own link works too.
    let cached_playlist_track_hrefs = vec![String::new(); cached_playlist_uris.len()];
    let cached_playlist_track_counts = config
        .library_snapshot
        .playlists
        .iter()
        .map(|item| item.track_count)
        .collect::<Vec<_>>();
    let local_volume_percent = if config.remember_volume { config.last_volume_percent.clamp(0, 100) } else { 100 };
    let cached_liked_uris = config
        .library_snapshot
        .liked_songs
        .iter()
        .map(|item| item.uri.clone())
        .collect::<Vec<_>>();
    let cached_liked_tracks = liked_tracks_from_snapshot(&config);
    // Only the first of Liked Songs is kept between runs, and the rest loads when asked for.
    let loaded_liked = {
        let snapshot = &config.library_snapshot;
        (snapshot.liked_songs_total > snapshot.liked_songs.len()).then_some(Loaded {
            total: snapshot.liked_songs_total,
            wanted: spotify::SONGS_PER_PART,
            more_from: Some(snapshot.liked_songs.len()),
            stamp: 0,
        })
    };
    let state = Arc::new(StateMutex::new(AppState {
        token: config.token.clone(),
        local_playback_token: config.local_playback_token.clone(),
        config,
        device_id: None,
        local_device_id: None,
        active_device_id: None,
        preferred_device_id: None,
        unanswered_devices: HashMap::new(),
        available_device_ids: Vec::new(),
        available_device_names: Vec::new(),
        shown_devices: Vec::new(),
        playlist_uris: cached_playlist_uris,
        playlist_track_hrefs: cached_playlist_track_hrefs,
        playlist_track_counts: cached_playlist_track_counts,
        track_uris: cached_liked_uris.clone(),
        playlist_track_cache: HashMap::from([(LIKED_SONGS_PLAYLIST_URI.to_string(), cached_liked_tracks)]),
        playlist_cache_versions: HashMap::new(),
        home_songs_at: HashMap::new(),
        saved_mixes: saved_mixes::load(),
        selected_playlist_uri: LIKED_SONGS_PLAYLIST_URI.to_string(),
        active_queue_playlist_uri: LIKED_SONGS_PLAYLIST_URI.to_string(),
        played_whole: None,
        mix: Vec::new(),
        playing_source: None,
        detail_page: None,
        current_track_uri: None,
        latest_local_track_uri: None,
        play_watch: history::Watch::default(),
        now_playing: None,
        parked: None,
        picking_up_since: None,
        left_off_modes: (false, "off".to_string()),
        missing_playback_since: None,
        playback_reported_at: None,
        playback_clock: PlaybackClock::default(),
        optimistic_playback_until: None,
        optimistic_is_playing: None,
        optimistic_track_uri: None,
        optimistic_track_until: None,
        optimistic_shuffle_until: None,
        optimistic_shuffle_enabled: None,
        optimistic_repeat_until: None,
        optimistic_repeat_mode: None,
        fast_playback_refresh_until: None,
        playback_engine: None,
        playback_engine_generation: 0,
        local_playback_start_lock: Arc::new(tokio::sync::Mutex::new(())),
        track_start_generation: 0,
        track_start_lock: Arc::new(tokio::sync::Mutex::new(())),
        library_refresh_in_flight: None,
        next_allowed_library_refresh_at_epoch,
        last_device_display: Vec::new(),
        last_queue_display: Vec::new(),
        last_queue_summary: "Queue unavailable until playback starts".to_string(),
        queue_override_tracks: Vec::new(),
        queue_override_active: false,
        queue_painted_uris: Vec::new(),
        queue_edited_at: None,
        queue_edit: None,
        spotify_queue_tracks: None,
        playback_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        spotify_queue_current_uri: None,
        last_spotify_queue_refresh: None,
        device_switch_generation: 0,
        pressed_generation: 0,
        current_album_art_url: None,
        current_album_art_path: None,
        last_album_art_ui_path: None,
        previous_volume_percent: 100,
        muted: false,
        last_volume_change: None,
        local_volume_percent,
        local_playing: false,
        local_connect_active: false,
        track_view_generation: 0,
        session: 0,
        loaded: loaded_liked.into_iter().map(|loaded| (LIKED_SONGS_PLAYLIST_URI.to_string(), loaded)).collect(),
        load_stamp: 0,
        playlists_revision: 0,
        account_asked_at: None,
    }));

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    window_chrome::prepare()?;
    let ui = AppWindow::new()?;
    ui.set_is_mac(cfg!(target_os = "macos"));
    ui.set_is_linux(cfg!(target_os = "linux"));
    #[cfg(target_os = "linux")]
    {
        ui.set_open_at_sign_in(startup_entry::opens_at_sign_in());
        ui.on_open_at_sign_in_changed(|on| {
            let _ = startup_entry::open_at_sign_in(on);
        });
    }
    {
        let guard = state.lock().unwrap();
        ui.set_client_id(guard.config.client_id.clone().into());
        ui.set_redirect_uri(guard.config.redirect_uri.clone().into());
        ui.set_artwork_enabled(guard.config.artwork_enabled);
        ui.set_show_artist_column(guard.config.show_artist_column);
        ui.set_show_time_column(guard.config.show_time_column);
        ui.set_compact_sidebars(guard.config.compact_sidebars);
        // The same limits a drag has.
        if guard.config.library_width > 0 {
            ui.set_library_width(guard.config.library_width.clamp(240, 420) as f32);
        }
        ui.set_mini_on_top(guard.config.mini_on_top);
        if guard.config.panel_width > 0 {
            ui.set_panel_width(guard.config.panel_width.clamp(300, 520) as f32);
        }
        ui.set_theme_mode(guard.config.theme_mode.clone().into());
        ui.set_accent_color(guard.config.accent_color.clone().into());
        ui.set_audio_quality(guard.config.audio_quality.clone().into());
        ui.set_output_device(guard.config.output_device.clone().into());
        audio_output::choose_device(&guard.config.output_device);
        ui.set_normalize_volume(guard.config.normalize_volume);
        ui.set_autoplay_similar(guard.config.autoplay_similar);
        ui.set_similar_songs(guard.config.similar_songs);
        ui.set_crossfade_seconds(guard.config.crossfade_seconds.min(MAX_CROSSFADE_SECONDS) as i32);
        set_crossfade(guard.config.crossfade_seconds);
        ui.set_remember_volume(guard.config.remember_volume);
        ui.set_volume_from(guard.config.volume_from.clone().into());
        ui.set_song_cache_gb(guard.config.song_cache_gb.min(i32::MAX as u32) as i32);
        ui.set_global_hotkeys(guard.config.global_hotkeys);
        ui.set_media_keys_enabled(guard.config.media_keys_enabled);
        ui.set_play_pause_hotkey(guard.config.play_pause_hotkey.clone().into());
        ui.set_next_hotkey(guard.config.next_hotkey.clone().into());
        ui.set_previous_hotkey(guard.config.previous_hotkey.clone().into());
        ui.set_shuffle_hotkey(guard.config.shuffle_hotkey.clone().into());
        ui.set_repeat_hotkey(guard.config.repeat_hotkey.clone().into());
        ui.set_minimize_to_tray(guard.config.minimize_to_tray);
        ui.set_close_to_tray(guard.config.close_to_tray);
        ui.set_start_minimized(guard.config.start_minimized);
        ui.set_tray_at_sign_in(guard.config.tray_at_sign_in);
        ui.set_low_resource_mode(guard.config.low_resource_mode);
        ui.set_reduce_animations(guard.config.reduce_animations);
        ui.set_disable_background_effects(guard.config.disable_background_effects);
        ui.set_album_colors(guard.config.album_colors);
        ui.set_bar_shape(guard.config.bar_shape.clone().into());
        ui.set_bar_look(guard.config.bar_look.clone().into());
        ui.set_bar_layout(guard.config.bar_layout.clone().into());
        window_chrome::set_mini_scale(guard.config.mini_scale);
        ui.set_bar_blur(guard.config.bar_blur);
        ui.set_log_level(guard.config.log_level.clone().into());
        ui.set_developer_mode(guard.config.developer_mode);
        ui.set_check_for_updates(guard.config.check_for_updates);
        ui.set_volume_percent(if guard.config.remember_volume { guard.config.last_volume_percent.clamp(0, 100) } else { 100 });
        ui.set_spotlight_logo(load_spotlight_logo());
        ui.set_album_art(slint::Image::default());
        ui.set_play_icon(load_icon("play.svg"));
        ui.set_pause_icon(load_icon("pause.svg"));
        ui.set_previous_icon(load_icon("previous.svg"));
        ui.set_next_icon(load_icon("next.svg"));
        ui.set_search_icon(load_icon("search.svg"));
        update_edge_fades(&ui);
        ui.on_page_colors_changed({
            let ui_weak = ui.as_weak();
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    update_edge_fades(&ui);
                }
            }
        });
        ui.set_refresh_icon(load_icon("refresh.svg"));
        ui.set_spinner_icon(load_icon("spinner.svg"));
        ui.set_settings_icon(load_icon("settings.svg"));
        ui.set_playlist_icon(load_icon("playlist.svg"));
        ui.set_device_icon(load_icon("device.svg"));
        ui.set_queue_icon(load_icon("queue.svg"));
        ui.set_shuffle_icon(load_icon("shuffle.svg"));
        ui.set_repeat_icon(load_icon("repeat.svg"));
        ui.set_volume_icon(load_icon("volume.svg"));
        ui.set_volume_low_icon(load_icon("volume-low.svg"));
        ui.set_mute_icon(load_icon("volume-mute.svg"));
        ui.set_repeat_one_icon(load_icon("repeat-one.svg"));
        ui.set_fullscreen_icon(load_icon("fullscreen.svg"));
        ui.set_plus_icon(load_icon("plus.svg"));
        ui.set_lyrics_icon(load_icon("lyrics.svg"));
        ui.set_mini_player_icon(load_icon("mini-player.svg"));
        let glyphs = Glyphs::get(&ui);
        glyphs.set_home(load_icon("home.svg"));
        glyphs.set_sidebar(load_icon("sidebar.svg"));
        glyphs.set_heart(load_icon("heart.svg"));
        glyphs.set_heart_filled(load_icon("heart-filled.svg"));
        glyphs.set_add(load_icon("add.svg"));
        glyphs.set_back(load_icon("back.svg"));
        glyphs.set_close(load_icon("close.svg"));
        glyphs.set_clock(load_icon("clock.svg"));
        glyphs.set_queue(load_icon("queue.svg"));
        glyphs.set_page_general(load_icon("page-general.svg"));
        glyphs.set_page_playback(load_icon("page-playback.svg"));
        glyphs.set_page_appearance(load_icon("page-appearance.svg"));
        glyphs.set_page_shortcuts(load_icon("page-shortcuts.svg"));
        glyphs.set_page_account(load_icon("page-account.svg"));
        glyphs.set_page_developer(load_icon("page-developer.svg"));
        apply_theme_to_ui(&ui);
        ui.set_signed_in(guard.token.is_some());
        // Nobody signed in yet: the setup guide opens, at the start or, with a Client ID
        // already given, where that's used.
        if !ui.get_signed_in() {
            ui.set_onboarding_step(if guard.config.client_id.trim().is_empty() { 1 } else { 3 });
        }
        ui.set_player_ready(guard.local_playback_token.is_some());
        ui.set_resume_on_startup(guard.config.resume_on_startup);
        ui.set_local_device_name(guard.config.device_name.clone().into());
        if guard.token.is_some() {
            ui.set_connection_status("Restoring saved session...".into());
        }
        if guard.local_playback_token.is_some() {
            ui.set_player_status("Starting local player...".into());
        }
    }

    apply_cached_library_to_ui(&ui, &state);

    let spotify_api = spotify::SpotifyApi::new();
    let (media_tx, mut media_rx) = mpsc::unbounded_channel::<MediaCommand>();
    media_controls::set_commands(media_tx.clone());
    let hotkeys = {
        let guard = state.lock().unwrap();
        let bindings = hotkey_bindings(&guard.config);
        media_controls::set_enabled(guard.config.media_keys_enabled);
        if guard.config.global_hotkeys && media_keys::OFFERED_HERE {
            match MediaKeyGuard::install(media_tx.clone(), &bindings) {
                Ok(installed) => {
                    ui.set_hotkey_warning(installed.warnings.join("\n").into());
                    Some(installed)
                }
                Err(error) => {
                    ui.set_hotkey_warning(format!("Shortcuts unavailable: {error}").into());
                    None
                }
            }
        } else {
            None
        }
    };
    // Shared on the window's thread only.
    #[allow(clippy::arc_with_non_send_sync)]
    let hotkeys_guard = Arc::new(Mutex::new(hotkeys));
    if state.lock().unwrap().config.close_to_tray || state.lock().unwrap().config.minimize_to_tray {
        tray::ensure_started();
    }

    {
        let ui_weak = ui.as_weak();
        tray::set_restore_handler(move || {
            let ui_weak = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let _ = ui.show();
                    ui.window().set_minimized(false);
                }
            });
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state_for_close = Arc::clone(&state);
        ui.window().on_close_requested(move || {
            let ui_wants_tray = ui_weak
                .upgrade()
                .map(|ui| ui.get_close_to_tray() || ui.get_minimize_to_tray());
            let config_wants_tray = {
                let guard = state_for_close.lock().unwrap();
                guard.config.close_to_tray || guard.config.minimize_to_tray
            };
            let hide_to_tray = ui_wants_tray
                .map(|enabled| enabled || config_wants_tray)
                .unwrap_or(config_wants_tray);
            // On a Mac the red button always only puts the window away. Quit is in the menu.
            // Linux has no tray to go to, so there the window closing ends the app.
            if (hide_to_tray && cfg!(not(target_os = "linux"))) || cfg!(target_os = "macos") {
                tray::ensure_started();
                tray::hide_spotlight_window();
                CloseRequestResponse::KeepWindowShown
            } else {
                config::exit_after_saving();
            }
        });
    }

    bind_callbacks(
        &ui,
        Arc::clone(&runtime),
        Arc::clone(&state),
        spotify_api.clone(),
        media_tx,
        Arc::clone(&hotkeys_guard),
    );
    bind_updates(&ui, &runtime, spotify_api.http().clone(), state.lock().unwrap().config.check_for_updates && updates::OFFERED_HERE);

    // Other apps, such as an assistant, playing and choosing music here.
    apply_remote_control(&ui, &runtime, &state, &spotify_api);
    ui.on_remote_control_changed({
        let (ui_weak, runtime, state, spotify_api) = (ui.as_weak(), Arc::clone(&runtime), Arc::clone(&state), spotify_api.clone());
        move |on| {
            let Some(ui) = ui_weak.upgrade() else { return };
            {
                let mut guard = state.lock().unwrap();
                guard.config.remote_control = on;
                config::save_config_background(&guard.config);
            }
            apply_remote_control(&ui, &runtime, &state, &spotify_api);
        }
    });
    ui.on_new_remote_key({
        let (ui_weak, runtime, state, spotify_api) = (ui.as_weak(), Arc::clone(&runtime), Arc::clone(&state), spotify_api.clone());
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            {
                let mut guard = state.lock().unwrap();
                guard.config.remote_key = remote::new_key();
                config::save_config_background(&guard.config);
            }
            file_log("Remote: a new link was made, so the old one no longer works");
            apply_remote_control(&ui, &runtime, &state, &spotify_api);
        }
    });

    {
        let ui_weak = ui.as_weak();
        runtime.spawn(async move {
            // Route keys through the same callbacks as the on-screen buttons so
            // they control whichever device is actually playing.
            while let Some(command) = media_rx.recv().await {
                let ui_weak_command = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_command.upgrade() {
                        match command {
                            MediaCommand::PlayPause => ui.invoke_play_pause(),
                            MediaCommand::Next => ui.invoke_next_track(),
                            MediaCommand::Previous => ui.invoke_previous_track(),
                            MediaCommand::Shuffle => ui.invoke_toggle_shuffle(),
                            MediaCommand::Repeat => ui.invoke_cycle_repeat(),
                            MediaCommand::SeekTo(ms) if !ui.get_current_track_uri().is_empty() => {
                                let ms = ms.min(ui.get_progress_max_ms());
                                ui.set_progress_ms(ms);
                                ui.set_elapsed(format_time(ms).into());
                                ui.invoke_seek_to(ms);
                            }
                            MediaCommand::SeekTo(_) => {}
                        }
                    }
                });
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        runtime.spawn(async move {
            // Just after opening, music may be going on another device, and at sign-in the
            // network can be late, so look often for the first minute.
            const STARTUP_WATCH: Duration = Duration::from_secs(60);
            const STARTUP_INTERVAL: Duration = Duration::from_secs(2);
            let opened_at = Instant::now();
            let mut last_poll = Instant::now();
            // Checks that failed in a row, and what the title bar says about it.
            let mut misses = 0u32;
            let mut trouble_shown = "";
            loop {
                let (interval, playback_only) = {
                    let guard = state.lock().unwrap();
                    let foreground = spotlight_window_is_foreground();
                    let low_resource = guard.config.low_resource_mode;
                    if guard.token.is_none() {
                        (Duration::from_secs(30), false)
                    } else if guard
                        .fast_playback_refresh_until
                        .is_some_and(|until| Instant::now() < until)
                    {
                        (Duration::from_millis(if foreground { 500 } else if low_resource { 1_000 } else { 750 }), true)
                    } else if guard.playback_clock.is_playing && guard.local_playing && guard.local_is_active() {
                        // This PC is the one playing. Its player's own events keep the bar
                        // right, the next song included, and it hears at once when another
                        // device takes over. Spotify is asked now and then for the rest, such as
                        // songs queued from a phone.
                        let secs = match (foreground, low_resource) {
                            (true, false) => 5,
                            (true, true) => 8,
                            (false, false) => 15,
                            (false, true) => 30,
                        };
                        (Duration::from_secs(secs), true)
                    } else if guard.playback_clock.is_playing {
                        let remaining_ms = guard
                            .playback_clock
                            .duration_ms
                            .saturating_sub(guard.playback_clock.displayed_progress_ms());
                        if guard.playback_clock.duration_ms > 0 && remaining_ms <= 6_000 {
                            (Duration::from_millis(if low_resource { 600 } else { 400 }), true)
                        } else if foreground {
                            (Duration::from_millis(if low_resource { 1_500 } else { 1_000 }), true)
                        } else {
                            (Duration::from_secs(if low_resource { 10 } else { 3 }), true)
                        }
                    } else if foreground {
                        (Duration::from_secs(if low_resource { 5 } else { 3 }), true)
                    } else {
                        (Duration::from_secs(if low_resource { 30 } else { 8 }), true)
                    }
                };
                let interval = if playback_only && opened_at.elapsed() < STARTUP_WATCH {
                    interval.min(STARTUP_INTERVAL)
                } else {
                    interval
                };
                // The wait is worked out again every second, so bringing the window to the
                // front catches up at once rather than sitting out a long background wait.
                let remaining = interval.saturating_sub(last_poll.elapsed());
                if !remaining.is_zero() {
                    tokio::time::sleep(remaining.min(Duration::from_secs(1))).await;
                    continue;
                }
                let signed_in = state.lock().unwrap().token.is_some();
                // Asking again before Spotify said to, for this or any other request, only
                // makes it wait longer.
                if let Some(wait) = spotify::rate_limit_wait() {
                    if signed_in {
                        show_sync_trouble(&ui_weak, &mut trouble_shown, RATE_LIMITED);
                    }
                    tokio::time::sleep(wait).await;
                    continue;
                }
                last_poll = Instant::now();
                if !signed_in {
                    misses = 0;
                    show_sync_trouble(&ui_weak, &mut trouble_shown, "");
                    continue;
                }
                let result = if playback_only {
                    refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api.clone()).await
                } else {
                    refresh_everything(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), false, false, false)
                        .await
                        .map(|_| ())
                };
                // Signed out while it was out: what it found is about the account that left.
                if state.lock().unwrap().token.is_some() {
                    show_sync_trouble(&ui_weak, &mut trouble_shown, sync_trouble(&result, &mut misses));
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        runtime.spawn(async move {
            loop {
                let foreground = spotlight_window_is_foreground();
                let low_resource = state.lock().unwrap().config.low_resource_mode;
                tokio::time::sleep(if foreground {
                    Duration::from_millis(if low_resource { 500 } else { 250 })
                } else {
                    Duration::from_secs(1)
                }).await;
                let (progress_ms, duration_ms, is_playing, playing_here) = {
                    let guard = state.lock().unwrap();
                    (
                        guard.playback_clock.displayed_progress_ms(),
                        guard.playback_clock.duration_ms,
                        guard.playback_clock.is_playing,
                        guard.local_playing && guard.local_is_active(),
                    )
                };
                if !is_playing || (duration_ms <= 0 && progress_ms <= 0) || (low_resource && !foreground) {
                    continue;
                }
                // This PC's player says itself when the next song starts, so Spotify isn't asked.
                let should_refresh_transition =
                    !playing_here && is_playing && duration_ms > 0 && duration_ms.saturating_sub(progress_ms) <= 250;
                let _ = slint::invoke_from_event_loop({
                    let ui_weak = ui_weak.clone();
                    let state = Arc::clone(&state);
                    move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            if should_refresh_transition {
                                begin_fast_playback_refresh(&state, Duration::from_secs(4));
                            } else {
                                show_progress(&ui, progress_ms);
                            }
                        }
                    }
                });
            }
        });
    }

    {
        let (volume_tx, mut volume_rx) = mpsc::unbounded_channel::<i32>();
        let (seek_tx, mut seek_rx) = mpsc::unbounded_channel::<i32>();
        bind_debounced_slider_callbacks(&ui, Arc::clone(&state), volume_tx, seek_tx);

        let ui_weak = ui.as_weak();
        let runtime = Arc::clone(&runtime);
        let volume_state = Arc::clone(&state);
        let volume_api = spotify_api.clone();
        runtime.spawn(async move {
            while let Some(mut value) = volume_rx.recv().await {
                while let Ok(next) = volume_rx.try_recv() {
                    value = next;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                while let Ok(next) = volume_rx.try_recv() {
                    value = next;
                }
                let value = value.clamp(0, 100);
                {
                    let mut guard = volume_state.lock().unwrap();
                    guard.last_volume_change = Some(Instant::now());
                    guard.muted = value == 0;
                    let local = guard.local_volume_is_target();
                    if local {
                        guard.local_volume_percent = value;
                    }
                    if value > 0 {
                        guard.previous_volume_percent = value;
                        // Only this PC's volume is remembered for the next start.
                        if local && guard.config.remember_volume {
                            guard.config.last_volume_percent = value;
                            config::save_config_background(&guard.config);
                        }
                    }
                };
                let result = apply_volume_change(Arc::clone(&volume_state), volume_api.clone(), value).await;
                let _ = slint::invoke_from_event_loop({
                    let ui_weak = ui_weak.clone();
                    move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            // Not when the volume has been changed again since: the window
                            // already shows that change, which is sent next.
                            if ui.get_volume_percent() == value {
                                ui.set_muted(value == 0);
                                if value > 0 {
                                    ui.set_previous_volume_percent(value);
                                }
                            }
                            if let Err(error) = result {
                                append_log(&ui, &format!("Volume change failed: {error}"));
                            }
                        }
                    }
                });
            }
        });
        let ui_weak = ui.as_weak();
        let seek_state = Arc::clone(&state);
        let seek_api = spotify_api.clone();
        runtime.spawn(async move {
            while let Some(mut value) = seek_rx.recv().await {
                // Only sent when the pointer is let go, so nothing to wait for.
                while let Ok(next) = seek_rx.try_recv() {
                    value = next;
                }
                let mut value = value.max(0);
                let (duration_ms, is_playing) = {
                    let mut guard = seek_state.lock().unwrap();
                    let duration_ms = guard.playback_clock.duration_ms.max(0);
                    value = value.clamp(0, duration_ms.max(1));
                    let is_playing = guard.playback_clock.is_playing;
                    guard.playback_clock.sync(value, duration_ms, is_playing);
                    guard.fast_playback_refresh_until = Some(Instant::now() + Duration::from_secs(2));
                    (duration_ms, is_playing)
                };
                let result = apply_seek_change(Arc::clone(&seek_state), seek_api.clone(), value).await;
                if result.is_ok() {
                    for _ in 0..1 {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        let _ = refresh_playback_only(
                            ui_weak.clone(),
                            Arc::clone(&seek_state),
                            seek_api.clone(),
                        )
                        .await;
                    }
                }
                let _ = slint::invoke_from_event_loop({
                    let ui_weak = ui_weak.clone();
                    move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            match result {
                                Ok(()) => {
                                    ui.set_elapsed(format_time(value).into());
                                    ui.set_duration(format_time(duration_ms).into());
                                    ui.set_is_playing(is_playing);
                                }
                                Err(error) => append_log(&ui, &format!("Seek failed: {error}")),
                            }
                        }
                    }
                });
            }
        });
    }

    // Where the music was when Spotlight last closed, paused, until it plays or something else
    // does.
    if state.lock().unwrap().token.is_some() {
        if let Some(left_off) = left_off::load() {
            let art_url = left_off.track.album.images.first().map(|image| image.url.clone());
            show_left_off(&ui, &state, left_off);
            // A cover that wasn't saved comes a moment later.
            if let Some(url) = art_url.filter(|url| cached_album_art_path(url).is_none()) {
                let ui_weak = ui.as_weak();
                let state = Arc::clone(&state);
                runtime.spawn(async move {
                    let Ok(path) = load_album_art(&url).await else { return };
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = ui_weak.upgrade() else { return };
                        let still_shown = state
                            .lock()
                            .unwrap()
                            .parked
                            .as_ref()
                            .is_some_and(|parked| parked.track.album.images.first().is_some_and(|image| image.url == url));
                        if still_shown {
                            set_album_art_if_changed(&ui, &state, Some(path));
                        }
                    });
                });
            }
        }
    }

    if state.lock().unwrap().token.is_some() {
        let ui_weak = ui.as_weak();
        let runtime_for_pick_up = Arc::clone(&runtime);
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        runtime.spawn(async move {
            let load_library_on_startup = should_refresh_library_at_startup(&state);
            let local_start = ensure_local_playback(Arc::clone(&state), ui_weak.clone());
            let session_restore = refresh_everything(
                ui_weak.clone(),
                Arc::clone(&state),
                spotify_api.clone(),
                load_library_on_startup,
                true,
                false,
            );
            // The full restore can page through the whole library before it asks what's playing,
            // so ask straight away too: music already going on a phone shows up at once.
            let playing_now = refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api.clone());
            let (local_result, restore_result, _) = tokio::join!(local_start, session_restore, playing_now);

            if let Err(error) = local_result {
                let ui_weak_error = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_error.upgrade() {
                        ui.set_player_status("Local player failed".into());
                        append_log(&ui, &format!("Startup local playback restore failed: {error}"));
                    }
                });
            }

            if let Err(error) = restore_result {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_connection_status("Restore failed".into());
                        append_log(&ui, &format!("Startup session restore failed: {error}"));
                    }
                });
                return;
            }

            let resume = state.lock().unwrap().config.resume_on_startup;
            // Music that was playing on this PC when Spotlight crashed plays on after the
            // restart. Opened by hand, it waits for play unless the setting says otherwise.
            let carry_on = after_crash.is_some_and(|left| left.was_playing);
            // With nothing playing anywhere, resuming carries on from where the music was left.
            let pick_up = (resume || carry_on) && state.lock().unwrap().parked.is_some();
            let _ = refresh_until_local_device_ready(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), resume && !pick_up).await;
            if !pick_up {
                return;
            }
            if state.lock().unwrap().parked.is_some() {
                let _ = slint::invoke_from_event_loop(move || {
                    if state.lock().unwrap().parked.is_some() {
                        pick_up_left_off(&ui_weak, &runtime_for_pick_up, &state, PickUp::WhereItWas);
                    }
                });
            } else if resume {
                // Something started elsewhere meanwhile, which resuming moves here as before.
                // Carrying on after a crash leaves it where it is.
                let _ = refresh_everything(ui_weak, state, spotify_api, false, false, true).await;
            }
        });
    }

    // A restart after a crash comes back the way the window was. Otherwise the settings say:
    // started by Windows at sign-in, or set to start minimized with the tray in use, it waits
    // in the tray.
    let (to_tray, minimized) = match after_crash {
        Some(left) => (left.was_in_tray, left.was_minimized),
        None => {
            let guard = state.lock().unwrap();
            let tray_in_use = guard.config.close_to_tray || guard.config.minimize_to_tray;
            let start_minimized = guard.config.start_minimized;
            ((at_sign_in && guard.config.tray_at_sign_in) || (start_minimized && tray_in_use), start_minimized && !tray_in_use)
        }
    };
    // Linux has no tray to wait in, so there it waits minimized.
    #[cfg(target_os = "linux")]
    let (to_tray, minimized) = (false, to_tray || minimized);
    if to_tray {
        // The window is made but not shown: the tray brings it out. Hiding it once the event
        // loop has shown it would flash it on the screen first.
        tray::ensure_started();
        i_slint_backend_winit::keep_first_window_hidden();
    }

    {
        ui.on_caption_layout(window_chrome::set_caption_layout);
        ui.on_minimize_window(window_chrome::minimize);
        ui.on_close_window(window_chrome::close);
        #[cfg(target_os = "macos")]
        ui.on_drag_window(window_chrome::start_drag);

        let ui_weak = ui.as_weak();
        ui.on_stage_tilt_redraw(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.window().request_redraw();
            }
        });

        // The bar stood still while hidden. It catches up from the clock before the first frame.
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_window_shown(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let (progress_ms, duration_ms) = {
                let guard = state.lock().unwrap();
                (guard.playback_clock.displayed_progress_ms(), guard.playback_clock.duration_ms)
            };
            if duration_ms > 0 || progress_ms > 0 {
                show_progress(&ui, progress_ms);
            }
        });

        // Slint creates the native window some time after the event loop
        // starts, so keep trying briefly until it exists. `ui.run()` shows the window, so going
        // to the taskbar waits for it too. Going to the tray kept it hidden already, and hiding
        // it again changes nothing. The window stays made while it's in the tray, so the media
        // keys and Windows' media controls still reach it.
        let ui_weak = ui.as_weak();
        retry_chrome_install(ui_weak, 500, move |ui| {
            if to_tray {
                tray::hide_spotlight_window();
            } else if minimized {
                ui.window().set_minimized(true);
            }
        });
    }

    if ui.get_signed_in() {
        ui.invoke_open_home();
    }

    // Every song that counts goes into the listening log, for "Your year".
    state.lock().unwrap().play_watch.report_to(listening::writer());

    // While music plays, its place is saved every so often, so a crash or a shutdown that skips
    // the usual way out still opens close to where it was.
    let left_off_timer = slint::Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        left_off_timer.start(slint::TimerMode::Repeated, Duration::from_secs(15), move || {
            if let Some(ui) = ui_weak.upgrade().filter(|ui| ui.get_is_playing()) {
                note_left_off(&ui, &state);
            }
        });
    }
    {
        let state = Arc::clone(&state);
        crash_restart::save_place_with(move || {
            if let Some(left_off) = left_off_now(&state) {
                let _ = left_off::save(&left_off);
            }
        });
    }
    {
        let state = Arc::clone(&state);
        config::before_exit(move || {
            if let Some(left_off) = left_off_now(&state) {
                let _ = left_off::save(&left_off);
            }
            // The song playing as Spotlight closes, for as long as it got to play.
            let last = state.lock().unwrap().play_watch.closing();
            if let Some(heard) = last {
                let _ = listening::record(&[heard]);
            }
        });
    }

    window_chrome::center_on_screen(&ui);
    window_chrome::install_frame_driver(&ui);
    let ran = ui.run();
    if let Err(error) = &ran {
        // The window couldn't be drawn, as when the graphics driver is part way through updating.
        append_crash_log(&format!("the event loop failed: {error}"));
        crash_restart::restart();
    }
    crash_restart::quitting();
    ran.context("slint event loop failed")
}

/// Fits the title bar and the rest once the native window exists, then does `then`.
fn retry_chrome_install(ui_weak: slint::Weak<AppWindow>, attempts_left: u32, then: impl FnOnce(&AppWindow) + 'static) {
    slint::Timer::single_shot(Duration::from_millis(10), move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        if window_chrome::install(&ui) || attempts_left == 0 {
            then(&ui);
        } else {
            retry_chrome_install(ui_weak, attempts_left - 1, then);
        }
    });
}

fn bind_debounced_slider_callbacks(
    ui: &AppWindow,
    state: Arc<StateMutex<AppState>>,
    volume_tx: mpsc::UnboundedSender<i32>,
    seek_tx: mpsc::UnboundedSender<i32>,
) {
    ui.on_set_volume(move |value| {
        // Heard at once when it's this PC's. Telling Spotify and saving it can wait for
        // the drag to end. Another device's volume never touches this PC's.
        if state.lock().unwrap().local_volume_is_target() {
            playback::set_volume_now(value.clamp(0, 100) as u16);
        }
        let _ = volume_tx.send(value);
    });

    ui.on_seek_to(move |value| {
        let _ = seek_tx.send(value);
    });
}

fn apply_theme_to_ui(ui: &AppWindow) {
    let accent = match ui.get_accent_color().as_str() {
        "Blue" => rgb(78, 156, 255),
        "Purple" => rgb(171, 132, 255),
        "White" => rgb(230, 230, 230),
        _ => rgb(30, 215, 96),
    };
    let light = matches!(ui.get_theme_mode().as_str(), "Light")
        || (matches!(ui.get_theme_mode().as_str(), "System") && system_prefers_light());
    // A white accent would vanish on light surfaces; it becomes its inverse.
    let mono_on_light = light && ui.get_accent_color() == "White";
    let accent = if mono_on_light { rgb(24, 24, 27) } else { accent };
    AppTheme::get(ui).set_on_accent(if mono_on_light { rgb(250, 250, 250) } else { rgb(11, 11, 11) });
    let theme = AppTheme::get(ui);
    theme.set_reduce_motion(ui.get_reduce_animations());
    window_chrome::set_smooth_scrolling(!ui.get_reduce_animations());
    theme.set_flat(!ui.get_album_colors());
    theme.set_is_light(light);
    // Surfaces and text are translucent, so they sit well on the album-colored
    // backdrop instead of cutting flat grey shapes out of it.
    let base = if light { 0u8 } else { 255u8 };
    let ink = |alpha: u8| Color::from_argb_u8(alpha, base, base, base);
    if light {
        theme.set_window_bg(rgb(242, 242, 245));
        theme.set_panel(Color::from_argb_u8(170, 255, 255, 255));
        theme.set_card_bg(rgb(250, 250, 252));
        theme.set_elevated_bg(rgb(255, 255, 255));
    } else {
        theme.set_window_bg(rgb(DARK_WINDOW.0, DARK_WINDOW.1, DARK_WINDOW.2));
        theme.set_panel(ink(13));
        theme.set_card_bg(rgb(24, 24, 24));
        theme.set_elevated_bg(rgb(36, 36, 36));
    }
    theme.set_border(ink(if light { 26 } else { 20 }));
    theme.set_hover_bg(ink(if light { 12 } else { 16 }));
    theme.set_selected_bg(ink(if light { 20 } else { 26 }));
    theme.set_active_bg(ink(if light { 28 } else { 36 }));
    theme.set_pressed_bg(ink(if light { 36 } else { 46 }));
    theme.set_button_bg(ink(if light { 14 } else { 22 }));
    theme.set_disabled_bg(ink(8));
    theme.set_disabled_border(ink(20));
    theme.set_text(if light { rgb(18, 18, 20) } else { rgb(246, 246, 246) });
    theme.set_secondary_text(ink(if light { 190 } else { 200 }));
    // The faintest text still reads at about 4.5:1 on the plain background.
    theme.set_subtle_text(ink(if light { 160 } else { 158 }));
    theme.set_muted_text(ink(if light { 150 } else { 128 }));
    theme.set_track_bg(ink(if light { 40 } else { 56 }));
    theme.set_control_fg(if light { rgb(18, 18, 20) } else { rgb(246, 246, 246) });
    theme.set_focus_ring(ink(if light { 70 } else { 60 }));
    // Text on the album-tinted panel, and the tint itself, follow the theme.
    let (ink, faint) = if light { (rgb(0, 0, 0), 150) } else { (rgb(255, 255, 255), 170) };
    theme.set_on_ambient(Color::from_argb_u8(235, ink.red(), ink.green(), ink.blue()));
    theme.set_on_ambient_soft(Color::from_argb_u8(faint, ink.red(), ink.green(), ink.blue()));
    let ambient = (!ui.get_current_track_uri().is_empty())
        .then(|| ambient_color_from_image(&ui.get_album_art(), light))
        .flatten()
        .unwrap_or_else(|| theme.get_window_bg());
    theme.set_ambient(ambient);
    let backdrop = (!ui.get_current_track_uri().is_empty())
        .then(|| bar_backdrop_from_image(&ui.get_album_art(), light))
        .flatten()
        .unwrap_or_default();
    ui.set_bar_backdrop(backdrop);
    theme.set_accent(accent);
    theme.set_accent_soft(Color::from_argb_u8(40, accent.red(), accent.green(), accent.blue()));
    theme.set_accent_border(Color::from_argb_u8(110, accent.red(), accent.green(), accent.blue()));
}

/// The settings that each need work done again when they change.
#[derive(PartialEq)]
struct SettingsInEffect {
    /// How the sidebar's rows look.
    sidebar: bool,
    theme: (String, String, bool, bool),
    shortcuts: (bool, bool, [String; 5]),
}

impl SettingsInEffect {
    fn of(config: &AppConfig) -> Self {
        Self {
            sidebar: config.artwork_enabled,
            theme: (config.theme_mode.clone(), config.accent_color.clone(), config.reduce_animations, config.album_colors),
            shortcuts: (config.global_hotkeys, config.media_keys_enabled, hotkey_bindings(config)),
        }
    }
}

/// Whether Windows has apps in light mode. Read straight from the registry, which takes
/// microseconds, where starting reg.exe for it held up the window for tens of milliseconds.
fn system_prefers_light() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
        let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0".encode_utf16().collect();
        let name: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
        let mut value: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), &mut value as *mut u32 as *mut _, &mut size)
        };
        status == 0 && value == 1
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        window_chrome::system_is_light()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    false
}

fn rgb(red: u8, green: u8, blue: u8) -> Color {
    Color::from_rgb_u8(red, green, blue)
}

fn bind_callbacks(
    ui: &AppWindow,
    runtime: Arc<Runtime>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    media_tx: mpsc::UnboundedSender<MediaCommand>,
    hotkeys_guard: Arc<Mutex<Option<MediaKeyGuard>>>,
) {
    // The setup guide's links, its Copy button, and its check on the Client ID.
    ui.on_open_link(|url| {
        let _ = webbrowser::open(url.as_str());
    });
    ui.on_copy_text(|text| window_chrome::copy_text(text.as_str()));
    ui.on_cancel_sign_in(auth::cancel_sign_in);
    ui.on_client_id_problem(|text| client_id_problem(text.as_str()).into());

    let ui_weak = ui.as_weak();
    ui.on_save_settings({
        let state = Arc::clone(&state);
        let media_tx = media_tx.clone();
        let hotkeys_guard = Arc::clone(&hotkeys_guard);
        let runtime = Arc::clone(&runtime);
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                let (audio_settings_changed, settings_before, playlists, liked_count, artwork_enabled, selected_playlist_uri, settings_now, song_cache_clear_now) = {
                    let mut guard = state.lock().unwrap();
                    // Decided under the same lock the settings are written under. A player
                    // being started checks them under it too as it is taken on, so either it
                    // sees the new ones or this sees it and starts it again.
                    let audio_settings_changed = guard.playback_engine.is_some()
                        && (guard.config.audio_quality != ui.get_audio_quality().as_str()
                            || guard.config.normalize_volume != ui.get_normalize_volume()
                            || guard.config.song_cache_gb != ui.get_song_cache_gb().max(0) as u32);
                    // Off keeps nothing, so what was saved goes too: now when no player is
                    // keeping songs, or else once it has made way for one that doesn't.
                    let song_cache_clear_now = guard.config.song_cache_gb > 0 && ui.get_song_cache_gb() <= 0 && !audio_settings_changed;
                    guard.config.song_cache_gb = ui.get_song_cache_gb().max(0) as u32;
                    // Who else may set the volume needs no new player: the running one is
                    // told and goes by it from then on, with the music playing on. One still
                    // being started isn't here yet, and is checked as it is taken on.
                    if guard.config.volume_from != ui.get_volume_from().as_str() {
                        if let Some(engine) = guard.playback_engine.as_ref() {
                            if let Err(error) = engine.set_volume_from(ui.get_volume_from().as_str()) {
                                file_log(&format!("Couldn't tell the player who may set its volume ({error}). The next player started goes by the setting."));
                            }
                        }
                    }
                    let settings_before = SettingsInEffect::of(&guard.config);
                    guard.config.client_id = ui.get_client_id().to_string();
                    guard.config.redirect_uri = ui.get_redirect_uri().to_string();
                    guard.config.artwork_enabled = ui.get_artwork_enabled();
                    guard.config.show_artist_column = ui.get_show_artist_column();
                    guard.config.show_time_column = ui.get_show_time_column();
                    guard.config.compact_sidebars = ui.get_compact_sidebars();
                    guard.config.theme_mode = ui.get_theme_mode().to_string();
                    guard.config.accent_color = ui.get_accent_color().to_string();
                    guard.config.audio_quality = ui.get_audio_quality().to_string();
                    if guard.config.output_device != ui.get_output_device().as_str() {
                        guard.config.output_device = ui.get_output_device().to_string();
                        audio_output::choose_device(&guard.config.output_device);
                    }
                    guard.config.normalize_volume = ui.get_normalize_volume();
                    guard.config.autoplay_similar = ui.get_autoplay_similar();
                    // Autoplay needs no new player either: the running one is told, and takes the
                    // similar songs out of what comes up or asks for them.
                    if guard.config.similar_songs != ui.get_similar_songs() {
                        if let Some(engine) = guard.playback_engine.as_ref() {
                            if let Err(error) = engine.set_similar_songs(ui.get_similar_songs()) {
                                file_log(&format!("Couldn't tell the player about Autoplay ({error}). The next player started goes by the setting."));
                            }
                        }
                    }
                    guard.config.similar_songs = ui.get_similar_songs();
                    guard.config.crossfade_seconds = ui.get_crossfade_seconds().max(0) as u32;
                    set_crossfade(guard.config.crossfade_seconds);
                    guard.config.remember_volume = ui.get_remember_volume();
                    guard.config.volume_from = ui.get_volume_from().to_string();
                    guard.config.resume_on_startup = ui.get_resume_on_startup();
                    guard.config.global_hotkeys = ui.get_global_hotkeys();
                    guard.config.media_keys_enabled = ui.get_media_keys_enabled();
                    guard.config.play_pause_hotkey = ui.get_play_pause_hotkey().to_string();
                    guard.config.next_hotkey = ui.get_next_hotkey().to_string();
                    guard.config.previous_hotkey = ui.get_previous_hotkey().to_string();
                    guard.config.shuffle_hotkey = ui.get_shuffle_hotkey().to_string();
                    guard.config.repeat_hotkey = ui.get_repeat_hotkey().to_string();
                    guard.config.minimize_to_tray = ui.get_minimize_to_tray();
                    guard.config.close_to_tray = ui.get_close_to_tray();
                    guard.config.start_minimized = ui.get_start_minimized();
                    guard.config.tray_at_sign_in = ui.get_tray_at_sign_in();
                    guard.config.low_resource_mode = ui.get_low_resource_mode();
                    guard.config.reduce_animations = ui.get_reduce_animations();
                    guard.config.disable_background_effects = ui.get_disable_background_effects();
                    guard.config.album_colors = ui.get_album_colors();
                    guard.config.bar_shape = ui.get_bar_shape().to_string();
                    guard.config.bar_look = ui.get_bar_look().to_string();
                    guard.config.bar_layout = ui.get_bar_layout().to_string();
                    guard.config.bar_blur = ui.get_bar_blur();
                    guard.config.log_level = ui.get_log_level().to_string();
                    guard.config.developer_mode = ui.get_developer_mode();
                    guard.config.check_for_updates = ui.get_check_for_updates();
                    UPDATE_AUTO_CHECK.store(guard.config.check_for_updates && updates::OFFERED_HERE, Ordering::Relaxed);
                    config::save_config_background(&guard.config);
                    let settings_now = SettingsInEffect::of(&guard.config);
                    // The sidebar's rows are made again only when how they look changed.
                    let playlists = if settings_now.sidebar != settings_before.sidebar {
                        guard.config.library_snapshot.playlists.clone()
                    } else {
                        Vec::new()
                    };
                    (
                        audio_settings_changed,
                        settings_before,
                        playlists,
                        liked_count(&guard.config.library_snapshot),
                        guard.config.artwork_enabled,
                        guard.selected_playlist_uri.clone(),
                        settings_now,
                        song_cache_clear_now,
                    )
                };
                if song_cache_clear_now {
                    show_song_cache_size(ui_weak.clone(), true, true);
                }
                if audio_settings_changed {
                    // Clicking through the options should cause one restart, so
                    // only the last change after a short pause goes ahead.
                    static LATEST_CHANGE: AtomicU64 = AtomicU64::new(0);
                    let change = LATEST_CHANGE.fetch_add(1, Ordering::SeqCst) + 1;
                    let ui_weak = ui_weak.clone();
                    let state = Arc::clone(&state);
                    runtime.spawn(async move {
                        tokio::time::sleep(Duration::from_millis(1_200)).await;
                        if LATEST_CHANGE.load(Ordering::SeqCst) != change {
                            return;
                        }
                        let result = restart_local_player(ui_weak.clone(), Arc::clone(&state)).await;
                        if state.lock().unwrap().config.song_cache_gb == 0 {
                            show_song_cache_size(ui_weak.clone(), true, true);
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                match result {
                                    Ok(()) => show_toast(&ui, "Audio settings applied", false),
                                    Err(error) => append_log(&ui, &format!("Applying audio settings failed: {error}")),
                                }
                            }
                        });
                    });
                }
                // Each toggle saves everything, so only what it changed is done again: making the
                // sidebar's rows, the theme and the shortcuts each take a moment.
                if settings_now.sidebar != settings_before.sidebar {
                    apply_playlist_rows(
                        &ui,
                        &playlists,
                        liked_count,
                        artwork_enabled,
                        Some(selected_playlist_uri.as_str()),
                    );
                }
                if settings_now.theme != settings_before.theme {
                    apply_theme_to_ui(&ui);
                }
                if settings_now.shortcuts != settings_before.shortcuts {
                    let mut hotkeys = hotkeys_guard.lock().unwrap();
                    // Release the old registrations before registering again,
                    // otherwise the same keys report "already registered".
                    *hotkeys = None;
                    if media_controls::set_enabled(ui.get_media_keys_enabled()) {
                        now_playing_changed(&ui, &state);
                    }
                    if ui.get_global_hotkeys() && media_keys::OFFERED_HERE {
                        let bindings = hotkey_bindings(&state.lock().unwrap().config);
                        match MediaKeyGuard::install(media_tx.clone(), &bindings) {
                            Ok(guard) => {
                                for warning in &guard.warnings {
                                    append_log(&ui, warning);
                                }
                                ui.set_hotkey_warning(guard.warnings.join("\n").into());
                                *hotkeys = Some(guard);
                            }
                            Err(error) => {
                                let message = format!("Shortcuts unavailable: {error}");
                                append_log(&ui, &message);
                                ui.set_hotkey_warning(message.into());
                            }
                        }
                    } else {
                        ui.set_hotkey_warning("".into());
                    }
                }
                if ui.get_close_to_tray() || ui.get_minimize_to_tray() {
                    tray::ensure_started();
                }
                append_log(&ui, "Saved settings.");
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_measure_cover_cache(move || show_cover_cache_size(ui_weak.clone(), false));
    let ui_weak = ui.as_weak();
    ui.on_clear_cover_cache(move || {
        if let Some(ui) = ui_weak.upgrade() {
            // Pressed once is enough, while the clearing goes on.
            ui.set_cover_cache_clearable(false);
        }
        show_cover_cache_size(ui_weak.clone(), true);
    });
    let ui_weak = ui.as_weak();
    ui.on_measure_song_cache(move || show_song_cache_size(ui_weak.clone(), false, false));
    let ui_weak = ui.as_weak();
    ui.on_clear_song_cache(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_song_cache_clearable(false);
        }
        show_song_cache_size(ui_weak.clone(), true, false);
    });

    // The hub at home.
    show_hub(ui, &state.lock().unwrap().config, HubState::Unknown);
    keep_hub_in_step(&runtime, &state, &ui.as_weak());
    ui.on_connect_hub({
        let (runtime, state, ui_weak) = (Arc::clone(&runtime), Arc::clone(&state), ui.as_weak());
        move |link| connect_hub(&runtime, &state, &ui_weak, link.to_string())
    });
    ui.on_disconnect_hub({
        let (state, ui_weak) = (Arc::clone(&state), ui.as_weak());
        move || {
            let (config, account) = {
                let mut guard = state.lock().unwrap();
                guard.config.hub = None;
                config::save_config_background(&guard.config);
                (guard.config.clone(), guard.config.account_id.clone())
            };
            let _ = std::thread::Builder::new().name("spotlight-hub-forget".into()).spawn(move || listening::forget_hub_copy(account.as_deref()));
            if let Some(ui) = ui_weak.upgrade() {
                show_hub(&ui, &config, HubState::Unknown);
            }
        }
    });

    // Last.fm and ListenBrainz.
    show_scrobblers(ui, &state.lock().unwrap().config);
    send_waiting_scrobbles(&runtime, &state, &ui.as_weak());
    ui.on_connect_lastfm({
        let (runtime, state, ui_weak) = (Arc::clone(&runtime), Arc::clone(&state), ui.as_weak());
        move || connect_lastfm(&runtime, &state, &ui_weak)
    });
    ui.on_connect_listenbrainz({
        let (runtime, state, ui_weak) = (Arc::clone(&runtime), Arc::clone(&state), ui.as_weak());
        move |token| connect_listenbrainz(&runtime, &state, &ui_weak, token.to_string())
    });
    ui.on_disconnect_lastfm({
        let (state, ui_weak) = (Arc::clone(&state), ui.as_weak());
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                disconnect_scrobbler(&state, &ui, scrobble::Lost::Lastfm);
            }
        }
    });
    ui.on_disconnect_listenbrainz({
        let (state, ui_weak) = (Arc::clone(&state), ui.as_weak());
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                disconnect_scrobbler(&state, &ui, scrobble::Lost::ListenBrainz);
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_refresh_output_devices(move || {
        let ui_weak = ui_weak.clone();
        let _ = std::thread::Builder::new().name("spotlight-audio-devices".to_string()).spawn(move || {
            let names = audio_output::device_names();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let chosen = ui.get_output_device();
                    ui.set_output_device_missing(!chosen.is_empty() && audio_output::find_device(&chosen, &names).is_none());
                    let rows: Vec<SharedString> = names.iter().map(SharedString::from).collect();
                    ui.set_output_devices(ModelRc::new(VecModel::from(rows)));
                }
            });
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_cycle_hotkey(move |action| {
        if let Some(ui) = ui_weak.upgrade() {
            match action.as_str() {
                "play-pause" => ui.set_play_pause_hotkey(cycle_binding(&ui.get_play_pause_hotkey(), "Ctrl+Alt+P", "Ctrl+Shift+P").into()),
                "next" => ui.set_next_hotkey(cycle_binding(&ui.get_next_hotkey(), "Ctrl+Alt+N", "Ctrl+Shift+N").into()),
                "previous" => ui.set_previous_hotkey(cycle_binding(&ui.get_previous_hotkey(), "Ctrl+Alt+B", "Ctrl+Shift+B").into()),
                "shuffle" => ui.set_shuffle_hotkey(cycle_binding(&ui.get_shuffle_hotkey(), "Ctrl+Alt+S", "Ctrl+Shift+S").into()),
                "repeat" => ui.set_repeat_hotkey(cycle_binding(&ui.get_repeat_hotkey(), "Ctrl+Alt+R", "Ctrl+Shift+R").into()),
                _ => {}
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_record_shortcut({
        let hotkeys_guard = Arc::clone(&hotkeys_guard);
        move |action| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let was_listening = !ui.get_recording_shortcut().is_empty();
            if action.is_empty() {
                if was_listening {
                    stop_listening_for_shortcut(&ui, &hotkeys_guard, true);
                }
                return;
            }
            ui.set_recording_shortcut(action);
            ui.set_shortcut_keys("".into());
            ui.set_shortcut_refused(false);
            if !was_listening {
                window_chrome::listen_for_shortcut(true);
                if let Some(guard) = hotkeys_guard.lock().unwrap().as_ref() {
                    guard.pause_custom();
                }
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_shortcut_key({
        let hotkeys_guard = Arc::clone(&hotkeys_guard);
        move |key, ctrl, alt, shift, win| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let action = ui.get_recording_shortcut();
            if action.is_empty() {
                return;
            }
            match media_keys::record_key(key as u16, ctrl, alt, shift, win) {
                media_keys::Recorded::Holding(keys) => {
                    // Key 0 is a modifier being let go. A refusal stays up through that,
                    // so it can be read, until the next key goes down.
                    if key == 0 && ui.get_shortcut_refused() {
                        return;
                    }
                    ui.set_shortcut_keys(keys.into());
                    ui.set_shortcut_refused(false);
                }
                media_keys::Recorded::Refused(why) => {
                    ui.set_shortcut_keys(why.into());
                    ui.set_shortcut_refused(true);
                }
                media_keys::Recorded::Cancelled => stop_listening_for_shortcut(&ui, &hotkeys_guard, true),
                media_keys::Recorded::Done(shortcut) => {
                    let shortcuts = shortcut_settings(&ui);
                    let taken_by = shortcuts
                        .iter()
                        .find(|(other, _, current)| *other != action.as_str() && media_keys::same_shortcut(current, &shortcut));
                    if let Some((_, label, _)) = taken_by {
                        ui.set_shortcut_keys(format!("Used by {label}").into());
                        ui.set_shortcut_refused(true);
                        return;
                    }
                    let unchanged = shortcuts
                        .iter()
                        .any(|(own, _, current)| *own == action.as_str() && current.as_str() == shortcut);
                    if unchanged {
                        stop_listening_for_shortcut(&ui, &hotkeys_guard, true);
                        return;
                    }
                    let shortcut = SharedString::from(shortcut);
                    match action.as_str() {
                        "play-pause" => ui.set_play_pause_hotkey(shortcut),
                        "next" => ui.set_next_hotkey(shortcut),
                        "previous" => ui.set_previous_hotkey(shortcut),
                        "shuffle" => ui.set_shuffle_hotkey(shortcut),
                        "repeat" => ui.set_repeat_hotkey(shortcut),
                        _ => {}
                    }
                    // Saving registers every shortcut again, the new one included.
                    stop_listening_for_shortcut(&ui, &hotkeys_guard, false);
                    ui.invoke_save_settings();
                }
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_sign_out({
        let state = Arc::clone(&state);
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                {
                    let mut guard = state.lock().unwrap();
                    guard.session = guard.session.wrapping_add(1);
                    guard.track_view_generation = guard.track_view_generation.wrapping_add(1);
                    guard.mix.clear();
                    guard.playing_source = None;
                    guard.token = None;
                    guard.local_playback_token = None;
                    guard.config.token = None;
                    guard.config.local_playback_token = None;
                    // Its Recently played stays on this PC, for when it signs in again. A song
                    // still waiting to count doesn't count for whoever comes next.
                    guard.config.account_id = None;
                    guard.account_asked_at = None;
                    guard.play_watch.stopped();
                    if let Some(engine) = guard.playback_engine.as_ref() {
                        engine.shutdown();
                    }
                    // The next account mustn't see this one's playlists, even for a moment,
                    // and its library loads straight away rather than after a wait.
                    guard.config.library_snapshot = Default::default();
                    guard.config.startup_snapshot = Default::default();
                    guard.next_allowed_library_refresh_at_epoch = 0;
                    guard.playlists_revision = guard.playlists_revision.wrapping_add(1);
                    guard.playlist_uris.clear();
                    guard.playlist_track_hrefs.clear();
                    guard.playlist_track_counts.clear();
                    guard.track_uris.clear();
                    guard.playlist_track_cache = HashMap::from([(LIKED_SONGS_PLAYLIST_URI.to_string(), Vec::new())]);
                    guard.playlist_cache_versions.clear();
                    guard.played_whole = None;
                    guard.loaded.clear();
                    guard.selected_playlist_uri = LIKED_SONGS_PLAYLIST_URI.to_string();
                    // Nor its Next up.
                    guard.queue_override_tracks.clear();
                    guard.queue_override_active = false;
                    guard.spotify_queue_tracks = None;
                    guard.spotify_queue_current_uri = None;
                    guard.last_queue_display.clear();
                    guard.last_queue_summary.clear();
                    guard.queue_painted_uris.clear();
                    config::save_config_background(&guard.config);
                }
                apply_playlist_rows(&ui, &[], 0, false, None);
                ui.set_more_playlists(false);
                show_tracks(&ui, Vec::new());
                clear_queue_rows(&ui);
                clear_local_playback_engine(&state);
                {
                    let mut guard = state.lock().unwrap();
                    guard.active_device_id = None;
                    guard.device_id = None;
                    guard.preferred_device_id = None;
                }
                forget_home(&ui);
                forget_trail(&ui);
                // Nor what it played: the right column's list and Your year.
                RECENT_ASKS.fetch_add(1, Ordering::Relaxed);
                YEAR_ASKS.fetch_add(1, Ordering::Relaxed);
                // Covers still on their way paint it again, unless there is nothing to paint.
                *YEAR_SHOWN.lock().unwrap() = None;
                paint_recent_rows(&ui, &state);
                ui.set_recent_shown(false);
                ui.set_year_open(false);
                ui.set_year_ready(false);
                ui.set_year_choices(ModelRc::default());
                ui.set_year_choice(0);
                UNDO.with(|undo| undo.borrow_mut().take());
                ui.set_toast_visible(false);
                clear_now_playing(&ui, &state);
                left_off::forget();
                ui.set_connection_status("Signed out".into());
                ui.set_player_status("Offline".into());
                ui.set_sync_trouble("".into());
                ui.set_signed_in(false);
                ui.set_connect_stage("".into());
                ui.set_player_ready(false);
                ui.set_show_settings(false);
                ui.set_onboarding_step(if ui.get_client_id().trim().is_empty() { 1 } else { 3 });
                append_log(&ui, "Signed out of Spotify.");
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_reset_app_data({
        let state = Arc::clone(&state);
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            // Signing out stops the player and lets go of everything the account had here.
            ui.invoke_sign_out();
            {
                let mut guard = state.lock().unwrap();
                guard.config = config::new_config();
                config::save_config_background(&guard.config);
            }
            ALBUM_ART_IMAGES.with(|cached| cached.borrow_mut().clear());
            PLAYLIST_COVERS.with(|cached| cached.borrow_mut().clear());
            if let Ok(dir) = config::config_dir() {
                let _ = std::fs::remove_dir_all(dir.join("album-art"));
                // Recently played, for every account that signed in here.
                for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with("history") && name.ends_with(".json") {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
            // Everything else, from the theme to the window and the shortcuts, starts again from
            // the defaults too, as on a first run. Opening again is the sure way to get that.
            if let Ok(exe) = std::env::current_exe() {
                let reopened = std::process::Command::new(exe)
                    .arg(updates::AFTER_UPDATE_ARG)
                    .arg(std::process::id().to_string())
                    .spawn();
                if reopened.is_ok() {
                    config::exit_after_saving();
                }
            }
            ui.set_status_log("Ready.".into());
            append_log(&ui, "Reset app data. Open Spotlight again to start afresh.");
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_connect_spotify({
        let state = Arc::clone(&state);
        let runtime = Arc::clone(&runtime);
        let spotify_api = spotify_api.clone();
        move || {
            // Text boxes save when they lose focus, and clicking a button doesn't take it.
            if let Some(ui) = ui_weak.upgrade() {
                // Pasted IDs often come with a space or a line break at the end.
                let client_id = ui.get_client_id().trim().to_string();
                ui.set_client_id(client_id.clone().into());
                ui.set_connect_stage("library".into());
                ui.set_connect_error("".into());
                let mut guard = state.lock().unwrap();
                guard.config.client_id = client_id;
                guard.config.redirect_uri = ui.get_redirect_uri().to_string();
            }
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let config_snapshot = { state.lock().unwrap().config.clone() };
                if config_snapshot.client_id.is_empty() {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_connection_status("Client ID needed".into());
                            ui.set_connect_stage("failed".into());
                            ui.set_connect_error("Paste your Spotify app's Client ID first.".into());
                            append_log(&ui, "Add your Spotify app Client ID in Settings → Account, then Connect.");
                        }
                    });
                    return;
                }
                match auth::login(&config_snapshot).await {
                    Ok(token) => {
                        // Signed in to another account this time: the one before signs out
                        // first, so its player, library and Next up don't carry over to this one.
                        // Only an account known to be the same one keeps them. If either can't
                        // be told, it signs out too: signing the player in again is better than
                        // playing on someone else's.
                        let now_signed_in = spotify_api.account_id(&token).await.ok();
                        let (signed_in_before, other_account) = {
                            let guard = state.lock().unwrap();
                            let signed_in_before = guard.token.is_some() || guard.local_playback_token.is_some();
                            let same_account = matches!(
                                (&guard.config.account_id, &now_signed_in),
                                (Some(before), Some(now)) if before == now
                            );
                            (signed_in_before, signed_in_before && !same_account)
                        };
                        // Spotify asking to wait is no sign of another account, and signing out
                        // over it would lose the player's sign-in and Next up. Nothing changes.
                        if signed_in_before && now_signed_in.is_none() && spotify::rate_limit_wait().is_some() {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    ui.set_connect_stage("done".into());
                                    append_log(&ui, "Reconnect failed: Spotify asked to wait. Nothing changed; try again in a few minutes.");
                                }
                            });
                            return;
                        }
                        if other_account {
                            let (signed_out_tx, signed_out) = tokio::sync::oneshot::channel();
                            let ui_weak = ui_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    ui.invoke_sign_out();
                                }
                                let _ = signed_out_tx.send(());
                            });
                            let _ = signed_out.await;
                        }
                        let player_signed_in = {
                            let mut guard = state.lock().unwrap();
                            // It may be another account than before, so what's still being asked
                            // for the one before is out of date, and a song waiting to count
                            // doesn't count for this one.
                            guard.session = guard.session.wrapping_add(1);
                            guard.play_watch.stopped();
                            guard.mix.clear();
                            guard.playing_source = None;
                            guard.token = Some(token.clone());
                            guard.config.token = Some(token.clone());
                            // Known now, so a Reconnect straight after can still tell.
                            guard.config.account_id = now_signed_in.clone();
                            guard.account_asked_at = None;
                            config::save_config_background(&guard.config);
                            guard.local_playback_token.is_some()
                        };
                        let ui_weak_signed = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak_signed.upgrade() {
                                ui.set_signed_in(true);
                                ui.invoke_open_home();
                                ui.set_connection_status("Connected".into());
                                // Playing here needs a sign-in of its own, unless it has one.
                                if !player_signed_in {
                                    ui.set_connect_stage("player".into());
                                }
                            }
                        });

                        let state_clone = Arc::clone(&state);
                        let spotify_clone = spotify_api.clone();
                        let player = ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await;
                        let player_ready = state.lock().unwrap().local_playback_token.is_some();
                        let ui_weak_ready = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak_ready.upgrade() {
                                ui.set_player_ready(player_ready);
                                ui.set_connect_stage("done".into());
                                if let Err(error) = player {
                                    append_log(&ui, &format!("Playing on this PC isn't set up: {error}"));
                                }
                            }
                        });

                        let _ = refresh_everything(ui_weak, state_clone, spotify_clone, true, true, false).await;
                    }
                    Err(error) => {
                        let cancelled = error.to_string() == auth::CANCELLED;
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_connection_status("Connect failed".into());
                                ui.set_player_status("Offline".into());
                                if cancelled {
                                    ui.set_connect_stage("".into());
                                } else {
                                    ui.set_connect_stage("failed".into());
                                    ui.set_connect_error(as_sentence(&error.to_string()).into());
                                }
                                // The setup guide shows what went wrong itself, and stopping on
                                // purpose isn't a failure worth a toast.
                                if cancelled || ui.get_onboarding_step() > 0 {
                                    write_log(&ui, &format!("Connect failed: {error}"));
                                } else {
                                    append_log(&ui, &format!("Connect failed: {error}"));
                                }
                            }
                        });
                    }
                }
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_refresh_library({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let _ = refresh_everything(ui_weak, state, spotify_api, true, true, false).await;
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_load_more_tracks({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if ui.get_track_view_more_busy() {
                return;
            }
            let (list_uri, loaded, session) = {
                let guard = state.lock().unwrap();
                let list_uri = guard.selected_playlist_uri.clone();
                let Some(loaded) = guard.loaded.get(&list_uri).copied().filter(|loaded| loaded.more_from.is_some()) else {
                    return;
                };
                (list_uri, loaded, guard.session)
            };
            ui.set_track_view_more_busy(true);
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let result = load_more_songs(&state, &spotify_api, session, &list_uri, loaded).await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    let (same_session, same_list) = {
                        let guard = state.lock().unwrap();
                        (guard.session == session, guard.selected_playlist_uri == list_uri)
                    };
                    // Another list is shown now, which let go of the button. This one keeps what
                    // came, for when it's back.
                    if !same_list {
                        return;
                    }
                    ui.set_track_view_more_busy(false);
                    // Signed out or in again meanwhile: what came was for the session before.
                    if !same_session {
                        show_more_to_load(&ui, &state);
                        return;
                    }
                    match result {
                        Ok(Some(tracks)) => {
                            refresh_tracks_in_place(&ui, tracks);
                            show_more_to_load(&ui, &state);
                        }
                        Ok(None) => show_more_to_load(&ui, &state),
                        Err(error) => {
                            append_log(&ui, &format!("Loading more songs failed: {error}"));
                            show_toast(&ui, "Couldn't load more songs", true);
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_load_more_playlists({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if ui.get_more_playlists_busy() {
                return;
            }
            let (from, session, revision) = {
                let guard = state.lock().unwrap();
                (guard.config.library_snapshot.playlists.len(), guard.session, guard.playlists_revision)
            };
            ui.set_more_playlists_busy(true);
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let fetched = match current_token(&state).await {
                    Ok(token) => spotify_api.playlists(&token, from, spotify::PLAYLISTS_PER_PART).await,
                    Err(error) => Err(error),
                };
                let failed = match fetched {
                    Ok(part) => {
                        let mut guard = state.lock().unwrap();
                        // Signed out, or the library changed meanwhile: it asks again if need be.
                        if ensure_same_session(&guard, session).is_ok() && guard.playlists_revision == revision {
                            guard.playlists_revision = revision.wrapping_add(1);
                            for item in &part.items {
                                guard.playlist_uris.push(item.uri.clone());
                                guard.playlist_track_hrefs.push(item.tracks.href.clone());
                                guard.playlist_track_counts.push(item.tracks.total);
                                guard.config.library_snapshot.playlists.push(cached_playlist(item));
                            }
                            guard.config.library_snapshot.playlists_total = part.total;
                            guard.config.library_snapshot.playlists_wanted = from + spotify::PLAYLISTS_PER_PART;
                            config::save_config_background(&guard.config);
                        }
                        None
                    }
                    Err(error) => Some(error.to_string()),
                };
                let _ = slint::invoke_from_event_loop({
                    let ui_weak = ui_weak.clone();
                    let state = Arc::clone(&state);
                    move || {
                        let Some(ui) = ui_weak.upgrade() else { return };
                        ui.set_more_playlists_busy(false);
                        if let Some(error) = failed {
                            append_log(&ui, &format!("Loading more playlists failed: {error}"));
                            show_toast(&ui, "Couldn't load more playlists", true);
                            return;
                        }
                        let guard = state.lock().unwrap();
                        let snapshot = &guard.config.library_snapshot;
                        apply_playlist_rows(&ui, &snapshot.playlists, liked_count(snapshot), guard.config.artwork_enabled, Some(guard.selected_playlist_uri.as_str()));
                        ui.set_more_playlists(more_playlists(snapshot));
                    }
                });
                warm_playlist_art_and_repaint(ui_weak, state).await;
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_select_playlist({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |index| {
            if index < 0 {
                return;
            }
            // By its link from here on: the library can change its order while the songs load.
            let Some(list) = library_key(&state.lock().unwrap(), index) else { return };
            let generation = {
                let mut guard = state.lock().unwrap();
                guard.track_view_generation = guard.track_view_generation.wrapping_add(1);
                // Nothing may act on the previous list while this one loads.
                guard.selected_playlist_uri.clear();
                guard.track_uris.clear();
                guard.track_view_generation
            };
            if let Some(ui) = ui_weak.upgrade() {
                arrive_at(&ui, Place::List(list.clone()));
                ui.set_track_view_loading(true);
                ui.set_track_view_trouble("".into());
                show_tracks(&ui, Vec::new());
            }
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                if let Err(error) = populate_tracks_for_playlist(list, generation, ui_weak.clone(), Arc::clone(&state), spotify_api).await {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            write_log(&ui, &format!("Playlist tracks failed to load: {error}"));
                            // Another page may be open by now.
                            if state.lock().unwrap().track_view_generation != generation {
                                return;
                            }
                            ui.set_track_view_loading(false);
                            ui.set_track_view_trouble(list_trouble().into());
                        }
                    });
                }
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_filter_tracks(move |text| {
        if let Some(ui) = ui_weak.upgrade() {
            set_track_filter(&ui, text.as_str());
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_search_changed({
        let state = Arc::clone(&state);
        move |text| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let needle = text.trim().to_lowercase();
            let mut suggestions = Vec::new();
            if !needle.is_empty() {
                let images = ui.get_playlist_images();
                let guard = state.lock().unwrap();
                let names = std::iter::once(("Liked Songs".to_string(), format!("{} songs", liked_count(&guard.config.library_snapshot))))
                    .chain(guard.config.library_snapshot.playlists.iter().map(|playlist| {
                        (
                            playlist.name.clone(),
                            playlist.track_count.map(|count| format!("{count} songs")).unwrap_or_else(|| "Playlist".to_string()),
                        )
                    }));
                let mut found = names
                    .enumerate()
                    .filter_map(|(index, (name, subtitle))| name_match(&name, &needle).map(|rank| (rank, index, name, subtitle)))
                    .collect::<Vec<_>>();
                // Equally good ones stay in the library's order.
                found.sort_by_key(|(rank, index, ..)| (*rank, *index));
                for (_, index, name, subtitle) in found.into_iter().take(6) {
                    suggestions.push(SearchSuggestion {
                        title: name.into(),
                        subtitle: subtitle.into(),
                        index: index as i32,
                        art: images.row_data(index).unwrap_or_default(),
                    });
                }
            }
            ui.set_search_suggestions(ModelRc::from(Rc::new(VecModel::from(suggestions))));
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_refresh_devices({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        // Only the last time asked says how it went.
        let asked = Arc::new(AtomicU64::new(0));
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_devices_state("looking".into());
            }
            let asked = Arc::clone(&asked);
            let this = asked.fetch_add(1, Ordering::Relaxed) + 1;
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let result = refresh_everything(ui_weak.clone(), state, spotify_api, false, true, false).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if asked.load(Ordering::Relaxed) != this {
                        return;
                    }
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_devices_state(if result.is_ok() { "none" } else { "failed" }.into());
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_search_tracks({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |query| {
            let query = query.trim().to_string();
            if query.is_empty() {
                return false;
            }

            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            let generation = {
                let mut guard = state.lock().unwrap();
                // Nothing may act on the previous list while this loads.
                guard.selected_playlist_uri.clear();
                guard.track_uris.clear();
                guard.track_view_generation = guard.track_view_generation.wrapping_add(1);
                guard.track_view_generation
            };
            if let Some(ui) = ui_weak.upgrade() {
                arrive_at(&ui, Place::Search(query.clone()));
                ui.set_track_view_loading(true);
                ui.set_track_view_trouble("".into());
                ui.set_track_view_title(query.as_str().into());
                ui.set_track_view_kicker("Search results".into());
                ui.set_track_view_artists(ModelRc::default());
                ui.set_track_view_has_art(false);
                ui.set_track_view_meta("".into());
                ui.set_selected_playlist_index(-1);
                ui.set_selected_liked_song_index(-1);
                show_tracks(&ui, Vec::new());
                show_artist_extras(&ui, ArtistExtras::default());
                show_mix(&ui, &state);
            }
            runtime.spawn(async move {
                let result = async {
                    let token = current_token(&state).await?;
                    spotify_api.search_everything(&token, &query, "track,artist,album,playlist", 10).await
                }
                .await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        if state.lock().unwrap().track_view_generation != generation {
                            return;
                        }
                        ui.set_track_view_loading(false);
                        let failed = result.is_err();
                        let found = match result {
                            Ok(found) => found,
                            Err(error) => {
                                write_log(&ui, &format!("Search failed: {error}"));
                                ui.set_track_view_trouble(list_trouble().into());
                                spotify::Found::default()
                            }
                        };
                        let id = |uri: &str| uri.rsplit(':').next().unwrap_or_default().to_string();
                        let extras = ArtistExtras {
                            found_artists: found
                                .artists
                                .iter()
                                .map(|artist| home::Similar {
                                    artist: models::Artist { id: Some(id(&artist.uri)), name: artist.name.clone() },
                                    image_url: artist.image_url.clone(),
                                })
                                .collect(),
                            releases: found
                                .albums
                                .iter()
                                .map(|album| home::Release {
                                    album: models::Album {
                                        id: Some(id(&album.uri)),
                                        name: album.name.clone(),
                                        release_date: album.release_date.clone(),
                                        images: album.image_url.iter().map(|url| models::AlbumImage { url: url.clone() }).collect(),
                                    },
                                    kind: "Album",
                                })
                                .collect(),
                            release_by: found.albums.iter().map(|album| album.by.clone()).collect(),
                            playlists: found
                                .playlists
                                .iter()
                                .map(|playlist| home::HomeCard {
                                    title: playlist.name.clone(),
                                    subtitle: if playlist.by.is_empty() { "Playlist".to_string() } else { format!("By {}", playlist.by) },
                                    uri: playlist.uri.clone(),
                                    image_url: playlist.image_url.clone(),
                                    kind: home::CardKind::Playlist,
                                })
                                .collect(),
                            similar: Vec::new(),
                        };
                        let tracks = found.tracks;
                        {
                            let mut guard = state.lock().unwrap();
                            guard.selected_playlist_uri = SEARCH_RESULTS_URI.to_string();
                            guard.track_uris = tracks.iter().map(|track| track.uri.clone()).collect();
                            guard.playlist_track_cache.insert(SEARCH_RESULTS_URI.to_string(), tracks.clone());
                        }
                        let result_count = tracks.len() + extras.found_artists.len() + extras.releases.len() + extras.playlists.len();
                        ui.set_track_view_title(query.clone().into());
                        ui.set_track_view_kicker("Search results".into());
                        show_tracks(&ui, tracks);
                        // The first few songs, then the artists, albums and playlists found.
                        show_artist_extras(&ui, extras);
                        ui.set_artist_overview(true);
                        fold_artist_songs(&ui, true);
                        ui.set_selected_playlist_index(-1);
                        ui.set_selected_liked_song_index(-1);
                        if !failed {
                            append_log(&ui, &format!("Search for \"{query}\" found {result_count} things."));
                        }
                    }
                });
            });
            true
        }
    });

    // Sleep leaves this PC's player on a dead connection and Spotify's last word stale.
    runtime.spawn(watch_for_wake(ui.as_weak(), Arc::clone(&state), spotify_api.clone()));

    let ui_weak = ui.as_weak();
    ui.on_activate_device({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |index| {
            if index < 0 {
                return;
            }
            let (token, device_id, device_name, is_local_device, generation, previous_device_id) = {
                let mut guard = state.lock().unwrap();
                let (device_id, device_name) = match guard.shown_devices.get(index as usize).cloned() {
                    Some((id, name)) => (Some(id), name),
                    None => (None, "selected device".to_string()),
                };
                let is_local_device = device_name == guard.config.device_name;
                guard.device_switch_generation = guard.device_switch_generation.wrapping_add(1);
                (
                    guard.token.clone(),
                    device_id,
                    device_name,
                    is_local_device,
                    guard.device_switch_generation,
                    guard.device_id.clone(),
                )
            };
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_device_switching(true);
                // The row turns a ring while this happens.
            }
            if token.is_none() || device_id.as_deref().is_none_or(str::is_empty) {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_device_switching(false);
                    show_toast(&ui, "Device unavailable — refresh and try again", true);
                }
                return;
            }
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let token = token.expect("validated device switch token");
                let device_id = device_id.expect("validated device id");
                let result = switch_playback_device(
                    ui_weak.clone(),
                    Arc::clone(&state),
                    spotify_api.clone(),
                    token,
                    device_id,
                    device_name.clone(),
                    is_local_device,
                )
                .await;
                let is_current = {
                    let mut guard = state.lock().unwrap();
                    if guard.device_switch_generation != generation {
                        false
                    } else {
                        match &result {
                            Ok(actual_device_id) => {
                                guard.unanswered_devices.remove(actual_device_id);
                                guard.preferred_device_id = Some(actual_device_id.clone());
                                guard.device_id = Some(actual_device_id.clone());
                            }
                            Err(_) => guard.device_id = previous_device_id,
                        }
                        true
                    }
                };
                if !is_current {
                    return;
                }
                let _ = refresh_everything(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), false, false, false).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_device_switching(false);
                        match result {
                            Ok(_) => {
                                append_log(&ui, &format!("Transferred playback to selected device {}.", device_name));
                            }
                            Err(error) => {
                                append_log(&ui, &format!("Device switch failed: {error}"));
                            }
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_toggle_mute({
        let state = Arc::clone(&state);
        move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let target_volume = {
                let mut guard = state.lock().unwrap();
                guard.last_volume_change = Some(Instant::now());
                let target = if ui.get_volume_percent() > 0 {
                    guard.previous_volume_percent = ui.get_volume_percent().clamp(1, 100);
                    guard.muted = true;
                    0
                } else {
                    let restored = guard.previous_volume_percent.clamp(1, 100);
                    guard.muted = false;
                    restored
                };
                if guard.local_volume_is_target() {
                    guard.local_volume_percent = target;
                }
                target
            };
            ui.set_volume_percent(target_volume);
            ui.set_muted(target_volume == 0);
            ui.set_previous_volume_percent({
                let guard = state.lock().unwrap();
                guard.previous_volume_percent
            });
            // Sent as the slider's changes are, by the one task that sends them. It takes
            // the newest, so a drag still waiting to be sent can't undo the mute, and its
            // changes go out in the order they were made.
            ui.invoke_set_volume(target_volume);
        }
    });

    ui.on_toggle_fullscreen(|| {
        toggle_spotlight_window_maximized();
    });

    ui.on_toggle_mini_player({
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if ui.get_mini_mode() {
                let left_at = window_chrome::leave_mini();
                ui.set_mini_mode(false);
                if let Some(position) = left_at {
                    let mut guard = state.lock().unwrap();
                    guard.config.mini_position = Some(position);
                    config::save_config_background(&guard.config);
                }
            } else {
                let (on_top, position) = {
                    let guard = state.lock().unwrap();
                    (guard.config.mini_on_top, guard.config.mini_position)
                };
                // The stage's cover is drawn over everything else, so it can't stay out. Lyrics
                // it covered are there again on the way back.
                ui.invoke_close_stage();
                if window_chrome::enter_mini(on_top, position) {
                    ui.set_mini_on_top(on_top);
                    ui.set_mini_mode(true);
                }
            }
        }
    });
    ui.on_mini_on_top_changed({
        let state = Arc::clone(&state);
        move |on_top| {
            window_chrome::set_mini_on_top(on_top);
            let mut guard = state.lock().unwrap();
            guard.config.mini_on_top = on_top;
            config::save_config_background(&guard.config);
        }
    });
    ui.on_mini_moved({
        let state = Arc::clone(&state);
        move |x, y| {
            let mut guard = state.lock().unwrap();
            if guard.config.mini_position != Some((x, y)) {
                guard.config.mini_position = Some((x, y));
                config::save_config_background(&guard.config);
            }
        }
    });
    ui.on_mini_scaled({
        let state = Arc::clone(&state);
        move |scale| {
            let mut guard = state.lock().unwrap();
            if (guard.config.mini_scale - scale).abs() > 0.001 {
                guard.config.mini_scale = scale;
                config::save_config_background(&guard.config);
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_move_queue_item({
        let state = Arc::clone(&state);
        move |from, to| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            if from >= 0 && to >= 0 && from != to && ui.get_queue_reorder_enabled() {
                edit_queue(&ui, &state, |tracks, painted| {
                    move_dragged_track(tracks, painted, from as usize, to as usize);
                });
            } else {
                // Rows wait for a drag to end before changing, whether or not it moved anything.
                repaint_queue(&ui, &state);
            }
            window_chrome::sync_hover_to_pointer(&ui);
        }
    });

    // Artist and album links and Home's cards open as a list of songs, in the search view's place.
    let load_detail = {
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move |ask: DetailAsk| {
            let Some(ui) = ui_weak.upgrade() else { return };
            arrive_at(&ui, Place::Detail(ask.clone()));
            let DetailAsk { source, playing: uri, title, kicker } = ask;
            {
                // Nothing may act on the previous list, or fill it in again, while this loads.
                let mut guard = state.lock().unwrap();
                guard.selected_playlist_uri.clear();
                guard.track_uris.clear();
            }

            let generation = {
                let mut guard = state.lock().unwrap();
                guard.track_view_generation = guard.track_view_generation.wrapping_add(1);
                guard.track_view_generation
            };
            ui.set_track_view_loading(true);
            ui.set_track_view_trouble("".into());
            ui.set_track_view_artists(ModelRc::default());
            ui.set_track_view_has_art(false);
            // On screen at once, while the songs load.
            ui.set_track_view_title(title);
            ui.set_track_view_kicker(kicker.into());
            ui.set_track_view_meta("".into());
            ui.set_selected_playlist_index(-1);
            show_tracks(&ui, Vec::new());
            show_mix(&ui, &state);
            // A Home card is known by its link. Pages from the song playing or a song's menu
            // are known by what they are and their title, once it has come.
            let mix_key = match &source {
                DetailSource::Card { card, .. } => Some(card.uri.clone()),
                DetailSource::Artist(models::Artist { id: Some(id), .. }) => Some(format!("spotify:artist:{id}")),
                DetailSource::Album(models::Album { id: Some(id), .. }) => Some(format!("spotify:album:{id}")),
                _ => Some(String::new()),
            };
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let result = load_detail_page(source, &uri, &state, &spotify_api).await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    if state.lock().unwrap().track_view_generation != generation {
                        return;
                    }
                    ui.set_track_view_loading(false);
                    match result {
                        Ok((title, kicker, tracks, photo, extras)) => {
                            if let Some(photo) = photo {
                                ui.set_track_view_art(load_full_size_art(&photo));
                                ui.set_track_view_has_art(true);
                            }
                            {
                                let mut guard = state.lock().unwrap();
                                guard.selected_playlist_uri = SEARCH_RESULTS_URI.to_string();
                                guard.track_uris = tracks.iter().map(|track| track.uri.clone()).collect();
                                guard.playlist_track_cache.insert(SEARCH_RESULTS_URI.to_string(), tracks.clone());
                                guard.detail_page = mix_key.map(|key| {
                                    let key = if key.is_empty() { format!("{kicker}:{title}") } else { key };
                                    (generation, key, title.clone())
                                });
                            }
                            if kicker == "Album" {
                                let names = album_artists(&tracks).into_iter().map(|artist| artist.name.into()).collect::<Vec<SharedString>>();
                                ui.set_track_view_artists(ModelRc::from(Rc::new(VecModel::from(names))));
                            }
                            show_tracks(&ui, tracks);
                            if kicker == "Artist" {
                                ui.set_artist_overview(true);
                                fold_artist_songs(&ui, true);
                            }
                            show_artist_extras(&ui, extras);
                            ui.set_track_view_title(title.into());
                            ui.set_track_view_kicker(kicker.into());
                            ui.set_selected_playlist_index(-1);
                            ui.set_selected_liked_song_index(-1);
                            show_mix(&ui, &state);
                        }
                        Err(error) => {
                            write_log(&ui, &format!("Couldn't open that page: {error}"));
                            ui.set_track_view_trouble(list_trouble().into());
                            // Play mustn't start the songs of the page before.
                            let mut guard = state.lock().unwrap();
                            guard.selected_playlist_uri.clear();
                            guard.track_uris.clear();
                        }
                    }
                });
            });
        }
    };
    let open_detail = {
        let load_detail = load_detail.clone();
        let ui_weak = ui.as_weak();
        move |source: DetailSource| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let (title, kicker): (SharedString, &'static str) = match &source {
                DetailSource::PlayingAlbum => (ui.get_track_album(), "Album"),
                DetailSource::PlayingArtist(name) => (name.as_str().into(), "Artist"),
                DetailSource::Card { card, .. } => (card.title.as_str().into(), card.kicker()),
                DetailSource::Artist(artist) => (artist.name.as_str().into(), "Artist"),
                DetailSource::Album(album) => (album.name.as_str().into(), "Album"),
                DetailSource::Radio(song) => (format!("{} Radio", song.name).into(), "Radio"),
            };
            load_detail(DetailAsk { source, playing: ui.get_current_track_uri().to_string(), title, kicker });
        }
    };
    ui.on_retry_detail({
        let load_detail = load_detail.clone();
        move || {
            if let Some(Place::Detail(ask)) = TRAIL.with(|trail| trail.borrow().here.clone()) {
                load_detail(ask_again(ask));
            }
        }
    });
    ui.on_back_wanted({
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let left = TRAIL.with(|trail| trail.borrow().here.clone());
            loop {
                let place = TRAIL.with(|trail| trail.borrow_mut().back());
                // With the page between them gone, the one before can be the one being left.
                if place.is_some() && place == left {
                    continue;
                }
                match place {
                    None => {
                        // Out of pages, so Home is the first one again.
                        TRAIL.with(|trail| trail.borrow_mut().here = Some(Place::Home));
                        ui.invoke_open_home();
                    }
                    Some(Place::Home) => ui.invoke_open_home(),
                    Some(Place::List(uri)) => {
                        let index = library_row(&state.lock().unwrap(), &uri);
                        // A playlist that has left the library since is passed over.
                        let Some(index) = index else { continue };
                        ui.invoke_open_playlist(index);
                    }
                    Some(Place::Search(query)) => {
                        ui.set_search_query(query.into());
                        ui.invoke_search_changed(ui.get_search_query());
                        ui.invoke_run_search();
                    }
                    Some(Place::Detail(ask)) => {
                        // As is a mix that has been deleted.
                        if let DetailSource::Card { card, .. } = &ask.source {
                            let mix = card.uri.starts_with(saved_mixes::SAVED_MIX_PREFIX);
                            if mix && !state.lock().unwrap().saved_mixes.iter().any(|saved| saved.uri == card.uri) {
                                continue;
                            }
                        }
                        ui.invoke_leave_for_detail();
                        ui.invoke_clear_search();
                        load_detail(ask_again(ask));
                    }
                }
                break;
            }
            ui.set_can_go_back(TRAIL.with(|trail| !trail.borrow().before.is_empty()));
        }
    });
    ui.on_open_view_artist({
        let open_detail = open_detail.clone();
        let state = Arc::clone(&state);
        move |name| {
            let artist = {
                let guard = state.lock().unwrap();
                guard.playlist_track_cache.get(SEARCH_RESULTS_URI).and_then(|songs| album_artists(songs).into_iter().find(|artist| artist.name == name.as_str()))
            };
            if let Some(artist) = artist {
                open_detail(DetailSource::Artist(artist));
            }
        }
    });
    ui.on_open_album({
        let open_detail = open_detail.clone();
        move || open_detail(DetailSource::PlayingAlbum)
    });
    ui.on_open_artist({
        let open_detail = open_detail.clone();
        move |name| open_detail(DetailSource::PlayingArtist(name.to_string()))
    });
    ui.on_open_artist_album({
        let open_detail = open_detail.clone();
        move |index| {
            let album = ARTIST_VIEW.with(|view| view.borrow().1.releases.get(index as usize).map(|release| release.album.clone()));
            if let Some(album) = album {
                open_detail(DetailSource::Album(album));
            }
        }
    });
    ui.on_open_similar_artist({
        let open_detail = open_detail.clone();
        move |index| {
            let (playlist, artist) = ARTIST_VIEW.with(|view| {
                let view = view.borrow();
                (view.1.playlists.get(index as usize).cloned(), view.1.similar.get(index as usize).map(|other| other.artist.clone()))
            });
            if let Some(card) = playlist {
                open_detail(DetailSource::Card { card, cover_shown: false });
            } else if let Some(artist) = artist {
                open_detail(DetailSource::Artist(artist));
            }
        }
    });
    ui.on_open_found_artist({
        let open_detail = open_detail.clone();
        move |index| {
            let artist = ARTIST_VIEW.with(|view| view.borrow().1.found_artists.get(index as usize).map(|other| other.artist.clone()));
            if let Some(artist) = artist {
                open_detail(DetailSource::Artist(artist));
            }
        }
    });
    ui.on_filter_library({
        let ui_weak = ui.as_weak();
        move |_| {
            if let Some(ui) = ui_weak.upgrade() {
                filter_library(&ui);
            }
        }
    });
    ui.on_artist_songs_all({
        let ui_weak = ui.as_weak();
        move |all| {
            if let Some(ui) = ui_weak.upgrade() {
                fold_artist_songs(&ui, !all);
            }
        }
    });
    ui.on_recent_wanted({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move || {
            let turn = RECENT_ASKS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let result = recently_played_songs(&state, &spotify_api).await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    if RECENT_ASKS.load(Ordering::Relaxed) != turn {
                        return;
                    }
                    match result {
                        Ok(songs) => {
                            state.lock().unwrap().playlist_track_cache.insert(RECENT_ALL_URI.to_string(), songs);
                            paint_recent_rows(&ui, &state);
                        }
                        // What was shown stays.
                        Err(error) => file_log(&format!("Couldn't load Recently played for the right column: {error}")),
                    }
                });
            });
        }
    });
    ui.on_year_wanted({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move |choice| {
            let turn = YEAR_ASKS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            let (hub, account) = {
                let guard = state.lock().unwrap();
                (guard.config.hub.clone(), guard.config.account_id.clone())
            };
            let every_device = hub.is_some();
            let ui_weak = ui_weak.clone();
            runtime.spawn(async move {
                // What is on this computer at once, then again with what the hub has now: the
                // other devices' plays would otherwise be up to an hour old.
                for pass in 0..2 {
                    if pass == 1 {
                        let (Some(hub), Some(account)) = (&hub, &account) else { break };
                        if !year_asks_hub() || hub::sync(hub, account).await.is_err() {
                            break;
                        }
                    }
                    let account = account.clone();
                    let now_s = history::now_ms() / 1000;
                    let own_device = hub.as_ref().map(|hub| hub.device.clone());
                    let shown = tokio::task::spawn_blocking(move || {
                        let log = listening::load(account.as_deref(), own_device.as_deref());
                        let mut shown = year_numbers(&log, choice, now_s, &listening::local_date);
                        shown.every_device = every_device;
                        shown
                    })
                    .await;
                    let ui_weak = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        let (Some(ui), Ok(shown)) = (ui_weak.upgrade(), shown) else { return };
                        if YEAR_ASKS.load(Ordering::Relaxed) != turn {
                            return;
                        }
                        *YEAR_SHOWN.lock().unwrap() = Some(shown);
                        paint_year(&ui);
                    });
                }
            });
        }
    });
    ui.on_recent_more_wanted({
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                paint_recent_rows(&ui, &state);
            }
        }
    });
    // Like a song from search: it plays ahead of what is playing, which then carries on.
    ui.on_play_recent_item({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move |index| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else { return };
            let song = state.lock().unwrap().playlist_track_cache.get(RECENT_URI).and_then(|songs| songs.get(index)).cloned();
            let Some(song) = song else { return };
            if play_song_next(&ui, &runtime, &state, &spotify_api, song) {
                return;
            }
            note_playing_source(&state, None);
            play_from_list(&ui_weak, &runtime, &state, &spotify_api, RECENT_URI.to_string(), index, PlayFrom::Elsewhere);
        }
    });
    ui.on_now_playing_changed({
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                now_playing_changed(&ui, &state);
            }
        }
    });
    ui.on_lyrics_wanted({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                show_lyrics(&ui, &runtime, &state);
            }
        }
    });

    // A song's menu, before it shows: whether the song is liked, from the saved library.
    ui.on_track_menu_opened({
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move |index| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let queue = current_queue_tracks(&state);
            let guard = state.lock().unwrap();
            let list = ui.get_track_context_list();
            let song = match list {
                0 => guard.playlist_track_cache.get(&guard.selected_playlist_uri).and_then(|songs| songs.get(index.max(0) as usize)),
                _ => side_song(&guard, &queue, list, index),
            };
            // While a song ending slides the rows up, Next up is already a row ahead of them.
            let song = song.filter(|song| list != 1 || guard.queue_painted_uris.get(index.max(0) as usize) == Some(&song.uri));
            if list != 0 {
                ui.set_track_context_uri(song.map_or("", |song| song.uri.as_str()).into());
                ui.set_track_context_title(song.map_or("", |song| song.name.as_str()).into());
            }
            let liked = song.is_some_and(|song| {
                (list == 0 && guard.selected_playlist_uri == LIKED_SONGS_PLAYLIST_URI)
                    || guard.config.library_snapshot.liked_songs.iter().any(|liked| liked.uri == song.uri)
            });
            let has_album = song.is_some_and(|song| song.album.id.is_some());
            ui.set_track_context_liked(liked);
            ui.set_track_context_has_album(has_album);
        }
    });
    ui.on_track_menu_action({
        let open_detail = open_detail.clone();
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move |action, index| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some(song) = menu_song(&ui, &state, index) else { return };
            match action.as_str() {
                "artist" => {
                    if let Some(artist) = song.artists.first() {
                        open_detail(DetailSource::Artist(artist.clone()));
                    }
                }
                "album" => open_detail(DetailSource::Album(song.album.clone())),
                "radio" => open_detail(DetailSource::Radio(song)),
                "copy-link" => {
                    let link = track_id_from_uri(&song.uri).map(|id| format!("https://open.spotify.com/track/{id}"));
                    match link.map(|link| window_chrome::copy_text(&link)) {
                        Some(true) => show_toast(&ui, "Link copied", false),
                        _ => show_toast(&ui, "Couldn't copy the link", true),
                    }
                }
                "like" | "unlike" => {
                    let liked = action == "like";
                    let ui_weak = ui_weak.clone();
                    let state = Arc::clone(&state);
                    let spotify_api = spotify_api.clone();
                    let session = state.lock().unwrap().session;
                    let place = if liked { None } else { liked_place(&state.lock().unwrap(), &song.uri) };
                    runtime.spawn(async move {
                        let mut added_at = None;
                        let result = async {
                            let token = current_token(&state).await?;
                            if let Some(place) = place {
                                added_at = spotify_api.liked_added_at(&token, place, &song.uri).await;
                            }
                            spotify_api.set_in_library(&token, &song.uri, liked).await
                        }
                        .await;
                        {
                            // As with the heart: only for the account that asked.
                            let mut guard = state.lock().unwrap();
                            if ensure_same_session(&guard, session).is_err() {
                                return;
                            }
                            if result.is_ok() {
                                remember_liked(&mut guard, &song.uri, liked.then_some(&song));
                            }
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(ui) = ui_weak.upgrade() else { return };
                            if state.lock().unwrap().session != session {
                                return;
                            }
                            match result {
                                Ok(()) => {
                                    if ui.get_current_track_uri() == song.uri.as_str() {
                                        ui.set_track_liked(liked);
                                    }
                                    if liked {
                                        show_toast(&ui, "Added to Liked Songs", false);
                                    } else {
                                        offer_undo(&ui, "Removed from Liked Songs", Undo::Unliked(UnlikedSong { song: song.clone(), place, added_at, session }));
                                    }
                                    let liked_songs = {
                                        let guard = state.lock().unwrap();
                                        (guard.selected_playlist_uri == LIKED_SONGS_PLAYLIST_URI)
                                            .then(|| guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI).cloned())
                                            .flatten()
                                    };
                                    if let Some(songs) = liked_songs {
                                        refresh_tracks_in_place(&ui, songs);
                                    }
                                }
                                Err(error) => {
                                    append_log(&ui, &format!("Liked Songs update failed: {error}"));
                                    show_toast(&ui, "Couldn't update Liked Songs", true);
                                }
                            }
                        });
                    });
                }
                _ => {}
            }
        }
    });

    // A new playlist, empty or with one song in it. It goes to the top of the library, where
    // Spotify puts it too, without waiting for the library to be fetched again.
    ui.on_create_playlist({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move |name, song_uri| {
            let name = name.trim().to_string();
            let song_uri = song_uri.to_string();
            if name.is_empty() {
                return;
            }
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let result = async {
                    let token = current_token(&state).await?;
                    let playlist = spotify_api.create_playlist(&token, &name).await?;
                    // Made already, so a song that won't go in still leaves the playlist.
                    let added = match track_id_from_uri(&playlist.uri).filter(|_| !song_uri.is_empty()) {
                        Some(id) => Some(spotify_api.add_tracks_to_playlist(&token, &id, std::slice::from_ref(&song_uri)).await.is_ok()),
                        None => None,
                    };
                    Ok::<_, anyhow::Error>((playlist, added))
                }
                .await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    match result {
                        Ok((playlist, added)) => {
                            let shown_name = playlist.name.clone();
                            add_new_playlist_to_library(&ui, &state, playlist, added == Some(true));
                            match added {
                                None => ui.invoke_open_playlist(1),
                                Some(true) => show_toast(&ui, &format!("Added to {shown_name}"), false),
                                Some(false) => show_toast(&ui, &format!("Made {shown_name}, but couldn't add the song"), true),
                            }
                        }
                        Err(error) => {
                            append_log(&ui, &format!("Creating a playlist failed: {error}"));
                            show_toast(&ui, "Couldn't create the playlist", true);
                        }
                    }
                });
            });
        }
    });

    // Home
    ui.on_home_opened({
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move || {
            // Nothing still loading may replace the list behind Home.
            {
                let mut guard = state.lock().unwrap();
                guard.track_view_generation = guard.track_view_generation.wrapping_add(1);
            }
            if let Some(ui) = ui_weak.upgrade() {
                arrive_at(&ui, Place::Home);
                ui.set_track_view_loading(false);
            }
            let stale = HOME_VIEW.with(|view| view.borrow().fetched_at.is_none_or(|at| at.elapsed() > HOME_MAX_AGE));
            if stale {
                refresh_home(ui_weak.clone(), Arc::clone(&state), spotify_api.clone());
            }
        }
    });
    ui.on_save_library_size({
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut guard = state.lock().unwrap();
            guard.config.compact_sidebars = ui.get_compact_sidebars();
            guard.config.library_width = ui.get_library_width().round().max(0.0) as u32;
            guard.config.panel_width = ui.get_panel_width().round().max(0.0) as u32;
            config::save_config_background(&guard.config);
        }
    });
    ui.on_refresh_home({
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move || refresh_home(ui_weak.clone(), Arc::clone(&state), spotify_api.clone())
    });
    ui.on_home_section_shown({
        let ui_weak = ui.as_weak();
        move |section, shown| {
            let ui_weak = ui_weak.clone();
            // This comes while the list is being laid out, which can't change its data.
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                // The mini player's window is far shorter than Home, which is still there behind it:
                // judged by that, rows still on Home's screen would lose their covers, and rows
                // whose layout doesn't change with the width never ask for them again.
                let sections_kept = if ui.get_mini_mode() {
                    usize::MAX
                } else {
                    let window = ui.window();
                    let rows_on_screen = window.size().to_logical(window.scale_factor()).height / HOME_SHORTEST_ROW;
                    rows_on_screen as usize + 2
                };
                home_section_shown(section.max(0) as usize, shown.max(0) as usize, sections_kept);
            });
        }
    });
    ui.on_home_toggle_section(|section| {
        HOME_VIEW.with(|view| {
            let mut view = view.borrow_mut();
            let Some(model) = view.model.clone() else { return };
            let Some(entry) = view.sections.get_mut(section.max(0) as usize) else { return };
            entry.expanded = !entry.expanded;
            if let Some(mut row) = model.row_data(section as usize) {
                row.expanded = entry.expanded;
                model.set_row_data(section as usize, row);
            }
        });
    });
    ui.on_open_home_card({
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move |section, card| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let chosen = home_card_at(section, card);
            let Some((chosen, cover)) = chosen else { return };
            // Liked Songs and the owner's playlists already have their own pages.
            match library_index_of(&chosen, &state) {
                Some(index) => ui.invoke_open_playlist(index),
                None => {
                    open_detail(DetailSource::Card { card: chosen, cover_shown: cover.is_some() });
                    // Already decoded for the card, so it needn't wait for the songs.
                    if let Some(cover) = cover {
                        ui.set_track_view_art(cover);
                        ui.set_track_view_has_art(true);
                    }
                }
            }
        }
    });

    // A card's play button plays it from the top and stays on Home. The songs load first if
    // they haven't been, and a later press wins over one still loading.
    ui.on_play_home_card({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move |section, card| {
            let Some((chosen, _)) = home_card_at(section, card) else { return };
            play_card(ui_weak.clone(), &runtime, &state, &spotify_api, chosen, None);
        }
    });

    // Liked state follows the current song.
    let ui_weak = ui.as_weak();
    ui.on_check_liked({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let uri = ui.get_current_track_uri().to_string();
            let cached = !uri.is_empty()
                && state
                    .lock()
                    .unwrap()
                    .playlist_track_cache
                    .get(LIKED_SONGS_PLAYLIST_URI)
                    .is_some_and(|tracks| tracks.iter().any(|track| track.uri == uri));
            ui.set_track_liked(cached);
            if uri.is_empty() {
                return;
            }
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let Ok(token) = current_token(&state).await else { return };
                let Ok(liked) = spotify_api.library_contains(&token, &uri).await else { return };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        if ui.get_current_track_uri() == uri.as_str() {
                            ui.set_track_liked(liked);
                        }
                    }
                });
            });
        }
    });

    // "Undo" on the toast after a song leaves Liked Songs: it goes back where it was when
    // Spotify takes the time it was first liked, and to the top when not.
    ui.on_toast_acted({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_toast_visible(false);
            let unliked = match UNDO.with(|undo| undo.borrow_mut().take()) {
                Some(Undo::Unliked(unliked)) => unliked,
                Some(Undo::Cleared { rows, moment }) => {
                    // Only while the rows are as Clear left them, behind the same music.
                    let untouched = {
                        let guard = state.lock().unwrap();
                        QueueMoment::now(&guard) == moment && guard.queue_override_tracks.is_empty()
                    };
                    if untouched {
                        let _ = edit_queue(&ui, &state, |tracks, _| *tracks = rows);
                    } else {
                        show_toast(&ui, "Next up has changed since", false);
                    }
                    return;
                }
                Some(Undo::DeletedMix { mix, place, art }) => {
                    let saved = {
                        let mut guard = state.lock().unwrap();
                        let place = place.min(guard.saved_mixes.len());
                        guard.saved_mixes.insert(place, mix.clone());
                        saved_mixes::save(&guard.saved_mixes)
                    };
                    if let Err(error) = saved {
                        write_log(&ui, &format!("Couldn't save the mix put back: {error}"));
                        show_toast(&ui, "The mix is back, but couldn't be saved", true);
                    }
                    if let (Some(art), Ok(path)) = (art, mix.art_path()) {
                        let _ = std::fs::write(path, art);
                    }
                    show_saved_mixes(&ui, &state);
                    return;
                }
                None => return,
            };
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let UnlikedSong { song, place, added_at, session } = unliked;
                let result = async {
                    let token = current_token(&state).await?;
                    if let Some(added_at) = &added_at {
                        if spotify_api.like_as_of(&token, &song.uri, added_at).await.is_ok() {
                            return Ok::<_, anyhow::Error>(true);
                        }
                    }
                    spotify_api.set_in_library(&token, &song.uri, true).await?;
                    Ok(false)
                }
                .await;
                {
                    let mut guard = state.lock().unwrap();
                    if ensure_same_session(&guard, session).is_err() {
                        return;
                    }
                    if let Ok(in_place) = result {
                        remember_liked(&mut guard, &song.uri, Some(&song));
                        if let Some(place) = place.filter(|_| in_place) {
                            if let Some(songs) = guard.playlist_track_cache.get_mut(LIKED_SONGS_PLAYLIST_URI) {
                                let first = songs.remove(0);
                                songs.insert(place.min(songs.len()), first);
                            }
                            let saved = &mut guard.config.library_snapshot.liked_songs;
                            if place < saved.len() {
                                let first = saved.remove(0);
                                saved.insert(place, first);
                            }
                        }
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    if state.lock().unwrap().session != session {
                        return;
                    }
                    match result {
                        Ok(in_place) => {
                            if ui.get_current_track_uri() == song.uri.as_str() {
                                ui.set_track_liked(true);
                            }
                            append_log(&ui, if in_place { "Undo: the song is back at its place in Liked Songs." } else { "Undo: the song is back in Liked Songs, at the top." });
                            show_toast(&ui, "Back in Liked Songs", false);
                            let liked_songs = {
                                let guard = state.lock().unwrap();
                                (guard.selected_playlist_uri == LIKED_SONGS_PLAYLIST_URI)
                                    .then(|| guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI).cloned())
                                    .flatten()
                            };
                            if let Some(songs) = liked_songs {
                                refresh_tracks_in_place(&ui, songs);
                            }
                        }
                        Err(error) => {
                            append_log(&ui, &format!("Liked Songs update failed: {error}"));
                            show_toast(&ui, "Couldn't put the song back", true);
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_toggle_like({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let uri = ui.get_current_track_uri().to_string();
            if uri.is_empty() {
                return;
            }
            let liked = !ui.get_track_liked();
            ui.set_track_liked(liked);
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            let session = state.lock().unwrap().session;
            // An unliked song is kept for a moment, so the toast can offer to put it back.
            let gone = if liked {
                None
            } else {
                let guard = state.lock().unwrap();
                let place = liked_place(&guard, &uri);
                let song = place
                    .and_then(|place| guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI)?.get(place).cloned())
                    .or_else(|| guard.now_playing.clone().filter(|song| song.uri == uri));
                song.map(|song| (song, place))
            };
            runtime.spawn(async move {
                let mut added_at = None;
                let result = async {
                    let token = current_token(&state).await?;
                    if let Some(place) = gone.as_ref().and_then(|(_, place)| *place) {
                        added_at = spotify_api.liked_added_at(&token, place, &uri).await;
                    }
                    spotify_api.set_in_library(&token, &uri, liked).await?;
                    Ok::<_, anyhow::Error>(if liked {
                        match track_id_from_uri(&uri) {
                            Some(id) => spotify_api.track(&token, &id).await.ok(),
                            None => None,
                        }
                    } else {
                        None
                    })
                }
                .await;
                {
                    // Signed out or into another account meanwhile: this was for the one before.
                    // Checked in the same hold of the lock as the change, so a sign-out can't
                    // come in between.
                    let mut guard = state.lock().unwrap();
                    if ensure_same_session(&guard, session).is_err() {
                        return;
                    }
                    match (&result, liked) {
                        (Ok(track), false) | (Ok(track @ Some(_)), true) => remember_liked(&mut guard, &uri, track.as_ref()),
                        // Liked, but the song's details didn't come. The song playing has them,
                        // if it's this one. If not, Liked Songs is fetched afresh when it next
                        // opens, rather than taking this as an unlike.
                        (Ok(None), true) => match guard.now_playing.clone().filter(|song| song.uri == uri) {
                            Some(song) => remember_liked(&mut guard, &uri, Some(&song)),
                            None => forget_liked_songs_list(&mut guard),
                        },
                        (Err(_), _) => {}
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    if state.lock().unwrap().session != session {
                        return;
                    }
                    match result {
                        Ok(_) => {
                            match gone {
                                Some((song, place)) => offer_undo(&ui, "Removed from Liked Songs", Undo::Unliked(UnlikedSong { song, place, added_at, session })),
                                None => show_toast(&ui, if liked { "Added to Liked Songs" } else { "Removed from Liked Songs" }, false),
                            }
                            let liked_tracks = {
                                let guard = state.lock().unwrap();
                                (guard.selected_playlist_uri == LIKED_SONGS_PLAYLIST_URI)
                                    .then(|| guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI).cloned())
                                    .flatten()
                            };
                            if let Some(tracks) = liked_tracks {
                                refresh_tracks_in_place(&ui, tracks);
                            }
                        }
                        Err(error) => {
                            if ui.get_current_track_uri() == uri.as_str() {
                                ui.set_track_liked(!liked);
                            }
                            append_log(&ui, &format!("Liked Songs update failed: {error}"));
                            let needs_permission = error.to_string().contains("403") || error.to_string().to_lowercase().contains("scope");
                            show_toast(
                                &ui,
                                if needs_permission { "Reconnect Spotify in Settings once to allow liking songs" } else { "Couldn't update Liked Songs" },
                                true,
                            );
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    // Covers are decoded for the scale they're shown at, which isn't known until the
    // window first opens, and changes when it moves to another monitor.
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(&state);
        ui.on_scale_changed(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            PLAYLIST_COVERS.with(|cached| cached.borrow_mut().clear());
            let guard = state.lock().unwrap();
            apply_playlist_rows(
                &ui,
                &guard.config.library_snapshot.playlists,
                liked_count(&guard.config.library_snapshot),
                guard.config.artwork_enabled,
                Some(guard.selected_playlist_uri.as_str()),
            );
        });
    }

    ui.on_filter_playlist_picker(move |query| {
        let Some(ui) = ui_weak.upgrade() else { return };
        let titles = ui.get_playlist_titles().iter().collect::<Vec<_>>();
        let indices = picker_matches(titles.iter().map(|title| title.as_str()), &query);
        ui.set_picker_indices(ModelRc::from(Rc::new(VecModel::from(indices))));
    });

    let ui_weak = ui.as_weak();
    ui.on_add_to_playlist({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |uri, playlist_index| {
            let uri = uri.to_string();
            if uri.is_empty() || playlist_index <= 0 {
                return;
            }
            let playlist = {
                let guard = state.lock().unwrap();
                let at = playlist_index as usize - 1;
                guard.playlist_uris.get(at).cloned().zip(
                    guard.config.library_snapshot.playlists.get(at).map(|playlist| playlist.name.clone()),
                )
            };
            let Some((playlist_uri, playlist_name)) = playlist else { return };
            let Some(playlist_id) = track_id_from_uri(&playlist_uri) else { return };
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let result = async {
                    let token = current_token(&state).await?;
                    spotify_api.add_tracks_to_playlist(&token, &playlist_id, &[uri]).await
                }
                .await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        match result {
                            Ok(()) => show_toast(&ui, &format!("Added to {playlist_name}"), false),
                            Err(error) => {
                                append_log(&ui, &format!("Add to playlist failed: {error}"));
                                show_toast(&ui, "Couldn't add to that playlist", true);
                            }
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_play_queue_item({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |index| {
            if index < 0 {
                return;
            }
            let index = index as usize;
            let queue = current_queue_tracks(&state);
            let Some(selected) = queue.get(index).cloned() else {
                return;
            };
            music_asked_for();
            let queue_uris = queue.iter().map(|track| track.uri.clone()).collect::<Vec<_>>();
            let shuffled = ui_weak.upgrade().is_some_and(|ui| ui.get_shuffle_enabled());
            let generation = {
                let mut guard = state.lock().unwrap();
                let source = track_uris(list_as_played(&guard));
                guard.queue_override_tracks = queue[index + 1..].to_vec();
                guard.queue_override_active = true;
                guard.track_start_generation = guard.track_start_generation.wrapping_add(1);
                // Rows moved or taken out by hand don't come round again behind the others.
                let edit = guard.queue_edit.as_ref().filter(|edit| edit.left_these(&queue_uris));
                let ended_with = edit.map(|edit| edit.ended_with.clone());
                // In shuffle a song taken out can be further on in the list's own order.
                let taken_out = edit.map(|edit| edit.taken_out.clone()).unwrap_or_default();
                let source = if shuffled { source.into_iter().filter(|uri| !taken_out.contains(uri) || ended_with.as_ref() == Some(uri)).collect() } else { source };
                (guard.track_start_generation, source, ended_with)
            };
            let (generation, source, ended_with) = generation;
            let uris = uris_from_queue_click(&queue_uris, index, &source, ended_with.as_deref(), shuffled);
            remember_last_track_uri(&state, current_session(&state), &selected.uri);
            if let Some(ui) = ui_weak.upgrade() {
                set_now_playing_from_track(&ui, &state, &selected, NowPlayingUpdate::Optimistic);
                repaint_queue(&ui, &state);
            }
            spawn_track_start_command(
                ui_weak.clone(),
                Arc::clone(&runtime),
                Arc::clone(&state),
                spotify_api.clone(),
                selected.uri.clone(),
                uris,
                generation,
                None,
            );
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_remove_queue_item({
        let state = Arc::clone(&state);
        move |index| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            if index >= 0 {
                edit_queue(&ui, &state, |tracks, painted| {
                    remove_painted_track(tracks, painted, index as usize);
                });
                // The next row has come up under the pointer, ready for its X to be clicked too.
                window_chrome::sync_hover_to_pointer(&ui);
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_clear_queue({
        let state = Arc::clone(&state);
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut rows = Vec::new();
                let taken = edit_queue(&ui, &state, |tracks, _| rows = std::mem::take(tracks));
                if taken && !rows.is_empty() {
                    let moment = QueueMoment::now(&state.lock().unwrap());
                    offer_undo(&ui, "Next up cleared", Undo::Cleared { rows, moment });
                }
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_queue_advanced({
        let state = Arc::clone(&state);
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                end_queue_slide(&ui, &state);
            }
        }
    });

    bind_mix_callbacks(ui, Arc::clone(&runtime), Arc::clone(&state), spotify_api.clone());
    bind_playback_callbacks(ui, runtime, state, spotify_api);
}

/// The library list at `uri` as a list for a mix, with the songs it has loaded.
fn library_source(guard: &AppState, uri: &str) -> Option<mix::MixSource> {
    let title = if uri == LIKED_SONGS_PLAYLIST_URI {
        "Liked Songs".to_string()
    } else {
        guard.config.library_snapshot.playlists.iter().find(|playlist| playlist.uri == uri)?.name.clone()
    };
    let songs = guard.playlist_track_cache.get(uri).cloned().unwrap_or_default();
    Some(mix::MixSource { key: uri.to_string(), title, songs })
}

/// The page open in place of a playlist as a list for a mix, if it can be one.
fn detail_page_source(guard: &AppState) -> Option<mix::MixSource> {
    let (generation, key, title) = guard.detail_page.clone()?;
    if generation != guard.track_view_generation || guard.selected_playlist_uri != SEARCH_RESULTS_URI {
        return None;
    }
    let songs = guard.playlist_track_cache.get(SEARCH_RESULTS_URI).cloned().unwrap_or_default();
    Some(mix::MixSource { key, title, songs })
}

/// A Home card as a list for a mix, once its songs have loaded.
fn home_card_source(guard: &AppState, card: &home::HomeCard) -> Option<mix::MixSource> {
    let uri = if card.kind == home::CardKind::LikedSongs { LIKED_SONGS_PLAYLIST_URI } else { card.uri.as_str() };
    if let Some(source) = library_source(guard, uri) {
        return Some(source);
    }
    let songs = guard.playlist_track_cache.get(&card.uri).cloned().unwrap_or_default();
    Some(mix::MixSource { key: card.uri.clone(), title: card.title.clone(), songs })
}

/// Notes the list music is starting from, for a mix started while it plays.
/// Says in the right column which list the music is from, when that's known: the list started
/// here, or the library playlist another device is playing.
fn show_playing_from(ui: &AppWindow, guard: &AppState) {
    let list = guard.active_queue_playlist_uri.as_str();
    let started_here = guard.playing_source.as_ref().filter(|source| source.key == list || list == SEARCH_RESULTS_URI);
    let (title, index) = if mixing(guard) {
        ("your mix".to_string(), -1)
    } else if list == LIKED_SONGS_PLAYLIST_URI {
        ("Liked Songs".to_string(), 0)
    } else if let Some(index) = guard.playlist_uris.iter().position(|uri| uri == list) {
        let title = guard.config.library_snapshot.playlists.iter().find(|playlist| playlist.uri == list).map(|playlist| playlist.name.clone());
        (title.unwrap_or_default(), index as i32 + 1)
    } else {
        (started_here.map(|source| source.title.clone()).unwrap_or_default(), -1)
    };
    ui.set_playing_from(title.into());
    ui.set_playing_from_index(index);
}

fn note_playing_source(state: &Arc<StateMutex<AppState>>, source: Option<mix::MixSource>) {
    state.lock().unwrap().playing_source = source.filter(|source| !source.songs.is_empty());
}

fn mixing(guard: &AppState) -> bool {
    guard.active_queue_playlist_uri == mix::MIX_URI && !guard.mix.is_empty()
}

fn in_mix(guard: &AppState, key: &str) -> bool {
    mixing(guard) && guard.mix.iter().any(|source| source.key == key)
}

/// The key of the playlist at `index` in the library list: 0 is Liked Songs.
fn library_key(guard: &AppState, index: i32) -> Option<String> {
    match index {
        0 => Some(LIKED_SONGS_PLAYLIST_URI.to_string()),
        index if index > 0 => guard.playlist_uris.get(index as usize - 1).cloned(),
        _ => None,
    }
}

/// Where a list is in the library now. The other way round from `library_key`.
fn library_row(guard: &AppState, uri: &str) -> Option<i32> {
    if uri == LIKED_SONGS_PLAYLIST_URI {
        return Some(0);
    }
    guard.playlist_uris.iter().position(|kept| kept == uri).map(|at| at as i32 + 1)
}

/// Shows the lists in the mix under Next up, and whether the page open is one of them.
fn show_mix(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let (titles, page_mixable, page_in_mix, library_page_in_mix) = {
        let guard = state.lock().unwrap();
        show_playing_from(ui, &guard);
        let titles: Vec<SharedString> = if mixing(&guard) { guard.mix.iter().map(|source| source.title.as_str().into()).collect() } else { Vec::new() };
        let page = detail_page_source(&guard);
        let page_in_mix = page.as_ref().is_some_and(|page| in_mix(&guard, &page.key));
        let library_page_in_mix = in_mix(&guard, &guard.selected_playlist_uri);
        (titles, page.is_some(), page_in_mix, library_page_in_mix)
    };
    let shown = ui.get_mix_titles();
    if shown.row_count() != titles.len() || shown.iter().zip(&titles).any(|(a, b)| a != *b) {
        ui.set_mix_titles(ModelRc::from(Rc::new(VecModel::from(titles))));
    }
    ui.set_detail_mixable(page_mixable);
    ui.set_detail_in_mix(page_in_mix);
    ui.set_library_page_in_mix(library_page_in_mix);
}

/// Puts `source` into the mix, or takes it out, and plays the mix as it now is.
fn toggle_mix_source(ui: &AppWindow, runtime: &Arc<Runtime>, state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi, source: mix::MixSource) {
    if source.songs.is_empty() {
        show_toast(ui, "That has no songs to mix", true);
        return;
    }
    let title = source.title.clone();
    let song_playing = ui.get_current_track_uri().to_string();
    let (added, was_mixing, left) = {
        let mut guard = state.lock().unwrap();
        let was_mixing = mixing(&guard);
        let playing = guard.playing_source.clone();
        let song_playing = Some(song_playing.as_str()).filter(|uri| !uri.is_empty());
        let added = mix::toggle(&mut guard.mix, was_mixing, playing.as_ref(), song_playing, source);
        (added, was_mixing, guard.mix.len())
    };
    if left == 0 {
        // The last list out: the music carries on as it is, with no mix.
        state.lock().unwrap().active_queue_playlist_uri.clear();
        show_mix(ui, state);
        show_toast(ui, "Mix ended", false);
        return;
    }
    // The song playing carries on into the mix, from where it is, when it's part of what's
    // mixed or a mix was already playing. Anything else, the mix starts afresh.
    let keep = {
        let guard = state.lock().unwrap();
        let from_mix = guard.mix.iter().any(|source| source.has_song(&song_playing));
        (was_mixing || from_mix).then(|| guard.now_playing.clone()).flatten().filter(|song| song.uri == song_playing)
    };
    play_mix(ui, runtime, state, spotify_api, keep);
    show_mix(ui, state);
    let message = match (added, left) {
        (true, 1) => format!("Shuffling {title}. Add more to mix them in"),
        (true, _) => format!("Added {title} to the mix"),
        (false, _) => format!("Took {title} out of the mix"),
    };
    show_toast(ui, &message, false);
}

/// Moves a list up or down the mix, which changes how much of it each list gets, and deals
/// the songs anew to match. The song playing carries on from where it is. How much each
/// place gets (`mix::share`) is never shown: the order is all there is to see.
fn move_mix_source(ui: &AppWindow, runtime: &Arc<Runtime>, state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi, from: usize, to: usize) {
    let song_playing = ui.get_current_track_uri().to_string();
    let (title, keep) = {
        let mut guard = state.lock().unwrap();
        if !mixing(&guard) || !mix::reorder(&mut guard.mix, from, to) {
            return;
        }
        let keep = guard.now_playing.clone().filter(|song| song.uri == song_playing);
        (guard.mix[to].title.clone(), keep)
    };
    play_mix(ui, runtime, state, spotify_api, keep);
    show_mix(ui, state);
    let more_or_less = if to < from { "More" } else { "Less" };
    show_toast(ui, &format!("{more_or_less} of {title} in the mix"), false);
}

/// Deals the mix's songs anew and plays them, carrying on from `keep` if given.
fn play_mix(ui: &AppWindow, runtime: &Arc<Runtime>, state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi, keep: Option<FullTrack>) {
    music_asked_for();
    let position_ms = if keep.is_some() { ui.get_progress_ms().max(0) } else { 0 };
    let songs = {
        let mut guard = state.lock().unwrap();
        let songs = mix::deal(&guard.mix, keep.as_ref());
        guard.playlist_track_cache.insert(mix::MIX_URI.to_string(), songs.clone());
        guard.active_queue_playlist_uri = mix::MIX_URI.to_string();
        guard.queue_override_tracks = songs.iter().skip(1).take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect();
        guard.queue_override_active = true;
        guard.queue_edit = None;
        guard.queue_edited_at = None;
        songs
    };
    let Some(first) = songs.first() else { return };
    if keep.is_none() {
        {
            let mut guard = state.lock().unwrap();
            guard.track_start_generation = guard.track_start_generation.wrapping_add(1);
        }
        set_now_playing_from_track(ui, state, first, NowPlayingUpdate::Optimistic);
    }
    repaint_queue(ui, state);
    // The mix is already shuffled. Spotify's shuffle would deal it again, and could start it
    // on another song than the one playing.
    let modes = Modes { shuffle: false, repeat: ui.get_repeat_mode().to_string() };
    ui.set_shuffle_enabled(false);
    {
        let mut guard = state.lock().unwrap();
        guard.optimistic_shuffle_enabled = Some(false);
        guard.optimistic_shuffle_until = Some(Instant::now() + Duration::from_secs(5));
    }
    file_log(&format!("Mix: {} lists, {} songs", state.lock().unwrap().mix.len(), songs.len()));
    let uris = track_uris(&songs);
    {
        let ui_weak = ui.as_weak();
        let state = Arc::clone(state);
        let spotify_api = spotify_api.clone();
        runtime.spawn(async move {
            warm_queue_art_and_repaint(ui_weak, state, spotify_api).await;
        });
    }
    spawn_start_command(ui.as_weak(), Arc::clone(runtime), Arc::clone(state), spotify_api.clone(), Some(modes), Start::Songs { uris, position_ms });
}

fn bind_mix_callbacks(ui: &AppWindow, runtime: Arc<Runtime>, state: Arc<StateMutex<AppState>>, spotify_api: spotify::SpotifyApi) {
    // Asked only as a menu opens, never while the window draws.
    ui.on_playlist_in_mix({
        let state = Arc::clone(&state);
        move |index| {
            let guard = state.lock().unwrap();
            library_key(&guard, index).is_some_and(|key| in_mix(&guard, &key))
        }
    });
    ui.on_home_card_in_mix({
        let state = Arc::clone(&state);
        move |section, card| {
            let Some((card, _)) = home_card_at(section, card) else { return false };
            let guard = state.lock().unwrap();
            let key = if card.kind == home::CardKind::LikedSongs { LIKED_SONGS_PLAYLIST_URI.to_string() } else { card.uri };
            in_mix(&guard, &key)
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_mix_playlist({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |index| {
            if index < 0 {
                return;
            }
            let Some(list) = library_key(&state.lock().unwrap(), index) else { return };
            let session = state.lock().unwrap().session;
            let ui_weak = ui_weak.clone();
            let player_runtime = Arc::clone(&runtime);
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let loaded = library_playlist_songs(list, &state, &spotify_api).await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    if state.lock().unwrap().session != session {
                        return;
                    }
                    let source = match &loaded {
                        Ok((uri, _)) => library_source(&state.lock().unwrap(), uri),
                        Err(_) => None,
                    };
                    match (source, loaded) {
                        (Some(source), _) => toggle_mix_source(&ui, &player_runtime, &state, &spotify_api, source),
                        (None, Err(error)) => {
                            append_log(&ui, &format!("Couldn't add that to the mix: {error}"));
                            show_toast(&ui, "Couldn't add that to the mix", true);
                        }
                        (None, Ok(_)) => show_toast(&ui, "Couldn't add that to the mix", true),
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_mix_home_card({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |section, card| {
            let Some((chosen, _)) = home_card_at(section, card) else { return };
            let library_list = library_index_of(&chosen, &state).and_then(|index| library_key(&state.lock().unwrap(), index));
            let session = state.lock().unwrap().session;
            let ui_weak = ui_weak.clone();
            let player_runtime = Arc::clone(&runtime);
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let loaded = match library_list {
                    Some(list) => library_playlist_songs(list, &state, &spotify_api).await.map(|_| ()),
                    None => home_card_songs(&chosen, &state, &spotify_api).await.map(|_| ()),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    if state.lock().unwrap().session != session {
                        return;
                    }
                    match loaded {
                        Ok(()) => {
                            let source = home_card_source(&state.lock().unwrap(), &chosen);
                            if let Some(source) = source {
                                toggle_mix_source(&ui, &player_runtime, &state, &spotify_api, source);
                            }
                        }
                        Err(error) => {
                            append_log(&ui, &format!("Couldn't add {} to the mix: {error}", chosen.title));
                            show_toast(&ui, "Couldn't add that to the mix", true);
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_play_page({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        let ui_weak = ui.as_weak();
        move || {
            let source = {
                let mut guard = state.lock().unwrap();
                let source = detail_page_source(&guard).filter(|source| !source.songs.is_empty());
                if let Some(source) = &source {
                    // Under its own name, as another page's songs will take this page's place.
                    // A playlist in the library has its songs there already.
                    let library = guard.playlist_uris.contains(&source.key) && guard.playlist_track_cache.get(&source.key).is_some_and(|songs| !songs.is_empty());
                    if !library {
                        guard.playlist_track_cache.insert(source.key.clone(), source.songs.clone());
                    }
                }
                source
            };
            let Some(source) = source else { return };
            play_whole_list(&ui_weak, &runtime, &state, &spotify_api, source.key.clone(), Some(source));
        }
    });
    ui.on_mix_page({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let source = {
                let guard = state.lock().unwrap();
                if guard.selected_playlist_uri == SEARCH_RESULTS_URI {
                    detail_page_source(&guard)
                } else {
                    let uri = guard.selected_playlist_uri.clone();
                    library_source(&guard, &uri)
                }
            };
            match source {
                Some(source) => toggle_mix_source(&ui, &runtime, &state, &spotify_api, source),
                None => show_toast(&ui, "Wait for the songs to load, then try again", true),
            }
        }
    });

    let ui_weak = ui.as_weak();
    // Home shows the mixes saved before from its first load on.
    HOME_VIEW.with(|view| view.borrow_mut().saved = saved_mix_cards(&state.lock().unwrap()));
    // "Save mix": the mix playing is kept, with its lists in their order, and Home shows it.
    ui.on_save_mix({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let saved = {
                let mut guard = state.lock().unwrap();
                if !mixing(&guard) {
                    return;
                }
                let keys: Vec<&str> = guard.mix.iter().map(|source| source.key.as_str()).collect();
                if guard.saved_mixes.iter().any(|saved| saved.same_lists(&keys)) {
                    None
                } else {
                    let titles: Vec<&str> = guard.mix.iter().map(|source| source.title.as_str()).collect();
                    let saved = saved_mixes::SavedMix {
                        uri: format!("{}{}", saved_mixes::SAVED_MIX_PREFIX, history::now_ms()),
                        name: saved_mixes::name_for(&titles),
                        sources: guard
                            .mix
                            .iter()
                            .map(|source| saved_mixes::SavedSource {
                                key: source.key.clone(),
                                title: source.title.clone(),
                                songs: source.songs.clone(),
                                picture: mix_source_picture(&guard, source),
                            })
                            .collect(),
                    };
                    guard.saved_mixes.insert(0, saved.clone());
                    let kept = saved_mixes::save(&guard.saved_mixes);
                    if kept.is_err() {
                        guard.saved_mixes.remove(0);
                    }
                    Some((saved, kept))
                }
            };
            match saved {
                None => show_toast(&ui, "This mix is already saved", false),
                Some((_, Err(error))) => {
                    write_log(&ui, &format!("Couldn't save the mix: {error}"));
                    show_toast(&ui, "Couldn't save the mix", true);
                }
                Some((saved, Ok(()))) => {
                    show_toast(&ui, "Mix saved. It's on Home", false);
                    show_saved_mixes(&ui, &state);
                    make_saved_mix_art(ui_weak.clone(), &runtime, &state, saved);
                }
            }
        }
    });
    ui.on_home_card_saved(|section, card| home_card_at(section, card).is_some_and(|(card, _)| card.uri.starts_with(saved_mixes::SAVED_MIX_PREFIX)));
    ui.on_delete_saved_mix({
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move |section, card| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some((card, _)) = home_card_at(section, card) else { return };
            let result = {
                let mut guard = state.lock().unwrap();
                let Some(place) = guard.saved_mixes.iter().position(|saved| saved.uri == card.uri) else { return };
                let mix = guard.saved_mixes.remove(place);
                match saved_mixes::save(&guard.saved_mixes) {
                    Ok(()) => Ok((mix, place)),
                    // It's still in the file, so it stays on Home too.
                    Err(error) => {
                        guard.saved_mixes.insert(place, mix);
                        Err(error)
                    }
                }
            };
            match result {
                Ok((mix, place)) => {
                    let art = mix.art_path().ok().and_then(|path| {
                        let art = std::fs::read(&path).ok();
                        let _ = std::fs::remove_file(path);
                        art
                    });
                    show_saved_mixes(&ui, &state);
                    offer_undo(&ui, "Saved mix deleted", Undo::DeletedMix { mix, place, art });
                }
                Err(error) => {
                    write_log(&ui, &format!("Couldn't save the change to the saved mixes: {error}"));
                    show_toast(&ui, "Couldn't delete the mix", true);
                }
            }
        }
    });
    ui.on_remove_mix_source({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |index| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let source = state.lock().unwrap().mix.get(index.max(0) as usize).cloned();
            if let Some(source) = source {
                toggle_mix_source(&ui, &runtime, &state, &spotify_api, source);
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_move_mix_source({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |from, to| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if from >= 0 && to >= 0 {
                move_mix_source(&ui, &runtime, &state, &spotify_api, from as usize, to as usize);
            }
            // The rows are new ones, which don't know the pointer is over them.
            window_chrome::sync_hover_to_pointer(&ui);
        }
    });
}

fn bind_playback_callbacks(
    ui: &AppWindow,
    runtime: Arc<Runtime>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
) {
    let ui_weak = ui.as_weak();
    ui.on_play_pause({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            if state.lock().unwrap().parked.is_some() {
                pick_up_left_off(&ui_weak, &runtime, &state, PickUp::WhereItWas);
                return;
            }
            let mut want_playing = false;
            if let Some(ui) = ui_weak.upgrade() {
                let next_is_playing = !ui.get_is_playing();
                want_playing = next_is_playing;
                ui.set_is_playing(next_is_playing);
                ui.set_connection_status(if next_is_playing {
                    "Connected - Playing".into()
                } else {
                    "Connected - Paused".into()
                });

                let mut guard = state.lock().unwrap();
                guard.pressed_generation = guard.pressed_generation.wrapping_add(1);
                // A card still loading doesn't play over it.
                music_asked_for();
                if guard.local_is_active() {
                    audio_output::set_paused(!next_is_playing);
                }
                let current_progress = guard.playback_clock.displayed_progress_ms();
                let duration_ms = guard.playback_clock.duration_ms;
                guard.playback_clock.sync(current_progress, duration_ms, next_is_playing);
                guard.optimistic_is_playing = Some(next_is_playing);
                guard.optimistic_playback_until = Some(Instant::now() + Duration::from_secs(1));
            }
            let ui_weak_inner = ui_weak.clone();
            let state_inner = Arc::clone(&state);
            let spotify_api_inner = spotify_api.clone();
            runtime.spawn(async move {
                let command_result = set_playing(ui_weak_inner.clone(), Arc::clone(&state_inner), spotify_api_inner.clone(), want_playing).await;

                let result = match command_result {
                    Err(error)
                        if want_playing
                            && (error.to_string().contains("nothing is currently queued to resume")
                                || error.to_string().contains("no local Spotify device ready")) =>
                    {
                        if error.to_string().contains("no local Spotify device ready") {
                            clear_local_playback_engine(&state_inner);
                            let _ = ensure_local_playback(Arc::clone(&state_inner), ui_weak_inner.clone()).await;
                            wait_for_local_device_refresh(
                                ui_weak_inner.clone(),
                                Arc::clone(&state_inner),
                                spotify_api_inner.clone(),
                            )
                            .await;
                        }
                        let _ = refresh_everything(
                            ui_weak_inner.clone(),
                            Arc::clone(&state_inner),
                            spotify_api_inner.clone(),
                            false,
                            false,
                            false,
                        )
                        .await;
                        // The song in the player bar if there is one, else the list on screen.
                        play_current_here(ui_weak_inner.clone(), Arc::clone(&state_inner), spotify_api_inner.clone(), None, None, &error).await
                    }
                    // Nothing that answers is playing it, so it's as good as paused.
                    Err(error) if !want_playing && error.to_string().to_ascii_lowercase().contains("no active device") => Ok(()),
                    other => other,
                };
                if result.is_ok() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    {
                        let mut guard = state_inner.lock().unwrap();
                        guard.optimistic_is_playing = None;
                        guard.optimistic_playback_until = None;
                    }
                    let _ = refresh_playback_only(
                        ui_weak_inner.clone(),
                        Arc::clone(&state_inner),
                        spotify_api_inner.clone(),
                    )
                    .await;
                }

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_inner.upgrade() {
                        if let Err(error) = result {
                            if let Ok(mut guard) = state_inner.lock() {
                                let current_progress = guard.playback_clock.displayed_progress_ms();
                                let duration_ms = guard.playback_clock.duration_ms;
                                let reverted = !ui.get_is_playing();
                                guard.playback_clock.sync(current_progress, duration_ms, reverted);
                                guard.optimistic_is_playing = None;
                                guard.optimistic_playback_until = None;
                            }
                            ui.set_is_playing(!ui.get_is_playing());
                            audio_output::set_paused(false);
                            ui.set_connection_status(if ui.get_is_playing() {
                                "Connected - Playing".into()
                            } else {
                                "Connected - Paused".into()
                            });
                            append_log(&ui, &format!("Playback command failed: {error}"));
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_previous_track({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            if state.lock().unwrap().parked.is_some() {
                pick_up_left_off(&ui_weak, &runtime, &state, PickUp::FromTheStart);
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                optimistic_previous(&ui, &state);
            }
            let use_local = {
                let mut guard = state.lock().unwrap();
                guard.pressed_generation = guard.pressed_generation.wrapping_add(1);
                // A card still loading doesn't play over it.
                music_asked_for();
                guard.local_is_active()
            };
            if use_local {
                audio_output::begin_skip();
                begin_fast_playback_refresh(&state, Duration::from_secs(3));
                let ui_weak_inner = ui_weak.clone();
                let state_inner = Arc::clone(&state);
                let spotify_api_inner = spotify_api.clone();
                runtime.spawn(async move {
                    let result = run_local_player_action_with_recovery(
                        Arc::clone(&state_inner),
                        ui_weak_inner.clone(),
                        spotify_api_inner.clone(),
                        LocalPlayerAction::Previous,
                    )
                    .await;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let _ = refresh_playback_only(
                        ui_weak_inner.clone(),
                        Arc::clone(&state_inner),
                        spotify_api_inner.clone(),
                    )
                    .await;
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_inner.upgrade() {
                            if let Err(error) = result {
                                append_log(&ui, &format!("Playback command failed: {error}"));
                            }
                        }
                    });
                });
            } else {
                spawn_device_command(ui_weak.clone(), Arc::clone(&runtime), Arc::clone(&state), spotify_api.clone(), |api, token, device| async move {
                    api.previous(&token, device.as_deref()).await
                });
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_next_track({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            if state.lock().unwrap().parked.is_some() {
                pick_up_left_off(&ui_weak, &runtime, &state, PickUp::NextSong);
                return;
            }
            let use_local = {
                let mut guard = state.lock().unwrap();
                guard.pressed_generation = guard.pressed_generation.wrapping_add(1);
                // A card still loading doesn't play over it.
                music_asked_for();
                guard.local_is_active()
            };
            if use_local {
                skip_here(&ui_weak, &runtime, &state, &spotify_api, LocalPlayerAction::Next);
            } else {
                spawn_device_command(ui_weak.clone(), Arc::clone(&runtime), Arc::clone(&state), spotify_api.clone(), |api, token, device| async move {
                    api.next(&token, device.as_deref()).await
                });
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_toggle_shuffle({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            if no_modes_for_a_similar_song(&ui_weak, &state) {
                return;
            }
            let enabled = if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_shuffle_enabled();
                ui.set_shuffle_enabled(next);
                remember_play_modes(&ui, &state);
                let mut guard = state.lock().unwrap();
                if guard.parked.is_some() {
                    // Nothing is playing to tell. It plays this way when it starts.
                    drop(guard);
                    note_left_off(&ui, &state);
                    return;
                }
                guard.optimistic_shuffle_enabled = Some(next);
                guard.optimistic_shuffle_until = Some(Instant::now() + Duration::from_secs(1));
                next
            } else {
                true
            };
            let ui_weak_inner = ui_weak.clone();
            let state_inner = Arc::clone(&state);
            let spotify_api_inner = spotify_api.clone();
            runtime.spawn(async move {
                let (token, device) = {
                    let guard = state_inner.lock().unwrap();
                    (guard.token.clone(), guard.device_id.clone())
                };
                let Some(token) = token else {
                    return;
                };
                let result = spotify_api_inner.shuffle(&token, device.as_deref(), enabled).await;
                if result.is_ok() {
                    // The new order takes a moment to reach Spotify. The queue then follows it
                    // now, rather than at the next regular refresh, so that no edit lands on the
                    // old order.
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    {
                        let mut guard = state_inner.lock().unwrap();
                        guard.queue_edited_at = None;
                        guard.last_spotify_queue_refresh = None;
                    }
                    let _ = refresh_playback_only(
                        ui_weak_inner.clone(),
                        Arc::clone(&state_inner),
                        spotify_api_inner.clone(),
                    )
                    .await;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_inner.upgrade() {
                        if let Err(error) = result {
                            if let Ok(mut guard) = state_inner.lock() {
                                guard.optimistic_shuffle_enabled = None;
                                guard.optimistic_shuffle_until = None;
                            }
                            ui.set_shuffle_enabled(!enabled);
                            remember_play_modes(&ui, &state_inner);
                            append_log(&ui, &format!("Playback command failed: {error}"));
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_cycle_repeat({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move || {
            if no_modes_for_a_similar_song(&ui_weak, &state) {
                return;
            }
            let (previous_mode, next_mode) = if let Some(ui) = ui_weak.upgrade() {
                let previous = ui.get_repeat_mode().to_string();
                let next = cycle_repeat_mode(&previous);
                ui.set_repeat_mode(next.clone().into());
                remember_play_modes(&ui, &state);
                let mut guard = state.lock().unwrap();
                if guard.parked.is_some() {
                    drop(guard);
                    note_left_off(&ui, &state);
                    return;
                }
                guard.optimistic_repeat_mode = Some(next.clone());
                guard.optimistic_repeat_until = Some(Instant::now() + Duration::from_secs(1));
                (previous, next)
            } else {
                ("off".to_string(), "context".to_string())
            };
            let ui_weak_inner = ui_weak.clone();
            let state_inner = Arc::clone(&state);
            let spotify_api_inner = spotify_api.clone();
            runtime.spawn(async move {
                let (token, device) = {
                    let guard = state_inner.lock().unwrap();
                    (guard.token.clone(), guard.device_id.clone())
                };
                let Some(token) = token else {
                    return;
                };
                let result = spotify_api_inner.repeat(&token, device.as_deref(), &next_mode).await;
                if result.is_ok() {
                    let _ = refresh_playback_only(
                        ui_weak_inner.clone(),
                        Arc::clone(&state_inner),
                        spotify_api_inner.clone(),
                    )
                    .await;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_inner.upgrade() {
                        if let Err(error) = result {
                            if let Ok(mut guard) = state_inner.lock() {
                                guard.optimistic_repeat_mode = None;
                                guard.optimistic_repeat_until = None;
                            }
                            ui.set_repeat_mode(previous_mode.into());
                            remember_play_modes(&ui, &state_inner);
                            append_log(&ui, &format!("Playback command failed: {error}"));
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_activate_playlist({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |index| {
            if index < 0 {
                return;
            }
            music_asked_for();
            let liked_track_uris = if index == 0 {
                Some(state.lock().unwrap().playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI).cloned().unwrap_or_default()
                    .into_iter()
                    .map(|track| track.uri)
                    .collect::<Vec<_>>())
            } else {
                None
            };
            let uri = if index == 0 {
                Some(LIKED_SONGS_PLAYLIST_URI.to_string())
            } else {
                state.lock().unwrap().playlist_uris.get(index as usize - 1).cloned()
            };
              if liked_track_uris.as_ref().is_some_and(Vec::is_empty) {
                  // Nothing to start, so what plays and what's next stay as they are.
                  if let Some(ui) = ui_weak.upgrade() {
                      show_toast(&ui, "No songs to play", false);
                  }
                  return;
              }
              if let Some(context_uri) = uri {
                  // The source is worked out in its own statement, so the lock is let go
                  // before `note_playing_source` takes it.
                  let source = library_source(&state.lock().unwrap(), &context_uri);
                  note_playing_source(&state, source);
                  if context_uri == LIKED_SONGS_PLAYLIST_URI {
                      {
                          let liked_tracks = state
                              .lock()
                              .unwrap()
                              .playlist_track_cache
                              .get(LIKED_SONGS_PLAYLIST_URI)
                              .cloned()
                              .unwrap_or_default();
                          let mut guard = state.lock().unwrap();
                          guard.active_queue_playlist_uri = LIKED_SONGS_PLAYLIST_URI.to_string();
                          guard.played_whole = None;
                          guard.queue_override_tracks = liked_tracks.into_iter().skip(1).take(MAX_LOCAL_QUEUE_TRACKS).collect();
                          guard.queue_override_active = true;
                      }
                      if let Some(mut track_uris) = liked_track_uris.filter(|tracks| !tracks.is_empty()) {
                          let modes = start_play_modes(&ui_weak, &state, &context_uri);
                          if modes.as_ref().is_some_and(|modes| modes.shuffle) {
                              // In shuffle it starts anywhere, as Spotify's own apps do.
                              let first = rand::thread_rng().gen_range(0..track_uris.len());
                              track_uris.swap(0, first);
                          }
                          spawn_start_command(ui_weak.clone(), Arc::clone(&runtime), Arc::clone(&state), spotify_api.clone(), modes, Start::songs(track_uris));
                    }
                    return;
                  }
                  remember_last_playlist_uri(&state, current_session(&state), &context_uri);
                  {
                      let playlist_tracks = state
                          .lock()
                          .unwrap()
                          .playlist_track_cache
                          .get(&context_uri)
                          .cloned()
                          .unwrap_or_default();
                      let mut guard = state.lock().unwrap();
                      guard.active_queue_playlist_uri = context_uri.clone();
                      guard.played_whole = None;
                      guard.queue_override_tracks = playlist_tracks.into_iter().skip(1).take(MAX_LOCAL_QUEUE_TRACKS).collect();
                      guard.queue_override_active = true;
                  }
                  let modes = start_play_modes(&ui_weak, &state, &context_uri);
                  // In shuffle it starts anywhere, as Spotify's own apps do.
                  let first_track = modes.as_ref().filter(|modes| modes.shuffle).and_then(|_| {
                      let guard = state.lock().unwrap();
                      let tracks = guard.playlist_track_cache.get(&context_uri)?;
                      (!tracks.is_empty()).then(|| tracks[rand::thread_rng().gen_range(0..tracks.len())].uri.clone())
                  });
                  spawn_start_command(ui_weak.clone(), Arc::clone(&runtime), Arc::clone(&state), spotify_api.clone(), modes, Start::List { uri: context_uri, first: first_track });
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_activate_liked_song({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |index| {
            if index < 0 {
                return;
            }
            let list_uri = state.lock().unwrap().selected_playlist_uri.clone();
            if list_uri == SEARCH_RESULTS_URI
                && ui_weak
                    .upgrade()
                    .is_some_and(|ui| play_search_result_next(&ui, &runtime, &state, &spotify_api, index as usize))
            {
                return;
            }
            let remember = list_uri != LIKED_SONGS_PLAYLIST_URI && list_uri != SEARCH_RESULTS_URI;
            let source = {
                let guard = state.lock().unwrap();
                if list_uri == SEARCH_RESULTS_URI { detail_page_source(&guard) } else { library_source(&guard, &list_uri) }
            };
            note_playing_source(&state, source);
            play_from_list(&ui_weak, &runtime, &state, &spotify_api, list_uri, index as usize, if remember { PlayFrom::Library } else { PlayFrom::Elsewhere });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_menu_song_there({
        let state = Arc::clone(&state);
        let ui_weak = ui.as_weak();
        move |index| ui_weak.upgrade().is_some_and(|ui| menu_song(&ui, &state, index).is_some())
    });
    ui.on_track_context_action({
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        move |action, index| {
            if index < 0 {
                return;
            }
            let action = action.to_string();
            if action != "queue" && action != "play-next" {
                return;
            }

            let track = ui_weak.upgrade().and_then(|ui| menu_song(&ui, &state, index));
            let (track, token, device_id, is_local) = {
                let guard = state.lock().unwrap();
                (
                    track,
                    guard.token.clone(),
                    guard.device_id.clone(),
                    guard.local_is_active(),
                )
            };

            let Some(track) = track else {
                if let Some(ui) = ui_weak.upgrade() {
                    append_log(&ui, "Queue action failed: no track selected.");
                }
                return;
            };
            let track_uri = track.uri.clone();
            let track_name = track.name.clone();

            if is_local {
                if let Some(ui) = ui_weak.upgrade() {
                    edit_queue(&ui, &state, |tracks, _| {
                        if action == "play-next" {
                            tracks.insert(0, track);
                        } else {
                            tracks.push(track);
                        }
                    });
                    append_log(
                        &ui,
                        &format!("{} {}.", if action == "play-next" { "Playing next:" } else { "Added to queue:" }, track_name),
                    );
                }
                return;
            }
            let Some(token) = token else {
                if let Some(ui) = ui_weak.upgrade() {
                    append_log(&ui, "Queue action failed: not connected to Spotify.");
                }
                return;
            };
            if action == "play-next" {
                // Spotify's API can only append to a remote device's queue, so
                // say so instead of quietly doing something else.
                if let Some(ui) = ui_weak.upgrade() {
                    show_toast(&ui, "Play next only works while playing on this PC. Use Add to queue instead.", true);
                }
                return;
            }

            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let result = spotify_api.add_to_queue(&token, device_id.as_deref(), &track_uri).await;
                if result.is_ok() {
                    let _ = refresh_playback_only(
                        ui_weak.clone(),
                        Arc::clone(&state),
                        spotify_api.clone(),
                    )
                    .await;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        match result {
                            Ok(()) => append_log(&ui, &format!("Added {} to queue.", track_name)),
                            Err(error) => append_log(&ui, &format!("Add to queue failed: {error}")),
                        }
                    }
                });
            });
        }
    });
}

/// Keeps Liked Songs and the saved library in step with a song just liked (`Some`) or
/// unliked (`None`), so menus know without asking Spotify.
fn remember_liked(guard: &mut AppState, uri: &str, song: Option<&FullTrack>) {
    let mut was_loaded = false;
    if let Some(songs) = guard.playlist_track_cache.get_mut(LIKED_SONGS_PLAYLIST_URI) {
        was_loaded = songs.iter().any(|known| known.uri == uri);
        songs.retain(|known| known.uri != uri);
        if let Some(song) = song {
            songs.insert(0, song.clone());
        }
    }
    // A new like goes at the top, moving the rest down one, and an unlike takes one out. A part
    // still loading was counted from before either, so it's numbered afresh.
    let (more, fewer) = (song.is_some() && !was_loaded, song.is_none());
    if more || fewer {
        guard.load_stamp = guard.load_stamp.wrapping_add(1);
        let stamp = guard.load_stamp;
        if let Some(loaded) = guard.loaded.get_mut(LIKED_SONGS_PLAYLIST_URI) {
            loaded.stamp = stamp;
            if more {
                loaded.total += 1;
                loaded.more_from = loaded.more_from.map(|from| from + 1);
            } else {
                loaded.total = loaded.total.saturating_sub(1);
                if was_loaded {
                    loaded.more_from = loaded.more_from.map(|from| from.saturating_sub(1));
                }
            }
        }
    }
    let total = &mut guard.config.library_snapshot.liked_songs_total;
    if *total > 0 {
        *total = if more { *total + 1 } else if fewer { total.saturating_sub(1) } else { *total };
    }
    let saved = &mut guard.config.library_snapshot.liked_songs;
    saved.retain(|known| known.uri != uri);
    if let Some(song) = song {
        saved.insert(0, CachedLikedSong {
            name: song.name.clone(),
            artists: song.artists.iter().map(|artist| artist.name.clone()).collect(),
            uri: song.uri.clone(),
            duration_ms: song.duration_ms,
            album: song.album.name.clone(),
            image_url: song.album.images.last().map(|image| image.url.clone()),
        });
    }
}

/// Drops the songs of Liked Songs held here, so they're fetched afresh when it next opens.
fn forget_liked_songs_list(guard: &mut AppState) {
    guard.playlist_track_cache.remove(LIKED_SONGS_PLAYLIST_URI);
    guard.loaded.remove(LIKED_SONGS_PLAYLIST_URI);
    guard.load_stamp = guard.load_stamp.wrapping_add(1);
}

/// A playlist just made, at the top of the library.
fn add_new_playlist_to_library(ui: &AppWindow, state: &StateMutex<AppState>, playlist: models::PlaylistItem, has_song: bool) {
    let (playlists, liked_count, artwork_enabled, selected_uri) = {
        let mut guard = state.lock().unwrap();
        let count = Some(u32::from(has_song));
        guard.playlists_revision = guard.playlists_revision.wrapping_add(1);
        // One more in the library too, so "Load more" still knows how many are left.
        if guard.config.library_snapshot.playlists_total > 0 {
            guard.config.library_snapshot.playlists_total += 1;
        }
        guard.playlist_uris.insert(0, playlist.uri.clone());
        guard.playlist_track_hrefs.insert(0, playlist.tracks.href.clone());
        guard.playlist_track_counts.insert(0, count);
        guard.config.library_snapshot.playlists.insert(0, CachedPlaylist {
            name: playlist.name.clone(),
            uri: playlist.uri.clone(),
            image_url: None,
            track_count: count,
            snapshot_id: playlist.snapshot_id.clone(),
        });
        config::save_config_background(&guard.config);
        (
            guard.config.library_snapshot.playlists.clone(),
            liked_count(&guard.config.library_snapshot),
            guard.config.artwork_enabled,
            guard.selected_playlist_uri.clone(),
        )
    };
    // Everything below Liked Songs moves down one.
    let selected = ui.get_selected_playlist_index();
    apply_playlist_rows(ui, &playlists, liked_count, artwork_enabled, Some(selected_uri.as_str()));
    if selected > 0 {
        ui.set_selected_playlist_index(selected + 1);
    }
}

/// Which sidebar rows the playlist picker shows. Row 0 is Liked Songs, which
/// isn't a playlist you can add to, so it is never offered.
fn picker_matches<'a>(titles: impl Iterator<Item = &'a str>, query: &str) -> Vec<i32> {
    let query = query.trim().to_lowercase();
    titles
        .enumerate()
        .skip(1)
        .filter(|(_, title)| title.to_lowercase().contains(&query))
        .map(|(index, _)| index as i32)
        .collect()
}

fn apply_cached_library_to_ui(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let guard = state.lock().unwrap();
    apply_playlist_rows(
        ui,
        &guard.config.library_snapshot.playlists,
        liked_count(&guard.config.library_snapshot),
        guard.config.artwork_enabled,
        Some(guard.selected_playlist_uri.as_str()),
    );
    ui.set_more_playlists(more_playlists(&guard.config.library_snapshot));
    ui.set_queue_summary("Queue unavailable until playback starts".into());
    clear_queue_rows(ui);
    ui.set_device_titles(ModelRc::from(Rc::new(VecModel::<SharedString>::from(Vec::new()))));
    ui.set_device_subtitles(ModelRc::from(Rc::new(VecModel::<SharedString>::from(Vec::new()))));
    ui.set_device_badges(ModelRc::from(Rc::new(VecModel::<SharedString>::from(Vec::new()))));
    ui.set_device_images(ModelRc::from(Rc::new(VecModel::<slint::Image>::from(Vec::new()))));
    ui.set_device_is_active(ModelRc::from(Rc::new(VecModel::<bool>::from(Vec::new()))));
    ui.set_device_is_local(ModelRc::from(Rc::new(VecModel::<bool>::from(Vec::new()))));
}

fn apply_playlist_rows(
    ui: &AppWindow,
    playlists: &[CachedPlaylist],
    liked_count: usize,
    artwork_enabled: bool,
    selected_playlist_uri: Option<&str>,
) {
    let mut titles = vec![SharedString::from("Liked Songs")];
    let mut subtitles = vec![SharedString::from(format!("{liked_count} songs"))];
    let mut images = vec![load_icon("liked-songs.svg")];
    let mut covers_in_use = std::collections::HashSet::new();

    titles.extend(playlists.iter().map(|playlist| SharedString::from(playlist.name.clone())));
    subtitles.extend(playlists.iter().map(|playlist| {
        SharedString::from(
            playlist
                .track_count
                .map(|count| format!("{count} songs"))
                .unwrap_or_else(|| "Playlist".to_string()),
        )
    }));
    images.extend(playlists.iter().enumerate().map(|(index, playlist)| {
        let should_load_art = index < MAX_EAGER_PLAYLIST_ARTWORK_ROWS
            || selected_playlist_uri.is_some_and(|uri| uri == playlist.uri);
        if artwork_enabled && should_load_art {
            playlist
                .image_url
                .as_deref()
                .and_then(cached_album_art_path)
                .map(|path| {
                    let cover = load_playlist_cover(&path, ui.window().scale_factor());
                    covers_in_use.insert(path);
                    cover
                })
                .unwrap_or_default()
        } else {
            slint::Image::default()
        }
    }));
    PLAYLIST_COVERS.with(|cached| cached.borrow_mut().retain(|path, _| covers_in_use.contains(path)));

    ui.set_playlist_titles(ModelRc::from(Rc::new(VecModel::from(titles))));
    ui.set_playlist_subtitles(ModelRc::from(Rc::new(VecModel::from(subtitles))));
    ui.set_playlist_images(ModelRc::from(Rc::new(VecModel::from(images))));
    filter_library(ui);
    // The search box's suggestions go by these rows. Some callers hold the state, so they're
    // found again just after.
    if !ui.get_search_query().is_empty() {
        let ui_weak = ui.as_weak();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_search_changed(ui.get_search_query());
            }
        });
    }
}

/// Which playlists in the library column match what's being looked for there, by name.
fn filter_library(ui: &AppWindow) {
    let wanted = ui.get_library_filter().trim().to_lowercase();
    if wanted.is_empty() {
        ui.set_library_slots(Default::default());
        ui.set_library_none(false);
        return;
    }
    let mut next = 0;
    let slots = ui
        .get_playlist_titles()
        .iter()
        .map(|title| {
            if title.to_lowercase().contains(&wanted) {
                next += 1;
                next - 1
            } else {
                -1
            }
        })
        .collect::<Vec<i32>>();
    ui.set_library_none(next == 0);
    ui.set_library_slots(ModelRc::from(Rc::new(VecModel::from(slots))));
}

/// Tracks currently shown in the main table. Lives on the UI thread because
/// the Slint model is `Rc`-based.
#[derive(Default)]
struct TrackView {
    source: Vec<FullTrack>,
    filter: String,
    model: Option<Rc<VecModel<TrackItem>>>,
    generation: u64,
    /// Thumbnails already decoded, so filtering never re-fetches them.
    art_by_url: HashMap<String, slint::Image>,
    /// Displayed rows waiting for each thumbnail.
    rows_by_url: HashMap<String, Vec<usize>>,
    /// Songs shown, songs in the list, and how long those shown play.
    counts: (usize, usize, i64),
    /// How long the whole list is on Spotify, while only part of it is loaded.
    in_spotify: Option<usize>,
    /// An artist's page starts with this many songs, until "Show all" or a filter.
    top_only: Option<usize>,
}

thread_local! {
    static TRACK_VIEW: RefCell<TrackView> = RefCell::new(TrackView::default());
    static TOAST_SEQ: RefCell<u64> = const { RefCell::new(0) };
}

/// Rows decoded eagerly when a list is shown; the rest stream in.
const EAGER_ROW_ART: usize = 60;

fn row_art_url(track: &FullTrack) -> Option<&str> {
    // Spotify lists images largest-first; rows only need the smallest one.
    track.album.images.last().map(|image| image.url.as_str())
}

fn track_matches(track: &FullTrack, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    track.name.to_lowercase().contains(needle)
        || track.album.name.to_lowercase().contains(needle)
        || track.artists.iter().any(|artist| artist.name.to_lowercase().contains(needle))
}

fn track_item(source_index: usize, track: &FullTrack, art: Option<slint::Image>) -> TrackItem {
    TrackItem {
        source_index: source_index as i32,
        number: SharedString::from((source_index + 1).to_string()),
        title: SharedString::from(track.name.as_str()),
        artists: SharedString::from(track.artists.iter().map(|artist| artist.name.as_str()).collect::<Vec<_>>().join(", ")),
        album: SharedString::from(track.album.name.as_str()),
        duration: SharedString::from(if track.duration_ms > 0 { format_time(track.duration_ms) } else { String::new() }),
        uri: SharedString::from(track.uri.as_str()),
        has_art: art.is_some(),
        art: art.unwrap_or_default(),
    }
}

/// Only touches the links when the artists changed: a new list rebuilds them, which
/// would lose the hover and any click in progress on every playback update.
fn show_track_artists(ui: &AppWindow, artists: &[models::Artist]) {
    let names: Vec<SharedString> = if artists.is_empty() {
        // One empty link keeps the line's height, with nothing to click.
        vec![SharedString::default()]
    } else {
        artists.iter().map(|artist| SharedString::from(artist.name.as_str())).collect()
    };
    let shown = ui.get_track_artists();
    if shown.row_count() == names.len() && names.iter().enumerate().all(|(index, name)| shown.row_data(index).as_ref() == Some(name)) {
        return;
    }
    ui.set_track_artists(ModelRc::from(Rc::new(VecModel::from(names))));
}

/// The artist behind a clicked name. If Spotify's details spell it differently, the
/// page still opens for the name clicked, only without a photo.
fn clicked_artist(artists: Vec<models::Artist>, clicked: &str) -> models::Artist {
    artists
        .into_iter()
        .find(|artist| artist.name == clicked)
        .unwrap_or_else(|| models::Artist { id: None, name: clicked.to_string() })
}

thread_local! {
    static TRAIL: RefCell<Trail> = RefCell::new(Trail::default());
}

/// What to say under a list that couldn't load. The log has the reason in full.
fn list_trouble() -> &'static str {
    if spotify::rate_limit_wait().is_some() {
        "Spotify is busy. Try again in a little while."
    } else {
        "Check the connection and try again."
    }
}

/// How well a playlist's name answers what was typed, lowest first: the name itself, its
/// start, the start of one of its words, or anywhere in it. `needle` is in lower case.
fn name_match(name: &str, needle: &str) -> Option<u8> {
    let name = name.to_lowercase();
    let at = name.find(needle)?;
    Some(if name.trim() == needle.trim() {
        0
    } else if at == 0 {
        1
    } else if name.match_indices(needle).any(|(at, _)| name[..at].chars().next_back().is_some_and(|before| !before.is_alphanumeric())) {
        2
    } else {
        3
    })
}

/// An album's own artists: those on every one of its songs. A compilation has none.
fn album_artists(songs: &[FullTrack]) -> Vec<models::Artist> {
    let Some((first, rest)) = songs.split_first() else { return Vec::new() };
    first
        .artists
        .iter()
        .filter(|artist| rest.iter().all(|song| song.artists.iter().any(|other| other.name == artist.name)))
        .cloned()
        .collect()
}

/// A page the window has shown, to go back to.
#[derive(Clone, PartialEq)]
enum Place {
    Home,
    /// Liked Songs or a playlist in the library, by its link: rows move.
    List(String),
    Search(String),
    Detail(DetailAsk),
}

/// The pages gone through, so Back retraces them.
#[derive(Default)]
struct Trail {
    here: Option<Place>,
    before: Vec<Place>,
}

impl Trail {
    const KEPT: usize = 50;

    /// Another page opens. The same one again, as when it's asked for once more, is no step.
    fn arrive(&mut self, place: Place) {
        if self.here.as_ref() == Some(&place) {
            return;
        }
        // In place of a page that has gone: the one before it, opened again, is no step either.
        if self.here.is_none() && self.before.last() == Some(&place) {
            self.before.pop();
        }
        if let Some(left) = self.here.replace(place) {
            self.before.push(left);
            if self.before.len() > Self::KEPT {
                self.before.remove(0);
            }
        }
    }

    /// A page that can't be opened any more, and the steps to it.
    fn forget(&mut self, gone: &Place) {
        self.before.retain(|place| place != gone);
        self.before.dedup();
        if self.here.as_ref() == Some(gone) {
            self.here = None;
        }
    }

    /// The page before this one, which is then where the window is.
    fn back(&mut self) -> Option<Place> {
        let place = self.before.pop()?;
        self.here = Some(place.clone());
        Some(place)
    }
}

fn arrive_at(ui: &AppWindow, place: Place) {
    TRAIL.with(|trail| {
        let mut trail = trail.borrow_mut();
        trail.arrive(place);
        ui.set_can_go_back(!trail.before.is_empty());
    });
}

/// The page now open, asked for once more. The card that lent it its cover isn't there to lend
/// it again, so the page fetches its own.
fn ask_again(mut ask: DetailAsk) -> DetailAsk {
    if let DetailSource::Card { cover_shown, .. } = &mut ask.source {
        *cover_shown = false;
    }
    TRAIL.with(|trail| trail.borrow_mut().here = Some(Place::Detail(ask.clone())));
    ask
}

fn forget_trail(ui: &AppWindow) {
    TRAIL.with(|trail| *trail.borrow_mut() = Trail::default());
    ui.set_can_go_back(false);
}

/// A list page asked for: what of, the song playing then, and what the page is called until
/// its songs are in.
#[derive(Clone, PartialEq)]
struct DetailAsk {
    source: DetailSource,
    playing: String,
    title: SharedString,
    kicker: &'static str,
}

/// Where a list page's songs come from.
#[derive(Clone, PartialEq)]
enum DetailSource {
    PlayingAlbum,
    PlayingArtist(String),
    Card { card: home::HomeCard, cover_shown: bool },
    /// From a song's menu.
    Artist(models::Artist),
    Album(models::Album),
    Radio(FullTrack),
}

/// The page's title, what kind of page it is, its songs, its picture, and for an artist
/// their releases and the artists like them.
type DetailPage = (String, &'static str, Vec<FullTrack>, Option<PathBuf>, ArtistExtras);

/// What an artist's page shows under their best-known songs.
#[derive(Clone, Default)]
struct ArtistExtras {
    releases: Vec<home::Release>,
    similar: Vec<home::Similar>,
    /// On a search's page: the artists found, shown first, and the playlists found, shown
    /// last in the similar artists' place.
    found_artists: Vec<home::Similar>,
    playlists: Vec<home::HomeCard>,
    /// Who each of a search's albums is by, shown under its name.
    release_by: Vec<String>,
}

/// How many of an artist's songs their page starts with. "Show all" brings the rest.
const ARTIST_TOP_SONGS: usize = 7;
/// A search's page starts with fewer, so the artists and albums found show without scrolling.
const SEARCH_TOP_SONGS: usize = 5;

thread_local! {
    /// The releases and artists on the artist page that is open, as its cards are numbered.
    static ARTIST_VIEW: RefCell<(u64, ArtistExtras)> = RefCell::new((0, ArtistExtras::default()));
}

/// Shows an artist's releases and the artists like them under their songs, and fetches the
/// pictures. An empty `extras` clears them, for a page that isn't an artist's.
fn show_artist_extras(ui: &AppWindow, extras: ArtistExtras) {
    // A card's menu holds the card's place in its row, and the rows are about to change.
    ui.invoke_close_home_card_menu();
    let generation = ARTIST_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        view.0 = view.0.wrapping_add(1);
        view.1 = extras.clone();
        view.0
    });
    let card = |title: &str, subtitle: String, round: bool| HomeCard { title: title.into(), subtitle: subtitle.into(), art: Default::default(), has_art: false, round };
    let releases = Rc::new(VecModel::from(
        extras
            .releases
            .iter()
            .enumerate()
            .map(|(index, release)| {
                let year = release.album.release_date.as_deref().map(|date| &date[..date.len().min(4)]).unwrap_or_default();
                // A search's albums say whose they are, an artist's own what kind they are.
                let kind = extras.release_by.get(index).filter(|by| !by.is_empty()).map_or(release.kind, String::as_str);
                let subtitle = if year.is_empty() { kind.to_string() } else { format!("{year} • {kind}") };
                card(&release.album.name, subtitle, false)
            })
            .collect::<Vec<_>>(),
    ));
    // The last row is a search's playlists, or the artists like this one.
    let similar = Rc::new(VecModel::from(if extras.playlists.is_empty() {
        extras.similar.iter().map(|other| card(&other.artist.name, "Artist".to_string(), true)).collect::<Vec<_>>()
    } else {
        extras.playlists.iter().map(|playlist| card(&playlist.title, playlist.subtitle.clone(), false)).collect::<Vec<_>>()
    }));
    let found = Rc::new(VecModel::from(extras.found_artists.iter().map(|other| card(&other.artist.name, "Artist".to_string(), true)).collect::<Vec<_>>()));
    ui.set_artist_albums(ModelRc::from(releases.clone()));
    ui.set_artist_similar(ModelRc::from(similar.clone()));
    ui.set_artist_similar_title(if extras.playlists.is_empty() { "Similar artists" } else { "Playlists" }.into());
    ui.set_found_artists(ModelRc::from(found.clone()));
    ui.set_artist_albums_open(false);
    let Some(handle) = RUNTIME_HANDLE.get() else { return };
    let wanted = extras
        .releases
        .iter()
        .enumerate()
        .map(|(index, release)| (0usize, index, release.album.images.first().map(|image| image.url.clone())))
        .chain(extras.similar.iter().enumerate().filter(|_| extras.playlists.is_empty()).map(|(index, other)| (1, index, other.image_url.clone())))
        .chain(extras.playlists.iter().enumerate().map(|(index, playlist)| (1, index, playlist.image_url.clone())))
        .chain(extras.found_artists.iter().enumerate().map(|(index, other)| (2, index, other.image_url.clone())))
        .collect::<Vec<_>>();
    for (slot, index, url) in wanted {
        let Some(url) = url else { continue };
        handle.spawn(async move {
            let pixels = async {
                let _slot = HOME_ART_SLOTS.acquire().await.ok()?;
                let path = if std::path::Path::new(&url).is_absolute() { PathBuf::from(&url) } else { load_album_art(&url).await.ok()? };
                tokio::task::spawn_blocking(move || home::thumbnail(&path, HOME_CARD_PIXELS)).await.ok()?
            }
            .await
            .map(|(width, height, pixels)| slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&pixels, width, height));
            let Some(pixels) = pixels else { return };
            let _ = slint::invoke_from_event_loop(move || {
                // Another page's cards have come since.
                if ARTIST_VIEW.with(|view| view.borrow().0) != generation {
                    return;
                }
                ARTIST_CARDS.with(|cards| {
                    let cards = cards.borrow();
                    let Some(model) = cards[slot].as_ref() else { return };
                    if let Some(mut row) = model.row_data(index) {
                        row.art = slint::Image::from_rgba8(pixels);
                        row.has_art = true;
                        model.set_row_data(index, row);
                    }
                });
            });
        });
    }
    ARTIST_CARDS.with(|cards| *cards.borrow_mut() = [Some(releases), Some(similar), Some(found)]);
}

thread_local! {
    /// The cards on the artist page (releases, the last row, a search's artists), so their
    /// pictures can be put in as they come.
    static ARTIST_CARDS: RefCell<[Option<Rc<VecModel<HomeCard>>>; 3]> = const { RefCell::new([None, None, None]) };
}

/// Folds an artist's songs to the best known, or a search's to the first few, or opens them
/// all again.
fn fold_artist_songs(ui: &AppWindow, folded: bool) {
    let top = if ui.get_track_view_kicker() == "Search results" { SEARCH_TOP_SONGS } else { ARTIST_TOP_SONGS };
    let long = TRACK_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        let long = view.source.len() > top;
        view.top_only = (folded && long).then_some(top);
        long
    });
    ui.set_artist_songs_folded(folded && long);
    ui.set_artist_all(!folded);
    apply_track_filter(ui);
    ui.invoke_scroll_tracks_top();
}

/// The connection Home reads through. It comes up with the player, a moment after launch.
/// Recently played songs, read with a token from the player's own login.
async fn recently_played_through_player(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi) -> Result<Vec<(i64, FullTrack)>> {
    let session = spotify_session(state).await?;
    let token = session
        .token_provider()
        .get_token("user-read-recently-played")
        .await
        .map_err(|error| anyhow!("couldn't get a token for history: {error}"))?;
    let token = TokenStore { access_token: token.access_token, refresh_token: String::new(), expires_at_epoch: 0 };
    spotify_api.recently_played(&token).await
}

async fn spotify_session(state: &Arc<StateMutex<AppState>>) -> Result<librespot_core::Session> {
    for attempt in 0..40 {
        let session = state.lock().unwrap().playback_engine.as_ref().map(|engine| engine.session());
        if let Some(session) = session.filter(|session| !session.is_invalid()) {
            return Ok(session);
        }
        if attempt < 39 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    Err(anyhow!("the player isn't connected to Spotify yet"))
}

/// An artist's songs: the most played, then their albums and singles, then any more search finds
/// (songs of theirs on other people's releases).
async fn artist_page(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    artist: models::Artist,
    with_photo: bool,
) -> Result<DetailPage> {
    let session = state.lock().unwrap().playback_engine.as_ref().map(|engine| engine.session());
    // The three parts of the page don't wait on each other. One after another they did, and
    // the page took as long as all of them together.
    let most_played = async {
        match (artist.id.as_deref(), session) {
            (Some(id), Some(session)) => home::artist_page(&session, id).await.unwrap_or_default(),
            _ => home::ArtistPage::default(),
        }
    };
    // A missing photo shouldn't lose the page.
    let photo = async {
        match artist.id.as_deref().filter(|_| with_photo) {
            Some(artist_id) => match spotify_api.artist_image_url(token, artist_id).await {
                Ok(Some(url)) => load_album_art(&url).await.ok(),
                _ => None,
            },
            None => None,
        }
    };
    let (page, found, photo) = tokio::join!(most_played, spotify_api.artist_tracks(token, &artist.name), photo);
    let home::ArtistPage { mut songs, releases, similar } = page;
    match found {
        Ok(found) => {
            for song in found {
                // By name too: search gives a song under whichever of its releases it likes.
                if !songs.iter().any(|known| known.uri == song.uri || known.name.eq_ignore_ascii_case(&song.name)) {
                    songs.push(song);
                }
            }
        }
        Err(error) if songs.is_empty() => return Err(error),
        Err(_) => {}
    }
    Ok((artist.name, "Artist", songs, photo, ArtistExtras { releases, similar, ..Default::default() }))
}

/// Recently played: Spotify's list and this PC's own, newest first.
async fn recently_played_songs(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi) -> Result<Vec<FullTrack>> {
    let from_spotify = match current_token(state).await {
        Ok(token) => match spotify_api.recently_played(&token).await {
            Ok(songs) => Ok(songs),
            // A login from before history came didn't ask Spotify for it. The player's own
            // login can, without signing in again.
            Err(error) if error.to_string().contains("Reconnect Spotify") => {
                recently_played_through_player(state, spotify_api).await.map_err(|_| error)
            }
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    // Spotify leaves out what this PC's player plays, so those come from Spotlight's own list.
    let account = state.lock().unwrap().config.account_id.clone();
    let played_here = tokio::task::spawn_blocking(move || history::load(account.as_deref())).await.unwrap_or_default();
    let from_spotify = match from_spotify {
        Ok(songs) => songs,
        Err(_) if !played_here.is_empty() => Vec::new(),
        Err(error) => return Err(error),
    };
    Ok(history::merge(from_spotify, played_here))
}

/// The right column's Recently played: the first `recent_limit` songs of the whole list, kept
/// under `RECENT_URI` too so a row's number finds its song. Covers not on disk yet are
/// fetched, and the rows painted again once they are.
/// The numbers for one of the page's choices: a year with listening in it, or all time.
fn year_numbers(log: &listening::Log, choice: i32, now_s: i64, date: &impl Fn(i64) -> (i32, u32)) -> YearShown {
    let years = log.years(date);
    let mut choices: Vec<String> = years.iter().map(|year| year.to_string()).collect();
    if years.len() > 1 {
        choices.push("All time".to_string());
    }
    if choices.is_empty() {
        choices.push(date(now_s).0.to_string());
    }
    let choice = usize::try_from(choice).unwrap_or(0).min(choices.len() - 1);
    // Past the years is "All time". With nothing played yet, this year, which is empty.
    let year = if years.is_empty() { Some(date(now_s).0) } else { years.get(choice).copied() };
    YearShown { choices, choice, summary: log.summary(year, date), since_s: log.since_s(), every_device: false }
}

/// 12480 as "12,480".
fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// Whether the page may ask the hub now: not more than twice a minute, as choosing another
/// year asks again.
fn year_asks_hub() -> bool {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if last.is_some_and(|at| at.elapsed() < Duration::from_secs(30)) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

/// The page's last line: since when it counts, and which devices.
fn year_note(since: &str, every_device: bool) -> String {
    if every_device {
        format!("Counted since {since}, on every device that sends its plays to your home hub.")
    } else {
        format!("Counted on this computer since {since}. Songs played on your other devices aren't included.")
    }
}

/// How long something was listened to, in a row of the page: "42 min", "3 h 12 min".
fn listened_text(seconds: u64) -> String {
    let minutes = (seconds / 60).max(1);
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes} min"),
        (hours, 0) => format!("{} h", grouped(hours)),
        (hours, minutes) => format!("{} h {minutes} min", grouped(hours)),
    }
}

/// A device's name on the hub as people would write it: "SpotlightPC-7545fe" is "Spotlight PC",
/// "SeansiPhone-1a2b3c" is "Seans iPhone". This computer has no name there.
fn hub_device_label(name: &str) -> String {
    if name.is_empty() {
        return "This computer".to_string();
    }
    // The few letters each Spotlight adds so two devices called the same stay apart.
    let name = match name.rsplit_once('-') {
        Some((name, own)) if !name.is_empty() && own.len() == 6 && own.chars().all(|letter| letter.is_ascii_hexdigit()) => name,
        _ => name,
    };
    if let Some(rest) = name.strip_prefix("ListenBrainz") {
        return if rest.trim_matches(['-', '_']).is_empty() { "ListenBrainz".to_string() } else { "Brought in from ListenBrainz".to_string() };
    }
    let letters: Vec<char> = name.chars().map(|letter| if letter == '-' || letter == '_' { ' ' } else { letter }).collect();
    let mut label = String::with_capacity(letters.len() + 4);
    for (index, &letter) in letters.iter().enumerate() {
        let before = index.checked_sub(1).map(|at| letters[at]);
        let after = letters.get(index + 1).copied();
        // A word starts at a capital after a small letter, except Apple's "iPhone", which starts
        // at its "i".
        let small_before = before.is_some_and(|before| before.is_ascii_lowercase() || before.is_ascii_digit());
        let apple_i = letter == 'i' && after.is_some_and(|after| after.is_ascii_uppercase()) && small_before;
        let capital = letter.is_ascii_uppercase() && small_before && before != Some('i');
        if apple_i || capital {
            label.push(' ');
        }
        label.push(letter);
    }
    label.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plays_text(plays: u32) -> String {
    if plays == 1 { "1 play".to_string() } else { format!("{} plays", grouped(plays as u64)) }
}

/// Fills "Your year" from what was last worked out, and fetches the covers it lacks.
fn paint_year(ui: &AppWindow) {
    let mut missing = Vec::new();
    {
        let shown = YEAR_SHOWN.lock().unwrap();
        let Some(shown) = shown.as_ref() else { return };
        let summary = &shown.summary;
        let mut rows = |entries: &[listening::Entry], figure: &dyn Fn(&listening::Entry) -> String, with_detail: bool| {
            let rows = entries
                .iter()
                .map(|entry| YearEntry {
                    title: entry.title.clone().into(),
                    detail: if with_detail { entry.detail.clone().into() } else { SharedString::default() },
                    figure: figure(entry).into(),
                    art: match entry.cover.as_deref() {
                        Some(url) => cached_album_art_path(url).map_or_else(
                            || {
                                missing.push(url.to_string());
                                slint::Image::default()
                            },
                            |path| load_image_from_path(&path),
                        ),
                        None => slint::Image::default(),
                    },
                })
                .collect::<Vec<_>>();
            ModelRc::from(Rc::new(VecModel::from(rows)))
        };
        ui.set_year_top_songs(rows(&summary.top_songs, &|entry| plays_text(entry.plays), true));
        ui.set_year_top_artists(rows(&summary.top_artists, &|entry| listened_text(entry.listened_s), false));
        ui.set_year_top_albums(rows(&summary.top_albums, &|entry| listened_text(entry.listened_s), true));
        ui.set_year_choices(ModelRc::from(Rc::new(VecModel::from(shown.choices.iter().map(SharedString::from).collect::<Vec<_>>()))));
        ui.set_year_choice(shown.choice as i32);
        ui.set_year_minutes(grouped(summary.listened_s / 60).into());
        ui.set_year_plays(grouped(summary.plays as u64).into());
        ui.set_year_songs(grouped(summary.songs as u64).into());
        ui.set_year_artists(grouped(summary.artists as u64).into());
        let fullest = summary.months.iter().copied().max().unwrap_or(0);
        let months = if fullest == 0 { Vec::new() } else { summary.months.iter().map(|month| *month as f32 / fullest as f32).collect() };
        ui.set_year_months(ModelRc::from(Rc::new(VecModel::from(months))));
        // Worth showing only when more than one device played.
        let most = summary.devices.first().map_or(0, |device| device.listened_s.max(1));
        let devices = if summary.devices.len() < 2 {
            Vec::new()
        } else {
            summary
                .devices
                .iter()
                .map(|device| YearDevice {
                    name: hub_device_label(&device.name).into(),
                    figure: format!("{} · {}", listened_text(device.listened_s), plays_text(device.plays)).into(),
                    share: device.listened_s as f32 / most as f32,
                })
                .collect()
        };
        ui.set_year_devices(ModelRc::from(Rc::new(VecModel::from(devices))));
        ui.set_year_note(
            shown
                .since_s
                .and_then(|since| {
                    use chrono::TimeZone;
                    chrono::Local.timestamp_opt(since, 0).single()
                })
                .map(|since| year_note(&since.format("%-d %B %Y").to_string(), shown.every_device))
                .unwrap_or_default()
                .into(),
        );
        ui.set_year_empty(summary.plays == 0);
        ui.set_year_ready(true);
    }
    let Some(handle) = RUNTIME_HANDLE.get().filter(|_| !missing.is_empty()) else {
        return;
    };
    missing.sort();
    missing.dedup();
    let ui_weak = ui.as_weak();
    handle.spawn(async move {
        let mut downloads = tokio::task::JoinSet::new();
        for url in missing {
            downloads.spawn(async move { load_album_art(&url).await.is_ok() });
        }
        let mut fetched_any = false;
        while let Some(result) = downloads.join_next().await {
            fetched_any |= result.unwrap_or(false);
        }
        // Painted again only if something came, so a cover that never comes ends it.
        if fetched_any {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    paint_year(&ui);
                }
            });
        }
    });
}

fn paint_recent_rows(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let limit = usize::try_from(ui.get_recent_limit()).unwrap_or(0);
    let moved;
    let songs = {
        let mut guard = state.lock().unwrap();
        let all = guard.playlist_track_cache.get(RECENT_ALL_URI).cloned().unwrap_or_default();
        ui.set_recent_has_more(all.len() > limit);
        let shown = all.into_iter().take(limit).collect::<Vec<_>>();
        moved = guard.playlist_track_cache.insert(RECENT_URI.to_string(), shown.clone()).is_none_or(|before| !shown.starts_with(&before));
        shown
    };
    if moved {
        ui.invoke_close_side_menu(2);
    }
    let mut missing = Vec::new();
    let images = songs
        .iter()
        .map(|song| match row_art_url(song) {
            Some(url) => cached_album_art_path(url).map_or_else(
                || {
                    missing.push(url.to_string());
                    slint::Image::default()
                },
                |path| load_image_from_path(&path),
            ),
            None => slint::Image::default(),
        })
        .collect::<Vec<_>>();
    let titles = songs.iter().map(|song| SharedString::from(song.name.clone())).collect::<Vec<_>>();
    let artists = songs
        .iter()
        .map(|song| SharedString::from(song.artists.iter().map(|artist| artist.name.clone()).collect::<Vec<_>>().join(", ")))
        .collect::<Vec<_>>();
    ui.set_recent_titles(ModelRc::from(Rc::new(VecModel::from(titles))));
    ui.set_recent_artists(ModelRc::from(Rc::new(VecModel::from(artists))));
    ui.set_recent_images(ModelRc::from(Rc::new(VecModel::from(images))));
    let Some(handle) = RUNTIME_HANDLE.get().filter(|_| !missing.is_empty()) else {
        return;
    };
    let ui_weak = ui.as_weak();
    let state = Arc::clone(state);
    handle.spawn(async move {
        let mut downloads = tokio::task::JoinSet::new();
        for url in missing {
            downloads.spawn(async move { load_album_art(&url).await.is_ok() });
        }
        let mut fetched_any = false;
        while let Some(result) = downloads.join_next().await {
            fetched_any |= result.unwrap_or(false);
        }
        // Each pass fetches only what is still missing, and paints again only if it got
        // something, so a cover that never comes ends it.
        if fetched_any {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    paint_recent_rows(&ui, &state);
                }
            });
        }
    });
}

async fn load_detail_page(
    source: DetailSource,
    playing_uri: &str,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
) -> Result<DetailPage> {
    let token = current_token(state).await?;
    let playing = || async {
        let id = track_id_from_uri(playing_uri).ok_or_else(|| anyhow!("no song playing"))?;
        spotify_api.track(&token, &id).await
    };
    match source {
        DetailSource::PlayingAlbum => {
            let track = playing().await?;
            let tracks = spotify_api.album_tracks(&token, &track.album).await?;
            Ok((track.album.name, "Album", tracks, None, ArtistExtras::default()))
        }
        DetailSource::PlayingArtist(clicked) => {
            let track = playing().await?;
            artist_page(state, spotify_api, &token, clicked_artist(track.artists, &clicked), true).await
        }
        DetailSource::Card { card, cover_shown } if card.kind == home::CardKind::Artist => {
            let artist = models::Artist { id: Some(card.id().to_string()), name: card.title.clone() };
            artist_page(state, spotify_api, &token, artist, !cover_shown).await
        }
        DetailSource::Artist(artist) => artist_page(state, spotify_api, &token, artist, true).await,
        DetailSource::Album(album) => {
            let tracks = spotify_api.album_tracks(&token, &album).await?;
            Ok((album.name, "Album", tracks, None, ArtistExtras::default()))
        }
        DetailSource::Radio(song) => {
            let session = spotify_session(state).await?;
            let radio = home::song_radio_uri(&session, &song.uri).await?;
            let uris = home::context_song_uris(&session, &radio).await?;
            let songs = home::songs_by_uri(&session, &uris).await;
            if songs.is_empty() {
                return Err(anyhow!("Spotify sent an empty radio"));
            }
            let cover = match song.album.images.first() {
                Some(image) => load_album_art(&image.url).await.ok(),
                None => None,
            };
            Ok((format!("{} Radio", song.name), "Radio", songs, cover, ArtistExtras::default()))
        }
        DetailSource::Card { card, cover_shown } => {
            let songs = home_card_songs(&card, state, spotify_api).await?;
            let cover = match card.image_url.as_deref().filter(|_| !cover_shown) {
                // A saved mix's picture is a file of Spotlight's own.
                Some(path) if card.uri.starts_with(saved_mixes::SAVED_MIX_PREFIX) => Some(PathBuf::from(path)).filter(|path| path.exists()),
                Some(url) => load_album_art(url).await.ok(),
                None => None,
            };
            let kicker = card.kicker();
            Ok((card.title, kicker, songs, cover, ArtistExtras::default()))
        }
    }
}

/// Goes up each time music is picked to start, so songs still loading for an earlier pick don't
/// take over from a later one.
static MUSIC_ASKS: AtomicU64 = AtomicU64::new(0);

fn music_asked_for() -> u64 {
    MUSIC_ASKS.fetch_add(1, Ordering::SeqCst) + 1
}

/// Plays a card's songs, as its Play button does: a playlist in the library as the sidebar
/// plays it, anything else (an artist, an album, a playlist from elsewhere) from its own songs.
/// `done` hears how it went, once the music has been sent on its way.
fn play_card(
    ui_weak: slint::Weak<AppWindow>,
    runtime: &Arc<Runtime>,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    chosen: home::HomeCard,
    done: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
) {
    let library_list = library_index_of(&chosen, state).and_then(|index| library_key(&state.lock().unwrap(), index));
    let press = music_asked_for();
    let session = state.lock().unwrap().session;
    let player_runtime = Arc::clone(runtime);
    let state = Arc::clone(state);
    let spotify_api = spotify_api.clone();
    runtime.spawn(async move {
        let loaded = match library_list {
            Some(list) => library_playlist_songs(list, &state, &spotify_api).await.map(|_| ()),
            None => home_card_songs(&chosen, &state, &spotify_api).await.map(|_| ()),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let tell = |result: Result<(), String>| {
                if let Some(done) = done {
                    let _ = done.send(result);
                }
            };
            let Some(ui) = ui_weak.upgrade() else { return tell(Err("Spotlight is closing".into())) };
            // Other music picked since, or by an account that has since signed out.
            if MUSIC_ASKS.load(Ordering::SeqCst) != press || state.lock().unwrap().session != session {
                return tell(Err("something else was asked for meanwhile".into()));
            }
            // Its row now: the library may have changed while the songs came.
            match (loaded, library_index_of(&chosen, &state)) {
                (Ok(()), Some(index)) => {
                    ui.invoke_activate_playlist(index);
                    tell(Ok(()));
                }
                (Ok(()), None) => {
                    let source = home_card_source(&state.lock().unwrap(), &chosen);
                    play_whole_list(&ui_weak, &player_runtime, &state, &spotify_api, chosen.uri, source);
                    tell(Ok(()));
                }
                (Err(error), _) => {
                    append_log(&ui, &format!("Couldn't play {}: {error}", chosen.title));
                    show_toast(&ui, "Couldn't play that", true);
                    tell(Err(error.to_string()));
                }
            }
        });
    });
}

/// Plays a list that isn't in the library, by its songs in the cache: all of them, whatever
/// "Keep playing the list" says of a song picked from one.
fn play_whole_list(
    ui_weak: &slint::Weak<AppWindow>,
    runtime: &Arc<Runtime>,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    list_uri: String,
    source: Option<mix::MixSource>,
) {
    // In shuffle it starts anywhere, as Spotify's own apps do.
    let first = {
        let guard = state.lock().unwrap();
        let shuffled = guard.config.play_modes.for_list(&list_uri).is_some_and(|modes| modes.shuffle);
        let songs = guard.playlist_track_cache.get(&list_uri).map_or(0, Vec::len);
        if shuffled && songs > 0 { rand::thread_rng().gen_range(0..songs) } else { 0 }
    };
    note_playing_source(state, source);
    play_from_list(ui_weak, runtime, state, spotify_api, list_uri, first, PlayFrom::Whole);
}

/// A Home card's songs, from the cache or fetched and kept there under the card's link, which
/// is where playing them looks.
async fn home_card_songs(
    card: &home::HomeCard,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
) -> Result<Vec<FullTrack>> {
    // A saved mix is dealt anew from its lists each time, with a library playlist's songs
    // as they are now when those are at hand.
    if card.uri.starts_with(saved_mixes::SAVED_MIX_PREFIX) {
        let mut guard = state.lock().unwrap();
        let saved = guard.saved_mixes.iter().find(|saved| saved.uri == card.uri).cloned().ok_or_else(|| anyhow!("that mix isn't saved any more"))?;
        let mut lists = saved.as_mix();
        for list in &mut lists {
            if let Some(songs) = guard.playlist_track_cache.get(&list.key).filter(|songs| !songs.is_empty()) {
                list.songs = songs.clone();
            }
        }
        let songs = mix::deal(&lists, None);
        if songs.is_empty() {
            return Err(anyhow!("no songs to show"));
        }
        guard.playlist_track_cache.insert(card.uri.clone(), songs.clone());
        return Ok(songs);
    }
    let (known, session) = {
        let guard = state.lock().unwrap();
        // A playlist in the library is fresh while it hasn't been edited since, as when it's
        // opened from the sidebar. Anything else, such as a mix, is only as fresh as when it
        // was fetched, which Home's refresh forgets.
        let fresh = match guard.home_songs_at.get(&card.uri) {
            Some(fetched) => fetched.elapsed() < HOME_MAX_AGE,
            None => guard
                .config
                .library_snapshot
                .playlists
                .iter()
                .find(|playlist| playlist.uri == card.uri)
                .is_some_and(|playlist| {
                    playlist.snapshot_id.is_none() || guard.playlist_cache_versions.get(&card.uri) == playlist.snapshot_id.as_ref()
                }),
        };
        (fresh.then(|| guard.playlist_track_cache.get(&card.uri).cloned()).flatten(), guard.session)
    };
    if let Some(songs) = known.filter(|songs| !songs.is_empty()) {
        return Ok(songs);
    }
    let songs = if card.kind == home::CardKind::Artist {
        let token = current_token(state).await?;
        let artist = models::Artist { id: Some(card.id().to_string()), name: card.title.clone() };
        artist_page(state, spotify_api, &token, artist, false).await?.2
    } else {
        let session = spotify_session(state).await?;
        let uris = home::context_song_uris(&session, &card.uri).await?;
        home::songs_by_uri(&session, &uris).await
    };
    if songs.is_empty() {
        return Err(anyhow!("no songs to show"));
    }
    let mut guard = state.lock().unwrap();
    // Signed out or into another account meanwhile: these were for the one before.
    ensure_same_session(&guard, session)?;
    let in_library = guard.config.library_snapshot.playlists.iter().find(|playlist| playlist.uri == card.uri).map(|playlist| playlist.snapshot_id.clone());
    match in_library {
        Some(Some(version)) => {
            guard.playlist_cache_versions.insert(card.uri.clone(), version);
        }
        Some(None) => {}
        None => {
            guard.home_songs_at.insert(card.uri.clone(), Instant::now());
        }
    }
    guard.playlist_track_cache.insert(card.uri.clone(), songs.clone());
    Ok(songs)
}

/// Fetching the Home page again after this long, when it's opened. The refresh button
/// does it any time.
const HOME_MAX_AGE: Duration = Duration::from_secs(30 * 60);
const HOME_CARD_PIXELS: u32 = 220;
const HOME_TILE_PIXELS: u32 = 96;
/// Home's shortest row of cards, for working out how many rows fit on screen. Covers
/// further away than that are let go.
const HOME_SHORTEST_ROW: f32 = 240.0;
static HOME_ART_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(6);

#[derive(Clone, Copy, PartialEq)]
enum CoverState {
    Missing,
    Loading,
    Shown,
}

struct HomeSectionView {
    data: home::HomeSection,
    cards: Rc<VecModel<HomeCard>>,
    covers: Vec<CoverState>,
    expanded: bool,
}

#[derive(Default)]
struct HomeView {
    /// The saved mixes' cards, which go into every Home that is shown.
    saved: Vec<home::HomeCard>,
    sections: Vec<HomeSectionView>,
    model: Option<Rc<VecModel<HomeSection>>>,
    fetched_at: Option<Instant>,
    loading: bool,
    generation: u64,
    /// Goes up when the account goes, so a load for the account before is ignored.
    account: u64,
}

thread_local! {
    static HOME_VIEW: RefCell<HomeView> = RefCell::new(HomeView::default());
}

/// A card on Home, with its cover when one is on screen. Rows below 0 are those of a search's
/// or an artist's page: the artists found (-1), the albums (-2), and the last row (-3).
fn home_card_at(section: i32, card: i32) -> Option<(home::HomeCard, Option<slint::Image>)> {
    if section < 0 {
        let index = usize::try_from(card).ok()?;
        return ARTIST_VIEW.with(|view| page_card(&view.borrow().1, section, index)).map(|card| (card, None));
    }
    HOME_VIEW.with(|view| {
        let view = view.borrow();
        let section = view.sections.get(section.max(0) as usize)?;
        let index = card.max(0) as usize;
        let cover = section.cards.row_data(index).filter(|row| row.has_art).map(|row| row.art);
        Some((section.data.cards.get(index)?.clone(), cover))
    })
}

/// A card from a row of a search's or an artist's page, as Home's are kept.
fn page_card(extras: &ArtistExtras, row: i32, index: usize) -> Option<home::HomeCard> {
    let artist = |other: &home::Similar| {
        let id = other.artist.id.as_deref()?;
        Some(home::HomeCard {
            title: other.artist.name.clone(),
            subtitle: String::new(),
            uri: format!("spotify:artist:{id}"),
            image_url: other.image_url.clone(),
            kind: home::CardKind::Artist,
        })
    };
    match row {
        -1 => artist(extras.found_artists.get(index)?),
        -2 => {
            let album = &extras.releases.get(index)?.album;
            Some(home::HomeCard {
                title: album.name.clone(),
                subtitle: String::new(),
                uri: format!("spotify:album:{}", album.id.as_deref()?),
                image_url: album.images.first().map(|image| image.url.clone()),
                kind: home::CardKind::Album,
            })
        }
        // A search's playlists, or the artists like this one.
        _ if extras.playlists.is_empty() => artist(extras.similar.get(index)?),
        _ => extras.playlists.get(index).cloned(),
    }
}

/// Where a Home card is in the library list, when it's Liked Songs (0) or one of the owner's
/// playlists, which have their own pages.
fn library_index_of(card: &home::HomeCard, state: &StateMutex<AppState>) -> Option<i32> {
    match card.kind {
        home::CardKind::LikedSongs => Some(0),
        home::CardKind::Playlist => state.lock().unwrap().playlist_uris.iter().position(|uri| *uri == card.uri).map(|index| index as i32 + 1),
        _ => None,
    }
}

/// The saved mixes as Home cards. One whose picture hasn't been made yet goes without.
fn saved_mix_cards(guard: &AppState) -> Vec<home::HomeCard> {
    guard
        .saved_mixes
        .iter()
        .map(|saved| home::HomeCard {
            title: saved.name.clone(),
            subtitle: "Saved mix".to_string(),
            uri: saved.uri.clone(),
            image_url: saved.art_path().ok().filter(|path| path.is_file()).map(|path| path.to_string_lossy().to_string()),
            kind: home::CardKind::Playlist,
        })
        .collect()
}

/// Puts the saved mixes' row into Home's rows: after the shortcuts and the artists, before
/// Spotify's own mixes. With none saved there is no row.
fn with_saved_mixes(mut sections: Vec<home::HomeSection>, saved: Vec<home::HomeCard>) -> Vec<home::HomeSection> {
    sections.retain(|section| section.title != saved_mixes::ROW_TITLE);
    if !saved.is_empty() && !sections.is_empty() {
        let at = sections.iter().position(|section| !section.tiles && section.title != home::ARTISTS_ROW).unwrap_or(sections.len());
        sections.insert(at, home::HomeSection { title: saved_mixes::ROW_TITLE.to_string(), cards: saved, tiles: false });
    }
    sections
}

/// Shows the saved mixes as they are now, on a Home that is already there.
fn show_saved_mixes(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let cards = saved_mix_cards(&state.lock().unwrap());
    let sections: Vec<home::HomeSection> = HOME_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        view.saved = cards;
        view.sections.iter().map(|section| section.data.clone()).collect()
    });
    if !sections.is_empty() {
        ui.invoke_close_home_card_menu();
        show_home_sections(ui, sections);
    }
}

/// Makes a saved mix's picture from its first lists' pictures, then shows it on Home.
fn make_saved_mix_art(ui_weak: slint::Weak<AppWindow>, runtime: &Arc<Runtime>, state: &Arc<StateMutex<AppState>>, saved: saved_mixes::SavedMix) {
    let state = Arc::clone(state);
    runtime.spawn(async move {
        let mut paths = Vec::new();
        for url in saved.sources.iter().filter_map(|source| source.picture.clone()).take(3) {
            let path = if std::path::Path::new(&url).is_absolute() { Some(PathBuf::from(&url)) } else { load_album_art(&url).await.ok() };
            paths.extend(path);
        }
        let made = tokio::task::spawn_blocking(move || -> Result<()> {
            let pictures: Vec<image::RgbaImage> = paths.iter().filter_map(|path| Some(image::load_from_memory(&std::fs::read(path).ok()?).ok()?.into_rgba8())).collect();
            if pictures.is_empty() {
                return Err(anyhow!("none of its lists has a picture"));
            }
            let path = saved.art_path()?;
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder)?;
            }
            saved_mixes::triangle(&pictures, saved_mixes::ART_SIZE).save(&path)?;
            Ok(())
        })
        .await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            match made {
                Ok(Ok(())) => show_saved_mixes(&ui, &state),
                Ok(Err(error)) => append_log(&ui, &format!("A saved mix has no picture: {error}")),
                Err(error) => append_log(&ui, &format!("A saved mix has no picture: {error}")),
            }
        });
    });
}

/// A picture for one of a mix's lists: a library playlist's cover, a Home card's picture
/// (an artist's photo), or else the cover of its first song.
fn mix_source_picture(guard: &AppState, source: &mix::MixSource) -> Option<String> {
    let cover = guard.config.library_snapshot.playlists.iter().find(|playlist| playlist.uri == source.key).and_then(|playlist| playlist.image_url.clone());
    let card = || {
        HOME_VIEW.with(|view| {
            view.borrow().sections.iter().flat_map(|section| &section.data.cards).find(|card| card.uri == source.key).and_then(|card| card.image_url.clone())
        })
    };
    let first_song = || source.songs.first().and_then(|song| song.album.images.first()).map(|image| image.url.clone());
    cover.or_else(card).or_else(first_song)
}

fn show_home_sections(ui: &AppWindow, sections: Vec<home::HomeSection>) {
    let sections = with_saved_mixes(sections, HOME_VIEW.with(|view| view.borrow().saved.clone()));
    // A reload keeps the covers already on screen and the rows already opened, so nothing
    // goes blank or folds shut while the same page comes back.
    let (old_covers, old_expanded) = HOME_VIEW.with(|view| {
        let view = view.borrow();
        let mut covers: HashMap<(bool, String), slint::Image> = HashMap::new();
        let mut expanded: HashSet<String> = HashSet::new();
        for section in &view.sections {
            if section.expanded {
                expanded.insert(section.data.title.clone());
            }
            for (index, card) in section.data.cards.iter().enumerate() {
                let Some(url) = card.image_url.clone() else { continue };
                if section.covers.get(index) != Some(&CoverState::Shown) {
                    continue;
                }
                if let Some(row) = section.cards.row_data(index).filter(|row| row.has_art) {
                    covers.insert((section.data.tiles, url), row.art);
                }
            }
        }
        (covers, expanded)
    });
    let model = Rc::new(VecModel::from(Vec::<HomeSection>::new()));
    let views: Vec<HomeSectionView> = sections
        .into_iter()
        .map(|data| {
            let mut covers = Vec::with_capacity(data.cards.len());
            let cards: Vec<HomeCard> = data
                .cards
                .iter()
                .map(|card| {
                    let art = card.image_url.as_ref().and_then(|url| old_covers.get(&(data.tiles, url.clone()))).cloned();
                    covers.push(if art.is_some() { CoverState::Shown } else { CoverState::Missing });
                    HomeCard {
                        title: card.title.as_str().into(),
                        subtitle: card.subtitle.as_str().into(),
                        has_art: art.is_some(),
                        art: art.unwrap_or_default(),
                        round: card.kind == home::CardKind::Artist,
                    }
                })
                .collect();
            let expanded = !data.tiles && old_expanded.contains(&data.title);
            let cards = Rc::new(VecModel::from(cards));
            model.push(HomeSection { title: data.title.as_str().into(), cards: ModelRc::from(cards.clone()), tiles: data.tiles, expanded });
            HomeSectionView { data, cards, covers, expanded }
        })
        .collect();
    // An empty last row lets the final cards scroll clear of the player bar.
    model.push(HomeSection::default());
    HOME_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        view.generation = view.generation.wrapping_add(1);
        view.sections = views;
        view.model = Some(model.clone());
        view.fetched_at = Some(Instant::now());
    });
    // A card's menu holds its place in the list, which may be another card's now.
    ui.invoke_close_home_card_menu();
    ui.set_home_sections(ModelRc::from(model));
}

/// Home belongs to the account, so it goes when the account does.
fn forget_home(ui: &AppWindow) {
    HOME_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        view.generation = view.generation.wrapping_add(1);
        view.sections.clear();
        view.model = None;
        view.account = view.account.wrapping_add(1);
        view.fetched_at = None;
        // A load still under way was for the account before, and is ignored when it ends.
        view.loading = false;
    });
    ui.set_show_home(false);
    ui.set_home_loading(false);
    ui.set_home_error("".into());
    ui.invoke_close_home_card_menu();
    ui.set_home_sections(ModelRc::default());
}

fn refresh_home(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, spotify_api: spotify::SpotifyApi) {
    let (already, account) = HOME_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        (std::mem::replace(&mut view.loading, true), view.account)
    });
    let Some(handle) = RUNTIME_HANDLE.get().filter(|_| !already) else {
        return;
    };
    if let Some(ui) = ui_weak.upgrade() {
        ui.set_home_loading(true);
        ui.set_home_error("".into());
    }
    handle.spawn(async move {
        let result = async {
            let session = spotify_session(&state).await?;
            let mut sections = home::fetch_home(&session).await?;
            // Home still works without these.
            let followed = match current_token(&state).await {
                Ok(token) => spotify_api.followed_artists(&token).await.unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            let followed = followed
                .into_iter()
                .map(|(name, id, picture)| home::HomeCard {
                    title: name,
                    subtitle: String::new(),
                    uri: format!("spotify:artist:{id}"),
                    image_url: picture,
                    kind: home::CardKind::Artist,
                })
                .collect();
            home::add_followed_artists(&mut sections, followed);
            Ok::<_, anyhow::Error>(sections)
        }
        .await;
        let _ = slint::invoke_from_event_loop(move || {
            let current = HOME_VIEW.with(|view| {
                let mut view = view.borrow_mut();
                let current = view.account == account;
                if current {
                    view.loading = false;
                }
                current
            });
            // Signed out meanwhile: this Home was for the account before.
            if !current {
                return;
            }
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_home_loading(false);
            match result {
                Ok(sections) if !sections.is_empty() => {
                    // Its mixes may have new songs under the same links now.
                    state.lock().unwrap().home_songs_at.clear();
                    show_home_sections(&ui, sections);
                }
                Ok(_) => ui.set_home_error("Spotify sent an empty Home page.".into()),
                Err(error) => {
                    append_log(&ui, &format!("Home failed to load: {error}"));
                    ui.set_home_error(format!("Couldn't load Home: {error}").into());
                }
            }
        });
    });
}

fn home_section_shown(section_index: usize, shown: usize, sections_kept: usize) {
    let (generation, tiles, wanted) = HOME_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        let generation = view.generation;
        // Far from view, a cover is only using memory. It comes back from disk.
        for (index, section) in view.sections.iter_mut().enumerate() {
            if index.abs_diff(section_index) > sections_kept {
                for (card, cover) in section.covers.iter_mut().enumerate() {
                    if *cover != CoverState::Missing {
                        *cover = CoverState::Missing;
                        if let Some(mut row) = section.cards.row_data(card) {
                            row.art = Default::default();
                            row.has_art = false;
                            section.cards.set_row_data(card, row);
                        }
                    }
                }
            }
        }
        let Some(section) = view.sections.get_mut(section_index) else {
            return (generation, false, Vec::new());
        };
        let mut wanted = Vec::new();
        for card in 0..shown.min(section.data.cards.len()) {
            if section.covers[card] == CoverState::Missing {
                if let Some(url) = section.data.cards[card].image_url.clone() {
                    section.covers[card] = CoverState::Loading;
                    wanted.push((card, url));
                }
            }
        }
        (generation, section.data.tiles, wanted)
    });
    let Some(handle) = RUNTIME_HANDLE.get() else { return };
    let size = if tiles { HOME_TILE_PIXELS } else { HOME_CARD_PIXELS };
    for (card, url) in wanted {
        handle.spawn(async move {
            let pixels = async {
                let _slot = HOME_ART_SLOTS.acquire().await.ok()?;
                let path = load_album_art(&url).await.ok()?;
                tokio::task::spawn_blocking(move || home::thumbnail(&path, size)).await.ok()?
            }
            .await
            .map(|(width, height, pixels)| slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&pixels, width, height));
            let _ = slint::invoke_from_event_loop(move || {
                HOME_VIEW.with(|view| {
                    let mut view = view.borrow_mut();
                    if view.generation != generation {
                        return;
                    }
                    let Some(section) = view.sections.get_mut(section_index) else { return };
                    // It may have been let go while this was on its way.
                    if section.covers[card] != CoverState::Loading {
                        return;
                    }
                    match pixels {
                        Some(pixels) => {
                            section.covers[card] = CoverState::Shown;
                            if let Some(mut row) = section.cards.row_data(card) {
                                row.art = slint::Image::from_rgba8(pixels);
                                row.has_art = true;
                                section.cards.set_row_data(card, row);
                            }
                        }
                        None => section.covers[card] = CoverState::Missing,
                    }
                });
            });
        });
    }
}

fn format_total_duration(total_ms: i64) -> String {
    let minutes = total_ms / 60_000;
    if minutes >= 60 {
        format!("{} hr {} min", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}

/// Replace the main track list. Resets the in-playlist filter.
fn show_tracks(ui: &AppWindow, tracks: Vec<FullTrack>) {
    ui.set_track_filter("".into());
    // A long library list offers the rest again once it's shown, by `show_more_to_load`.
    ui.set_track_view_more(false);
    ui.set_track_view_more_busy(false);
    TRACK_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        view.source = tracks;
        view.filter.clear();
        view.in_spotify = None;
        view.top_only = None;
        // 64px thumbnails are ~16 KB each. Other lists' covers decode again quickly from the
        // disk, so once there are many only this list's stay.
        if view.art_by_url.len() > 300 {
            let view = &mut *view;
            let shown: std::collections::HashSet<&str> = view.source.iter().filter_map(row_art_url).collect();
            view.art_by_url.retain(|url, _| shown.contains(url.as_str()));
        }
    });
    ui.set_artist_overview(false);
    ui.set_artist_songs_folded(false);
    ui.set_artist_all(false);
    apply_track_filter(ui);
    ui.invoke_scroll_tracks_top();
}

/// Swap in fresher data for the same list (e.g. a library refresh) without
/// disturbing the filter or scroll, and keep the same song selected.
fn refresh_tracks_in_place(ui: &AppWindow, tracks: Vec<FullTrack>) {
    let selected_uri = usize::try_from(ui.get_selected_liked_song_index())
        .ok()
        .and_then(|index| ui.get_track_rows().row_data(index))
        .map(|row| row.uri);
    TRACK_VIEW.with(|view| view.borrow_mut().source = tracks);
    apply_track_filter(ui);
    let new_index = selected_uri.and_then(|uri| {
        let rows = ui.get_track_rows();
        (0..rows.row_count()).find(|index| rows.row_data(*index).is_some_and(|row| row.uri == uri))
    });
    ui.set_selected_liked_song_index(new_index.map(|index| index as i32).unwrap_or(-1));
}

fn set_track_filter(ui: &AppWindow, filter: &str) {
    TRACK_VIEW.with(|view| view.borrow_mut().filter = filter.trim().to_lowercase());
    apply_track_filter(ui);
}

fn apply_track_filter(ui: &AppWindow) {
    let (mut rows, generation, missing) = TRACK_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        // A new list supersedes any thumbnail stream still running for the old one.
        view.generation = view.generation.wrapping_add(1);
        let view = &mut *view;
        let mut rows = Vec::new();
        let mut rows_by_url: HashMap<String, Vec<usize>> = HashMap::new();
        let mut total_ms: i64 = 0;
        let mut folded = 0;
        for (index, track) in view.source.iter().enumerate() {
            if !track_matches(track, &view.filter) {
                continue;
            }
            total_ms += track.duration_ms.max(0) as i64;
            // The rest of an artist's songs still count, towards the line under their name.
            if view.filter.is_empty() && view.top_only.is_some_and(|top| rows.len() >= top) {
                folded += 1;
                continue;
            }
            let url = row_art_url(track);
            let mut art = url.and_then(|url| view.art_by_url.get(url).cloned());
            if art.is_none() && rows.len() < EAGER_ROW_ART {
                if let Some(url) = url {
                    if let Some(path) = cached_album_art_path(url) {
                        let image = load_image_from_path(&path);
                        view.art_by_url.insert(url.to_string(), image.clone());
                        art = Some(image);
                    }
                }
            }
            if art.is_none() {
                if let Some(url) = url {
                    rows_by_url.entry(url.to_string()).or_default().push(rows.len());
                }
            }
            rows.push(track_item(index, track, art));
        }
        // Stream in display order so the visible rows fill first.
        let mut missing = rows_by_url.keys().cloned().collect::<Vec<_>>();
        missing.sort_by_key(|url| rows_by_url[url].first().copied().unwrap_or(usize::MAX));
        view.rows_by_url = rows_by_url;
        view.counts = (rows.len() + folded, view.source.len(), total_ms);
        (rows, view.generation, missing)
    });
    ui.set_tracks_have_album(rows.iter().any(|row| !row.album.is_empty()));
    // A search that found no songs still has its artists, albums and playlists to show.
    let extras_only = rows.is_empty() && ui.get_artist_overview() && ARTIST_VIEW.with(|view| {
        let extras = &view.borrow().1;
        !(extras.found_artists.is_empty() && extras.releases.is_empty() && extras.playlists.is_empty() && extras.similar.is_empty())
    });
    if !rows.is_empty() || extras_only {
        // An empty last row lets the final songs scroll clear of the player bar.
        rows.push(TrackItem { source_index: -1, ..Default::default() });
    }
    let model = Rc::new(VecModel::from(rows));
    ui.set_track_rows(ModelRc::from(model.clone()));
    TRACK_VIEW.with(|view| view.borrow_mut().model = Some(model));
    show_track_meta(ui);
    stream_row_art(ui.as_weak(), generation, missing);
}

/// The line under the list's title: how many songs, and how long they play.
fn show_track_meta(ui: &AppWindow) {
    let meta = TRACK_VIEW.with(|view| {
        let view = view.borrow();
        let (shown, total, total_ms) = view.counts;
        let songs = |n: usize| if n == 1 { "1 song".to_string() } else { format!("{n} songs") };
        match view.in_spotify {
            // Only part is loaded, which says why the list ends where it does.
            Some(in_spotify) => format!("{shown} of {}", songs(in_spotify)),
            None if shown == total && total_ms > 0 => format!("{} • {}", songs(total), format_total_duration(total_ms)),
            None if shown == total => songs(total),
            None => format!("{shown} of {}", songs(total)),
        }
    });
    ui.set_track_view_meta(meta.into());
}

/// Offers the rest of the library list shown, if only part of it is loaded.
fn show_more_to_load(ui: &AppWindow, state: &StateMutex<AppState>) {
    let in_spotify = {
        let guard = state.lock().unwrap();
        guard
            .loaded
            .get(&guard.selected_playlist_uri)
            .filter(|loaded| loaded.more_from.is_some())
            .map(|loaded| loaded.total)
    };
    TRACK_VIEW.with(|view| view.borrow_mut().in_spotify = in_spotify);
    ui.set_track_view_more(in_spotify.is_some());
    show_track_meta(ui);
}

/// Whether the library has more playlists than are loaded.
fn more_playlists(snapshot: &models::LibrarySnapshot) -> bool {
    snapshot.playlists_total > snapshot.playlists.len()
}

/// A library list's songs from the start, as far as was asked for, fetched and kept with how
/// much more there is. Liked Songs too.
async fn fetch_list_songs(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    session: u64,
    list_uri: &str,
) -> Result<Vec<FullTrack>> {
    let wanted = songs_wanted(&state.lock().unwrap(), list_uri);
    let part = fetch_songs(state, spotify_api, token, list_uri, 0, wanted).await?;
    let mut guard = state.lock().unwrap();
    ensure_same_session(&guard, session)?;
    mark_loaded(&mut guard, list_uri, Loaded { total: part.total, wanted, more_from: part.more_from, stamp: 0 });
    guard.playlist_track_cache.insert(list_uri.to_string(), part.items.clone());
    Ok(part.items)
}

/// About `count` of a library list's songs from `from` on.
async fn fetch_songs(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    list_uri: &str,
    from: usize,
    count: usize,
) -> Result<spotify::Part<FullTrack>> {
    if list_uri == LIKED_SONGS_PLAYLIST_URI {
        return spotify_api.liked_songs(token, from, count).await;
    }
    let href = {
        let guard = state.lock().unwrap();
        guard
            .playlist_uris
            .iter()
            .position(|uri| uri == list_uri)
            .and_then(|index| guard.playlist_track_hrefs.get(index).filter(|href| !href.is_empty()).cloned())
    };
    match href {
        Some(href) => spotify_api.playlist_tracks_by_href(token, &href, from, count).await,
        None => {
            let playlist_id = spotify_playlist_id_from_uri(list_uri).ok_or_else(|| anyhow!("invalid playlist URI"))?;
            spotify_api.playlist_tracks(token, &playlist_id, from, count).await
        }
    }
}

/// The next part of a long list, added to what's kept of it. Gives the whole list as it now
/// stands, or `None` if the list changed meanwhile, as a library refresh can.
async fn load_more_songs(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    session: u64,
    list_uri: &str,
    loaded: Loaded,
) -> Result<Option<Vec<FullTrack>>> {
    let Some(from) = loaded.more_from else { return Ok(None) };
    let token = current_token(state).await?;
    let part = fetch_songs(state, spotify_api, &token, list_uri, from, spotify::SONGS_PER_PART).await?;
    let mut guard = state.lock().unwrap();
    ensure_same_session(&guard, session)?;
    if guard.loaded.get(list_uri) != Some(&loaded) {
        return Ok(None);
    }
    let Some(tracks) = guard.playlist_track_cache.get_mut(list_uri) else { return Ok(None) };
    if list_uri == LIKED_SONGS_PLAYLIST_URI {
        // A like elsewhere can move a song across the cut. A playlist can hold a song twice.
        let known: std::collections::HashSet<String> = tracks.iter().map(|track| track.uri.clone()).collect();
        tracks.extend(part.items.into_iter().filter(|track| !known.contains(&track.uri)));
    } else {
        tracks.extend(part.items);
    }
    let tracks = tracks.clone();
    mark_loaded(
        &mut guard,
        list_uri,
        Loaded { total: part.total, wanted: from + spotify::SONGS_PER_PART, more_from: part.more_from, stamp: 0 },
    );
    if list_uri == LIKED_SONGS_PLAYLIST_URI {
        guard.config.library_snapshot.liked_songs_total = part.total;
    }
    if guard.selected_playlist_uri == list_uri {
        guard.track_uris = tracks.iter().map(|track| track.uri.clone()).collect();
    }
    Ok(Some(tracks))
}

/// Download (if needed) and decode row thumbnails in the background, patching
/// rows in place so scroll position and selection are kept.
fn stream_row_art(ui_weak: slint::Weak<AppWindow>, generation: u64, urls: Vec<String>) {
    if urls.is_empty() {
        return;
    }
    let Some(handle) = RUNTIME_HANDLE.get() else {
        return;
    };
    handle.spawn(async move {
        for url in urls {
            let still_current = {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let _ = slint::invoke_from_event_loop(move || {
                    let _ = tx.send(TRACK_VIEW.with(|view| view.borrow().generation) == generation);
                });
                rx.await.unwrap_or(false)
            };
            if !still_current {
                return;
            }
            let Ok(path) = load_album_art(&url).await else {
                continue;
            };
            let ui_weak = ui_weak.clone();
            let url_for_ui = url.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if ui_weak.upgrade().is_none() {
                    return;
                }
                TRACK_VIEW.with(|view| {
                    let mut view = view.borrow_mut();
                    if view.generation != generation {
                        return;
                    }
                    let image = load_image_from_path(&path);
                    view.art_by_url.insert(url_for_ui.clone(), image.clone());
                    let rows = view.rows_by_url.remove(&url_for_ui).unwrap_or_default();
                    let Some(model) = view.model.as_ref() else {
                        return;
                    };
                    for row_index in rows {
                        if let Some(mut row) = model.row_data(row_index) {
                            row.art = image.clone();
                            row.has_art = true;
                            model.set_row_data(row_index, row);
                        }
                    }
                });
            });
        }
    });
}

/// Brief confirmation/error message shown above the player bar.
/// Settings' update rows, and the check when Spotlight opens and once a day after.
fn bind_updates(ui: &AppWindow, runtime: &Arc<Runtime>, http: reqwest::Client, check_automatically: bool) {
    let kind = updates::this_copy();
    ui.set_app_version(updates::CURRENT_VERSION.into());
    ui.set_update_installs_here(kind.installs_itself());
    UPDATE_AUTO_CHECK.store(check_automatically, Ordering::Relaxed);

    ui.on_check_for_update({
        let ui_weak = ui.as_weak();
        let runtime = Arc::clone(runtime);
        let http = http.clone();
        move || {
            if UPDATE_BUSY.swap(true, Ordering::SeqCst) {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_update_busy("checking".into());
                ui.set_update_note("".into());
            }
            let (ui_weak, http) = (ui_weak.clone(), http.clone());
            runtime.spawn(async move {
                check_for_update(ui_weak, http, kind, false).await;
            });
        }
    });

    ui.on_open_update_notes(|| {
        let page = UPDATE_FOUND.lock().unwrap().as_ref().map_or_else(updates::releases_page, |release| release.page.clone());
        let _ = webbrowser::open(&page);
    });

    ui.on_install_update({
        let ui_weak = ui.as_weak();
        let runtime = Arc::clone(runtime);
        let http = http.clone();
        move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Some(release) = UPDATE_FOUND.lock().unwrap().clone() else {
                return;
            };
            // A copy that can't install it gets the release page, to download it by hand.
            let Some(download) = release.download.clone().filter(|_| kind.installs_itself()) else {
                let _ = webbrowser::open(&release.page);
                return;
            };
            // Without a checksum the download can't be checked against the release, so the
            // user says first that it's fine.
            if download.sha256.is_none() && !ui.get_update_confirming() {
                ui.set_update_confirming(true);
                return;
            }
            ui.set_update_confirming(false);
            let destination = match updates::download_path(kind, &download) {
                Ok(destination) => destination,
                Err(error) => {
                    ui.set_update_error(error.to_string().into());
                    return;
                }
            };
            if UPDATE_BUSY.swap(true, Ordering::SeqCst) {
                return;
            }
            ui.set_update_error("".into());
            ui.set_update_progress(0.0);
            ui.set_update_busy("downloading".into());
            let ui_weak = ui_weak.clone();
            let http = http.clone();
            runtime.spawn(async move {
                let progress_ui = ui_weak.clone();
                let result = updates::download(&http, &download, &destination, move |share| {
                    let ui_weak = progress_ui.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_update_progress(share);
                        }
                    });
                })
                .await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else {
                        return;
                    };
                    match result.and_then(|()| updates::start_install(kind, &destination)) {
                        Ok(()) => {
                            // The new version takes over from here.
                            tray::remove_icon();
                            config::exit_after_saving();
                        }
                        Err(error) => {
                            // Shown in the update's own banner, where Update was pressed.
                            write_log(&ui, &format!("Update failed: {error:#}"));
                            ui.set_update_error(error.to_string().into());
                            ui.set_update_busy("".into());
                            UPDATE_BUSY.store(false, Ordering::SeqCst);
                        }
                    }
                });
            });
        }
    });

    let ui_weak = ui.as_weak();
    runtime.spawn(async move {
        // Out of the way of everything Spotlight does as it opens. By now a Setup that
        // started this copy has finished, so what it left can go.
        tokio::time::sleep(Duration::from_secs(20)).await;
        let _ = tokio::task::spawn_blocking(updates::clean_up).await;
        let _ = tokio::task::spawn_blocking(trim_album_art_cache).await;
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let mut last_check: Option<std::time::SystemTime> = None;
        let mut hours_since_trim = 0u32;
        loop {
            // By the clock on the wall, so a day asleep counts.
            let due = last_check.map_or(true, |at| at.elapsed().map_or(true, |since| since >= DAY));
            if due && UPDATE_AUTO_CHECK.load(Ordering::Relaxed) && !UPDATE_BUSY.swap(true, Ordering::SeqCst) {
                let started = std::time::SystemTime::now();
                // One that fails, say with no connection yet, is tried again in an hour.
                if check_for_update(ui_weak.clone(), http.clone(), kind, true).await {
                    last_check = Some(started);
                }
            }
            tokio::time::sleep(Duration::from_secs(60 * 60)).await;
            // A copy left running in the tray for weeks keeps fetching covers too.
            hours_since_trim += 1;
            if hours_since_trim >= 24 {
                hours_since_trim = 0;
                let _ = tokio::task::spawn_blocking(trim_album_art_cache).await;
            }
        }
    });
}

/// Asks GitHub for a newer version and shows the answer. The caller has set `UPDATE_BUSY`.
/// Found without being asked, a new version gets a toast; failures then stay quiet. True if
/// GitHub answered.
async fn check_for_update(ui_weak: slint::Weak<AppWindow>, http: reqwest::Client, kind: updates::Kind, automatic: bool) -> bool {
    let result = updates::check(&http, kind).await;
    let answered = result.is_ok();
    let _ = slint::invoke_from_event_loop(move || {
        UPDATE_BUSY.store(false, Ordering::SeqCst);
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        if ui.get_update_busy() == "checking" {
            ui.set_update_busy("".into());
        }
        match result {
            Ok(Some(release)) => {
                let new_to_us = ui.get_update_version() != release.version.as_str();
                if new_to_us {
                    // A yes was for the file asked about, not for this one.
                    ui.set_update_confirming(false);
                }
                ui.set_update_version(release.version.as_str().into());
                ui.set_update_note("".into());
                if automatic && new_to_us {
                    show_toast(&ui, &format!("Spotlight {} is out. Update it in Settings.", release.version), false);
                }
                *UPDATE_FOUND.lock().unwrap() = Some(release);
            }
            Ok(None) => {
                ui.set_update_version("".into());
                ui.set_update_note("Up to date".into());
                *UPDATE_FOUND.lock().unwrap() = None;
            }
            Err(error) => {
                // A check by hand shows why beside its button. The daily one stays quiet: no
                // connection, or GitHub being busy, will pass.
                write_log(&ui, &format!("Update check failed: {error}"));
                if !automatic {
                    ui.set_update_note(error.to_string().into());
                }
            }
        }
    });
    answered
}

/// The song at a row of the right column: Next up (1) or Recently played (2).
fn side_song<'a>(guard: &'a AppState, queue: &'a [FullTrack], list: i32, index: i32) -> Option<&'a FullTrack> {
    let index = usize::try_from(index).ok()?;
    if list == 1 { queue.get(index) } else { guard.playlist_track_cache.get(RECENT_URI)?.get(index) }
}

/// The song whose menu is open.
fn menu_song(ui: &AppWindow, state: &Arc<StateMutex<AppState>>, index: i32) -> Option<FullTrack> {
    let list = ui.get_track_context_list();
    let queue = if list == 1 { current_queue_tracks(state) } else { Vec::new() };
    let guard = state.lock().unwrap();
    let song = if list == 0 {
        guard.playlist_track_cache.get(&guard.selected_playlist_uri)?.get(usize::try_from(index).ok()?)
    } else {
        side_song(&guard, &queue, list, index)
    };
    // Never a song other than the one the menu opened on: a like or a refresh moves the rows.
    song.filter(|song| ui.get_track_context_uri() == song.uri.as_str()).cloned()
}

/// A song just taken out of Liked Songs: which, where it was in the list and when it was
/// first liked, as far as those are known.
struct UnlikedSong {
    song: FullTrack,
    place: Option<usize>,
    added_at: Option<String>,
    session: u64,
}

/// What was playing, from which list and where, and when Next up was last changed by hand.
#[derive(PartialEq)]
struct QueueMoment {
    edited_at: Option<Instant>,
    list: String,
    starts: u64,
    song: Option<String>,
    device: Option<String>,
}

impl QueueMoment {
    fn now(guard: &AppState) -> Self {
        Self {
            edited_at: guard.queue_edited_at,
            list: guard.active_queue_playlist_uri.clone(),
            starts: guard.track_start_generation,
            song: guard.current_track_uri.clone(),
            device: guard.active_device_id.clone(),
        }
    }
}

/// What the toast's "Undo" puts back.
enum Undo {
    Unliked(UnlikedSong),
    /// Next up as it was before Clear, for as long as nothing else has started since.
    Cleared { rows: Vec<FullTrack>, moment: QueueMoment },
    /// A saved mix, its place among them and its picture.
    DeletedMix { mix: saved_mixes::SavedMix, place: usize, art: Option<Vec<u8>> },
}

thread_local! {
    static UNDO: RefCell<Option<Undo>> = const { RefCell::new(None) };
}

/// Where a song is in Liked Songs, as far as the list has been read.
fn liked_place(guard: &AppState, uri: &str) -> Option<usize> {
    guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI)?.iter().position(|song| song.uri == uri)
}

/// Says what was done, with "Undo" beside it for a few seconds.
fn offer_undo(ui: &AppWindow, message: &str, undo: Undo) {
    UNDO.with(|kept| *kept.borrow_mut() = Some(undo));
    show_toast_for(ui, message, false, LONG_TOAST);
    ui.set_toast_action("Undo".into());
}

const LONG_TOAST: Duration = Duration::from_millis(4_500);

fn show_toast(ui: &AppWindow, message: &str, is_error: bool) {
    show_toast_for(ui, message, is_error, if is_error { LONG_TOAST } else { Duration::from_millis(2_400) });
}

fn show_toast_for(ui: &AppWindow, message: &str, is_error: bool, shown_for: Duration) {
    // Only the toast that offers it can undo.
    ui.set_toast_action("".into());
    let seq = TOAST_SEQ.with(|seq| {
        let mut seq = seq.borrow_mut();
        *seq += 1;
        *seq
    });
    ui.set_toast_text(message.into());
    ui.set_toast_error(is_error);
    ui.set_toast_visible(true);
    let ui_weak = ui.as_weak();
    slint::Timer::single_shot(shown_for, move || {
        if TOAST_SEQ.with(|current| *current.borrow()) != seq {
            return;
        }
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_toast_visible(false);
        }
    });
}

/// The dark window's own colour: a pure gray, as every gray of the dark theme is. They leaned
/// blue once, which showed most on the player bar (owner, 2026-12-05).
const DARK_WINDOW: (u8, u8, u8) = (12, 12, 12);
/// How much of the album's colour the dark window takes. In full it outweighed the covers on
/// the page (owner, 2026-12-05). The light window's tint is pale as it is and stays whole.
const DARK_TINT: f32 = 0.69;

/// Average the artwork into one muted color for tinting surfaces.
fn ambient_color_from_image(image: &slint::Image, light: bool) -> Option<Color> {
    let buffer = image.to_rgba8()?;
    let pixels = buffer.as_slice();
    if pixels.is_empty() {
        return None;
    }
    let step = (pixels.len() / 1024).max(1);
    let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
    for pixel in pixels.iter().step_by(step) {
        // Favor colorful pixels; a plain mean of most covers is mud.
        let max = pixel.r.max(pixel.g).max(pixel.b) as u64;
        let min = pixel.r.min(pixel.g).min(pixel.b) as u64;
        let weight = 1 + (max - min) * (max - min) / 64;
        r += pixel.r as u64 * weight;
        g += pixel.g as u64 * weight;
        b += pixel.b as u64 * weight;
        n += weight;
    }
    let (r, g, b) = ((r / n) as f32 / 255.0, (g / n) as f32 / 255.0, (b / n) as f32 / 255.0);
    let (h, s, _) = rgb_to_hsl(r, g, b);
    let (s, l) = if light { (s.min(0.55), 0.86) } else { (s.min(0.48), 0.22) };
    let (r, g, b) = even_brightness(hsl_to_rgb(h, s, l), light);
    // The dark window takes only part of the colour, mixed into its own.
    let part = |value: f32, window: u8| {
        let full = value * 255.0;
        (if light { full } else { window as f32 + (full - window as f32) * DARK_TINT }).round() as u8
    };
    Some(Color::from_rgb_u8(part(r, DARK_WINDOW.0), part(g, DARK_WINDOW.1), part(b, DARK_WINDOW.2)))
}

/// The cover as the player bar's frosted backing: its colours from left to right, blurred
/// until no shape is left, then darkened (or paled, in the light theme) so the bar's text
/// and buttons read on any cover. Slint can't blur, so the blur is made here, once a song.
fn bar_backdrop_from_image(image: &slint::Image, light: bool) -> Option<slint::Image> {
    const COLUMNS: usize = 96;
    const ROWS: usize = 2;
    let buffer = image.to_rgba8()?;
    let (width, height) = (buffer.width() as usize, buffer.height() as usize);
    if width == 0 || height == 0 {
        return None;
    }
    let pixels = buffer.as_slice();
    // One colour for each strip of the cover, favouring its colourful pixels as the window's tint does.
    let (step_x, step_y) = ((width / 256).max(1), (height / 48).max(1));
    let mut strips = [[0f32; 3]; COLUMNS];
    for (column, strip) in strips.iter_mut().enumerate() {
        let from = column * width / COLUMNS;
        let to = ((column + 1) * width / COLUMNS).max(from + 1).min(width);
        let (mut sum, mut n) = ([0f32; 3], 0f32);
        for y in (0..height).step_by(step_y) {
            for x in (from..to).step_by(step_x) {
                let pixel = pixels[y * width + x];
                let (max, min) = (pixel.r.max(pixel.g).max(pixel.b) as f32, pixel.r.min(pixel.g).min(pixel.b) as f32);
                let weight = 1.0 + (max - min) * (max - min) / 64.0;
                sum[0] += srgb_to_linear(pixel.r as f32 / 255.0) * weight;
                sum[1] += srgb_to_linear(pixel.g as f32 / 255.0) * weight;
                sum[2] += srgb_to_linear(pixel.b as f32 / 255.0) * weight;
                n += weight;
            }
        }
        if n > 0.0 {
            *strip = [sum[0] / n, sum[1] / n, sum[2] / n];
        }
    }
    // A wide blur along the bar. The ends repeat, so the edges keep their own colour.
    const REACH: isize = 22;
    const SIGMA: f32 = 9.0;
    let mut row = Vec::with_capacity(COLUMNS * 4);
    for column in 0..COLUMNS as isize {
        let (mut sum, mut total) = ([0f32; 3], 0f32);
        for offset in -REACH..=REACH {
            let weight = (-((offset * offset) as f32) / (2.0 * SIGMA * SIGMA)).exp();
            let strip = strips[(column + offset).clamp(0, COLUMNS as isize - 1) as usize];
            sum[0] += strip[0] * weight;
            sum[1] += strip[1] * weight;
            sum[2] += strip[2] * weight;
            total += weight;
        }
        let (r, g, b) = (linear_to_srgb(sum[0] / total), linear_to_srgb(sum[1] / total), linear_to_srgb(sum[2] / total));
        // Smoked over: mostly the theme's own surface, with the cover showing through it.
        let (base, keep) = if light { ([0.965f32, 0.965, 0.975], 0.30) } else { ([0.049f32, 0.049, 0.049], 0.30) };
        let mixed = (base[0] + (r - base[0]) * keep, base[1] + (g - base[1]) * keep, base[2] + (b - base[2]) * keep);
        let (r, g, b) = bar_brightness(mixed, light);
        row.extend_from_slice(&[(r * 255.0).round() as u8, (g * 255.0).round() as u8, (b * 255.0).round() as u8, 255]);
    }
    let out = row.repeat(ROWS);
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&out, COLUMNS as u32, ROWS as u32);
    Some(slint::Image::from_rgba8(buffer))
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
}

/// Keeps the bar's backing dark enough for white text in the dark theme, and pale enough for
/// black text in the light one, whatever the cover.
fn bar_brightness((r, g, b): (f32, f32, f32), light: bool) -> (f32, f32, f32) {
    let (lr, lg, lb) = (srgb_to_linear(r), srgb_to_linear(g), srgb_to_linear(b));
    let luminance = 0.2126 * lr + 0.7152 * lg + 0.0722 * lb;
    let (lr, lg, lb) = if light {
        const LEAST: f32 = 0.66;
        if luminance >= LEAST {
            return (r, g, b);
        }
        let toward_white = (LEAST - luminance) / (1.0 - luminance);
        (lr + (1.0 - lr) * toward_white, lg + (1.0 - lg) * toward_white, lb + (1.0 - lb) * toward_white)
    } else {
        const MOST: f32 = 0.038;
        if luminance <= MOST {
            return (r, g, b);
        }
        let scale = MOST / luminance;
        (lr * scale, lg * scale, lb * scale)
    };
    (linear_to_srgb(lr).clamp(0.0, 1.0), linear_to_srgb(lg).clamp(0.0, 1.0), linear_to_srgb(lb).clamp(0.0, 1.0))
}

/// HSL lightness makes a yellow or green tint several times brighter than a blue one, enough
/// that faint text on it gets hard to read. This brings the tint to an even brightness: no
/// brighter than a blue one in the dark theme, and no darker than a pale one in the light.
fn even_brightness((r, g, b): (f32, f32, f32), light: bool) -> (f32, f32, f32) {
    let to_linear = |c: f32| if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
    let to_srgb = |c: f32| if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
    let (lr, lg, lb) = (to_linear(r), to_linear(g), to_linear(b));
    let luminance = 0.2126 * lr + 0.7152 * lg + 0.0722 * lb;
    let (lr, lg, lb) = if light {
        const LEAST: f32 = 0.72;
        if luminance >= LEAST {
            return (r, g, b);
        }
        let toward_white = (LEAST - luminance) / (1.0 - luminance);
        (lr + (1.0 - lr) * toward_white, lg + (1.0 - lg) * toward_white, lb + (1.0 - lb) * toward_white)
    } else {
        const MOST: f32 = 0.04;
        if luminance <= MOST {
            return (r, g, b);
        }
        let scale = MOST / luminance;
        (lr * scale, lg * scale, lb * scale)
    };
    (to_srgb(lr).clamp(0.0, 1.0), to_srgb(lg).clamp(0.0, 1.0), to_srgb(lb).clamp(0.0, 1.0))
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if (max - min).abs() < f32::EPSILON {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h / 6.0, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    if s == 0.0 {
        return (l, l, l);
    }
    let hue = |p: f32, q: f32, mut t: f32| {
        if t < 0.0 { t += 1.0; }
        if t > 1.0 { t -= 1.0; }
        if t < 1.0 / 6.0 { p + (q - p) * 6.0 * t }
        else if t < 0.5 { q }
        else if t < 2.0 / 3.0 { p + (q - p) * (2.0 / 3.0 - t) * 6.0 }
        else { p }
    };
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    (hue(p, q, h + 1.0 / 3.0), hue(p, q, h), hue(p, q, h - 1.0 / 3.0))
}

/// Liked songs are cached without full album metadata; rebuild lightweight
/// `FullTrack`s from the snapshot.
fn liked_tracks_from_snapshot(config: &AppConfig) -> Vec<FullTrack> {
    config
        .library_snapshot
        .liked_songs
        .iter()
        .map(|item| FullTrack {
            name: item.name.clone(),
            uri: item.uri.clone(),
            duration_ms: item.duration_ms,
            album: crate::models::Album {
                id: None,
                name: item.album.clone(),
                release_date: None,
                images: item
                    .image_url
                    .iter()
                    .map(|url| crate::models::AlbumImage { url: url.clone() })
                    .collect(),
            },
            artists: item.artists.iter().cloned().map(|name| crate::models::Artist { id: None, name }).collect(),
        })
        .collect()
}

fn build_queue_items(state: &Arc<StateMutex<AppState>>) -> Vec<String> {
    current_queue_tracks(state)
        .iter()
        .map(|track| {
            format!(
                "{} - {}",
                track.name,
                track.artists.iter().map(|artist| artist.name.clone()).collect::<Vec<_>>().join(", ")
            )
        })
        .collect()
}

fn queue_summary_text(upcoming: usize) -> String {
    if upcoming == 0 {
        "Queue unavailable until playback starts".to_string()
    } else {
        format!("{upcoming} upcoming tracks")
    }
}

fn apply_device_rows(
    ui: &AppWindow,
    devices: &[crate::models::Device],
    device_name: &str,
) {
    let titles = devices
        .iter()
        .map(|d| SharedString::from(d.name.clone()))
        .collect::<Vec<_>>();
    let subtitles = devices
        .iter()
        .map(|d| {
            let kind = if d.name == device_name {
                "This device"
            } else if d.device_type.is_empty() {
                "Device"
            } else {
                d.device_type.as_str()
            };
            let state = if d.is_active { "Active" } else { "" };
            let volume = d.volume_percent.map(|v| format!("{}%", v)).unwrap_or_default();
            let parts = [kind, state, volume.as_str()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>();
            SharedString::from(parts.join(" • "))
        })
        .collect::<Vec<_>>();
    let badges = devices
        .iter()
        .map(|d| SharedString::from(device_type_badge(&d.device_type)))
        .collect::<Vec<_>>();
    let images = devices
        .iter()
        .map(|d| load_icon(device_type_icon(&d.device_type)))
        .collect::<Vec<_>>();
    let active = devices.iter().map(|d| d.is_active).collect::<Vec<_>>();
    let local = devices.iter().map(|d| d.name == device_name).collect::<Vec<_>>();

    ui.set_device_titles(ModelRc::from(Rc::new(VecModel::from(titles))));
    ui.set_device_subtitles(ModelRc::from(Rc::new(VecModel::from(subtitles))));
    ui.set_device_badges(ModelRc::from(Rc::new(VecModel::from(badges))));
    ui.set_device_images(ModelRc::from(Rc::new(VecModel::from(images))));
    ui.set_device_is_active(ModelRc::from(Rc::new(VecModel::from(active))));
    ui.set_device_is_local(ModelRc::from(Rc::new(VecModel::from(local))));
}

thread_local! {
    /// What the queue shows: its songs, which have covers, and whether it can be edited.
    static QUEUE_PAINTED: RefCell<Option<(Vec<String>, Vec<bool>, bool)>> = const { RefCell::new(None) };
    /// Counts the times the queue has been asked to slide up, so a timer that fires late
    /// can tell its own slide from a newer one.
    static QUEUE_SLIDES: Cell<u32> = const { Cell::new(0) };
}

fn apply_queue_rows(
    ui: &AppWindow,
    state: &Arc<StateMutex<AppState>>,
    reorder_enabled: bool,
) {
    paint_queue_rows(ui, state, reorder_enabled, true);
}

/// `may_slide` is off where the list has already shown the change itself, as when a row
/// was taken out of it by hand.
fn paint_queue_rows(
    ui: &AppWindow,
    state: &Arc<StateMutex<AppState>>,
    reorder_enabled: bool,
    may_slide: bool,
) {
    // Other music starting ends a mix, which the strip under Next up then stops showing.
    show_mix(ui, state);
    // Replacing the rows would lose one in motion. It repaints when it lands.
    if ui.get_queue_busy() || ui.get_queue_sliding() {
        return;
    }
    let tracks = current_queue_tracks(state);
    let uris: Vec<String> = tracks.iter().map(|track| track.uri.clone()).collect();
    // A song ending takes the first row away. The list shows that itself: the row fades and
    // the others slide up, and only then are the rows replaced.
    if may_slide
        && queue_slide_shows(ui)
        && QUEUE_PAINTED.with(|last| last.borrow().as_ref().is_some_and(|(shown, _, _)| queue_moved_up(shown, &uris)))
    {
        start_queue_slide(ui, state);
        return;
    }
    let moved = {
        let mut guard = state.lock().unwrap();
        let moved = guard.queue_painted_uris != uris;
        guard.queue_painted_uris = uris.clone();
        moved
    };
    if moved {
        ui.invoke_close_side_menu(1);
    }
    let mut missing = Vec::new();
    let art_paths = tracks
        .iter()
        .map(|track| {
            let url = row_art_url(track)?;
            let path = cached_album_art_path(url);
            if path.is_none() {
                missing.push(url.to_string());
            }
            path
        })
        .collect::<Vec<_>>();
    // Spotify's queue is fetched every few seconds while music plays, and is mostly the same.
    let painted = (uris, art_paths.iter().map(Option::is_some).collect::<Vec<_>>(), reorder_enabled);
    if QUEUE_PAINTED.with(|last| last.borrow().as_ref() == Some(&painted)) {
        return;
    }
    QUEUE_PAINTED.with(|last| *last.borrow_mut() = Some(painted));
    let titles = tracks.iter().map(|t| SharedString::from(t.name.clone())).collect::<Vec<_>>();
    let artists = tracks
        .iter()
        .map(|t| SharedString::from(t.artists.iter().map(|a| a.name.clone()).collect::<Vec<_>>().join(", ")))
        .collect::<Vec<_>>();
    let images = art_paths
        .iter()
        .map(|path| path.as_ref().map_or_else(slint::Image::default, load_image_from_path))
        .collect::<Vec<_>>();

    ui.set_queue_titles(ModelRc::from(Rc::new(VecModel::from(titles))));
    ui.set_queue_artists(ModelRc::from(Rc::new(VecModel::from(artists))));
    ui.set_queue_images(ModelRc::from(Rc::new(VecModel::from(images))));
    ui.set_queue_reorder_enabled(reorder_enabled);
    fetch_missing_queue_art(ui, state, missing);
}

/// Whether `now` is `shown` with its first song gone, which is what a song ending does to
/// the queue. Spotify may add one at the end as it goes.
fn queue_moved_up(shown: &[String], now: &[String]) -> bool {
    // The same list again is a repaint, for a cover that has arrived, say. A list of one
    // song over and over would otherwise pass for itself moved up.
    if shown == now {
        return false;
    }
    match shown.split_first() {
        None => false,
        Some((_, [])) => now.is_empty(),
        Some((_, rest)) => now.len() <= shown.len() && now.starts_with(rest),
    }
}

/// The slide is only worth waiting for where the list is there to show it.
fn queue_slide_shows(ui: &AppWindow) -> bool {
    ui.get_has_track() && ui.get_inspector_tab() == 1 && !ui.get_recent_shown() && !ui.get_mini_mode() && !ui.get_reduce_animations()
}

/// From here until `end_queue_slide`, `queue_sliding` is set: the rows on screen are a
/// song behind the queue, so they aren't replaced and the list takes no clicks.
fn start_queue_slide(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let turn = QUEUE_SLIDES.get().wrapping_add(1);
    QUEUE_SLIDES.set(turn);
    // The rows are one song on already, so an open menu's row is another song.
    ui.invoke_close_side_menu(1);
    ui.set_queue_sliding(true);
    ui.set_queue_advances(ui.get_queue_advances().wrapping_add(1));
    // The list answers when its rows have moved. It isn't always there to answer, so the
    // rows are set after a while whatever happens.
    let ui_weak = ui.as_weak();
    let state = Arc::clone(state);
    slint::Timer::single_shot(Duration::from_millis(600), move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        if QUEUE_SLIDES.get() == turn && ui.get_queue_sliding() {
            // The list never answered, so it has gone, perhaps part way through the slide.
            // What it was doing went with it, and nothing new starts in it while it slides.
            ui.set_queue_busy(false);
            end_queue_slide(&ui, &state);
        }
    });
}

/// The rows have slid up, or nothing will slide them, so the new ones can take their places.
fn end_queue_slide(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    ui.set_queue_sliding(false);
    // If the music has gone meanwhile, the rows went with it and stay gone.
    if ui.get_has_track() {
        repaint_queue_rows(ui, state, false);
    }
}

/// However the queue changed, any thumbnail it lacks gets fetched, then the
/// queue repaints. Each URL is tried once so a failed download can't loop.
fn fetch_missing_queue_art(ui: &AppWindow, state: &Arc<StateMutex<AppState>>, missing: Vec<String>) {
    thread_local! {
        static ATTEMPTED: RefCell<std::collections::HashSet<String>> = RefCell::new(Default::default());
    }
    let urls = ATTEMPTED.with(|attempted| {
        let mut attempted = attempted.borrow_mut();
        missing.into_iter().filter(|url| attempted.insert(url.clone())).collect::<Vec<_>>()
    });
    let Some(handle) = RUNTIME_HANDLE.get().filter(|_| !urls.is_empty()) else {
        return;
    };
    let ui_weak = ui.as_weak();
    let state = Arc::clone(state);
    handle.spawn(async move {
        let mut downloads = tokio::task::JoinSet::new();
        for url in urls {
            downloads.spawn(async move { load_album_art(&url).await.is_ok() });
        }
        let mut fetched_any = false;
        while let Some(result) = downloads.join_next().await {
            fetched_any |= result.unwrap_or(false);
        }
        if fetched_any {
            repaint_queue_on_event_loop(ui_weak, state);
        }
    });
}

fn optimistic_advance_queue(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) -> bool {
    let shuffled = ui.get_shuffle_enabled();
    let next_track = {
        let mut guard = state.lock().unwrap();
        if guard.queue_override_active {
            if guard.queue_override_tracks.is_empty() {
                return false;
            }
            let track = guard.queue_override_tracks.remove(0);
            track
        } else {
            let Some(current_track_uri) = guard.current_track_uri.as_ref() else {
                return false;
            };
            // The first row on screen, if that list is for this song.
            let spotify_next = guard
                .spotify_queue_tracks
                .as_ref()
                .filter(|_| guard.spotify_queue_current_uri.as_ref() == Some(current_track_uri))
                .and_then(|tracks| tracks.first());
            if let Some(next_track) = spotify_next {
                next_track.clone()
            } else {
                // In shuffle the next in the playlist isn't what's coming, so wait to be told.
                if shuffled {
                    return false;
                }
                let tracks = list_as_played(&guard);
                let Some(current_index) = tracks.iter().position(|track| &track.uri == current_track_uri) else {
                    return false;
                };
                let Some(next_track) = tracks.get(current_index.saturating_add(1)).cloned() else {
                    return false;
                };
                next_track
            }
        }
    };

    set_now_playing_from_track(ui, state, &next_track, NowPlayingUpdate::Optimistic);
    begin_fast_playback_refresh(state, Duration::from_secs(4));
    ui.set_queue_summary(queue_summary_text(current_queue_tracks(state).len()).into());
    let reorder_enabled = {
        let guard = state.lock().unwrap();
        guard.local_is_selected()
    };
    apply_queue_rows(ui, state, reorder_enabled);
    true
}

fn optimistic_previous(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) -> bool {
    let previous_track = {
        let mut guard = state.lock().unwrap();
        if guard.playback_clock.displayed_progress_ms() > 3_000 {
            let duration = guard.playback_clock.duration_ms;
            let playing = guard.playback_clock.is_playing;
            guard.playback_clock.sync(0, duration, playing);
            guard.optimistic_playback_until = Some(Instant::now() + Duration::from_secs(2));
            ui.set_progress_ms(0);
            ui.set_elapsed("0:00".into());
            return true;
        }
        let Some(current_track_uri) = guard.current_track_uri.as_ref() else {
            return false;
        };
        let tracks = list_as_played(&guard);
        let Some(current_index) = tracks.iter().position(|track| &track.uri == current_track_uri) else {
            return false;
        };
        if current_index == 0 {
            return false;
        }
        tracks.get(current_index - 1).cloned()
    };
    let Some(previous_track) = previous_track else {
        return false;
    };
    set_now_playing_from_track(ui, state, &previous_track, NowPlayingUpdate::Optimistic);
    begin_fast_playback_refresh(state, Duration::from_secs(4));
    true
}

/// What the title bar says while Spotify asks Spotlight to slow down.
const RATE_LIMITED: &str = "Spotify asked Spotlight to wait";

/// What keeps Spotlight from keeping up with Spotify, after a background check, or "" for
/// nothing. A single miss passes unremarked, since the next check usually works.
fn sync_trouble(result: &Result<()>, misses: &mut u32) -> &'static str {
    let Err(error) = result else {
        *misses = 0;
        return "";
    };
    *misses = misses.saturating_add(1);
    let offline = error
        .chain()
        .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some_and(|error| error.is_connect() || error.is_timeout()));
    if error.downcast_ref::<spotify::RateLimitError>().is_some() || spotify::rate_limit_wait().is_some() {
        RATE_LIMITED
    } else if error.downcast_ref::<auth::SignInExpired>().is_some() {
        "Reconnect Spotify in Settings"
    } else if *misses < 2 {
        ""
    } else if offline {
        "Offline · trying again"
    } else {
        "Reconnecting to Spotify…"
    }
}

/// Puts `trouble` in the title bar, unless it's there already.
fn show_sync_trouble(ui_weak: &slint::Weak<AppWindow>, shown: &mut &'static str, trouble: &'static str) {
    if *shown == trouble {
        return;
    }
    *shown = trouble;
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_sync_trouble(trouble.into());
        }
    });
}

fn begin_fast_playback_refresh(state: &Arc<StateMutex<AppState>>, duration: Duration) {
    let mut guard = state.lock().unwrap();
    guard.fast_playback_refresh_until = Some(Instant::now() + duration);
}

fn pending_track_blocks_observation(
    expected: Option<&str>,
    until: Option<Instant>,
    observed: &str,
    now: Instant,
) -> bool {
    expected.is_some_and(|expected| expected != observed)
        && until.is_some_and(|until| now < until)
}

/// While this PC is playing, librespot knows what is really coming out of the
/// speakers. Spotify's Web API can lag behind or keep reporting an old session,
/// so it never overrides the local player's track.
fn local_player_disagrees(state: &Arc<StateMutex<AppState>>, track_uri: &str) -> bool {
    let guard = state.lock().unwrap();
    local_track_conflict(guard.local_is_active(), guard.latest_local_track_uri.as_deref(), track_uri)
}

fn local_track_conflict(local_active: bool, local_track: Option<&str>, reported: &str) -> bool {
    local_active && local_track.is_some_and(|local| local != reported)
}

fn should_ignore_stale_playback_track(state: &Arc<StateMutex<AppState>>, track_uri: &str) -> bool {
    if local_player_disagrees(state, track_uri) {
        return true;
    }
    let mut guard = state.lock().unwrap();
    if guard.optimistic_track_uri.is_none() {
        return false;
    }
    if pending_track_blocks_observation(
        guard.optimistic_track_uri.as_deref(),
        guard.optimistic_track_until,
        track_uri,
        Instant::now(),
    ) {
        return true;
    }
    guard.optimistic_track_uri = None;
    guard.optimistic_track_until = None;
    false
}

async fn warm_queue_art_and_repaint(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
) {
    let enriched_any = enrich_visible_queue_metadata(
        Arc::clone(&state),
        spotify_api,
        QUEUE_ARTWORK_WARM_LIMIT,
    )
    .await;
    if enriched_any {
        repaint_queue_on_event_loop(ui_weak.clone(), Arc::clone(&state));
    }
    let warmed_any = warm_queue_album_art_cache(Arc::clone(&state), QUEUE_ARTWORK_WARM_LIMIT).await;
    if !warmed_any {
        return;
    }

    repaint_queue_on_event_loop(ui_weak, state);
}

fn repaint_queue_on_event_loop(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            let reorder_enabled = {
                let guard = state.lock().unwrap();
                guard.local_is_selected()
            };
            apply_queue_rows(&ui, &state, reorder_enabled);
        }
    });
}

async fn warm_playlist_art_and_repaint(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
) {
    let image_urls = {
        let guard = state.lock().unwrap();
        if !guard.config.artwork_enabled {
            return;
        }
        guard
            .config
            .library_snapshot
            .playlists
            .iter()
            .filter_map(|playlist| playlist.image_url.clone())
            .filter(|url| cached_album_art_path(url).is_none())
            .take(PLAYLIST_ARTWORK_WARM_LIMIT)
            .collect::<Vec<_>>()
    };

    if image_urls.is_empty() {
        return;
    }

    let mut warmed_any = false;
    for url in image_urls {
        if load_album_art(&url).await.is_ok() {
            warmed_any = true;
        }
        tokio::time::sleep(Duration::from_millis(35)).await;
    }

    if !warmed_any {
        return;
    }

    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            let (playlists, liked_count, artwork_enabled, selected_playlist_uri) = {
                let guard = state.lock().unwrap();
                (
                    guard.config.library_snapshot.playlists.clone(),
                    liked_count(&guard.config.library_snapshot),
                    guard.config.artwork_enabled,
                    guard.selected_playlist_uri.clone(),
                )
            };
            apply_playlist_rows(
                &ui,
                &playlists,
                liked_count,
                artwork_enabled,
                Some(selected_playlist_uri.as_str()),
            );
            append_log(&ui, "Playlist artwork refreshed.");
        }
    });
}

async fn backfill_missing_playlist_image_urls(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    limit: usize,
) -> bool {
    let missing = {
        let guard = state.lock().unwrap();
        if !guard.config.artwork_enabled {
            return false;
        }
        guard
            .config
            .library_snapshot
            .playlists
            .iter()
            .filter(|playlist| playlist.image_url.as_deref().unwrap_or_default().is_empty())
            .filter_map(|playlist| spotify_playlist_id_from_uri(&playlist.uri).map(|id| (playlist.uri.clone(), id)))
            .take(limit)
            .collect::<Vec<_>>()
    };

    if missing.is_empty() {
        return false;
    }

    let mut found = Vec::new();
    for (uri, playlist_id) in missing {
        if let Ok(Some(image_url)) = spotify_api.playlist_image_url(token, &playlist_id).await {
            found.push((uri, image_url));
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    if found.is_empty() {
        return false;
    }

    let mut guard = state.lock().unwrap();
    // By link, as the list may have changed meanwhile.
    for (uri, image_url) in found {
        if let Some(playlist) = guard.config.library_snapshot.playlists.iter_mut().find(|playlist| playlist.uri == uri) {
            playlist.image_url = Some(image_url);
        }
    }
    config::save_config_background(&guard.config);
    true
}

async fn enrich_visible_queue_metadata(
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    limit: usize,
) -> bool {
    let token = state.lock().unwrap().token.clone();
    let tracks_to_enrich = current_queue_tracks(&state)
        .into_iter()
        .take(limit)
        .filter(|track| track.duration_ms <= 0 || track.album.images.is_empty() || track.album.name.is_empty())
        .filter_map(|track| track_id_from_uri(&track.uri).map(|track_id| (track.uri, track_id)))
        .collect::<Vec<_>>();

    let Some(token) = token else {
        return false;
    };

    let track_ids = tracks_to_enrich
        .into_iter()
        .map(|(_, track_id)| track_id)
        .collect::<Vec<_>>();
    let enriched_tracks = spotify_api.tracks(&token, &track_ids).await.unwrap_or_default();

    if enriched_tracks.is_empty() {
        return false;
    }

    let mut guard = state.lock().unwrap();
    for enriched in enriched_tracks {
        update_track_metadata_in_state(&mut guard, enriched);
    }
    true
}

fn update_track_metadata_in_state(guard: &mut AppState, enriched: FullTrack) {
    for track in guard.queue_override_tracks.iter_mut() {
        if track.uri == enriched.uri {
            *track = enriched.clone();
        }
    }

    for tracks in guard.playlist_track_cache.values_mut() {
        for track in tracks.iter_mut() {
            if track.uri == enriched.uri {
                *track = enriched.clone();
            }
        }
    }
}

async fn warm_queue_album_art_cache(state: Arc<StateMutex<AppState>>, limit: usize) -> bool {
    let image_urls = {
        current_queue_tracks(&state)
            .into_iter()
            .take(limit)
            .filter_map(|track| row_art_url(&track).map(str::to_string))
            .filter(|url| cached_album_art_path(url).is_none())
            .collect::<Vec<_>>()
    };

    let mut downloads = tokio::task::JoinSet::new();
    for url in image_urls {
        downloads.spawn(async move { load_album_art(&url).await.is_ok() });
    }
    let mut warmed_any = false;
    while let Some(result) = downloads.join_next().await {
        warmed_any |= result.unwrap_or(false);
    }
    warmed_any
}

fn clear_queue_rows(ui: &AppWindow) {
    if ui.get_queue_busy() {
        return;
    }
    ui.set_queue_titles(ModelRc::from(Rc::new(VecModel::<SharedString>::from(Vec::new()))));
    ui.set_queue_artists(ModelRc::from(Rc::new(VecModel::<SharedString>::from(Vec::new()))));
    ui.set_queue_images(ModelRc::from(Rc::new(VecModel::<slint::Image>::from(Vec::new()))));
    ui.set_queue_reorder_enabled(false);
    QUEUE_PAINTED.with(|painted| *painted.borrow_mut() = None);
}

fn set_now_playing_from_track(
    ui: &AppWindow,
    state: &Arc<StateMutex<AppState>>,
    track: &FullTrack,
    update: NowPlayingUpdate,
) {
    show_playing_from(ui, &state.lock().unwrap());
    let visible_index = {
        let mut guard = state.lock().unwrap();
        let visible_index = guard
            .playlist_track_cache
            .get(&guard.selected_playlist_uri)
            .and_then(|tracks| tracks.iter().position(|candidate| candidate.uri == track.uri));
        guard.current_track_uri = Some(track.uri.clone());
        guard.now_playing = Some(track.clone());
        if guard.parked.as_ref().is_some_and(|parked| parked.track.uri != track.uri) {
            guard.parked = None;
        }
        guard.missing_playback_since = None;
        guard.playback_clock.sync(0, track.duration_ms, true);
        match update {
            NowPlayingUpdate::Optimistic => {
                guard.optimistic_track_uri = Some(track.uri.clone());
                guard.optimistic_track_until = Some(Instant::now() + OPTIMISTIC_TRACK_TTL);
            }
            NowPlayingUpdate::Authoritative => {
                guard.optimistic_track_uri = None;
                guard.optimistic_track_until = None;
                guard.latest_local_track_uri = Some(track.uri.clone());
                if let Some(position) = guard
                    .queue_override_tracks
                    .iter()
                    .position(|queued| queued.uri == track.uri)
                {
                    guard.queue_override_tracks.drain(..=position);
                }
            }
            NowPlayingUpdate::Enrichment => {}
        }
        visible_index
    };
    let _ = visible_index;
    ui.set_current_track_uri(track.uri.clone().into());
    if matches!(update, NowPlayingUpdate::Authoritative) {
        // Authoritative updates come from the local librespot player.
        ui.set_playing_device_name("".into());
        ui.set_active_device_name(ui.get_local_device_name());
        ui.set_device_icon(load_icon("computer.svg"));
    }
    ui.set_is_playing(true);
    ui.set_connection_status("Connected - Playing".into());
    ui.set_track_title(track.name.clone().into());
    show_track_artists(ui, &track.artists);

    ui.set_track_album(track.album.name.clone().into());
    ui.set_track_release_date(track.album.release_date.clone().unwrap_or_default().into());
    ui.set_progress_ms(0);
    ui.set_progress_max_ms(track.duration_ms.max(1));
    ui.set_elapsed("0:00".into());
    ui.set_duration(format_time(track.duration_ms).into());
    set_album_art_if_changed(
        ui,
        state,
        track
            .album
            .images
            .first()
            .and_then(|img| cached_album_art_path(&img.url))
    );
}

fn reset_album_art_to_logo(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    {
        let mut guard = state.lock().unwrap();
        guard.current_album_art_url = None;
        guard.current_album_art_path = None;
        guard.last_album_art_ui_path = None;
    }
    ui.set_album_art(slint::Image::default());
    ui.set_bar_backdrop(slint::Image::default());
}

async fn build_startup_queue_from_playlist(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    playlist_uri: &str,
    track_uri: &str,
) -> Option<Vec<String>> {
    if plays_alone(playlist_uri) {
        return None;
    }

    let cached_tracks = state
        .lock()
        .unwrap()
        .playlist_track_cache
        .get(playlist_uri)
        .cloned()
        .unwrap_or_default();
    if let Some(start_index) = cached_tracks.iter().position(|track| track.uri == track_uri) {
        return Some(
            cached_tracks
                .into_iter()
                .skip(start_index)
                .map(|track| track.uri)
                .collect(),
        );
    }

    let session = current_session(state);
    let fetched_tracks = fetch_list_songs(state, spotify_api, token, session, playlist_uri).await.ok()?;
    let start_index = fetched_tracks.iter().position(|track| track.uri == track_uri)?;
    let queue = fetched_tracks
        .iter()
        .skip(start_index)
        .map(|track| track.uri.clone())
        .collect::<Vec<_>>();

    let mut guard = state.lock().unwrap();
    if guard.selected_playlist_uri == playlist_uri {
        guard.track_uris = fetched_tracks.into_iter().map(|track| track.uri).collect();
    }

    Some(queue)
}

fn current_queue_tracks(state: &Arc<StateMutex<AppState>>) -> Vec<FullTrack> {
    let guard = state.lock().unwrap();
    if guard.queue_override_active {
        return guard.queue_override_tracks.clone();
    }
    if guard.spotify_queue_current_uri.as_deref() == guard.current_track_uri.as_deref() {
        if let Some(tracks) = guard.spotify_queue_tracks.as_ref() {
            return tracks.iter().take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect();
        }
    }
    if guard.current_track_uri.is_none() {
        return Vec::new();
    }
    if let Some(tracks) = guard.spotify_queue_tracks.as_ref().filter(|_| guard.spotify_queue_current_uri.is_none()) {
        return tracks.iter().take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect();
    }
    let Some(current_track_uri) = guard.current_track_uri.as_ref() else {
        return Vec::new();
    };
    // The song has moved on and Spotify hasn't given the new queue yet. The new
    // song is usually in the old queue, so what follows it is what's coming up.
    let last_queue = guard.spotify_queue_tracks.as_deref().unwrap_or_default();
    if let Some(start) = queue_tail_start(last_queue.iter().map(|track| track.uri.as_str()), current_track_uri) {
        return last_queue.iter().skip(start).take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect();
    }
    let tracks = list_as_played(&guard);
    if let Some(start) = queue_tail_start(tracks.iter().map(|track| track.uri.as_str()), current_track_uri) {
        return tracks.iter().skip(start).take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect();
    }
    // Something else started. Hold the old list for the moment the refresh takes
    // rather than flashing "Nothing queued", but never leave it up for long.
    let refresh_due = guard.fast_playback_refresh_until.is_some_and(|until| Instant::now() < until);
    if refresh_due {
        return last_queue.iter().take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect();
    }
    Vec::new()
}

/// Where the songs after `current` start in a queue, if it's in there at all.
fn queue_tail_start<'a>(mut queue: impl Iterator<Item = &'a str>, current: &str) -> Option<usize> {
    queue.position(|uri| uri == current).map(|at| at + 1)
}

fn reserve_spotify_queue_refresh(state: &Arc<StateMutex<AppState>>) -> bool {
    if spotify::rate_limit_wait().is_some() {
        return false;
    }
    let mut guard = state.lock().unwrap();
    // A song change shouldn't wait out the usual gap for its new queue.
    let queue_is_behind = guard.spotify_queue_current_uri != guard.current_track_uri
        && guard.fast_playback_refresh_until.is_some_and(|until| Instant::now() < until);
    let minimum_interval = if queue_is_behind {
        Duration::from_secs(1)
    } else if guard.optimistic_track_uri.is_some() {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(5)
    };
    if guard
        .last_spotify_queue_refresh
        .is_some_and(|last| last.elapsed() < minimum_interval)
    {
        return false;
    }
    // Reserve the slot before starting I/O. A rejected/mismatched response must
    // not cause every fast playback poll to issue another queue request.
    guard.last_spotify_queue_refresh = Some(Instant::now());
    true
}

fn update_spotify_queue(
    state: &Arc<StateMutex<AppState>>,
    session: u64,
    playback: Option<&PlaybackState>,
    queue: crate::models::QueueResponse,
) {
    let playback_uri = playback.and_then(|p| p.item.as_ref()).map(|track| track.uri.as_str());
    let queue_uri = queue.currently_playing.as_ref().map(|track| track.uri.as_str());
    let mut guard = state.lock().unwrap();
    // Asked for the account that has since signed out.
    if ensure_same_session(&guard, session).is_err() {
        return;
    }
    // Next up is where it was left, until something plays. Music on another device takes
    // over, queue and all, even if its queue arrives before its song has cleared the park.
    if guard.parked.is_some() && playback_uri.is_none() {
        return;
    }
    // A queue for a session the local player isn't playing must not replace ours.
    if guard.local_is_active()
        && guard.latest_local_track_uri.is_some()
        && guard.latest_local_track_uri.as_deref() != queue_uri
    {
        return;
    }
    if playback_uri != queue_uri
        || guard
            .optimistic_track_uri
            .as_deref()
            .is_some_and(|expected| Some(expected) != playback_uri)
    {
        return;
    }
    let before = guard.spotify_queue_tracks.as_deref().unwrap_or_default();
    if queue_is_of_the_song_before(guard.spotify_queue_current_uri.as_deref(), before, queue_uri, &queue.queue) {
        file_log("Spotify named the new song with the queue of the one before, so that queue was left out");
        return;
    }
    let just_edited = guard.queue_edited_at.is_some_and(|at| at.elapsed() < QUEUE_EDIT_SETTLE);
    if spotify_queue_replaces_ours(&queue.queue, &guard.queue_override_tracks, just_edited) {
        guard.queue_override_active = false;
    }
    guard.spotify_queue_current_uri = queue_uri.map(str::to_string);
    guard.spotify_queue_tracks = Some(queue.queue);
    guard.last_spotify_queue_refresh = Some(Instant::now());
}

fn starts_with_tracks(tracks: &[FullTrack], start: &[FullTrack]) -> bool {
    tracks.len() >= start.len() && tracks.iter().zip(start).all(|(track, other)| track.uri == other.uri)
}

/// Whether Spotify gives another song the very queue it gave the song before. Going on to the
/// next song takes at least that song off it, so the queue hasn't caught up with music just
/// started. Taken as it is, the old songs would show as Next up, and the next change to Next up
/// would send them to the player behind the new music.
fn queue_is_of_the_song_before(song_before: Option<&str>, queue_before: &[FullTrack], song: Option<&str>, queue: &[FullTrack]) -> bool {
    song_before.is_some() && song_before != song && !queue.is_empty() && queue.len() == queue_before.len() && starts_with_tracks(queue, queue_before)
}

/// Spotify's list is the truth, unless it can't have heard of an edit yet. It only reports the
/// next few songs, so while they match, the longer list this app holds stays on screen.
fn spotify_queue_replaces_ours(spotify: &[FullTrack], ours: &[FullTrack], just_edited: bool) -> bool {
    !just_edited && (spotify.is_empty() || !starts_with_tracks(ours, spotify))
}

/// The list an edit starts from, given the rows on screen. Spotify only reports the next
/// few songs, so more follows them: the list this app holds if the rows are the start of it,
/// otherwise the rest of the playlist. Without that, the edit would end the music after them.
/// In shuffle the rows are enough: the player keeps its own shuffled order behind them, and the
/// playlist's order would replace it.
fn queue_to_edit(shown: &[FullTrack], held: &[FullTrack], playlist: &[FullTrack], shuffled: bool) -> Vec<FullTrack> {
    if starts_with_tracks(held, shown) {
        return held.to_vec();
    }
    if shuffled {
        return shown.to_vec();
    }
    let rest = shown
        .last()
        .and_then(|last| playlist.iter().position(|track| track.uri == last.uri))
        .map_or(&[][..], |at| &playlist[at + 1..]);
    shown.iter().chain(rest).take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect()
}

/// Puts a dragged song where it was dropped. A song can end during a drag, which takes the
/// top rows off the real list, so if the list has moved on from the rows that were dragged
/// the song lands below the same neighbour instead.
fn move_dragged_track(tracks: &mut Vec<FullTrack>, painted: &[String], from: usize, to: usize) {
    let Some(moved) = painted.get(from) else {
        return;
    };
    let unchanged = tracks.len() >= painted.len() && tracks.iter().zip(painted).all(|(track, uri)| &track.uri == uri);
    if unchanged {
        let track = tracks.remove(from);
        tracks.insert(to.min(painted.len() - 1), track);
        return;
    }
    let Some(at) = tracks.iter().position(|track| &track.uri == moved) else {
        return;
    };
    let track = tracks.remove(at);
    let mut others = painted.to_vec();
    others.remove(from);
    let above = others[..to.min(others.len())]
        .iter()
        .rev()
        .find_map(|uri| tracks.iter().position(|track| &track.uri == uri));
    tracks.insert(above.map_or(0, |position| position + 1), track);
}

fn remove_painted_track(tracks: &mut Vec<FullTrack>, painted: &[String], index: usize) {
    let Some(uri) = painted.get(index) else {
        return;
    };
    let at = if tracks.get(index).is_some_and(|track| &track.uri == uri) {
        Some(index)
    } else {
        tracks.iter().position(|track| &track.uri == uri)
    };
    if let Some(at) = at {
        tracks.remove(at);
    }
}

/// A change made by hand to the songs coming up.
struct QueueEdit {
    /// The rows as the change left them. `queue_override_tracks` is these, less the songs
    /// that have played since, until other music replaces it.
    rows: Vec<String>,
    /// The last row before any change. The player keeps the playlist's songs after that one
    /// behind the rows, whatever is done to the rows. Empty if there were no rows or they
    /// were all taken off since, which ends the list: nothing is behind the rows then.
    ended_with: String,
    /// Songs taken out by hand, in this change and those before it.
    taken_out: Vec<String>,
}

impl QueueEdit {
    /// Whether `rows` are what is left of the rows this change made: they go off the front
    /// as they play.
    fn left_these(&self, rows: &[String]) -> bool {
        !rows.is_empty() && self.rows.ends_with(rows)
    }
}

/// Applies a change to the queue as it stands on screen, then shows it and passes it to the
/// player, whose list changes without the song being touched. False if the player didn't take it.
fn edit_queue(
    ui: &AppWindow,
    state: &Arc<StateMutex<AppState>>,
    edit: impl FnOnce(&mut Vec<FullTrack>, &[String]),
) -> bool {
    let shown = current_queue_tracks(state);
    let shuffled = ui.get_shuffle_enabled();
    let (before, after, send_to_player) = {
        let mut guard = state.lock().unwrap();
        let playlist = list_as_played(&guard);
        let held = if guard.queue_override_active { guard.queue_override_tracks.as_slice() } else { &[] };
        let mut tracks = queue_to_edit(&shown, held, playlist, shuffled);
        let before = track_uris(&tracks);
        edit(&mut tracks, &guard.queue_painted_uris);
        let after = track_uris(&tracks);
        // Rows changed before still end where they did before the first change. Emptying
        // them ends the list in the player, so nothing follows them from then on.
        let earlier = guard.queue_edit.take().filter(|earlier| earlier.left_these(&before));
        let (ended_with, mut taken_out) = match earlier {
            Some(earlier) => (earlier.ended_with, earlier.taken_out),
            None => (before.last().cloned().unwrap_or_default(), Vec::new()),
        };
        let ended_with = if after.is_empty() { String::new() } else { ended_with };
        taken_out.extend(before.iter().filter(|uri| !after.contains(uri)).cloned());
        guard.queue_edit = Some(QueueEdit { rows: after.clone(), ended_with, taken_out });
        guard.queue_override_tracks = tracks;
        guard.queue_override_active = true;
        guard.queue_edited_at = Some(Instant::now());
        // Only while this PC is playing: another device's session isn't ours to change.
        (before, after, guard.local_is_active())
    };
    // An edit is never a song ending, though taking out the first row looks like one.
    repaint_queue_rows(ui, state, false);
    note_left_off(ui, state);
    if send_to_player && run_local_player_command(Arc::clone(state), |engine| engine.set_upcoming(before, after)).is_err() {
        show_toast(ui, "Couldn't update the queue", true);
        return false;
    }
    true
}

fn track_uris(tracks: &[FullTrack]) -> Vec<String> {
    tracks.iter().map(|track| track.uri.clone()).collect()
}

fn repaint_queue(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    repaint_queue_rows(ui, state, true);
}

fn repaint_queue_rows(ui: &AppWindow, state: &Arc<StateMutex<AppState>>, may_slide: bool) {
    ui.set_queue_summary(queue_summary_text(current_queue_tracks(state).len()).into());
    let editable = {
        let guard = state.lock().unwrap();
        guard.local_is_selected()
    };
    paint_queue_rows(ui, state, editable, may_slide);
}

fn device_type_badge(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "computer" => "PC",
        "speaker" => "SPK",
        "smartphone" => "PHN",
        "castvideo" | "tv" | "avr" => "TV",
        _ => "DEV",
    }
}

fn device_type_icon(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "computer" => "computer.svg",
        "speaker" => "speaker.svg",
        "smartphone" => "phone.svg",
        "castvideo" | "tv" | "avr" => "tv.svg",
        _ => "device.svg",
    }
}

fn track_id_from_uri(track_uri: &str) -> Option<String> {
    track_uri
        .rsplit(':')
        .next()
        .filter(|segment| !segment.is_empty())
        .map(|segment| segment.to_string())
}

fn spotify_playlist_id_from_uri(uri: &str) -> Option<String> {
    uri.strip_prefix("spotify:playlist:")
        .filter(|id| !id.is_empty())
        .map(|id| id.to_string())
}

fn should_refresh_library_at_startup(state: &Arc<StateMutex<AppState>>) -> bool {
    let guard = state.lock().unwrap();
    let snapshot = &guard.config.library_snapshot;
    let now = config::now_epoch();
    let cache_empty = snapshot.playlists.is_empty() && snapshot.liked_songs.is_empty();
    let stale = snapshot.fetched_at_epoch == 0 || now.saturating_sub(snapshot.fetched_at_epoch) > 21_600;
    let missing_liked_durations = snapshot
        .liked_songs
        .iter()
        .any(|track| track.duration_ms <= 0);
    // Older Spotlight builds rewrite the cache without artwork and album names.
    let missing_liked_details = !snapshot.liked_songs.is_empty()
        && snapshot.liked_songs.iter().all(|track| track.image_url.is_none());
    let needs_repair = missing_liked_durations || missing_liked_details;
    // Spotlight 1.1.0 kept no totals, so whether there's more to load isn't known yet.
    let missing_totals = (snapshot.liked_songs_total == 0 && snapshot.liked_songs.len() >= spotify::SONGS_PER_PART)
        || (snapshot.playlists_total == 0 && snapshot.playlists.len() >= spotify::PLAYLISTS_PER_PART);
    let rate_limited = now < guard.next_allowed_library_refresh_at_epoch && !needs_repair;
    (cache_empty || stale || needs_repair || missing_totals) && !rate_limited
}

/// The session now, for work done straight away rather than after a wait.
fn current_session(state: &StateMutex<AppState>) -> u64 {
    state.lock().unwrap().session
}

fn remember_last_track_uri(state: &Arc<StateMutex<AppState>>, session: u64, track_uri: &str) {
    let mut guard = state.lock().unwrap();
    if ensure_same_session(&guard, session).is_err() {
        return;
    }
    if guard.config.startup_snapshot.last_track_uri.as_deref() == Some(track_uri) {
        return;
    }
    guard.config.startup_snapshot.last_track_uri = Some(track_uri.to_string());
    guard.config.startup_snapshot.last_played_at_epoch = config::now_epoch();
    config::save_config_background(&guard.config);
}

/// Plays a song from search ahead of what's playing, which then carries on where it was: the
/// song goes to the front of the queue and is skipped to. Returns false when nothing is
/// playing, as there's nothing to go back to.
fn play_search_result_next(
    ui: &AppWindow,
    runtime: &Arc<Runtime>,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    index: usize,
) -> bool {
    let track = state.lock().unwrap().playlist_track_cache.get(SEARCH_RESULTS_URI).and_then(|tracks| tracks.get(index)).cloned();
    track.is_some_and(|track| play_song_next(ui, runtime, state, spotify_api, track))
}

/// What `play_search_result_next` does, for any song.
fn play_song_next(
    ui: &AppWindow,
    runtime: &Arc<Runtime>,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    track: FullTrack,
) -> bool {
    music_asked_for();
    let was_paused = !ui.get_is_playing();
    let (has_song, here, elsewhere) = {
        let guard = state.lock().unwrap();
        // A song only on show, like the last one from before a restart, isn't playing or
        // paused part way, so there's nothing to go back to.
        let has_song = guard.current_track_uri.is_some() && (!was_paused || guard.playback_clock.displayed_progress_ms() > 0);
        // Spotify can name this PC as the active device when its player isn't. The song then
        // starts here by itself, below.
        let elsewhere = guard.active_device_id.is_some() && guard.active_device_id != guard.local_device_id;
        (has_song, guard.local_is_active(), elsewhere)
    };
    if !has_song {
        return false;
    }
    if here {
        edit_queue(ui, state, |tracks, _| tracks.insert(0, track));
        if was_paused {
            // Skipping keeps a paused player paused, and a song you pick should play.
            audio_output::set_paused(false);
            ui.set_is_playing(true);
            ui.set_connection_status("Connected - Playing".into());
            let mut guard = state.lock().unwrap();
            guard.optimistic_is_playing = Some(true);
            guard.optimistic_playback_until = Some(Instant::now() + Duration::from_secs(1));
        }
        skip_here(&ui.as_weak(), runtime, state, spotify_api, LocalPlayerAction::NextAndPlay);
        return true;
    }
    if !elsewhere {
        return false;
    }
    // Another device's queue can only be added to, after any songs queued by hand there, and
    // Spotify takes a moment to show it. Skipping before this song is next would play another.
    let track_uri = track.uri;
    let ui_weak = ui.as_weak();
    let state_for_command = Arc::clone(state);
    spawn_device_command(ui.as_weak(), Arc::clone(runtime), Arc::clone(state), spotify_api.clone(), move |api, token, device| async move {
        if let Err(error) = within(REMOTE_COMMAND_LIMIT, api.add_to_queue(&token, device.as_deref(), &track_uri)).await {
            // The device with the music has closed or gone to sleep: the song plays here.
            let Some(gone) = device.filter(|_| device_is_gone(&error)) else { return Err(error) };
            let had_on = state_for_command.lock().unwrap().current_track_uri.clone();
            let name = forget_unanswered_device(&state_for_command, &gone, Some(had_on));
            file_log(&format!("Play from search: {name} didn't answer ({error}), so it starts on this computer"));
            start_here(ui_weak.clone(), Arc::clone(&state_for_command), &Start::songs(vec![track_uri])).await?;
            tell_playing_here(ui_weak, name, error.to_string());
            return Ok(());
        }
        let mut queued_behind_others = false;
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let Ok(queue) = api.queue(&token).await else { continue };
            if queue.queue.first().is_some_and(|next| next.uri == track_uri) {
                api.next(&token, device.as_deref()).await?;
                if was_paused {
                    api.resume(&token, device.as_deref()).await?;
                }
                return Ok(());
            }
            if queue.queue.iter().any(|queued| queued.uri == track_uri) {
                queued_behind_others = true;
                break;
            }
        }
        let message = if queued_behind_others { "Added to the queue, after the songs already in it" } else { "Added to the queue" };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                show_toast(&ui, message, false);
            }
        });
        Ok(())
    });
    true
}

/// Skips to the next song on this PC. What's on screen moves at once; the player is told after.
fn skip_here(
    ui_weak: &slint::Weak<AppWindow>,
    runtime: &Arc<Runtime>,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    action: fn(u64) -> LocalPlayerAction,
) {
    let action = action(audio_output::begin_skip());
    begin_fast_playback_refresh(state, Duration::from_secs(3));
    if let Some(ui) = ui_weak.upgrade() {
        optimistic_advance_queue(&ui, state);
    }
    let ui_weak = ui_weak.clone();
    let state = Arc::clone(state);
    let spotify_api = spotify_api.clone();
    runtime.spawn(async move {
        let result = run_local_player_action_with_recovery(Arc::clone(&state), ui_weak.clone(), spotify_api.clone(), action).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api).await;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if let Err(error) = result {
                    append_log(&ui, &format!("Playback command failed: {error}"));
                }
            }
        });
    });
}

/// A list's songs from the one at `index` on. With `whole`, the ones before it come after the
/// last, so a list started part way in shuffle still plays all of them.
fn songs_from(songs: &[FullTrack], index: usize, whole: bool) -> impl Iterator<Item = &FullTrack> {
    let (before, on) = songs.split_at(index.min(songs.len()));
    on.iter().chain(if whole { before } else { &[] })
}

/// The playing list in the order it was started in.
fn list_as_played(guard: &AppState) -> &[FullTrack] {
    let list = &guard.active_queue_playlist_uri;
    match &guard.played_whole {
        Some((played, songs)) if played == list => songs,
        _ => guard.playlist_track_cache.get(list).map_or(&[], Vec::as_slice),
    }
}

/// What was pressed to play from a list.
#[derive(Clone, Copy, PartialEq)]
enum PlayFrom {
    /// A song in a library list, which the app reopens on.
    Library,
    /// A song anywhere else.
    Elsewhere,
    /// The list's own Play button.
    Whole,
}

/// Plays the list kept in the cache under `list_uri`, starting with the song at `index`. The
/// songs after it follow when autoplay is on, and always when the whole list was asked for. A
/// song in a library list keeps that list as the one to come back to on the next start. A song
/// from search plays alone: nobody wants all the results.
fn play_from_list(
    ui_weak: &slint::Weak<AppWindow>,
    runtime: &Arc<Runtime>,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    list_uri: String,
    index: usize,
    from: PlayFrom,
) {
    music_asked_for();
    // A song from the list that's already playing carries on as it is.
    let starts_list = state.lock().unwrap().active_queue_playlist_uri != list_uri;
    let modes = if starts_list { start_play_modes(ui_weak, state, &list_uri) } else { None };
    let (selected_track, track_start_generation) = {
        let mut guard = state.lock().unwrap();
        let selected_track = guard
            .playlist_track_cache
            .get(&list_uri)
            .and_then(|tracks| tracks.get(index))
            .cloned();
        if selected_track.is_some() {
            guard.track_start_generation = guard.track_start_generation.wrapping_add(1);
        }
        (selected_track, guard.track_start_generation)
    };
    if let Some(selected_track) = selected_track {
        // The displayed metadata and command URI must come from the
        // same immutable row snapshot. `track_uris` can be replaced
        // independently by an async library refresh.
        let track_uri = selected_track.uri.clone();
        remember_last_track_uri(state, current_session(state), &track_uri);
        if from == PlayFrom::Library {
            remember_last_playlist_uri(state, current_session(state), &list_uri);
        }
        let rest_follows = !plays_alone(&list_uri) && (from == PlayFrom::Whole || state.lock().unwrap().config.autoplay_similar);
        {
            let mut guard = state.lock().unwrap();
            let whole = (from == PlayFrom::Whole).then(|| {
                let songs = guard.playlist_track_cache.get(&list_uri).map_or(&[][..], Vec::as_slice);
                (list_uri.clone(), songs_from(songs, index, true).cloned().collect())
            });
            let override_tracks = if rest_follows {
                let songs = guard.playlist_track_cache.get(&list_uri).map_or(&[][..], Vec::as_slice);
                songs_from(songs, index, from == PlayFrom::Whole).skip(1).take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            guard.active_queue_playlist_uri = list_uri.clone();
            guard.played_whole = whole;
            guard.queue_override_tracks = override_tracks;
            guard.queue_override_active = true;
        }
        if let Some(ui) = ui_weak.upgrade() {
            set_now_playing_from_track(&ui, &state, &selected_track, NowPlayingUpdate::Optimistic);
            ui.set_queue_summary(queue_summary_text(current_queue_tracks(&state).len()).into());
            let reorder_enabled = {
                let guard = state.lock().unwrap();
                guard.local_is_selected()
            };
            apply_queue_rows(&ui, &state, reorder_enabled);
        }
        {
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                warm_queue_art_and_repaint(ui_weak, state, spotify_api).await;
            });
        }
        {
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            let selected_track = selected_track.clone();
            let track_uri = track_uri.clone();
            runtime.spawn(async move {
                let needs_enrichment = selected_track.duration_ms <= 0
                    || selected_track.album.images.is_empty()
                    || selected_track.album.name.is_empty();
                if !needs_enrichment {
                    return;
                }
                let token = {
                    let guard = state.lock().unwrap();
                    guard.token.clone()
                };
                let Some(token) = token else {
                    return;
                };
                let Some(track_id) = track_id_from_uri(&track_uri) else {
                    return;
                };
                let Ok(track) = spotify_api.track(&token, &track_id).await else {
                    return;
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        let should_apply = {
                            let guard = state.lock().unwrap();
                            guard.optimistic_track_uri.as_deref() == Some(track.uri.as_str())
                        };
                        if should_apply {
                            set_now_playing_from_track(&ui, &state, &track, NowPlayingUpdate::Enrichment);
                        }
                    }
                });
            });
        }
        if list_uri != LIKED_SONGS_PLAYLIST_URI {
            let mut queue_tracks = if rest_follows {
                let guard = state.lock().unwrap();
                let songs = guard.playlist_track_cache.get(&list_uri).map_or(&[][..], Vec::as_slice);
                songs_from(songs, index, from == PlayFrom::Whole).map(|song| song.uri.clone()).collect()
            } else {
                Vec::new()
            };
            if queue_tracks.is_empty() {
                queue_tracks.push(track_uri.clone());
            }
            spawn_track_start_command(
                ui_weak.clone(),
                Arc::clone(&runtime),
                Arc::clone(&state),
                spotify_api.clone(),
                track_uri.clone(),
                queue_tracks,
                track_start_generation,
                modes.clone(),
            );
        } else {
            let autoplay = state.lock().unwrap().config.autoplay_similar;
            let mut queue_tracks = if autoplay {
                state
                    .lock()
                    .unwrap()
                    .playlist_track_cache
                    .get(LIKED_SONGS_PLAYLIST_URI)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .skip(index)
                    .map(|track| track.uri)
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            if queue_tracks.is_empty() {
                queue_tracks.push(track_uri.clone());
            }
            spawn_track_start_command(
                ui_weak.clone(),
                Arc::clone(&runtime),
                Arc::clone(&state),
                spotify_api.clone(),
                track_uri.clone(),
                queue_tracks,
                track_start_generation,
                modes,
            );
        }
    }
}

/// Shuffle and repeat are for a list. With Autoplay, songs like it carry on once it has run out,
/// and while one of those plays on this computer Spotify takes neither: the press was sent,
/// turned down, and the button flicked on and back off. This says why instead, and returns
/// whether it did. Other devices play by their own rules, which aren't known here.
fn no_modes_for_a_similar_song(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>) -> bool {
    let similar = {
        let guard = state.lock().unwrap();
        guard.parked.is_none()
            && guard.local_is_active()
            && guard.playback_engine.as_ref().is_some_and(|engine| engine.playing_a_similar_song())
    };
    if similar {
        if let Some(ui) = ui_weak.upgrade() {
            show_toast(&ui, "No shuffle or repeat while Autoplay picks the songs", false);
        }
    }
    similar
}

/// The longest crossfade Settings offers.
const MAX_CROSSFADE_SECONDS: u32 = 12;

/// How long the player fades one song into the next. Zero turns it off.
fn set_crossfade(seconds: u32) {
    librespot_playback::player::set_crossfade(Duration::from_secs(seconds.min(MAX_CROSSFADE_SECONDS).into()));
}

fn remember_last_playlist_uri(state: &Arc<StateMutex<AppState>>, session: u64, playlist_uri: &str) {
    let mut guard = state.lock().unwrap();
    if ensure_same_session(&guard, session).is_err() {
        return;
    }
    if guard.config.startup_snapshot.last_playlist_uri.as_deref() == Some(playlist_uri) {
        return;
    }
    guard.config.startup_snapshot.last_playlist_uri = Some(playlist_uri.to_string());
    guard.config.startup_snapshot.last_played_at_epoch = config::now_epoch();
    config::save_config_background(&guard.config);
}

/// A library playlist's songs, from the cache when it has them in full, otherwise fetched and
/// kept there. Index 0 is Liked Songs. Returns the playlist's link with them.
async fn library_playlist_songs(
    playlist_uri: String,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
) -> Result<(String, Vec<FullTrack>)> {
    let session = state.lock().unwrap().session;
    let (cached_tracks, latest_version) = {
        let guard = state.lock().unwrap();
        let latest_version = guard
            .config
            .library_snapshot
            .playlists
            .iter()
            .find(|playlist| playlist.uri == playlist_uri)
            .and_then(|playlist| playlist.snapshot_id.clone());
        // Edited since its songs were fetched, maybe on another device.
        let changed = latest_version
            .as_ref()
            .is_some_and(|latest| guard.playlist_cache_versions.get(&playlist_uri) != Some(latest));
        let cached = guard.playlist_track_cache.get(&playlist_uri).filter(|_| !changed).cloned();
        (cached, latest_version)
    };

    let cached_tracks_are_full = cached_tracks
        .as_ref()
        .is_some_and(|tracks| tracks.iter().any(|track| track.duration_ms > 0 && !track.album.images.is_empty()));

    let tracks = if let Some(cached_tracks) = cached_tracks.filter(|_| cached_tracks_are_full) {
        cached_tracks
    } else {
        let token = current_token(state).await?;
        let tracks = fetch_list_songs(state, spotify_api, &token, session, &playlist_uri).await?;
        if playlist_uri != LIKED_SONGS_PLAYLIST_URI {
            let mut guard = state.lock().unwrap();
            ensure_same_session(&guard, session)?;
            match latest_version {
                Some(version) => guard.playlist_cache_versions.insert(playlist_uri.clone(), version),
                None => guard.playlist_cache_versions.remove(&playlist_uri),
            };
        }
        tracks
    };
    Ok((playlist_uri, tracks))
}

async fn populate_tracks_for_playlist(
    playlist_uri: String,
    generation: u64,
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
) -> Result<()> {
    let (playlist_uri, tracks) = library_playlist_songs(playlist_uri, &state, &spotify_api).await?;
    let playlist_label = if playlist_uri == LIKED_SONGS_PLAYLIST_URI {
        "Liked Songs".to_string()
    } else {
        state
            .lock()
            .unwrap()
            .config
            .library_snapshot
            .playlists
            .iter()
            .find(|item| item.uri == playlist_uri)
            .map(|item| item.name.clone())
            .unwrap_or_else(|| "playlist".to_string())
    };

    let track_uris = tracks.iter().map(|track| track.uri.clone()).collect::<Vec<_>>();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            if state.lock().unwrap().track_view_generation != generation {
                return;
            }
            ui.set_track_view_loading(false);
            ui.set_track_view_trouble("".into());
            {
                // Browsing a playlist must not touch the queue of whatever is
                // currently playing; only starting playback replaces it.
                let mut guard = state.lock().unwrap();
                guard.track_uris = track_uris;
                guard.selected_playlist_uri = playlist_uri.clone();
            }
            // The library may have changed its order while the songs came.
            if let Some(row) = library_row(&state.lock().unwrap(), &playlist_uri) {
                ui.set_selected_playlist_index(row);
            }
            show_tracks(&ui, tracks);
            show_more_to_load(&ui, &state);
            ui.set_track_view_title(playlist_label.clone().into());
            ui.set_selected_liked_song_index(-1);
            show_mix(&ui, &state);
        }
    });

    Ok(())
}

fn spawn_device_command<F, Fut>(
    ui_weak: slint::Weak<AppWindow>,
    runtime: Arc<Runtime>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    f: F,
)
where
    F: FnOnce(spotify::SpotifyApi, TokenStore, Option<String>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<()>> + Send + 'static,
{
    runtime.spawn(async move {
        let token = match current_token(&state).await {
            Ok(token) => token,
            Err(error) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        append_log(&ui, &format!("Playback command failed: {error}"));
                    }
                });
                return;
            }
        };
        let device = state.lock().unwrap().device_id.clone();

        let result = f(spotify_api.clone(), token, device).await;
        if result.is_ok() {
            let _ = refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api).await;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                match result {
                    Ok(()) => {}
                    Err(error) => append_log(&ui, &format!("Playback command failed: {error}")),
                }
            }
        });
    });
}

fn spawn_track_start_command(
    ui_weak: slint::Weak<AppWindow>,
    runtime: Arc<Runtime>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    expected_track_uri: String,
    track_uris: Vec<String>,
    generation: u64,
    modes: Option<Modes>,
) {
    runtime.spawn(async move {
        let start_lock = state.lock().unwrap().track_start_lock.clone();
        let result = {
            let _start_guard = start_lock.lock().await;
            if state.lock().unwrap().track_start_generation != generation {
                return;
            }
            if track_uris.is_empty() {
                Err(anyhow!("no track selected"))
            } else {
                start_on_best_device(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), &Start::songs(track_uris)).await
            }
        };
        if state.lock().unwrap().track_start_generation != generation {
            return;
        }
        if result.is_ok() {
            if let Some(modes) = modes {
                tokio::time::sleep(Duration::from_millis(400)).await;
                apply_play_modes(&state, &spotify_api, &modes).await;
            }
            let mut matched_confirmed_track = false;
            for _ in 0..6 {
                tokio::time::sleep(Duration::from_millis(400)).await;
                if state.lock().unwrap().track_start_generation != generation {
                    return;
                }
                let _ = refresh_playback_only(
                    ui_weak.clone(),
                    Arc::clone(&state),
                    spotify_api.clone(),
                ).await;
                let matched = {
                    let guard = state.lock().unwrap();
                    guard.current_track_uri.as_deref() == Some(expected_track_uri.as_str())
                        && guard.optimistic_track_uri.is_none()
                        && guard.playback_clock.duration_ms > 0
                };
                if matched {
                    matched_confirmed_track = true;
                    break;
                }
            }
            if !matched_confirmed_track {
                {
                    let mut guard = state.lock().unwrap();
                    if guard.track_start_generation == generation
                        && guard.optimistic_track_uri.as_deref() == Some(expected_track_uri.as_str())
                    {
                        guard.optimistic_track_uri = None;
                        guard.optimistic_track_until = None;
                    }
                }
                let _ = refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api.clone()).await;
            }
        } else {
            {
                let mut guard = state.lock().unwrap();
                if guard.track_start_generation == generation
                    && guard.optimistic_track_uri.as_deref() == Some(expected_track_uri.as_str())
                {
                    guard.optimistic_track_uri = None;
                    guard.optimistic_track_until = None;
                }
            }
            let _ = refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api.clone()).await;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if let Err(error) = result {
                    append_log(&ui, &format!("Playback command failed: {error}"));
                }
            }
        });
    });
}

/// Music to start, on whichever device it ends up.
#[derive(Clone, Debug, PartialEq)]
enum Start {
    /// A plain list of songs, from `position_ms` into the first.
    Songs { uris: Vec<String>, position_ms: i32 },
    /// A playlist or album Spotify has, from its start, or shuffled from the song `first`.
    List { uri: String, first: Option<String> },
}

impl Start {
    fn songs(uris: Vec<String>) -> Self {
        Self::Songs { uris, position_ms: 0 }
    }

    /// Through Spotify, which passes it on to `device_id`.
    async fn on_device(&self, spotify_api: &spotify::SpotifyApi, token: &TokenStore, device_id: &str) -> Result<()> {
        match self {
            Self::Songs { uris, position_ms } if *position_ms > 0 => spotify_api.play_tracks_at(token, device_id, uris, *position_ms).await,
            Self::Songs { uris, .. } if uris.len() == 1 => spotify_api.play_track(token, device_id, &uris[0]).await,
            Self::Songs { uris, .. } => spotify_api.play_tracks(token, device_id, uris).await,
            Self::List { uri, first: Some(first) } => spotify_api.play_context_from_track(token, device_id, uri, first).await,
            Self::List { uri, first: None } => spotify_api.play_playlist(token, device_id, uri).await,
        }
    }

    /// Straight to this PC's own player.
    fn here(&self, engine: &playback::PlaybackEngine) -> Result<()> {
        match self {
            Self::Songs { uris, position_ms } => engine.start_songs(uris.clone(), (*position_ms).max(0) as u32, true),
            // A first song is only named to start a shuffled list anywhere in it. The player
            // picks one itself, from the whole list: it may not have the named one to hand yet
            // in a long list, and would then begin at the top every time.
            Self::List { uri, first } => engine.start_list(uri.clone(), first.is_some()),
        }
    }
}

/// When this PC's player was last told to start music, until it says the music plays.
static LOCAL_START_SENT: Mutex<Option<Instant>> = Mutex::new(None);

fn local_start_sent() -> std::sync::MutexGuard<'static, Option<Instant>> {
    LOCAL_START_SENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Notes in the log how long this PC took to begin playing what it was last told to start.
fn note_local_start_played() {
    asked_of_this_player().take();
    let sent = local_start_sent().take();
    if let Some(sent) = sent {
        file_log(&format!("Start: this computer began playing after {} ms", sent.elapsed().as_millis()));
    }
}

/// Music this PC's player was asked for and hasn't begun, kept so it can be asked again of a
/// new player. A player whose connection died while the computer slept, or while it sat idle,
/// takes the command and then stops or stays silent: the song used to be lost with it, and
/// only pressing play again (or reopening the app) got music.
struct AskedOfThisPlayer {
    sent: Instant,
    start: Start,
    /// What had been pressed when it was asked. Anything pressed since, a pause above all,
    /// means it's no longer wanted.
    pressed: (u64, u64, u64),
    /// Asked a second time already. It isn't asked a third.
    again: bool,
}

static ASKED_OF_THIS_PLAYER: Mutex<Option<AskedOfThisPlayer>> = Mutex::new(None);

fn asked_of_this_player() -> std::sync::MutexGuard<'static, Option<AskedOfThisPlayer>> {
    ASKED_OF_THIS_PLAYER.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// How long music asked of this PC's player is still worth asking for again.
const ASK_AGAIN_WITHIN: Duration = Duration::from_secs(30);

fn pressed_now(state: &Arc<StateMutex<AppState>>) -> (u64, u64, u64) {
    let guard = state.lock().unwrap();
    (guard.device_switch_generation, guard.track_start_generation, guard.pressed_generation)
}

/// The music this PC's player was asked for and never began, when it's still wanted: asked
/// once, a moment ago, with nothing pressed since. Taken, so it's asked again only once.
fn start_to_ask_again(state: &Arc<StateMutex<AppState>>, only_sent_at: Option<Instant>) -> Option<Start> {
    let pressed = pressed_now(state);
    let mut asked = asked_of_this_player();
    let wanted = asked.as_ref().is_some_and(|asked| {
        !asked.again
            && asked.sent.elapsed() < ASK_AGAIN_WITHIN
            && asked.pressed == pressed
            && only_sent_at.is_none_or(|sent| sent == asked.sent)
    });
    if !wanted {
        return None;
    }
    asked.take().map(|asked| asked.start)
}

/// Starts this PC's player afresh and asks it again for `start`. Boxed: it is reached from
/// inside `start_here_attempt`, which it calls.
fn ask_this_player_again(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    start: Start,
    why: &'static str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        file_log(&format!("Start: {why}, so its player is started afresh and asked again"));
        *local_start_sent() = None;
        clear_local_playback_engine(&state);
        if let Err(error) = start_here_attempt(ui_weak, state, &start, true).await {
            file_log(&format!("Start: asking again failed ({error})"));
        }
    })
}

/// Starts `start` on this PC's own player, which is started first if it isn't running. The
/// player takes it directly. It used to go to Spotify and come back, which took a request
/// there and back before the song began to load, and couldn't be done at all until Spotify
/// listed this PC as a device, some seconds after Spotlight opens.
async fn start_here(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, start: &Start) -> Result<()> {
    start_here_attempt(ui_weak, state, start, false).await
}

async fn start_here_attempt(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, start: &Start, again: bool) -> Result<()> {
    /// Long enough for a song to load on a slow connection.
    const SHOULD_PLAY_WITHIN: Duration = Duration::from_secs(10);
    let mut retried = false;
    let pressed = pressed_now(&state);
    loop {
        if !local_player_is_running(&state) {
            clear_local_playback_engine(&state);
            ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await?;
        }
        let sent = Instant::now();
        *local_start_sent() = Some(sent);
        // A pause made here is left for the player's output to lift as the new song starts.
        // It drops what the paused song still had waiting, which lifting the pause now would
        // let out for a moment first.
        let result = run_local_player_command(Arc::clone(&state), |engine| start.here(engine));
        // A player that stopped between the check and the command is started again, once.
        if !retried && is_stale_local_player_error(&result) {
            retried = true;
            clear_local_playback_engine(&state);
            continue;
        }
        match &result {
            Ok(()) => {
                // The player takes commands without answering, so one that never plays is
                // said here: it would otherwise show nowhere.
                *asked_of_this_player() = Some(AskedOfThisPlayer { sent, start: start.clone(), pressed, again });
                let (ui_weak, state) = (ui_weak.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    tokio::time::sleep(SHOULD_PLAY_WITHIN).await;
                    let silent = {
                        let mut pending = local_start_sent();
                        let silent = *pending == Some(sent);
                        if silent {
                            *pending = None;
                        }
                        silent
                    };
                    if silent {
                        file_log(&format!("Start: this computer still isn't playing {} s after it was asked", SHOULD_PLAY_WITHIN.as_secs()));
                        // A player that takes commands and plays nothing has lost its
                        // connection without noticing yet.
                        if let Some(start) = start_to_ask_again(&state, Some(sent)) {
                            ask_this_player_again(ui_weak, state, start, "this computer stayed silent").await;
                        }
                    }
                });
            }
            Err(error) => {
                *asked_of_this_player() = None;
                *local_start_sent() = None;
                file_log(&format!("Start: this computer didn't take it ({error})"));
            }
        }
        return result;
    }
}

/// Notes the player bar's shuffle and repeat as the last used, and as the playing list's.
fn remember_play_modes(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let modes = Modes { shuffle: ui.get_shuffle_enabled(), repeat: ui.get_repeat_mode().to_string() };
    let mut guard = state.lock().unwrap();
    let list = guard.active_queue_playlist_uri.clone();
    // A mix is dealt anew each time, so it has no shuffle of its own to remember.
    let list = Some(list.as_str()).filter(|uri| !uri.is_empty() && !plays_alone(uri) && *uri != mix::MIX_URI);
    if guard.config.play_modes.remember(list, modes) {
        config::save_config_background(&guard.config);
    }
}

/// The shuffle and repeat `list_uri` starts with: as it was last left, or as the last list
/// was. The player bar shows them at once, while the music starts.
fn start_play_modes(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, list_uri: &str) -> Option<Modes> {
    if list_uri.is_empty() || plays_alone(list_uri) {
        return None;
    }
    let modes = state.lock().unwrap().config.play_modes.for_list(list_uri).cloned()?;
    if let Some(ui) = ui_weak.upgrade() {
        ui.set_shuffle_enabled(modes.shuffle);
        ui.set_repeat_mode(modes.repeat.clone().into());
    }
    let mut guard = state.lock().unwrap();
    let until = Some(Instant::now() + Duration::from_secs(5));
    guard.optimistic_shuffle_enabled = Some(modes.shuffle);
    guard.optimistic_shuffle_until = until;
    guard.optimistic_repeat_mode = Some(modes.repeat.clone());
    guard.optimistic_repeat_until = until;
    Some(modes)
}

/// Sets shuffle and repeat as `modes` has them, once a list has started. Only what differs is
/// sent: turning shuffle on again would shuffle the order anew.
async fn apply_play_modes(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi, modes: &Modes) {
    let Ok(token) = current_token(state).await else { return };
    // Music started on this PC in its first seconds as a device plays before Spotify can say
    // so. Giving up at the first empty answer left the list without its shuffle and repeat.
    let mut playback = None;
    for wait_ms in [0, 500, 800, 1_200] {
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        match spotify_api.current_playback(&token).await {
            Ok(Some(now)) if now.device.is_some() => {
                playback = Some(now);
                break;
            }
            Ok(_) => {}
            Err(_) => return,
        }
    }
    let Some(playback) = playback else { return };
    let device = playback.device.and_then(|device| device.id);
    if playback.shuffle_state != modes.shuffle {
        let _ = spotify_api.shuffle(&token, device.as_deref(), modes.shuffle).await;
    }
    if playback.repeat_state != modes.repeat {
        let _ = spotify_api.repeat(&token, device.as_deref(), &modes.repeat).await;
    }
}

/// Starts music with `start` on the device new music goes to. Spotify can go on listing a
/// device that has closed, gone to sleep or lost its connection, even as the active one. When
/// a device other than this PC doesn't take the music, it's left out for a while and the music
/// starts here instead, rather than not at all.
async fn start_on_best_device(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    start: &Start,
) -> Result<()> {
    let Some(device_id) = other_device_to_start_on(&state, &spotify_api).await else {
        file_log("Start: on this computer");
        return start_here(ui_weak, state, start).await;
    };
    let token = current_token(&state).await?;
    file_log(&format!("Start: on {}", device_label(&state, &device_id)));
    // What Spotify says of the device as the command goes, to tell new music from what it had
    // on. Asked alongside, so the music isn't held up: an answer from just after still reads
    // right, as new music is then no further in than the time since.
    let sent = Instant::now();
    let (before, started) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(3), spotify_api.current_playback(&token)),
        within(REMOTE_COMMAND_LIMIT, start.on_device(&spotify_api, &token, &device_id)),
    );
    // The song it had on, when Spotify said how things stood.
    let had_on = match &before {
        Ok(Ok(playback)) => Some(
            playback
                .as_ref()
                .filter(|playback| playback.device.as_ref().and_then(|device| device.id.as_deref()) == Some(device_id.as_str()))
                .and_then(|playback| playback.item.as_ref())
                .map(|track| track.uri.clone()),
        ),
        _ => None,
    };
    let before = match before {
        Ok(Ok(playback)) => playback,
        _ => None,
    };
    let error = match started {
        Ok(()) if remote_start_confirmed(&spotify_api, &token, &device_id, before.as_ref(), sent).await => return Ok(()),
        Ok(()) => anyhow!("it took the command but didn't start playing"),
        Err(error) if device_may_be_gone(&error) => error,
        Err(error) => {
            file_log(&format!("Start: failed ({error})"));
            return Err(error);
        }
    };
    let name = forget_unanswered_device(&state, &device_id, had_on);
    file_log(&format!("Start: {name} didn't answer ({error}), so it starts on this computer"));
    let result = start_here(ui_weak.clone(), state, start).await;
    if result.is_ok() {
        tell_playing_here(ui_weak, name, error.to_string());
    }
    result
}

/// Whether `device_id` began the music it was just sent. Spotify can accept a command for a
/// device that has closed or gone to sleep, and nothing ever plays. An answer that can't be
/// read counts as yes: it's no reason to take the music away from the device.
async fn remote_start_confirmed(
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    device_id: &str,
    before: Option<&PlaybackState>,
    sent: Instant,
) -> bool {
    // Speakers can take a few seconds to wake.
    for wait_ms in [400, 600, 1000, 1500, 2500] {
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        match spotify_api.current_playback(token).await {
            Ok(Some(now)) => {
                if remote_start_shows(before, &now, device_id, sent.elapsed().as_millis() as i64) {
                    return true;
                }
            }
            Ok(None) => {}
            Err(_) => return true,
        }
    }
    false
}

/// Whether Spotify's report `now` shows `device_id` playing music begun in the last `since_ms`.
/// A device that has gone can go on being reported as playing what it had on, further and
/// further into the song, so playing alone doesn't show it.
fn remote_start_shows(before: Option<&PlaybackState>, now: &PlaybackState, device_id: &str, since_ms: i64) -> bool {
    let on_device = |playback: &PlaybackState| playback.device.as_ref().and_then(|device| device.id.as_deref()) == Some(device_id);
    if !on_device(now) || !now.is_playing {
        return false;
    }
    // It wasn't playing there before, and is now.
    let Some(before) = before.filter(|before| before.is_playing && on_device(before)) else { return true };
    let song = |playback: &PlaybackState| playback.item.as_ref().map(|track| track.uri.clone());
    if song(before) != song(now) {
        return true;
    }
    // The same song again: it began anew if it's nearer its start than it was, or no further
    // in than the time since.
    let progress = i64::from(now.progress_ms.unwrap_or(0));
    progress < i64::from(before.progress_ms.unwrap_or(0)) || progress <= since_ms + 1_500
}

/// Leaves `device_id` out of new music for a while, and gives its name.
fn forget_unanswered_device(state: &Arc<StateMutex<AppState>>, device_id: &str, had_on: Option<Option<String>>) -> String {
    let mut guard = state.lock().unwrap();
    let name = guard
        .available_device_ids
        .iter()
        .position(|id| id == device_id)
        .and_then(|at| guard.available_device_names.get(at).cloned())
        .unwrap_or_else(|| "The other device".to_string());
    guard.forget_unanswered_device(device_id, had_on);
    name
}

/// True only when a failure says the device itself isn't there: it didn't answer in time, or
/// Spotify doesn't know it. Anything else, like a passing fault at Spotify or a song that
/// can't be queued, says nothing about the device.
fn device_is_gone(error: &anyhow::Error) -> bool {
    if error.downcast_ref::<reqwest::Error>().is_some_and(|error| error.is_timeout()) {
        return true;
    }
    let message = error.to_string().to_ascii_lowercase();
    ["didn't answer in time", "no active device", "device not found"].iter().any(|sign| message.contains(sign))
}

fn tell_playing_here(ui_weak: slint::Weak<AppWindow>, name: String, error: String) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            write_log(&ui, &format!("{name} didn't answer ({error}), so it's playing on this computer"));
            show_toast(&ui, &format!("{name} didn't answer, so it's playing here"), false);
        }
    });
}

/// Play was pressed but the device holding the music didn't answer: the song in the player bar
/// carries on here from where it was, with Next up after it.
async fn play_current_here(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    tried: Option<String>,
    // Where Spotify has the song, when it was just asked. The player bar's own clock has been
    // running since play was pressed, however long the device was waited on.
    paused_at: Option<i32>,
    error: &anyhow::Error,
) -> Result<()> {
    let (gone, track, position) = {
        let guard = state.lock().unwrap();
        let local = guard.local_device_id.clone();
        let mut gone = vec![tried, guard.active_device_id.clone()];
        gone.retain(|id| id.is_some() && *id != local);
        gone.dedup();
        let position = paused_at.unwrap_or_else(|| guard.playback_clock.displayed_progress_ms());
        (gone.into_iter().flatten().collect::<Vec<_>>(), guard.current_track_uri.clone(), position)
    };
    let names = gone.iter().map(|id| forget_unanswered_device(&state, id, Some(track.clone()))).collect::<Vec<_>>();
    let Some(track) = track else {
        return start_current_visible_tracks(state, spotify_api).await;
    };
    let mut uris = vec![track];
    uris.extend(current_queue_tracks(&state).into_iter().map(|track| track.uri));
    let start = Start::Songs { uris, position_ms: position };
    // The devices that didn't answer are left out by now. Another that was last in use still
    // gets the music, as it does for any new music.
    match other_device_to_start_on(&state, &spotify_api).await {
        Some(device_id) => {
            let token = current_token(&state).await?;
            start.on_device(&spotify_api, &token, &device_id).await?;
        }
        None => start_here(ui_weak.clone(), Arc::clone(&state), &start).await?,
    }
    if let Some(name) = names.into_iter().next() {
        tell_playing_here(ui_weak, name, error.to_string());
    }
    Ok(())
}

/// False for the failures that playing somewhere else wouldn't get past: Spotify asking to
/// slow down, a missing permission or Premium.
fn device_may_be_gone(error: &anyhow::Error) -> bool {
    if error.downcast_ref::<spotify::RateLimitError>().is_some() {
        return false;
    }
    let message = error.to_string().to_ascii_lowercase();
    !["premium", "denied", "scope", "not connected", "signed out"].iter().any(|word| message.contains(word))
}

/// The device new music goes to: whatever is current, else the last one in use.
/// `None` means there has never been one, so this PC is the only choice.
fn pick_start_device(active: Option<&String>, last_used: Option<&String>, available: &[String]) -> Option<String> {
    active
        .or_else(|| last_used.filter(|id| available.contains(id)))
        .cloned()
}

/// Songs to send when a queue row is clicked: that row, the rows after it, then
/// whatever follows the last row in the list the queue came from (the panel only
/// shows part of it).
/// In shuffle the rows are in the player's order, so the list's order can have some of them
/// again after the last: those aren't added twice.
///
/// `ended_with` is the last row there was before the rows were changed by hand, if they were.
fn uris_from_queue_click(queue: &[String], index: usize, source: &[String], ended_with: Option<&str>, shuffled: bool) -> Vec<String> {
    let Some(from_queue) = queue.get(index..).filter(|rows| !rows.is_empty()) else {
        return Vec::new();
    };
    let mut uris = from_queue.to_vec();
    if let Some(after_last) = ended_with
        .or(queue.last().map(String::as_str))
        .and_then(|last| source.iter().position(|uri| uri == last))
    {
        let rows = if shuffled { queue.iter().collect::<HashSet<_>>() } else { HashSet::new() };
        uris.extend(source[after_last + 1..].iter().filter(|uri| !rows.contains(uri)).cloned());
    }
    uris
}

/// How long Spotify's last word on what plays where is taken as still true when music is
/// started. The window asks every few seconds while it's in front.
const PLAYBACK_REPORT_FRESH: Duration = Duration::from_secs(5);

/// The other device new music goes to, or `None` when it plays on this PC. Only clicking a
/// device changes where music plays: every way of starting a song goes to the current device.
async fn other_device_to_start_on(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi) -> Option<String> {
    let (mut target, local, own, just_asked) = {
        let guard = state.lock().unwrap();
        // This PC's own player has the music, by its own word, which is newer than anything
        // Spotify has said: for a moment after music starts here Spotify can still report
        // no device, and the next song would go to whichever device was last in use.
        if guard.local_is_active() {
            return None;
        }
        // While Spotify has Spotlight wait, no other device can be told anything, nor asked
        // what it plays. This PC's own player needs neither, so the music starts here rather
        // than not at all.
        if spotify::rate_limit_wait().is_some() {
            file_log("Start: Spotify has asked Spotlight to wait, so other devices can't be reached");
            return None;
        }
        let just_asked = guard.playback_reported_at.is_some_and(|at| at.elapsed() < PLAYBACK_REPORT_FRESH);
        (guard.start_device(), guard.local_device_id.clone(), guard.own_device_id(), just_asked)
    };
    // No device is known to have the music, and none was last in use. Spotify is asked rather
    // than music taken from a phone that began playing a moment ago, unless it was just asked:
    // that question held up every first song after opening by a request there and back.
    if target.is_none() && !just_asked {
        if let Ok(token) = current_token(state).await {
            if let Ok(Ok(Some(playback))) = tokio::time::timeout(Duration::from_secs(3), spotify_api.current_playback(&token)).await {
                let unanswered = state.lock().unwrap().unanswered_devices.clone();
                target = playback
                    .device
                    .filter(|device| device.is_active)
                    .and_then(|device| device.id)
                    .filter(|id| !unanswered.get(id).is_some_and(Unanswered::still_left_out));
            }
        }
    }
    target.filter(|id| Some(id) != local.as_ref() && Some(id) != own.as_ref())
}

fn spawn_start_command(
    ui_weak: slint::Weak<AppWindow>,
    runtime: Arc<Runtime>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    modes: Option<Modes>,
    start: Start,
) {
    runtime.spawn(async move {
        let result = start_on_best_device(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), &start).await;
        if result.is_ok() {
            begin_fast_playback_refresh(&state, Duration::from_secs(4));
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Some(modes) = modes {
                apply_play_modes(&state, &spotify_api, &modes).await;
            }
            let _ = refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api).await;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if let Err(error) = result {
                    append_log(&ui, &format!("Playback command failed: {error}"));
                }
            }
        });
    });
}

async fn refresh_until_local_device_ready(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    resume_on_local_device: bool,
) -> Result<()> {
    for _ in 0..8 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let resumed = refresh_everything(
            ui_weak.clone(),
            Arc::clone(&state),
            spotify_api.clone(),
            false,
            false,
            resume_on_local_device,
        )
        .await?;
        if state.lock().unwrap().local_device_id.is_some() {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    append_log(&ui, "Local Spotify device detected after startup.");
                    if resumed {
                        append_log(&ui, "Started playback on Spotlight PC after startup.");
                    }
                }
            });
            break;
        }
    }

    Ok(())
}

async fn current_token(state: &Arc<StateMutex<AppState>>) -> Result<TokenStore> {
    let read_token = || {
        let guard = state.lock().unwrap();
        guard
            .token
            .clone()
            .map(|token| (token, guard.config.client_id.clone()))
            .ok_or_else(|| anyhow!("not connected to Spotify"))
    };
    let (token, _) = read_token()?;
    if token.expires_at_epoch > config::now_epoch() {
        return Ok(token);
    }

    // Spotify rotates PKCE refresh tokens. If several tasks refreshed at once
    // they would all send the same old refresh token and all but one would
    // fail, so serialise refreshes and re-check after taking the lock.
    static REFRESH_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    let _refresh_guard = REFRESH_LOCK.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    let (token, client_id) = read_token()?;
    if token.expires_at_epoch > config::now_epoch() {
        return Ok(token);
    }
    let refreshed = auth::refresh_token(&client_id, &token.refresh_token).await?;
    {
        let mut guard = state.lock().unwrap();
        // Signing out while the refresh was out mustn't sign back in when it returns.
        if guard.token.as_ref().map(|current| &current.refresh_token) != Some(&token.refresh_token) {
            return Err(anyhow!("not connected to Spotify"));
        }
        guard.token = Some(refreshed.clone());
        guard.config.token = Some(refreshed.clone());
        config::save_config_background(&guard.config);
    }
    Ok(refreshed)
}

fn clear_expired_optimistic_state(state: &Arc<StateMutex<AppState>>) {
    let mut guard = state.lock().unwrap();
    if guard
        .optimistic_track_until
        .is_some_and(|until| Instant::now() >= until)
    {
        guard.optimistic_track_uri = None;
        guard.optimistic_track_until = None;
    }
    if guard
        .optimistic_playback_until
        .is_some_and(|until| Instant::now() >= until)
    {
        guard.optimistic_playback_until = None;
        guard.optimistic_is_playing = None;
    }
    if guard
        .optimistic_shuffle_until
        .is_some_and(|until| Instant::now() >= until)
    {
        guard.optimistic_shuffle_until = None;
        guard.optimistic_shuffle_enabled = None;
    }
    if guard
        .optimistic_repeat_until
        .is_some_and(|until| Instant::now() >= until)
    {
        guard.optimistic_repeat_until = None;
        guard.optimistic_repeat_mode = None;
    }
    if guard
        .fast_playback_refresh_until
        .is_some_and(|until| Instant::now() >= until)
    {
        guard.fast_playback_refresh_until = None;
    }
}

fn should_preserve_missing_playback(state: &Arc<StateMutex<AppState>>) -> bool {
    let mut guard = state.lock().unwrap();
    if guard
        .optimistic_track_until
        .is_some_and(|until| Instant::now() < until)
        && guard.optimistic_track_uri.is_some()
    {
        return true;
    }
    if guard.current_track_uri.is_none() {
        return false;
    }
    let missing_since = *guard.missing_playback_since.get_or_insert_with(Instant::now);
    missing_since.elapsed() < MISSING_PLAYBACK_GRACE
}

fn clear_now_playing(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let had_track = {
        let mut guard = state.lock().unwrap();
        let had_track = guard.current_track_uri.is_some();
        guard.current_track_uri = None;
        guard.now_playing = None;
        guard.parked = None;
        guard.latest_local_track_uri = None;
        guard.missing_playback_since = None;
        guard.playback_clock = PlaybackClock::default();
        guard.optimistic_track_uri = None;
        guard.optimistic_track_until = None;
        guard.current_album_art_url = None;
        guard.current_album_art_path = None;
        guard.last_album_art_ui_path = None;
        had_track
    };
    // Polls keep arriving with nothing playing, and redrawing for each one is wasted.
    if !had_track && !ui.get_is_playing() && ui.get_track_title() == "Nothing playing" && ui.get_progress_ms() == 0 {
        return;
    }
    ui.set_is_playing(false);
    ui.set_current_track_uri("".into());
    ui.set_playing_device_name("".into());
    ui.set_active_device_name("".into());
    ui.set_device_icon(load_icon("device.svg"));
    ui.set_stream_quality("".into());
    ui.set_track_title("Nothing playing".into());
    show_track_artists(ui, &[]);
    ui.set_track_album("".into());
    ui.set_track_release_date("".into());
    ui.set_progress_ms(0);
    ui.set_progress_max_ms(1);
    ui.set_elapsed("0:00".into());
    ui.set_duration("0:00".into());
    reset_album_art_to_logo(ui, state);
}

/// Keeps the song in the player bar when Spotify stops saying anything about it, which it does
/// once music has sat paused for a while, or when the device that had it drops away. Before,
/// the bar and Next up went empty until play was pressed (owner, 2026-12-05). The song is now
/// held the way one left from last time is: paused where it was, with Next up, shuffle and
/// repeat, and play carries on from there on this PC. False when the bar holds no song.
fn park_now_playing(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) -> bool {
    // This PC's own player is playing and says so itself: that is no paused song, whatever
    // Spotify reports or doesn't.
    let playing_here = own_player_is_playing(&state.lock().unwrap());
    if playing_here {
        return false;
    }
    let Some(left_off) = left_off_now(state) else { return false };
    let position = parked_position(left_off.position_ms, left_off.track.duration_ms);
    let title = left_off.track.name.clone();
    {
        let mut guard = state.lock().unwrap();
        guard.playback_clock.sync(position, left_off.track.duration_ms, false);
        guard.queue_override_tracks = left_off.upcoming.clone();
        guard.queue_override_active = true;
        guard.missing_playback_since = None;
        guard.optimistic_track_uri = None;
        guard.optimistic_track_until = None;
        guard.parked = Some(left_off::LeftOff { position_ms: position, ..left_off });
    }
    file_log(&format!("Spotify no longer reports any music. Kept \"{title}\" in the player bar, paused where it was."));
    ui.set_is_playing(false);
    // It is on no device now, and play starts it on this one.
    ui.set_playing_device_name("".into());
    show_progress(ui, position);
    repaint_queue(ui, state);
    now_playing_changed(ui, state);
    true
}

/// Where in the song a kept song is held. One that had played to its end, as the last song
/// does when the music runs out, starts from the top: held at its last moment, play would end
/// it at once.
fn parked_position(position_ms: i32, duration_ms: i32) -> i32 {
    let duration = duration_ms.max(0);
    let position = position_ms.clamp(0, duration);
    if duration > 0 && position >= duration - PARKED_AT_THE_END_MS { 0 } else { position }
}

/// How close to its end a song counts as played to the end, when it is kept.
const PARKED_AT_THE_END_MS: i32 = 1500;

/// Whether this PC's own player is the active device and playing, by its own word.
fn own_player_is_playing(guard: &AppState) -> bool {
    guard.local_is_active() && guard.local_playing
}

/// Whether Spotify's report is about this PC's own player while it is the active device.
fn own_player_is_reported(local_active: bool, own_id: Option<&str>, reported_on: Option<&str>) -> bool {
    local_active && own_id.is_some() && own_id == reported_on
}

fn apply_playback_to_ui(
    ui: &AppWindow,
    state: &Arc<StateMutex<AppState>>,
    playback: Option<PlaybackState>,
    album_art: Option<std::path::PathBuf>,
) {
    let Some(playback) = playback else {
        // Nothing is playing anywhere, so where the music was left stays up, ready to play.
        if state.lock().unwrap().parked.is_some() {
            ui.set_connection_status("Connected".into());
            return;
        }
        // This PC's own player is playing and says so itself. Spotify not knowing of it yet,
        // as in the first seconds after Spotlight opens, is no reason to empty the player bar.
        if own_player_is_playing(&state.lock().unwrap()) {
            return;
        }
        if should_preserve_missing_playback(state) {
            ui.set_connection_status("Connected".into());
            return;
        }
        // Spotify forgets music that has sat paused for a while. The song stays where it was.
        if park_now_playing(ui, state) {
            ui.set_connection_status("Connected".into());
            return;
        }
        clear_now_playing(ui, state);
        ui.set_connection_status("Connected".into());
        ui.set_shuffle_enabled(false);
        ui.set_repeat_mode("off".into());

        let should_clear_queue = {
            let mut guard = state.lock().unwrap();
            if !guard.last_queue_display.is_empty()
                || guard.last_queue_summary != "Queue unavailable until playback starts"
            {
                guard.last_queue_display.clear();
                guard.last_queue_summary = "Queue unavailable until playback starts".to_string();
                true
            } else {
                false
            }
        };
        if should_clear_queue {
            ui.set_queue_summary("Queue unavailable until playback starts".into());
            clear_queue_rows(ui);
        }
        return;
    };

    // This PC's own player is playing and says so itself, as where Spotify reports nothing
    // at all: a report with no song lags behind it, and nothing in it is taken, neither an
    // empty player bar nor its shuffle, repeat and list.
    if playback.item.is_none() {
        let playing_here = own_player_is_playing(&state.lock().unwrap());
        if playing_here {
            return;
        }
    }

    let (suppress_shuffle_state, suppress_repeat_state, suppress_play_state, own_player_has_it) = {
        let guard = state.lock().unwrap();
        let suppress_shuffle = guard
            .optimistic_shuffle_until
            .is_some_and(|until| Instant::now() < until)
            && guard.optimistic_shuffle_enabled != Some(playback.shuffle_state);
        let suppress_repeat = guard
            .optimistic_repeat_until
            .is_some_and(|until| Instant::now() < until)
            && guard.optimistic_repeat_mode.as_deref() != Some(playback.repeat_state.as_str());
        let optimistic_is_playing = if guard
            .optimistic_playback_until
            .is_some_and(|until| Instant::now() < until)
        {
            guard.optimistic_is_playing
        } else {
            None
        };
        // While this PC's own player has the music, playing or paused and where in the song
        // come from the player itself, at once. Spotify's report of the same player is that
        // news come back late, and for a moment after a press it still says the opposite.
        let reported_on = playback.device.as_ref().and_then(|device| device.id.as_deref());
        let own_player_has_it = own_player_is_reported(guard.local_is_active(), guard.own_device_id().as_deref(), reported_on);
        let suppress_play = own_player_has_it
            || optimistic_is_playing
                .map(|expected| expected != playback.is_playing)
                .unwrap_or(false);
        (suppress_shuffle, suppress_repeat, suppress_play, own_player_has_it)
    };

    if !suppress_shuffle_state {
        {
            let mut guard = state.lock().unwrap();
            guard.optimistic_shuffle_enabled = None;
            guard.optimistic_shuffle_until = None;
        }
        ui.set_shuffle_enabled(playback.shuffle_state);
    }
    if !suppress_repeat_state {
        {
            let mut guard = state.lock().unwrap();
            guard.optimistic_repeat_mode = None;
            guard.optimistic_repeat_until = None;
        }
        ui.set_repeat_mode(playback.repeat_state.clone().into());
    }

    if let Some(context_uri) = playback
        .context
        .as_ref()
        .and_then(|context| context.uri.clone())
        .filter(|uri| uri.starts_with("spotify:playlist:"))
    {
        let mut guard = state.lock().unwrap();
        guard.active_queue_playlist_uri = context_uri;
        // Another device plays the list in its own order, not the one it was started in here.
        if !own_player_has_it {
            guard.played_whole = None;
        }
    }

    let Some(track) = playback.item else {
        let parked = state.lock().unwrap().parked.is_some();
        if !parked && !should_preserve_missing_playback(state) {
            // Something that is no song plays on another device, a podcast or an advert, which
            // Spotify reports as playing with no song. That isn't a paused song to keep: play
            // would start the old song here over what is playing there.
            let kept = !playback.is_playing && park_now_playing(ui, state);
            if !kept {
                clear_now_playing(ui, state);
            }
        }
        return;
    };
    {
        // Something is playing, which takes over from where the music was left.
        let mut guard = state.lock().unwrap();
        guard.missing_playback_since = None;
        if guard.parked.take().is_some() {
            // The saved Next up belonged to the parked song. What's playing now brings its own,
            // so ask for that next time rather than waiting out the usual gap.
            guard.queue_override_active = false;
            guard.queue_override_tracks.clear();
            if guard.spotify_queue_current_uri.as_deref() != Some(track.uri.as_str()) {
                guard.last_spotify_queue_refresh = None;
            }
        }
    }
    if local_player_disagrees(state, &track.uri) {
        // Not transient, so don't start fast polling over it.
        return;
    }
    if should_ignore_stale_playback_track(state, &track.uri) {
        begin_fast_playback_refresh(state, Duration::from_secs(2));
        return;
    }

    let track_changed = {
        let mut guard = state.lock().unwrap();
        let changed = guard.current_track_uri.as_deref() != Some(track.uri.as_str());
        guard.optimistic_track_uri = None;
        guard.optimistic_track_until = None;
        guard.current_track_uri = Some(track.uri.clone());
        guard.now_playing = Some(track.clone());
        if !guard.local_is_active() {
            // While local, only librespot's own events set this.
            guard.latest_local_track_uri = Some(track.uri.clone());
        }
        if let Some(position) = guard
            .queue_override_tracks
            .iter()
            .position(|queued| queued.uri == track.uri)
        {
            guard.queue_override_tracks.drain(..=position);
        }
        if !suppress_play_state {
            guard
                .playback_clock
                .sync(playback.progress_ms.unwrap_or_default(), track.duration_ms, playback.is_playing);
        }
        changed
    };

    let album_art_path = album_art.or_else(|| {
        track
            .album
            .images
            .first()
            .and_then(|image| cached_album_art_path(&image.url))
    });
    set_album_art_if_changed(ui, state, album_art_path);
    ui.set_current_track_uri(track.uri.clone().into());
    {
        // Show where audio is coming out when it isn't this PC.
        let local_name = state.lock().unwrap().config.device_name.clone();
        let active_name = playback.device.as_ref().map(|device| device.name.clone()).unwrap_or_default();
        let remote_name = if active_name == local_name { String::new() } else { active_name.clone() };
        if !remote_name.is_empty() {
            // Another device's stream isn't ours to report on.
            ui.set_stream_quality("".into());
        }
        // The icon by the device's name shows what kind it is: phone, speaker, TV or computer.
        let kind = playback.device.as_ref().map(|device| device.device_type.as_str()).unwrap_or_default();
        ui.set_device_icon(load_icon(if remote_name.is_empty() { "computer.svg" } else { device_type_icon(kind) }));
        ui.set_playing_device_name(remote_name.into());
        ui.set_active_device_name(active_name.into());
    }
    ui.set_track_title(track.name.clone().into());
    show_track_artists(ui, &track.artists);

    ui.set_track_album(track.album.name.clone().into());
    ui.set_track_release_date(track.album.release_date.clone().unwrap_or_default().into());
    ui.set_progress_max_ms(track.duration_ms);
    ui.set_duration(format_time(track.duration_ms).into());

    if !suppress_play_state {
        show_progress(ui, playback.progress_ms.unwrap_or_default());
        ui.set_is_playing(playback.is_playing);
        ui.set_connection_status(if playback.is_playing {
            "Connected - Playing".into()
        } else {
            "Connected - Paused".into()
        });
    }

    if track_changed {
        begin_fast_playback_refresh(state, Duration::from_secs(3));
    }

    let queue_strings = build_queue_items(state);
    let summary = queue_summary_text(queue_strings.len());
    let should_update_queue = {
        let mut guard = state.lock().unwrap();
        if guard.last_queue_display != queue_strings || guard.last_queue_summary != summary {
            guard.last_queue_display = queue_strings;
            guard.last_queue_summary = summary.clone();
            true
        } else {
            false
        }
    };
    if should_update_queue {
        ui.set_queue_summary(summary.into());
        let reorder_enabled = {
            let guard = state.lock().unwrap();
            guard.local_is_selected()
        };
        apply_queue_rows(ui, state, reorder_enabled);
    }
}

fn set_album_art_if_changed(
    ui: &AppWindow,
    state: &Arc<StateMutex<AppState>>,
    album_art_path: Option<PathBuf>,
) {
    let should_update = {
        let mut guard = state.lock().unwrap();
        if guard.last_album_art_ui_path != album_art_path {
            guard.last_album_art_ui_path = album_art_path.clone();
            true
        } else {
            false
        }
    };
    if should_update {
        let image = album_art_path
            .as_deref()
            .map(load_full_size_art)
            .unwrap_or_default();
        let theme = AppTheme::get(ui);
        let ambient = album_art_path
            .as_ref()
            .and_then(|_| ambient_color_from_image(&image, theme.get_is_light()))
            .unwrap_or_else(|| theme.get_window_bg());
        theme.set_ambient(ambient);
        let backdrop = album_art_path
            .as_ref()
            .and_then(|_| bar_backdrop_from_image(&image, theme.get_is_light()))
            .unwrap_or_default();
        ui.set_bar_backdrop(backdrop);
        ui.set_album_art(image);
    }
}

/// Learns which account is signed in, once per sign-in, and gives it the plays recorded here
/// before it was known. A failed try is retried a minute later.
async fn learn_account(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi, token: &TokenStore, session: u64) {
    {
        let mut guard = state.lock().unwrap();
        if guard.config.account_id.is_some() || guard.account_asked_at.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
            return;
        }
        guard.account_asked_at = Some(Instant::now());
    }
    let Ok(account_id) = spotify_api.account_id(token).await else { return };
    {
        let mut guard = state.lock().unwrap();
        if ensure_same_session(&guard, session).is_err() || guard.config.account_id.is_some() {
            return;
        }
        guard.config.account_id = Some(account_id.clone());
        config::save_config_background(&guard.config);
    }
    let _ = tokio::task::spawn_blocking(move || history::adopt(&account_id)).await;
}

async fn refresh_playback_only(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
) -> Result<()> {
    let refresh_lock = state.lock().unwrap().playback_refresh_lock.clone();
    let _refresh_guard = refresh_lock.lock().await;
    clear_expired_optimistic_state(&state);
    let session = state.lock().unwrap().session;
    let token = current_token(&state).await?;
    // On its own, so a slow answer doesn't hold up what's playing, under this lock.
    if state.lock().unwrap().config.account_id.is_none() {
        let (state, spotify_api, token) = (Arc::clone(&state), spotify_api.clone(), token.clone());
        tokio::spawn(async move { learn_account(&state, &spotify_api, &token, session).await });
    }

    // Do not collapse a request/parse failure into Spotify's real 204/no-playback
    // state. An error keeps the last confirmed snapshot and the next tick retries.
    let mut playback = spotify_api.current_playback(&token).await?;
    let mut notes = Vec::new();
    let remote_volume = {
        let mut guard = state.lock().unwrap();
        // Signed out while Spotify answered: the answer was about the account that left.
        ensure_same_session(&guard, session)?;
        guard.playback_reported_at = Some(Instant::now());
        // Spotify can go on saying this PC plays after its player stopped being the active
        // device. The player knows best, and nothing can be heard, so it counts as paused.
        let own_id = guard.own_device_id();
        if let Some(playback) = playback.as_mut().filter(|playback| playback.is_playing) {
            let here = own_id.is_some() && playback.device.as_ref().and_then(|device| device.id.clone()) == own_id;
            if here && !guard.local_is_active() {
                playback.is_playing = false;
            }
        }
        let reported_active = playback
            .as_ref()
            .and_then(|p| p.device.as_ref())
            .filter(|d| d.is_active)
            .and_then(|d| d.id.clone());
        let changed = guard.active_device_id != reported_active;
        let is_playing = playback.as_ref().is_some_and(|playback| playback.is_playing);
        if changed {
            let name = match reported_active.as_deref() {
                Some(id) => device_label_in(&guard, id),
                None => "none".to_string(),
            };
            notes.push(format!("Spotify's active device is now: {name} ({})", if is_playing { "playing" } else { "not playing" }));
        }
        // A device left out for not answering is let back in once it shows it's there.
        if let Some(id) = reported_active.as_ref().filter(|_| is_playing) {
            let took_over = changed && guard.active_device_id.is_some();
            let song_now = playback.as_ref().and_then(|playback| playback.item.as_ref()).map(|track| track.uri.as_str());
            if guard.unanswered_devices.get(id).is_some_and(|left_out| left_out.answers_again(song_now, took_over)) {
                guard.unanswered_devices.remove(id);
                notes.push(format!("{} answers again, so new music can go to it", device_label_in(&guard, id)));
            }
        }
        guard.active_device_id = reported_active.clone();
        if let Some(active) = reported_active {
            guard.preferred_device_id = Some(active.clone());
            guard.device_id = Some(active);
        }
        let recently_changed = guard
            .last_volume_change
            .is_some_and(|at| at.elapsed() < Duration::from_secs(3));
        if recently_changed {
            None
        } else if guard.local_volume_is_target() {
            // This PC's volume is the one shown. Spotify's report can still be about the
            // device played on before, like a speaker left at 20%.
            Some(guard.local_volume_percent)
        } else {
            playback
                .as_ref()
                .and_then(|p| p.device.as_ref())
                .filter(|d| d.is_active)
                .and_then(|d| d.volume_percent)
        }
    };
    for note in notes {
        file_log(&note);
    }
    if let Some(volume) = remote_volume {
        let ui_weak = ui_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_volume_percent() != volume {
                    ui.set_volume_percent(volume.clamp(0, 100));
                    ui.set_muted(volume == 0);
                }
            }
        });
    }
    if playback
        .as_ref()
        .and_then(|playback| playback.item.as_ref())
        .is_some_and(|track| local_player_disagrees(&state, &track.uri))
    {
        // Spotify is describing a session we aren't playing: ignore its track,
        // queue and artwork. librespot's events keep the UI correct.
        return Ok(());
    }
    let accepted_track_uri = playback
        .as_ref()
        .and_then(|playback| playback.item.as_ref())
        .map(|track| track.uri.clone())
        .filter(|track_uri| !should_ignore_stale_playback_track(&state, track_uri));
    let art_url = playback
        .as_ref()
        .and_then(|playback| playback.item.as_ref())
        .and_then(|track| track.album.images.first())
        .map(|image| image.url.clone());
    let cached_art = art_url.as_deref().and_then(cached_album_art_path);
    if let (Some(url), Some(path)) = (art_url.as_ref(), cached_art.as_ref()) {
        let mut guard = state.lock().unwrap();
        guard.current_album_art_url = Some(url.clone());
        guard.current_album_art_path = Some(path.clone());
    }

    let playback_for_background = playback.clone();
    let _ = slint::invoke_from_event_loop({
        let ui_weak = ui_weak.clone();
        let state = Arc::clone(&state);
        move || {
            // Signing out can come first, while this waits its turn.
            if state.lock().unwrap().session != session {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                apply_playback_to_ui(&ui, &state, playback, cached_art);
            }
        }
    });
    drop(_refresh_guard);

    if let Some(track_uri) = accepted_track_uri {
        remember_last_track_uri(&state, session, &track_uri);
    }
    if let Some(context_uri) = playback_for_background
        .as_ref()
        .and_then(|playback| playback.context.as_ref())
        .and_then(|context| context.uri.clone())
        .filter(|uri| uri.starts_with("spotify:playlist:"))
    {
        remember_last_playlist_uri(&state, session, &context_uri);
    }

    if reserve_spotify_queue_refresh(&state) {
        let queue_state = Arc::clone(&state);
        let queue_ui = ui_weak.clone();
        let queue_api = spotify_api.clone();
        let queue_token = token.clone();
        let queue_playback = playback_for_background.clone();
        tokio::spawn(async move {
            if let Ok(queue) = queue_api.queue(&queue_token).await {
                update_spotify_queue(&queue_state, session, queue_playback.as_ref(), queue);
                repaint_queue_on_event_loop(queue_ui, queue_state);
            }
        });
    }

    if let (Some(track_uri), Some(url)) = (
        playback_for_background
            .as_ref()
            .and_then(|playback| playback.item.as_ref())
            .map(|track| track.uri.clone()),
        art_url,
    ) {
        let should_download = {
            let mut guard = state.lock().unwrap();
            if guard.current_album_art_url.as_deref() == Some(url.as_str()) {
                false
            } else {
                guard.current_album_art_url = Some(url.clone());
                guard.current_album_art_path = None;
                true
            }
        };
        if should_download {
            let art_state = Arc::clone(&state);
            let art_ui = ui_weak;
            tokio::spawn(async move {
                match load_album_art(&url).await {
                    Ok(path) => {
                        let still_current = {
                            let mut guard = art_state.lock().unwrap();
                            let matches = guard.current_track_uri.as_deref() == Some(track_uri.as_str())
                                && guard.current_album_art_url.as_deref() == Some(url.as_str());
                            if matches {
                                guard.current_album_art_path = Some(path.clone());
                            }
                            matches
                        };
                        if still_current {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = art_ui.upgrade() {
                                    set_album_art_if_changed(&ui, &art_state, Some(path));
                                }
                            });
                        }
                    }
                    Err(_) => {
                        let mut guard = art_state.lock().unwrap();
                        if guard.current_album_art_url.as_deref() == Some(url.as_str())
                            && guard.current_album_art_path.is_none()
                        {
                            guard.current_album_art_url = None;
                        }
                    }
                }
            });
        }
    }

    Ok(())
}

/// Which of Spotify's `devices` is this PC's player: the one with its id. A player that was
/// closed or restarted can stay in Spotify's list a while under the same name, and going by
/// the name alone could pick that one, which never answers. The name is only gone by when
/// there's no player to ask, or Spotify lists it under another id than its own.
fn local_device_in(devices: &[models::Device], own_id: Option<&str>, name: &str) -> Option<String> {
    let listed = |id: &str| devices.iter().any(|device| device.id.as_deref() == Some(id));
    match own_id {
        Some(own) if listed(own) => Some(own.to_string()),
        _ => devices.iter().find(|device| device.name == name).and_then(|device| device.id.clone()),
    }
}

/// Leaves out of `devices` what is left of a player this PC had before: listed under this
/// PC's name beside its player, with another id, and not the device playing. It showed as a
/// second "this PC" in the list, and picking it sent the music to nothing.
fn without_this_pcs_old_players(mut devices: Vec<models::Device>, local_id: Option<&str>, own_id: Option<&str>, name: &str) -> Vec<models::Device> {
    if local_id.is_some() && local_id == own_id {
        devices.retain(|device| device.name != name || device.id.as_deref() == local_id || device.is_active);
    }
    devices
}

async fn refresh_everything(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    include_library: bool,
    log_refresh: bool,
    resume_on_local_device: bool,
) -> Result<bool> {
    clear_expired_optimistic_state(&state);
    let session = {
        let guard = state.lock().unwrap();
        if guard.token.is_none() {
            return Ok(false);
        }
        guard.session
    };
    let token = current_token(&state).await?;
    learn_account(&state, &spotify_api, &token, session).await;
    // Spotify may have just asked to wait, maybe over the account question above. Asking
    // sooner only makes the wait longer, so the rest waits for the next regular check.
    if spotify::rate_limit_wait().is_some() {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_connection_status("Connected - refresh delayed".into());
            }
        });
        return Err(anyhow!("waiting, as Spotify asked"));
    }

    let devices = match spotify_api.devices(&token).await {
        Ok(devices) => devices,
        Err(error) => {
            let message = error.to_string();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_connection_status("Connected - refresh delayed".into());
                    append_log(&ui, &format!("Spotify device refresh failed: {message}"));
                }
            });
            return Err(error);
        }
    };
    let device_name = state.lock().unwrap().config.device_name.clone();
    let preferred_device_id = state.lock().unwrap().preferred_device_id.clone();
    let own_device_id = state.lock().unwrap().own_device_id();
    let local_device_id = local_device_in(&devices, own_device_id.as_deref(), &device_name);
    let devices = without_this_pcs_old_players(devices, local_device_id.as_deref(), own_device_id.as_deref(), &device_name);
    let active_device_id = devices.iter().find(|d| d.is_active).and_then(|d| d.id.clone());
    // Control whatever is actually playing. Only when nothing is active do we
    // fall back to the user's pick, then this PC.
    let selected_device_id = active_device_id
        .clone()
        .or_else(|| {
            preferred_device_id.and_then(|preferred| {
                devices
                    .iter()
                    .find(|d| d.id.as_deref() == Some(preferred.as_str()))
                    .and_then(|d| d.id.clone())
            })
        })
        .or_else(|| local_device_id.clone());
    let mut ordered_devices = devices;
    if let Some(selected_id) = selected_device_id.as_deref() {
        ordered_devices.sort_by_key(|device| {
            if device.id.as_deref() == Some(selected_id) {
                0
            } else {
                1
            }
        });
    } else {
        ordered_devices.sort_by_key(|device| if device.is_active { 0 } else { 1 });
    }
    let device_summary = ordered_devices
        .iter()
        .map(|d| format!("{}{}", d.name, if d.is_active { " (active)" } else { "" }))
        .collect::<Vec<_>>()
        .join(", ");
    let device_display_strings = ordered_devices
        .iter()
        .map(|d| {
            let marker = if d.name == device_name {
                "[PC]"
            } else if d.is_active {
                "[ON]"
            } else {
                "[DV]"
            };
            let volume = d
                .volume_percent
                .map(|value| format!(" - {}%", value))
                .unwrap_or_default();
            format!("{marker} {}{}", d.name, volume)
        })
        .collect::<Vec<_>>();
    let device_ids = ordered_devices
        .iter()
        .map(|d| d.id.clone().unwrap_or_default())
        .collect::<Vec<_>>();
    let device_names = ordered_devices.iter().map(|d| d.name.clone()).collect::<Vec<_>>();
    let shown_devices = ordered_devices.iter().map(|d| (d.id.clone().unwrap_or_default(), d.name.clone())).collect::<Vec<_>>();
    {
        let mut guard = state.lock().unwrap();
        // These are the devices of the account before, if it signed out meanwhile.
        if ensure_same_session(&guard, session).is_err() {
            return Ok(false);
        }
        guard.local_device_id = local_device_id.clone();
        guard.active_device_id = active_device_id;
        guard.device_id = selected_device_id;
        guard.available_device_ids = device_ids.clone();
        guard.available_device_names = device_names;
    }

    let mut liked_full_tracks: Option<Vec<FullTrack>> = None;
    // How much of Liked Songs and of the playlists there is, as far as this refresh found.
    let mut liked_loaded: Option<Loaded> = None;
    let mut playlists_found: Option<(usize, usize)> = None;
    let mut asked_at_revision = 0;
    let (playlist_uris, playlist_track_hrefs, playlist_track_counts, liked_uris, liked_table_columns, snapshot) = if include_library {
        let now = config::now_epoch();
        let refresh_gate = {
            let mut guard = state.lock().unwrap();
            if guard.library_refresh_in_flight == Some(guard.session) {
                Some(Err::<(), String>("Library refresh already in progress.".to_string()))
            } else if now < guard.next_allowed_library_refresh_at_epoch {
                let wait_secs = guard.next_allowed_library_refresh_at_epoch.saturating_sub(now);
                Some(Err::<(), String>(format!("Library refresh cooling down for another {}s.", wait_secs)))
            } else {
                guard.library_refresh_in_flight = Some(session);
                None
            }
        };

        if let Some(Err(message)) = refresh_gate {
            let _ = slint::invoke_from_event_loop({
                let ui_weak = ui_weak.clone();
                move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        append_log(&ui, &message);
                    }
                }
            });
                (None, None, None, None, None, None)
        } else {
            let (playlists_asked, liked_wanted) = {
                let guard = state.lock().unwrap();
                asked_at_revision = guard.playlists_revision;
                (guard.config.library_snapshot.playlists_wanted.max(spotify::PLAYLISTS_PER_PART), songs_wanted(&guard, LIKED_SONGS_PLAYLIST_URI))
            };
            let playlists = match spotify_api.playlists(&token, 0, playlists_asked).await {
                Ok(part) => {
                    playlists_found = Some((part.total, playlists_asked));
                    Some(part.items)
                }
                Err(error) => {
                    let retry_after = error.downcast_ref::<spotify::RateLimitError>().map(|e| e.retry_after_secs);
                    if let Some(retry_after) = retry_after {
                        let mut guard = state.lock().unwrap();
                        let until = config::now_epoch().saturating_add(retry_after);
                        guard.next_allowed_library_refresh_at_epoch = until;
                        guard.config.library_snapshot.next_allowed_refresh_at_epoch = until;
                        config::save_config_background(&guard.config);
                    }
                    let _ = slint::invoke_from_event_loop({
                        let ui_weak = ui_weak.clone();
                        let message = format!("Playlist refresh failed: {error}");
                        move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                append_log(&ui, &message);
                            }
                        }
                    });
                    None
                }
            };
            // Spotify just asked to wait, so asking it for more now would only stretch the wait.
            let liked = match spotify::rate_limit_wait() {
                Some(_) => Err(anyhow!("waiting, as Spotify asked")),
                None => spotify_api.liked_songs(&token, 0, liked_wanted).await,
            };
            let liked = match liked {
                Ok(part) => {
                    liked_loaded = Some(Loaded { total: part.total, wanted: liked_wanted, more_from: part.more_from, stamp: 0 });
                    Some(part.items)
                }
                Err(error) => {
                    let retry_after = error.downcast_ref::<spotify::RateLimitError>().map(|e| e.retry_after_secs);
                    if let Some(retry_after) = retry_after {
                        let mut guard = state.lock().unwrap();
                        let until = config::now_epoch().saturating_add(retry_after);
                        guard.next_allowed_library_refresh_at_epoch = until;
                        guard.config.library_snapshot.next_allowed_refresh_at_epoch = until;
                        config::save_config_background(&guard.config);
                    }
                    let _ = slint::invoke_from_event_loop({
                        let ui_weak = ui_weak.clone();
                        let message = format!("Liked songs refresh failed: {error}");
                        move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                append_log(&ui, &message);
                            }
                        }
                    });
                    None
                }
            };

            {
                let mut guard = state.lock().unwrap();
                if guard.library_refresh_in_flight == Some(session) {
                    guard.library_refresh_in_flight = None;
                }
            }
            liked_full_tracks = liked.clone();

            let playlist_uris = playlists.as_ref().map(|playlists| {
                playlists.iter().map(|item| item.uri.clone()).collect::<Vec<_>>()
            });
            let playlist_track_hrefs = playlists.as_ref().map(|playlists| {
                playlists.iter().map(|item| item.tracks.href.clone()).collect::<Vec<_>>()
            });
            let playlist_track_counts = playlists.as_ref().map(|playlists| {
                playlists.iter().map(|item| item.tracks.total).collect::<Vec<_>>()
            });
            let liked_uris = liked.as_ref().map(|liked| {
                liked.iter().map(|track| track.uri.clone()).collect::<Vec<_>>()
            });
            let liked_table_columns = liked.clone();
            let snapshot = if let (Some(playlists), Some(liked)) = (playlists.as_ref(), liked.as_ref()) {
                Some((
                    playlists.iter().map(cached_playlist).collect::<Vec<_>>(),
                    liked
                        .iter()
                        // The rest loads again when asked for, which keeps the settings file small.
                        .take(spotify::SONGS_PER_PART)
                        .map(|track| CachedLikedSong {
                            name: track.name.clone(),
                            artists: track.artists.iter().map(|artist| artist.name.clone()).collect::<Vec<_>>(),
                            uri: track.uri.clone(),
                            duration_ms: track.duration_ms,
                            album: track.album.name.clone(),
                            image_url: track.album.images.last().map(|image| image.url.clone()),
                        })
                        .collect::<Vec<_>>(),
                    config::now_epoch(),
                ))
            } else {
                None
            };
            (playlist_uris, playlist_track_hrefs, playlist_track_counts, liked_uris, liked_table_columns, snapshot)
        }
    } else {
        (None, None, None, None, None, None)
    };

    {
        let mut guard = state.lock().unwrap();
        // Signed out while the library was loading: it belongs to the account that left.
        if ensure_same_session(&guard, session).is_err() {
            return Ok(false);
        }
        // What was fetched goes in below, with the sidebar; the wait starts now.
        if let Some((_, _, fetched_at_epoch)) = snapshot.as_ref() {
            guard.config.library_snapshot.fetched_at_epoch = *fetched_at_epoch;
            guard.config.library_snapshot.next_allowed_refresh_at_epoch = fetched_at_epoch.saturating_add(120);
            guard.next_allowed_library_refresh_at_epoch = guard.config.library_snapshot.next_allowed_refresh_at_epoch;
        }
    }

    // Library/device pagination is intentionally outside the playback lock so a
    // manual refresh cannot starve the now-playing poller.
    let refresh_lock = state.lock().unwrap().playback_refresh_lock.clone();
    let refresh_guard = refresh_lock.lock().await;
    // Spotify asked to wait just now, maybe for the library above. The regular check asks
    // again once it may.
    let playback = match spotify::rate_limit_wait() {
        Some(_) => Err(anyhow!("waiting, as Spotify asked")),
        None => spotify_api.current_playback(&token).await,
    };
    let (playback, playback_refresh_error) = match playback {
        Ok(playback) => (playback, None),
        Err(error) => (None, Some(error.to_string())),
    };
    if playback_refresh_error.is_none() && reserve_spotify_queue_refresh(&state) {
        // On its own, as in the quick refresh, so a slow queue doesn't hold up what's playing
        // or the next refresh, which waits for this one's lock.
        let (queue_state, queue_ui, queue_api) = (Arc::clone(&state), ui_weak.clone(), spotify_api.clone());
        let (queue_token, queue_playback) = (token.clone(), playback.clone());
        tokio::spawn(async move {
            if let Ok(queue) = queue_api.queue(&queue_token).await {
                update_spotify_queue(&queue_state, session, queue_playback.as_ref(), queue);
                repaint_queue_on_event_loop(queue_ui, queue_state);
            }
        });
    }
    if ensure_same_session(&state.lock().unwrap(), session).is_err() {
        return Ok(false);
    }
    if playback_refresh_error.is_none() && !resume_on_local_device {
        if let Some(track_uri) = playback
            .as_ref()
            .and_then(|playback| playback.item.as_ref())
            .map(|track| track.uri.clone())
            .filter(|track_uri| !should_ignore_stale_playback_track(&state, track_uri))
        {
            remember_last_track_uri(&state, session, &track_uri);
        }
        if let Some(context_uri) = playback
            .as_ref()
            .and_then(|playback| playback.context.as_ref())
            .and_then(|context| context.uri.clone())
            .filter(|uri| uri.starts_with("spotify:playlist:"))
        {
            remember_last_playlist_uri(&state, session, &context_uri);
        }
    }
    let cached_first_liked_uri = {
        let guard = state.lock().unwrap();
        guard.track_uris.first().cloned()
    };
    let cached_first_playlist_uri = {
        let guard = state.lock().unwrap();
        guard.playlist_uris.first().cloned()
    };
    let remembered_last_track_uri = state.lock().unwrap().config.startup_snapshot.last_track_uri.clone();
    let remembered_last_playlist_uri = state.lock().unwrap().config.startup_snapshot.last_playlist_uri.clone();
    let first_liked_uri = liked_uris
        .as_ref()
        .and_then(|tracks| tracks.first().cloned())
        .or(cached_first_liked_uri);
    let first_playlist_uri = playlist_uris
        .as_ref()
        .and_then(|playlists| playlists.first().cloned())
        .or(cached_first_playlist_uri);
    let should_resume_on_local = resume_on_local_device
        && playback_refresh_error.is_none()
        && playback.as_ref().and_then(|p| p.item.as_ref()).is_some()
        && state.lock().unwrap().local_device_id.is_some();
    let mut resumed_on_local = false;
    if should_resume_on_local {
        let device_id = state.lock().unwrap().local_device_id.clone();
        if let Some(device_id) = device_id {
            if spotify_api.transfer(&token, &device_id, true).await.is_ok() {
                resumed_on_local = true;
            }
        }
    }
    let mut started_fallback_playback = false;
    let mut fallback_started_track = None;
    if resume_on_local_device
        && playback_refresh_error.is_none()
        && !resumed_on_local
        && playback.as_ref().and_then(|p| p.item.as_ref()).is_none()
    {
        let device_id = state.lock().unwrap().local_device_id.clone();
        if let Some(device_id) = device_id {
            let remembered_track_uri = remembered_last_track_uri.or(first_liked_uri);
            let remembered_playlist_uri = remembered_last_playlist_uri.or(first_playlist_uri);
            if let Some(track_uri) = remembered_track_uri {
                let remembered_context_uri = remembered_playlist_uri
                    .as_deref()
                    .filter(|uri| uri.starts_with("spotify:playlist:"));
                let queue_from_playlist = if let Some(playlist_uri) = remembered_context_uri {
                    build_startup_queue_from_playlist(&state, &spotify_api, &token, playlist_uri, &track_uri).await
                } else {
                    None
                };
                {
                    let started = if let Some(context_uri) = remembered_context_uri {
                        if spotify_api
                            .play_context_from_track(&token, &device_id, context_uri, &track_uri)
                            .await
                            .is_ok()
                        {
                            true
                        } else if let Some(track_uris) = queue_from_playlist {
                            spotify_api.play_tracks(&token, &device_id, &track_uris).await.is_ok()
                        } else {
                            spotify_api.play_playlist(&token, &device_id, context_uri).await.is_ok()
                        }
                    } else {
                        spotify_api.play_track(&token, &device_id, &track_uri).await.is_ok()
                    };
                    if started {
                        remember_last_track_uri(&state, session, &track_uri);
                        if let Some(context_uri) = remembered_playlist_uri {
                            remember_last_playlist_uri(&state, session, &context_uri);
                        }
                        if let Some(track_id) = track_id_from_uri(&track_uri) {
                            fallback_started_track = spotify_api.track(&token, &track_id).await.ok();
                        }
                        started_fallback_playback = true;
                    }
                }
            } else if let Some(context_uri) = remembered_playlist_uri {
                if spotify_api.play_playlist(&token, &device_id, &context_uri).await.is_ok() {
                    remember_last_playlist_uri(&state, session, &context_uri);
                    started_fallback_playback = true;
                }
            }
        }
    }
    let album_art = playback
        .as_ref()
        .and_then(|p| p.item.as_ref())
        .or(fallback_started_track.as_ref())
        .and_then(|track| track.album.images.first())
        .and_then(|image| cached_album_art_path(&image.url));
    let warm_ui_weak = ui_weak.clone();
    let warm_state = Arc::clone(&state);
    // Dropped once the library below is in, or isn't going in.
    let (library_in, library_in_wait) = tokio::sync::oneshot::channel::<()>();
    let _ = slint::invoke_from_event_loop(move || {
        let _library_in = library_in;
        // Signing out can come first, while this waits its turn.
        if state.lock().unwrap().session != session {
            return;
        }
        if let Some(ui) = ui_weak.upgrade() {
            // More liked songs loaded meanwhile are kept: this refresh asked for less.
            let liked_superseded = {
                let guard = state.lock().unwrap();
                liked_loaded.is_some_and(|fresh| guard.loaded.get(LIKED_SONGS_PLAYLIST_URI).is_some_and(|now| now.wanted > fresh.wanted))
            };
            let liked_uris = liked_uris.filter(|_| !liked_superseded);
            let liked_table_columns = liked_table_columns.filter(|_| !liked_superseded);
            let mut library_moved = false;
            {
                let mut guard = state.lock().unwrap();
                // Rows index into the track cache, so whenever fresh liked songs are
                // shown the cache must update too, even if the playlist fetch failed.
                if let Some(liked_uris) = liked_uris.as_ref() {
                    if guard.selected_playlist_uri == LIKED_SONGS_PLAYLIST_URI {
                        guard.track_uris = liked_uris.clone();
                    }
                    if let Some(liked_tracks) = liked_full_tracks.clone() {
                        guard
                            .playlist_track_cache
                            .insert(LIKED_SONGS_PLAYLIST_URI.to_string(), liked_tracks);
                    }
                    if let Some(loaded) = liked_loaded {
                        mark_loaded(&mut guard, LIKED_SONGS_PLAYLIST_URI, loaded);
                    }
                }
                // Replaced only when both fetches succeed. The sidebar draws from the snapshot
                // and a click goes by these lists, so they change here together, just before
                // the rows are drawn again, unless a "Load more" or a new playlist changed them
                // since this refresh asked.
                if let Some((playlist_snapshot, liked_snapshot, _)) = snapshot {
                    if let (Some(playlist_uris), Some(playlist_track_hrefs), Some(playlist_track_counts), true) =
                        (playlist_uris, playlist_track_hrefs, playlist_track_counts, guard.playlists_revision == asked_at_revision)
                    {
                        guard.playlists_revision = asked_at_revision.wrapping_add(1);
                        library_moved = guard.playlist_uris != playlist_uris;
                        guard.playlist_uris = playlist_uris;
                        guard.playlist_track_hrefs = playlist_track_hrefs;
                        guard.playlist_track_counts = playlist_track_counts;
                        guard.config.library_snapshot.playlists = playlist_snapshot;
                        if let Some((total, asked)) = playlists_found {
                            guard.config.library_snapshot.playlists_total = total;
                            guard.config.library_snapshot.playlists_wanted = asked;
                        }
                    }
                    guard.config.library_snapshot.liked_songs = liked_snapshot;
                    if let Some(loaded) = liked_loaded {
                        guard.config.library_snapshot.liked_songs_total = loaded.total;
                    }
                    config::save_config_background(&guard.config);
                }
            }
            if library_moved {
                ui.invoke_close_library_menu();
                ui.set_search_highlight(-1);
                // The page open goes by its row in the library, which may be another one now.
                // The history knows it by its link, also while it loads and when it couldn't.
                let open = TRAIL.with(|trail| match &trail.borrow().here {
                    Some(Place::List(uri)) => Some(uri.clone()),
                    _ => None,
                });
                if let Some(uri) = open.filter(|_| ui.get_selected_playlist_index() > 0) {
                    let row = library_row(&state.lock().unwrap(), &uri);
                    if let Some(row) = row {
                        ui.set_selected_playlist_index(row);
                    } else {
                        // It's no longer in the library. What is open over it stays.
                        TRAIL.with(|trail| trail.borrow_mut().forget(&Place::List(uri)));
                        let (settings, lyrics, stage) = (ui.get_show_settings(), ui.get_lyrics_open(), ui.get_stage_open());
                        ui.invoke_open_home();
                        ui.set_show_settings(settings);
                        ui.set_lyrics_open(lyrics);
                        ui.set_stage_open(stage);
                    }
                }
            }
            {
                let (playlists, liked_count, artwork_enabled, selected_playlist_uri) = {
                    let guard = state.lock().unwrap();
                    (
                        guard.config.library_snapshot.playlists.clone(),
                        liked_count(&guard.config.library_snapshot),
                        guard.config.artwork_enabled,
                        guard.selected_playlist_uri.clone(),
                    )
                };
                apply_playlist_rows(
                    &ui,
                    &playlists,
                    liked_count,
                    artwork_enabled,
                    Some(selected_playlist_uri.as_str()),
                );
                let more = more_playlists(&state.lock().unwrap().config.library_snapshot);
                ui.set_more_playlists(more);
            }
            if state.lock().unwrap().selected_playlist_uri == LIKED_SONGS_PLAYLIST_URI && !ui.get_show_home() {
                if let Some(liked_tracks) = liked_table_columns {
                    refresh_tracks_in_place(&ui, liked_tracks);
                    show_more_to_load(&ui, &state);
                }
            }
            let should_update_devices = {
                let mut guard = state.lock().unwrap();
                guard.shown_devices = shown_devices;
                if guard.last_device_display != device_display_strings {
                    guard.last_device_display = device_display_strings.clone();
                    true
                } else {
                    false
                }
            };
            if should_update_devices {
                apply_device_rows(&ui, &ordered_devices, &device_name);
            }
            let device_ready = state.lock().unwrap().local_device_id.is_some();
            ui.set_player_status(if device_ready { "Local player ready".into() } else { "Waiting for local player".into() });
            if log_refresh {
                let device_log = if device_summary.is_empty() {
                    "Spotify devices: none".to_string()
                } else {
                    format!("Spotify devices: {device_summary}")
                };
                append_log(&ui, &device_log);
            }

            if let Some(error) = playback_refresh_error {
                ui.set_connection_status("Connected - playback sync delayed".into());
                if log_refresh {
                    append_log(&ui, &format!("Playback refresh failed: {error}"));
                }
            } else if let Some(track) = fallback_started_track {
                set_now_playing_from_track(&ui, &state, &track, NowPlayingUpdate::Optimistic);
                if let Some(album_art) = album_art.as_ref() {
                    set_album_art_if_changed(&ui, &state, Some(album_art.clone()));
                }
                begin_fast_playback_refresh(&state, Duration::from_secs(5));
            } else {
                apply_playback_to_ui(&ui, &state, playback, album_art);
            }
            if log_refresh {
                append_log(&ui, "State refreshed.");
            }
        }
    });
    drop(refresh_guard);

    if include_library {
        // Covers found now go into the fresh list, not one about to be replaced.
        let _ = library_in_wait.await;
        let _ = backfill_missing_playlist_image_urls(
            &warm_state,
            &spotify_api,
            &token,
            PLAYLIST_ARTWORK_WARM_LIMIT,
        )
        .await;
        warm_playlist_art_and_repaint(warm_ui_weak.clone(), Arc::clone(&warm_state)).await;
    }
    if spotlight_window_is_foreground() {
        warm_queue_art_and_repaint(warm_ui_weak, warm_state, spotify_api).await;
    }

    Ok(resumed_on_local || started_fallback_playback)
}

fn album_art_cache_dir() -> Result<PathBuf> {
    if let Some(path) = ALBUM_ART_CACHE_DIR.get() {
        return Ok(path.clone());
    }
    let path = config::config_dir()?.join("album-art");
    let _ = ALBUM_ART_CACHE_DIR.set(path.clone());
    Ok(path)
}

/// The covers saved on disk: when each was fetched, its size and where it is.
fn album_art_files() -> Vec<(std::time::SystemTime, u64, PathBuf)> {
    let Ok(entries) = album_art_cache_dir().and_then(|dir| Ok(std::fs::read_dir(dir)?)) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let metadata = entry.metadata().ok()?;
            metadata.is_file().then(|| (metadata.modified().unwrap_or(std::time::UNIX_EPOCH), metadata.len(), entry.path()))
        })
        .collect()
}

/// Works out, off the UI thread, how much the saved covers take, first deleting them if asked,
/// and shows it in Settings.
fn show_cover_cache_size(ui_weak: slint::Weak<AppWindow>, clear_first: bool) {
    let _ = std::thread::Builder::new().name("spotlight-cover-cache".to_string()).spawn(move || {
        if clear_first {
            // One being written or read just now stays. It's fetched again when it's next needed.
            for (_, _, path) in album_art_files() {
                let _ = std::fs::remove_file(path);
            }
        }
        let bytes: u64 = album_art_files().iter().map(|(_, size, _)| size).sum();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_cover_cache_note(cover_cache_note(bytes).into());
                ui.set_cover_cache_clearable(bytes > 0);
                if clear_first {
                    show_toast(&ui, "Saved covers cleared", false);
                }
            }
        });
    });
}

fn cover_cache_note(bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    match bytes {
        0 => "None saved yet. Album covers are kept on this PC, so they show at once.".to_string(),
        _ if bytes < MB => "Less than 1 MB of album covers, kept so they show at once.".to_string(),
        _ => format!("{} MB of album covers, kept so they show at once.", (bytes + MB / 2) / MB),
    }
}

/// Where the player keeps the songs played, one file each, in folders librespot makes itself.
fn song_cache_dir() -> Result<PathBuf> {
    Ok(config::config_dir()?.join("saved-songs"))
}

/// The songs kept on disk: how many and how much they take.
fn song_cache_usage(folder: &std::path::Path) -> (u64, u64) {
    let mut count = 0;
    let mut bytes = 0;
    let mut folders = vec![folder.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else { continue };
            if metadata.is_dir() {
                folders.push(entry.path());
            } else if metadata.is_file() {
                count += 1;
                bytes += metadata.len();
            }
        }
    }
    (count, bytes)
}

/// Works out, off the UI thread, how many songs are kept and how much they take, first
/// deleting them if asked, and shows it in Settings. `quiet` leaves out the toast, for when
/// turning the setting off clears them.
fn show_song_cache_size(ui_weak: slint::Weak<AppWindow>, clear_first: bool, quiet: bool) {
    let _ = std::thread::Builder::new().name("spotlight-song-cache".to_string()).spawn(move || {
        let Ok(folder) = song_cache_dir() else { return };
        let mut cleared = false;
        if clear_first && folder.exists() {
            // The song playing may be read from here. Windows lets it go all the same, and
            // the player keeps reading what it opened.
            cleared = song_cache_usage(&folder).0 > 0;
            let _ = std::fs::remove_dir_all(&folder);
        }
        let (count, bytes) = song_cache_usage(&folder);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_song_cache_note(song_cache_note(count, bytes, ui.get_song_cache_gb().max(0) as u64).into());
                ui.set_song_cache_clearable(count > 0);
                if cleared && !quiet {
                    show_toast(&ui, "Saved songs cleared", false);
                }
            }
        });
    });
}

fn song_cache_note(count: u64, bytes: u64, limit_gb: u64) -> String {
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * MB;
    let songs = if count == 1 { "1 song".to_string() } else { format!("{count} songs") };
    let size = if bytes < GB {
        format!("{} MB", ((bytes + MB / 2) / MB).max(1))
    } else {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    };
    match (count, limit_gb) {
        (0, 0) => "Nothing saved. Each song is fetched from Spotify as it plays.".to_string(),
        (0, _) => "None saved yet. Songs are kept as you play them.".to_string(),
        (_, 0) => format!("{songs} ({size}) still saved."),
        _ => format!("{songs}, {size} of {limit_gb} GB. The ones played longest ago make room."),
    }
}

/// Keeps the covers on disk from growing for ever: past 250 MB, the ones fetched longest ago
/// go until it's 200 MB. One still in use is simply fetched again.
fn trim_album_art_cache() {
    const LIMIT: u64 = 250 * 1024 * 1024;
    const TRIMMED_TO: u64 = 200 * 1024 * 1024;
    let mut files = album_art_files();
    let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
    if total <= LIMIT {
        return;
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, size, path) in files {
        if total <= TRIMMED_TO {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= size;
        }
    }
}

async fn load_album_art(url: &str) -> Result<std::path::PathBuf> {
    let cache_dir = tokio::task::spawn_blocking(|| -> Result<PathBuf> {
        let cache_dir = album_art_cache_dir()?;
        std::fs::create_dir_all(&cache_dir)?;
        Ok(cache_dir)
    })
    .await??;
    use sha2::Digest;
    let extension = album_art_extension(url);
    let filename = format!("{:x}.{}", sha2::Sha256::digest(url.as_bytes()), extension);
    let path = cache_dir.join(filename);

    if !path.exists() {
        let bytes = ALBUM_ART_CLIENT
            .get_or_init(|| {
                reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(4))
                    .timeout(Duration::from_secs(10))
                    .pool_idle_timeout(Duration::from_secs(30))
                    .build()
                    .expect("valid artwork HTTP client configuration")
            })
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        let write_path = path.clone();
        // Written aside first so an interrupted download can't leave a broken cover.
        tokio::task::spawn_blocking(move || {
            let partial = write_path.with_extension("partial");
            std::fs::write(&partial, &bytes)?;
            std::fs::rename(&partial, &write_path)
        })
        .await??;
    }

    Ok(path)
}

fn album_art_extension(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .path_segments()
                .and_then(|mut segments| segments.next_back().map(|s| s.to_string()))
        })
        .and_then(|name| name.rsplit('.').next().map(|ext| ext.to_ascii_lowercase()))
        .filter(|ext| matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp"))
        .unwrap_or_else(|| "jpg".to_string())
}

fn cached_album_art_path(url: &str) -> Option<std::path::PathBuf> {
    use sha2::Digest;
    let cache_dir = album_art_cache_dir().ok()?;
    let filename = format!("{:x}.{}", sha2::Sha256::digest(url.as_bytes()), album_art_extension(url));
    let path = cache_dir.join(filename);
    if path.exists() {
        Some(path)
    } else {
        None
    }
}

fn load_image_from_path(path: &std::path::PathBuf) -> slint::Image {
    ALBUM_ART_IMAGES.with(|cached| {
        if let Some(image) = cached.borrow().get(path).cloned() {
            return image;
        }
        let image = slint::Image::load_from_path(path)
            .ok()
            .or_else(|| decode_by_content(path))
            .unwrap_or_else(load_spotlight_logo);
        let mut cached = cached.borrow_mut();
        if cached.len() >= MAX_DECODED_ALBUM_ART_IMAGES {
            cached.clear();
        }
        cached.insert(path.clone(), image.clone());
        image
    })
}

/// Art that fills a large area. Not kept here once nothing shows it: holding on
/// would keep a megabyte or two for every song played this session.
fn load_full_size_art(path: &std::path::Path) -> slint::Image {
    slint::Image::load_from_path(path)
        .ok()
        .or_else(|| decode_by_content(path))
        .unwrap_or_else(load_spotlight_logo)
}

/// Spotify's playlist covers are usually 640px and every one is on screen at once,
/// so decoding them at the size they're drawn is what keeps the sidebar small.
///
/// Shrinking a 640px cover takes about 7 ms, which for 30 playlists held up the first frame by
/// a fifth of a second. So the small copy is saved beside the cover and read back next time,
/// which takes about half a millisecond.
fn load_playlist_cover(path: &std::path::PathBuf, scale_factor: f32) -> slint::Image {
    PLAYLIST_COVERS.with(|cached| {
        if let Some(image) = cached.borrow().get(path).cloned() {
            return image;
        }
        let size = (PLAYLIST_COVER_PX * scale_factor).round() as u32;
        let small_copy = path.with_file_name(format!(
            "{}.sidebar-{size}.png",
            path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default()
        ));
        let saved = std::fs::read(&small_copy)
            .ok()
            .and_then(|bytes| image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).ok())
            .map(|decoded| decoded.into_rgba8())
            .filter(|rgba| rgba.width() == size && rgba.height() == size);
        let rgba = saved.or_else(|| {
            let decoded = image::load_from_memory(&std::fs::read(path).ok()?).ok()?;
            // Same crop as the `image-fit: cover` these are drawn with.
            let rgba = decoded.resize_to_fill(size, size, image::imageops::FilterType::Triangle).into_rgba8();
            save_small_cover(small_copy, rgba.clone());
            Some(rgba)
        });
        let image = rgba
            .map(|rgba| {
                let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
                slint::Image::from_rgba8(buffer)
            })
            .unwrap_or_else(|| load_image_from_path(path));
        cached.borrow_mut().insert(path.clone(), image.clone());
        image
    })
}

/// Written off the UI thread, under another name first so a half-written copy is never read.
/// It lives with the covers, so clearing or trimming them takes it too.
fn save_small_cover(path: PathBuf, rgba: image::RgbaImage) {
    let Some(handle) = RUNTIME_HANDLE.get() else { return };
    handle.spawn_blocking(move || {
        let part = path.with_extension("png.part");
        let saved = rgba.save_with_format(&part, image::ImageFormat::Png).is_ok() && std::fs::rename(&part, &path).is_ok();
        if !saved {
            let _ = std::fs::remove_file(&part);
        }
    });
}

/// The cached file's extension comes from its URL, which can be wrong (Spotify
/// sends WebP from extensionless URLs), so go by what the bytes actually are.
fn decode_by_content(path: &std::path::Path) -> Option<slint::Image> {
    let rgba = image::load_from_memory(&std::fs::read(path).ok()?).ok()?.into_rgba8();
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
    Some(slint::Image::from_rgba8(buffer))
}

fn load_spotlight_logo() -> slint::Image {
    SPOTLIGHT_LOGO_IMAGE.with(|cached| {
        if let Some(image) = cached.borrow().as_ref().cloned() {
            return image;
        }
        // A vector, so it's drawn sharp at whatever size it's shown. The 1024 px PNG
        // turned jagged at title bar size and held 4 MB once decoded.
        let image = embedded_asset_path("spotlight-mark.svg")
            .and_then(|path| slint::Image::load_from_path(&path).ok())
            .unwrap_or_default();
        *cached.borrow_mut() = Some(image.clone());
        image
    })
}

/// Home's rows of cards fade into the page where they run on past an edge. Slint can't fade
/// what it draws, so app.slint lays the page's own colours over the cards through these:
/// solid at the edge (the left one, or the right), clear further in, eased at both ends so
/// neither shows as a line. The outer eighth stays solid, as the cards are cut a little
/// inside the edge. Top to bottom they run through the page's colours as the window draws
/// them. They're coloured here, not with Slint's `colorize`: on some graphics drivers (this
/// PC's AMD one among them) a texture tinted that way comes out with holes, and the cards
/// showed through.
fn update_edge_fades(ui: &AppWindow) {
    let tint = ui.get_page_tint();
    let base = AppTheme::get(ui).get_window_bg();
    ui.set_edge_fade_left(edge_fade(true, tint, base));
    ui.set_edge_fade_right(edge_fade(false, tint, base));
}

fn edge_fade(solid_on_left: bool, tint: Color, base: Color) -> slint::Image {
    const WIDTH: u32 = 64;
    const HEIGHT: u32 = 128;
    const SOLID: f32 = 0.125;
    let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(WIDTH, HEIGHT);
    for (y, line) in pixels.make_mut_slice().chunks_mut(WIDTH as usize).enumerate() {
        // As app.slint lays the base over the tint: none of it at the top, three quarters
        // of it 45% of the way down, and all of it from 90%.
        let down = (y as f32 + 0.5) / HEIGHT as f32;
        let over = if down < 0.45 { 0.75 * down / 0.45 } else { (0.75 + 0.25 * (down - 0.45) / 0.45).min(1.0) };
        let mix = |from: u8, to: u8| (from as f32 + (to as f32 - from as f32) * over).round() as u8;
        let (r, g, b) = (mix(tint.red(), base.red()), mix(tint.green(), base.green()), mix(tint.blue(), base.blue()));
        for (x, pixel) in line.iter_mut().enumerate() {
            let along = (x as f32 + 0.5) / WIDTH as f32;
            let inward = if solid_on_left { along } else { 1.0 - along };
            let inward = ((inward - SOLID) / (1.0 - SOLID)).clamp(0.0, 1.0);
            let clear = inward * inward * (3.0 - 2.0 * inward);
            *pixel = slint::Rgba8Pixel { r, g, b, a: ((1.0 - clear) * 255.0).round() as u8 };
        }
    }
    slint::Image::from_rgba8(pixels)
}

fn load_icon(name: &str) -> slint::Image {
    STATIC_ICON_IMAGES.with(|cached| {
        if let Some(image) = cached.borrow().get(name).cloned() {
            return image;
        }
        let image = embedded_asset_path(name)
            .and_then(|path| slint::Image::load_from_path(&path).ok())
            .unwrap_or_default();
        cached.borrow_mut().insert(name.to_string(), image.clone());
        image
    })
}

macro_rules! embedded_icon {
    ($name:literal) => {
        ($name, include_bytes!(concat!("../assets/icons/", $name)).as_slice())
    };
}

/// The installer ships only the exe, so assets live inside it and are unpacked
/// to the app data folder for Slint to load by path.
fn embedded_asset_path(name: &str) -> Option<PathBuf> {
    let assets: [(&str, &[u8]); 41] = [
        ("spotlight-mark.svg", include_bytes!("../assets/spotlight-mark.svg").as_slice()),
        embedded_icon!("computer.svg"),
        embedded_icon!("device.svg"),
        embedded_icon!("liked-songs.svg"),
        embedded_icon!("next.svg"),
        embedded_icon!("pause.svg"),
        embedded_icon!("phone.svg"),
        embedded_icon!("play.svg"),
        embedded_icon!("playlist.svg"),
        embedded_icon!("previous.svg"),
        embedded_icon!("queue.svg"),
        embedded_icon!("refresh.svg"),
        embedded_icon!("repeat.svg"),
        embedded_icon!("search.svg"),
        embedded_icon!("settings.svg"),
        embedded_icon!("shuffle.svg"),
        embedded_icon!("speaker.svg"),
        embedded_icon!("spinner.svg"),
        embedded_icon!("tv.svg"),
        embedded_icon!("volume.svg"),
        embedded_icon!("volume-low.svg"),
        embedded_icon!("volume-mute.svg"),
        embedded_icon!("repeat-one.svg"),
        embedded_icon!("fullscreen.svg"),
        embedded_icon!("plus.svg"),
        embedded_icon!("lyrics.svg"),
        embedded_icon!("mini-player.svg"),
        embedded_icon!("home.svg"),
        embedded_icon!("sidebar.svg"),
        embedded_icon!("heart.svg"),
        embedded_icon!("heart-filled.svg"),
        embedded_icon!("add.svg"),
        embedded_icon!("back.svg"),
        embedded_icon!("close.svg"),
        embedded_icon!("clock.svg"),
        embedded_icon!("page-general.svg"),
        embedded_icon!("page-playback.svg"),
        embedded_icon!("page-appearance.svg"),
        embedded_icon!("page-shortcuts.svg"),
        embedded_icon!("page-account.svg"),
        embedded_icon!("page-developer.svg"),
    ];
    let bytes = assets.iter().find(|(asset, _)| *asset == name)?.1;
    let dir = config::config_dir().ok()?.join("assets");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(name);
    // Rewrite when the build's copy differs, so updated icons take effect.
    if std::fs::read(&path).ok().as_deref() != Some(bytes) {
        std::fs::write(&path, bytes).ok()?;
    }
    Some(path)
}

/// Plays or pauses, whichever was asked for, on whatever holds the music. It's asked for by
/// name, not as "the other one": Spotify's word on what's playing lags, so a toggle could pause
/// a song that had only just started when play was pressed.
async fn set_playing(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    want_playing: bool,
) -> Result<()> {
    let (use_local, device, local, own_id, has_bar_song) = {
        let guard = state.lock().unwrap();
        let own_id = guard.playback_engine.as_ref().map(|engine| engine.session().device_id().to_string());
        (guard.local_is_active(), guard.device_id.clone(), guard.local_device_id.clone(), own_id, guard.current_track_uri.is_some())
    };
    if use_local {
        let action = if want_playing { LocalPlayerAction::Play } else { LocalPlayerAction::Pause };
        return run_local_player_action_with_recovery(state, ui_weak, spotify_api, action).await;
    }
    let token = current_token(&state).await?;
    let playback = spotify_api.current_playback(&token).await?;
    // The device that holds the music, which is the one to tell.
    let holder = playback.as_ref().and_then(|playback| playback.device.as_ref()).and_then(|device| device.id.clone());
    // Spotify names this PC, whose player isn't the active device: nothing holds the music.
    let held_here = holder.is_some() && (holder == local || holder == own_id);
    let is_playing = !held_here && playback.as_ref().is_some_and(|playback| playback.is_playing);
    // Where the player bar's song is, if that's the song Spotify has.
    let paused_at = {
        let guard = state.lock().unwrap();
        playback
            .as_ref()
            .filter(|playback| playback.item.as_ref().map(|track| &track.uri) == guard.current_track_uri.as_ref())
            .and_then(|playback| playback.progress_ms)
    };
    if !want_playing {
        if !is_playing {
            return Ok(());
        }
        return spotify_api.pause(&token, holder.as_deref().or(device.as_deref())).await;
    }
    if is_playing {
        return Ok(());
    }
    if let Some(holder) = holder.filter(|_| !held_here) {
        // Another device has it, paused. One that was closed or has gone to sleep stays in
        // Spotify's list a while, and may even take the command, yet never plays.
        file_log(&format!("Play: resuming on {}", device_label(&state, &holder)));
        {
            // The bar goes on showing play while the device is given its time to answer.
            let mut guard = state.lock().unwrap();
            guard.optimistic_is_playing = Some(true);
            guard.optimistic_playback_until = Some(Instant::now() + REMOTE_COMMAND_LIMIT + Duration::from_secs(4));
        }
        let failure = match within(REMOTE_COMMAND_LIMIT, spotify_api.resume(&token, Some(holder.as_str()))).await {
            Ok(()) if remote_resumed(&spotify_api, &token, &holder).await => return Ok(()),
            Ok(()) => anyhow!("it took the command but didn't start playing"),
            Err(error) if device_may_be_gone(&error) => error,
            Err(error) => return Err(error),
        };
        return play_current_here(ui_weak, state, spotify_api, Some(holder), paused_at, &failure).await;
    }
    // Nothing else holds the music, so it plays here. This PC's player isn't the active
    // device, so it has to be told what to play: it can't resume what it doesn't hold.
    if has_bar_song {
        file_log("Play: nothing else holds the music, so the song in the player bar starts here");
        return play_current_here(ui_weak, state, spotify_api, None, paused_at, &anyhow!("no device holds the music")).await;
    }
    let nothing_queued = || anyhow!("nothing is currently queued to resume; start a playlist or liked song first");
    match device {
        // Nothing in the player bar either: ask Spotify to resume the last session here.
        Some(device_id) => spotify_api.transfer(&token, &device_id, true).await.map_err(|_| nothing_queued()),
        None => Err(nothing_queued()),
    }
}

/// How long a command to another device may take. Spotify waits on the device, and one that
/// has gone holds the request until it gives up.
const REMOTE_COMMAND_LIMIT: Duration = Duration::from_secs(5);

/// `command`, given up on after `limit`.
async fn within<F>(limit: Duration, command: F) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    match tokio::time::timeout(limit, command).await {
        Ok(result) => result,
        Err(_) => Err(anyhow!("it didn't answer in time")),
    }
}

/// Whether `device_id` is playing a moment after being told to carry on. An answer that can't
/// be read counts as yes: it's no reason to take the music away from the device.
async fn remote_resumed(spotify_api: &spotify::SpotifyApi, token: &TokenStore, device_id: &str) -> bool {
    // A phone's app may have to wake first.
    for wait_ms in [500, 800, 1200, 2000] {
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        match spotify_api.current_playback(token).await {
            Ok(Some(playback)) => {
                let there = playback.device.as_ref().and_then(|device| device.id.as_deref()) == Some(device_id);
                if there && playback.is_playing {
                    return true;
                }
            }
            Ok(None) => {}
            Err(_) => return true,
        }
    }
    false
}

/// A device's name for the log, or its id when the list doesn't have it.
fn device_label(state: &Arc<StateMutex<AppState>>, device_id: &str) -> String {
    device_label_in(&state.lock().unwrap(), device_id)
}

fn device_label_in(guard: &AppState, device_id: &str) -> String {
    if guard.local_device_id.as_deref() == Some(device_id) {
        return "this computer".to_string();
    }
    guard
        .available_device_ids
        .iter()
        .position(|id| id == device_id)
        .and_then(|at| guard.available_device_names.get(at).cloned())
        .unwrap_or_else(|| format!("device {device_id}"))
}

async fn start_current_visible_tracks(
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
) -> Result<()> {
    let (token, device_id, selected_playlist_uri, queue_tracks, first_track) = {
        let guard = state.lock().unwrap();
        let queue_tracks = guard
            .playlist_track_cache
            .get(&guard.selected_playlist_uri)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|track| track.uri)
            .collect::<Vec<_>>();
        let first_track = guard.track_uris.first().cloned();
        (
            guard.token.clone(),
            guard.device_id.clone(),
            guard.selected_playlist_uri.clone(),
            queue_tracks,
            first_track,
        )
    };

    let token = token.ok_or_else(|| anyhow!("not connected"))?;
    let device_id = device_id.ok_or_else(|| anyhow!("no local Spotify device ready"))?;

    if !queue_tracks.is_empty() {
        if selected_playlist_uri != LIKED_SONGS_PLAYLIST_URI {
            remember_last_playlist_uri(&state, current_session(&state), &selected_playlist_uri);
        }
        if let Some(track_uri) = queue_tracks.first() {
            remember_last_track_uri(&state, current_session(&state), track_uri);
        }
        spotify_api.play_tracks(&token, &device_id, &queue_tracks).await
    } else if let Some(track_uri) = first_track {
        remember_last_track_uri(&state, current_session(&state), &track_uri);
        spotify_api.play_track(&token, &device_id, &track_uri).await
    } else {
        Err(anyhow!("nothing is currently queued to resume; start a playlist or liked song first"))
    }
}

async fn switch_playback_device(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    token: TokenStore,
    mut device_id: String,
    _device_name: String,
    is_local_device: bool,
) -> Result<String> {
    let this_move = DeviceMove::starting(&state);
    // Whether this PC plays the music as the device is picked. It stops being the player part
    // way through the move.
    let played_here = state.lock().unwrap().local_is_active();
    // What plays and what follows it, as Spotify has them now. The songs coming up are what
    // has to arrive on the other device too.
    let (playback_before, queue_before) = tokio::join!(spotify_api.current_playback(&token), spotify_api.queue(&token));
    // This PC can take the music without Spotify's word on it, from what the player bar shows.
    let playback_before = match playback_before {
        Err(error) if is_local_device => {
            file_log(&format!("Device picked: Spotify didn't say what plays ({error})"));
            return bar_song_to_this_player(ui_weak, state, device_id, None).await;
        }
        other => other?,
    };
    let was_playing = playback_before.as_ref().map(|p| p.is_playing).unwrap_or(false);
    let list = playback_before.as_ref().and_then(|playback| moving_list(&state, playback, queue_before.ok(), played_here));
    file_log(&format!(
        "Device picked: {} (music was {}, {} coming up)",
        if is_local_device { "this computer".to_string() } else { device_label(&state, &device_id) },
        if was_playing { "playing" } else { "not playing" },
        list.as_ref().map_or(0, |list| list.uris.len().saturating_sub(1)),
    ));
    let current_progress_ms = playback_before
        .as_ref()
        .and_then(|p| p.progress_ms)
        .unwrap_or_default()
        .max(0);

    if is_local_device {
        if !local_player_is_running(&state) {
            clear_local_playback_engine(&state);
            ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await?;
        }
        // This PC's player goes by its own id, which is known without asking Spotify. Every
        // pick of this PC used to wait about a second and read the whole device list first.
        if let Some(own_device_id) = state.lock().unwrap().own_device_id() {
            device_id = own_device_id;
        }
    }

    let mut moved = spotify_api.transfer(&token, &device_id, false).await;
    if is_local_device {
        // A player started a moment ago can take a few seconds to be known to Spotify.
        for _ in 0..6 {
            // Not once another device has been picked instead.
            let still_wanted = state.lock().unwrap().device_switch_generation == this_move.switch_generation;
            if !moved.as_ref().is_err_and(device_is_gone) || !still_wanted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(600)).await;
            moved = spotify_api.transfer(&token, &device_id, false).await;
        }
        // Spotify couldn't hand the music over: there was none to hand, its own fault, or
        // this PC's player isn't known to it yet. The player is given the song directly.
        if let Err(error) = &moved {
            if state.lock().unwrap().device_switch_generation == this_move.switch_generation {
                file_log(&format!("Device picked: Spotify didn't move the music here ({error})"));
                return bar_song_to_this_player(ui_weak, state, device_id, Some(was_playing)).await;
            }
        }
    }
    moved?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Pause pressed, other music started or another device picked while the music was on its
    // way: it is then no longer this pick's to start.
    if was_playing && this_move.nothing_pressed_since(&state) {
        // The device carries on by itself when it takes the music. Asking as well covers one
        // that took it paused.
        let _ = spotify_api.resume(&token, Some(device_id.as_str())).await;
        if !remote_resumed(&spotify_api, &token, &device_id).await {
            // It has the music but isn't playing it, so it's told what to play: the song from
            // where it was, with the songs that were coming up. This used to send the song
            // alone unless it was in the playlist last started here, which emptied the queue.
            // Not if other music was started meanwhile: that is what should play.
            if this_move.nothing_pressed_since(&state) {
                // A queue changed by hand while the music was on its way goes as it now
                // stands on screen. The music still has to start.
                let list = match &playback_before {
                    Some(playback) if this_move.queue_changed_since(&state) => moving_list(&state, playback, None, played_here),
                    _ => list,
                };
                match &list {
                    Some(list) => {
                        file_log(&format!("Device picked: it didn't carry on by itself, so it's sent the song and the {} after it", list.uris.len() - 1));
                        spotify_api.play_tracks_at(&token, &device_id, &list.uris, current_progress_ms).await?;
                    }
                    None => start_current_visible_tracks(Arc::clone(&state), spotify_api.clone()).await?,
                }
            }
        } else if let Some(list) = list.filter(|list| !list.from_a_playlist && list.uris.len() > 1) {
            // A playlist or album the device asks Spotify for itself. A plain list of songs
            // has to come over whole, which is checked once the music has settled there. It
            // isn't waited for: the device shows as picked meanwhile.
            tokio::spawn(keep_list_after_switch(Arc::clone(&state), spotify_api.clone(), device_id.clone(), list, this_move));
        }
    }

    begin_fast_playback_refresh(&state, Duration::from_secs(4));
    Ok(device_id)
}

/// This PC was picked and Spotify couldn't move the music to it, so its own player is given
/// the song in the player bar and the songs after it, from where the bar has it. `playing` is
/// whether music was playing, when Spotify said; else the bar's own word is taken. With no
/// song in the bar there is nothing to move, and this PC is simply where music starts next.
async fn bar_song_to_this_player(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    device_id: String,
    playing: Option<bool>,
) -> Result<String> {
    if !local_player_is_running(&state) {
        clear_local_playback_engine(&state);
        ensure_local_playback(Arc::clone(&state), ui_weak).await?;
    }
    let device_id = state.lock().unwrap().own_device_id().unwrap_or(device_id);
    let queue = current_queue_tracks(&state).into_iter().map(|track| track.uri).collect::<Vec<_>>();
    let (track, position, playing) = {
        let guard = state.lock().unwrap();
        (
            guard.current_track_uri.clone(),
            guard.playback_clock.displayed_progress_ms(),
            playing.unwrap_or(guard.playback_clock.is_playing),
        )
    };
    let Some(track) = track else {
        file_log("Device picked: nothing to move, so music starts on this computer from now on");
        return Ok(device_id);
    };
    let mut uris = vec![track];
    uris.extend(queue);
    file_log(&format!(
        "Device picked: this computer's player is given the song and the {} after it itself, {}",
        uris.len() - 1,
        if playing { "playing" } else { "paused" },
    ));
    run_local_player_command(Arc::clone(&state), |engine| engine.start_songs(uris, position.max(0) as u32, playing))?;
    begin_fast_playback_refresh(&state, Duration::from_secs(4));
    Ok(device_id)
}

/// The clock running this far ahead of the app's own count of time means the computer slept.
const SLEPT_AT_LEAST: Duration = Duration::from_secs(45);

/// Notices the computer waking, by the clock having leapt between two looks, and puts the app
/// back in step. A sleep leaves this PC's player on a connection that died in the meantime,
/// which it can take over a minute to notice: it takes commands and plays nothing. Spotify's
/// last word on which device has the music is hours old by then too, and on a Mac the app's
/// own count of time stood still, so that word still read as fresh. Pressing play after a
/// night's sleep went to a dead player or to a device that had long stopped, and only
/// reopening the app helped.
async fn watch_for_wake(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, spotify_api: spotify::SpotifyApi) {
    const EVERY: Duration = Duration::from_secs(5);
    let mut last = std::time::SystemTime::now();
    loop {
        tokio::time::sleep(EVERY).await;
        let now = std::time::SystemTime::now();
        let gap = now.duration_since(last).unwrap_or_default();
        last = now;
        if gap < EVERY + SLEPT_AT_LEAST {
            continue;
        }
        let playing_here = {
            let mut guard = state.lock().unwrap();
            let playing_here = guard.local_playing && guard.local_is_active();
            guard.playback_reported_at = None;
            // Devices that didn't answer before the sleep may answer now.
            guard.unanswered_devices.clear();
            if !playing_here {
                // Whichever device had the music, or was last in use, is asked about anew
                // below. Until Spotify names one, music starts on the computer in hand.
                let own = guard.own_device_id();
                if guard.active_device_id != own {
                    guard.active_device_id = None;
                }
                if guard.preferred_device_id != own {
                    guard.preferred_device_id = None;
                }
            }
            playing_here
        };
        file_log(&format!(
            "Woke after about {} min asleep{}",
            gap.as_secs() / 60,
            if playing_here { "" } else { ": this computer's player is started afresh" },
        ));
        if !playing_here {
            match start_to_ask_again(&state, None) {
                // Play was pressed in the first seconds after waking, and went to the old player.
                Some(start) => ask_this_player_again(ui_weak.clone(), Arc::clone(&state), start, "the computer had just woken").await,
                None => {
                    clear_local_playback_engine(&state);
                    // The network can take some seconds to come back.
                    let mut delay = Duration::from_secs(1);
                    for _ in 0..6 {
                        if local_player_is_running(&state) {
                            break; // A press of play started it meanwhile.
                        }
                        match start_local_playback(Arc::clone(&state), ui_weak.clone(), false).await {
                            Ok(()) => break,
                            Err(error) => {
                                file_log(&format!("Woke: this computer's player didn't start yet ({error})"));
                                tokio::time::sleep(delay).await;
                                delay *= 2;
                            }
                        }
                    }
                }
            }
        }
        begin_fast_playback_refresh(&state, Duration::from_secs(6));
        let _ = refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api.clone()).await;
    }
}

/// One pick of a device, told apart from whatever the user does next.
struct DeviceMove {
    switch_generation: u64,
    start_generation: u64,
    pressed_generation: u64,
    picked_at: Instant,
}

impl DeviceMove {
    fn starting(state: &Arc<StateMutex<AppState>>) -> Self {
        let guard = state.lock().unwrap();
        Self {
            switch_generation: guard.device_switch_generation,
            start_generation: guard.track_start_generation,
            pressed_generation: guard.pressed_generation,
            picked_at: Instant::now(),
        }
    }

    /// Whether the music is still what this pick moved. Another device picked, other music
    /// started, play or pause pressed or the queue changed by hand since: the music from
    /// before the pick is then no longer the music to put back.
    fn still_stands(&self, state: &Arc<StateMutex<AppState>>) -> bool {
        let guard = state.lock().unwrap();
        self.nothing_pressed(&guard) && guard.queue_edited_at.is_none_or(|at| at <= self.picked_at)
    }

    /// Whether the music is still meant to play as it did when the device was picked: no
    /// other device picked, no other music started and none of play, pause, next and
    /// previous pressed since.
    fn nothing_pressed_since(&self, state: &Arc<StateMutex<AppState>>) -> bool {
        self.nothing_pressed(&state.lock().unwrap())
    }

    /// Whether the songs coming up were changed by hand since the device was picked.
    fn queue_changed_since(&self, state: &Arc<StateMutex<AppState>>) -> bool {
        state.lock().unwrap().queue_edited_at.is_some_and(|at| at > self.picked_at)
    }

    fn nothing_pressed(&self, state: &AppState) -> bool {
        self.pressed_as_at(state.device_switch_generation, state.track_start_generation, state.pressed_generation)
    }

    /// Whether the counts of devices picked, music started and buttons pressed (play, pause,
    /// next, previous) are those of this pick.
    fn pressed_as_at(&self, switch_generation: u64, start_generation: u64, pressed_generation: u64) -> bool {
        switch_generation == self.switch_generation
            && start_generation == self.start_generation
            && pressed_generation == self.pressed_generation
    }
}

/// The music as it stands when a device is picked: the song playing, then the songs after it.
struct MovingList {
    uris: Vec<String>,
    /// Whether it plays from a playlist or album, which the device taking over can ask
    /// Spotify for. A plain list of songs, as most music started in Spotlight is, exists only
    /// on the device playing it.
    from_a_playlist: bool,
}

/// What `playback` is playing and what follows it. `played_here` is whether this PC's own
/// player had the music when the device was picked.
fn moving_list(state: &Arc<StateMutex<AppState>>, playback: &PlaybackState, queue: Option<QueueResponse>, played_here: bool) -> Option<MovingList> {
    let song = playback.item.as_ref()?.uri.clone();
    let reported = queue
        .filter(|queue| queue.currently_playing.as_ref().is_some_and(|playing| playing.uri == song))
        .map(|queue| queue.queue);
    let on_screen = current_queue_tracks(state);
    let guard = state.lock().unwrap();
    // The queue on screen, if it is of this song.
    let on_screen = (guard.current_track_uri.as_deref() == Some(song.as_str())).then_some(on_screen);
    let just_edited = guard.queue_override_active && guard.queue_edited_at.is_some_and(|at| at.elapsed() < QUEUE_EDIT_SETTLE);
    let held = if guard.queue_override_active { guard.queue_override_tracks.as_slice() } else { &[] };
    let playlist = list_as_played(&guard);
    let shown = songs_shown_coming_up(reported, on_screen, just_edited);
    // Where the list held ended before it was changed by hand, if it was. Only this PC's own
    // player takes such changes: on another device they are on screen and no more.
    let held_ended_with = guard
        .queue_edit
        .as_ref()
        .filter(|edit| played_here && edit.left_these(&track_uris(held)))
        .map(|edit| edit.ended_with.as_str());
    let upcoming = with_the_songs_behind(&song, shown, held, playlist, playback.shuffle_state, held_ended_with);
    let mut uris = vec![song];
    uris.extend(upcoming.into_iter().map(|track| track.uri));
    let from_a_playlist = spotify_has_the_list(playback.context.as_ref().and_then(|context| context.uri.as_deref()));
    Some(MovingList { uris, from_a_playlist })
}

/// The songs known to follow the one playing when a device is picked. Spotify's own word
/// (`reported`) counts when it has one for this song, unless the queue was changed here too
/// recently for Spotify to have heard (`just_edited`): then, and when Spotify has no word, it
/// is the queue `on_screen`, which is given when it is of this song.
fn songs_shown_coming_up(reported: Option<Vec<FullTrack>>, on_screen: Option<Vec<FullTrack>>, just_edited: bool) -> Vec<FullTrack> {
    match (reported, on_screen) {
        (Some(_), Some(on_screen)) if just_edited => on_screen,
        (Some(reported), _) => reported,
        (None, on_screen) => on_screen.unwrap_or_default(),
    }
}

/// `shown`, the songs seen to follow `song`, with those behind them. Spotify reports only the
/// next few, and a device that takes the music without its list is sent this one, so a list
/// cut short there would end the music early. More follows them:
/// - the list `held` here, if they are the start of it;
/// - then the rest of the `playlist` last started here, but only if the music is from it
///   (`playlist_after`). It may have nothing to do with what plays: music started on another
///   device, there or brought here since.
///
/// A list held that was changed by hand while this PC plays is different. The player keeps
/// the playlist's songs after the one the list ended with before (`held_ended_with`), so a
/// song taken off its end or moved up must not come back behind it. Nothing follows a list
/// that was emptied (an empty `held_ended_with`).
///
/// In shuffle the playlist's order says nothing about what follows.
fn with_the_songs_behind(
    song: &str,
    shown: Vec<FullTrack>,
    held: &[FullTrack],
    playlist: &[FullTrack],
    shuffled: bool,
    held_ended_with: Option<&str>,
) -> Vec<FullTrack> {
    if shown.is_empty() {
        // Nothing follows it, as far as can be told.
        return shown;
    }
    let held_follows = starts_with_tracks(held, &shown);
    let mut songs = if held_follows { held.to_vec() } else { shown };
    if shuffled {
        return songs;
    }
    // Where in the playlist the songs behind them start.
    let from = match held_ended_with.filter(|_| held_follows) {
        Some(ended_with) => playlist.iter().position(|track| track.uri == ended_with).map(|at| at + 1),
        None => playlist_after(playlist, song, &songs),
    };
    // With repeat on, the songs seen can have come round to the start of the playlist already.
    // They then lead up to a place before the song playing, and what is between has been seen.
    let song_at = playlist.iter().position(|track| track.uri == song);
    if let Some(from) = from.filter(|&from| song_at.is_none_or(|at| from > at)) {
        songs.extend_from_slice(&playlist[from..]);
    }
    songs
}

/// Where in `playlist` the songs start that follow `song` and those `coming_up` after it, if
/// the music is from that playlist: the last few of them are then in it side by side. One song
/// in common says nothing, and that this PC plays the music doesn't either, as it can have
/// come from another device.
fn playlist_after(playlist: &[FullTrack], song: &str, coming_up: &[FullTrack]) -> Option<usize> {
    if coming_up.is_empty() {
        return None;
    }
    let heard: Vec<&str> = std::iter::once(song).chain(coming_up.iter().map(|track| track.uri.as_str())).collect();
    let last_few = &heard[heard.len().saturating_sub(4)..];
    playlist
        .windows(last_few.len())
        .position(|run| run.iter().map(|track| track.uri.as_str()).eq(last_few.iter().copied()))
        .map(|at| at + last_few.len())
}

/// Whether music said to play from `context` is a list Spotify keeps, which any device can ask
/// it for. Anything else is treated as a plain list of songs: checking one that did arrive
/// costs nothing.
fn spotify_has_the_list(context: Option<&str>) -> bool {
    context.is_some_and(|uri| {
        ["spotify:playlist:", "spotify:album:", "spotify:artist:", "spotify:show:"].iter().any(|kind| uri.starts_with(kind))
            || (uri.starts_with("spotify:user:") && uri.ends_with(":collection"))
    })
}

/// How the songs coming up fared in a move to another device.
#[derive(Debug, PartialEq)]
enum ListAfterSwitch {
    /// Spotify doesn't describe the music on that device yet.
    NotYet,
    Kept,
    /// Something else plays there now.
    Replaced,
    /// The song plays there with none of the songs that followed it. It is at `from` in the
    /// list.
    Lost { from: usize },
}

/// Reads Spotify's reports from after a move to `device_id` against `list`, the song that
/// was playing and those after it. A song may have ended since, so the song now playing is
/// looked up in the list. Spotify reports only the next few songs, and they are enough to tell.
///
/// Sending the list again starts the song again, so the list counts as lost only when that is
/// plain: nothing follows the song, or nothing that was in the list. A queue that has some of
/// the list's songs next was kept, and anything else different about it (a song queued on the
/// device since, a shuffle dealt again) is the device's own doing.
fn list_after_switch(list: &[String], playback: &PlaybackState, queue: &QueueResponse, device_id: &str) -> ListAfterSwitch {
    let on_device = playback.device.as_ref().and_then(|device| device.id.as_deref()) == Some(device_id);
    let Some(song) = playback.item.as_ref().map(|track| track.uri.as_str()).filter(|_| on_device && playback.is_playing) else {
        return ListAfterSwitch::NotYet;
    };
    // The songs coming up are reported apart from the song playing, and can be from before.
    if queue.currently_playing.as_ref().map(|track| track.uri.as_str()) != Some(song) {
        return ListAfterSwitch::NotYet;
    }
    // A song can be in a list twice.
    let mut places = list.iter().enumerate().filter(|(_, uri)| uri.as_str() == song).map(|(at, _)| at).peekable();
    let Some(&first) = places.peek() else { return ListAfterSwitch::Replaced };
    // Repeating one song, a device may report only that song as coming up, list or no list.
    if playback.repeat_state == "track" {
        return ListAfterSwitch::Kept;
    }
    let next = &queue.queue[..queue.queue.len().min(3)];
    let followed_as_before = |at: usize| {
        let expected = &list[at + 1..];
        let checked = expected.len().min(3);
        next.len() >= checked && expected.iter().zip(next).all(|(uri, track)| *uri == track.uri)
    };
    let some_of_it_follows = next.iter().any(|track| track.uri != song && list.contains(&track.uri));
    if places.any(followed_as_before) || some_of_it_follows {
        ListAfterSwitch::Kept
    } else {
        ListAfterSwitch::Lost { from: first }
    }
}

/// Makes sure a plain list of songs arrived on the device the music moved to, and sends it
/// again if it didn't. Spotlight on this PC keeps the list by itself. Other players can take
/// over with only the song playing: an older Spotlight on a phone or Mac does. The song then
/// starts again there from where it is, with the songs that followed it.
async fn keep_list_after_switch(
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    device_id: String,
    list: MovingList,
    this_move: DeviceMove,
) {
    // Spotify can describe the move a moment late, so the list counts as lost only when two
    // reports in a row say so.
    let mut seemed_lost = false;
    for wait_ms in [700, 900, 1200, 1500] {
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        if !this_move.still_stands(&state) {
            return;
        }
        let Ok(token) = current_token(&state).await else { return };
        let (Ok(Some(playback)), Ok(queue)) = tokio::join!(spotify_api.current_playback(&token), spotify_api.queue(&token)) else {
            continue;
        };
        match list_after_switch(&list.uris, &playback, &queue, &device_id) {
            ListAfterSwitch::NotYet => seemed_lost = false,
            ListAfterSwitch::Kept => {
                file_log("Device picked: the songs coming up came along");
                return;
            }
            ListAfterSwitch::Replaced => return,
            ListAfterSwitch::Lost { .. } if !seemed_lost => seemed_lost = true,
            ListAfterSwitch::Lost { from } => {
                // The reports took a moment to come. Music started in that moment stays.
                if !this_move.still_stands(&state) {
                    return;
                }
                let uris = &list.uris[from..];
                let position = playback.progress_ms.unwrap_or(0).max(0);
                let name = device_label(&state, &device_id);
                file_log(&format!("Device picked: {name} took the song without the {} after it, so they're sent again", uris.len() - 1));
                match within(REMOTE_COMMAND_LIMIT, spotify_api.play_tracks_at(&token, &device_id, uris, position)).await {
                    Ok(()) => begin_fast_playback_refresh(&state, Duration::from_secs(4)),
                    Err(error) => file_log(&format!("Device picked: sending them again failed ({error})")),
                }
                return;
            }
        }
    }
}

/// Sets the volume of whichever device has the music. Only the volume task calls this, one
/// change after another: the slider and the mute button both go through it. A change sent
/// to another device is a mark and a volume, and two changes mixed together would mark
/// nothing: the device would keep its volume while this window showed the new one.
async fn apply_volume_change(
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    volume_percent: i32,
) -> Result<()> {
    let volume_percent = volume_percent.clamp(0, 100);
    let (use_local, target_device_id, has_token) = {
        let guard = state.lock().unwrap();
        let target = guard.active_device_id.clone().or_else(|| guard.device_id.clone());
        // This PC's player is told itself, also in the moment Spotify has it as the device
        // playing and the player hasn't said so yet. Asked through Spotify, it would refuse
        // the volume when other devices aren't let to change it. Told by the running
        // player's own id: `local_device_id` goes by name, which another PC can share.
        let own_player = guard
            .playback_engine
            .as_ref()
            .is_some_and(|engine| !engine.is_finished() && target.as_deref() == Some(engine.session().device_id()));
        (guard.local_volume_is_target() || own_player, target, guard.token.is_some())
    };
    if use_local {
        return run_local_player_command(state, |engine| engine.set_volume(volume_percent as u16));
    }
    // Another device is playing: only its volume changes. This PC keeps its own, so
    // turning a speaker down never turns this PC down with it.
    match target_device_id {
        Some(device_id) if has_token => {
            let token = current_token(&state).await?;
            send_marked_volume(&spotify_api, &token, &device_id, volume_percent).await
        }
        _ => Ok(()),
    }
}

/// Asks another device for a volume, with Spotlight's mark first: Spotlight on that device
/// may take volumes from Spotlight alone, and knows this one by the mark. The mark is one
/// percent off and replaced at once, so a device that takes any volume is at it for a moment.
async fn send_marked_volume(
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    device_id: &str,
    volume_percent: i32,
) -> Result<()> {
    let mark = librespot_connect::mark_for_volume(volume_percent as u32) as i32;
    let mark_sent = Instant::now();
    let marked = spotify_api.volume(token, Some(device_id), mark).await;
    let mark_took = mark_sent.elapsed();
    // A mark that couldn't be sent is no reason not to ask for the volume: a device that
    // takes any volume still gets it. Unless Spotify said to slow down, which asking again
    // at once would only make longer.
    if marked.as_ref().is_err_and(|error| error.is::<spotify::RateLimitError>()) {
        return marked;
    }
    let asked = spotify_api.volume(token, Some(device_id), volume_percent).await;
    // A device that takes volumes from Spotlight alone refuses one that comes too long
    // after its mark, and nothing here shows that it did. So the log says when the two
    // were slow, or the mark failed: Spotify may hold a request until the device answers,
    // and such a device never answers a mark.
    if marked.is_err() || mark_sent.elapsed() > Duration::from_secs(1) {
        file_log(&format!(
            "Sending another device a volume of {volume_percent}% and its mark took {:.1}s, the mark {:.1}s of it{}. Spotlight on that device takes the volume if it comes within {}s of the mark.",
            mark_sent.elapsed().as_secs_f32(),
            mark_took.as_secs_f32(),
            marked.as_ref().err().map(|error| format!(", and the mark failed ({error})")).unwrap_or_default(),
            librespot_connect::VOLUME_MARK_WINDOW.as_secs(),
        ));
    }
    let (Ok(()), Err(error)) = (&marked, &asked) else {
        return asked;
    };
    // The device may now be at the mark: one percent off, and for a mute still heard. The
    // volume is asked for once more, after as long as Spotify says to wait, when that is
    // soon enough for the mark still to count. A request that failed by taking too long
    // has used that time up, and asking again would only hold up the next change.
    let told_to_wait = error.downcast_ref::<spotify::RateLimitError>().map(|limit| limit.retry_after_secs);
    let Some(wait) = wait_to_ask_again(mark_sent.elapsed(), told_to_wait) else {
        return asked;
    };
    tokio::time::sleep(wait).await;
    spotify_api.volume(token, Some(device_id), volume_percent).await
}

/// How long to wait before asking once more for a volume that failed after its mark went:
/// as long as Spotify said to, or half a second. `None` when the volume would then come too
/// long after the mark to count, with half a second allowed for it to get there.
fn wait_to_ask_again(since_mark: Duration, told_to_wait_secs: Option<u64>) -> Option<Duration> {
    let wait = told_to_wait_secs.map_or(Duration::from_millis(500), Duration::from_secs);
    let in_time = librespot_connect::VOLUME_MARK_WINDOW.saturating_sub(Duration::from_millis(500));
    since_mark.checked_add(wait).is_some_and(|by_then| by_then <= in_time).then_some(wait)
}

async fn apply_seek_change(
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    position_ms: i32,
) -> Result<()> {
    let position_ms = position_ms.max(0);
    let (use_local, target_device_id) = {
        let mut guard = state.lock().unwrap();
        // Not playing yet: it starts from there.
        if let Some(parked) = guard.parked.as_mut() {
            parked.position_ms = position_ms;
            return Ok(());
        }
        (
            guard.local_is_active(),
            guard.active_device_id.clone().or_else(|| guard.device_id.clone()),
        )
    };
    if use_local {
        audio_output::begin_skip();
        let result = run_local_player_command(state, |engine| engine.seek(position_ms as u32));
        if result.is_err() {
            audio_output::end_skip();
        }
        return result;
    }
    let Some(device_id) = target_device_id else {
        return Err(anyhow!("nothing is playing"));
    };
    let token = current_token(&state).await?;
    spotify_api.seek(&token, Some(device_id.as_str()), position_ms).await
}

fn run_local_player_command<F>(state: Arc<StateMutex<AppState>>, f: F) -> Result<()>
where
    F: FnOnce(&playback::PlaybackEngine) -> Result<()>,
{
    let guard = state.lock().unwrap();
    let engine = guard
        .playback_engine
        .as_ref()
        .ok_or_else(|| anyhow!("local player is not running"))?;
    f(engine)
}

async fn run_local_player_action_with_recovery(
    state: Arc<StateMutex<AppState>>,
    ui_weak: slint::Weak<AppWindow>,
    spotify_api: spotify::SpotifyApi,
    action: LocalPlayerAction,
) -> Result<()> {
    if !local_player_is_running(&state) {
        clear_local_playback_engine(&state);
        ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await?;
        wait_for_local_device_refresh(ui_weak.clone(), Arc::clone(&state), spotify_api.clone()).await;
    }

    let result = run_local_player_command(Arc::clone(&state), |engine| action.run(engine));
    if result.is_ok() || !is_stale_local_player_error(&result) {
        return result;
    }

    clear_local_playback_engine(&state);
    ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await?;
    wait_for_local_device_refresh(ui_weak, Arc::clone(&state), spotify_api).await;
    run_local_player_command(state, |engine| action.run(engine))
}

fn local_player_is_running(state: &Arc<StateMutex<AppState>>) -> bool {
    state
        .lock()
        .unwrap()
        .playback_engine
        .as_ref()
        .map(|engine| !engine.is_finished())
        .unwrap_or(false)
}

/// The format librespot will pick for a track, in its own preference order.
/// A track without a 320 kbps file silently plays lower, so this reports what
/// is really being played rather than what the setting asks for.
fn stream_quality_label(available: &[String], audio_quality: &str) -> String {
    let order: &[&str] = match audio_quality {
        "High" => &["OGG_VORBIS_320", "MP3_320", "MP3_256", "OGG_VORBIS_160", "MP3_160", "OGG_VORBIS_96", "MP3_96"],
        "Low" => &["OGG_VORBIS_96", "MP3_96", "OGG_VORBIS_160", "MP3_160", "MP3_256", "OGG_VORBIS_320", "MP3_320"],
        _ => &["OGG_VORBIS_160", "MP3_160", "OGG_VORBIS_96", "MP3_96", "MP3_256", "OGG_VORBIS_320", "MP3_320"],
    };
    order
        .iter()
        .find(|format| available.iter().any(|candidate| candidate == *format))
        .and_then(|format| format.rsplit_once('_'))
        .map(|(codec, kbps)| {
            let codec = if codec.starts_with("OGG") { "Ogg Vorbis" } else { "MP3" };
            format!("{kbps} kbps {codec}")
        })
        .unwrap_or_default()
}

/// Audio settings are fixed when a librespot player is created, so applying a
/// change means replacing the player. If it was playing, music carries on from
/// the same spot and queue.
async fn restart_local_player(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
) -> Result<()> {
    let (was_active, current_track, queue_uris, progress_ms, was_playing) = {
        let queue_uris = current_queue_tracks(&state).into_iter().map(|track| track.uri).collect::<Vec<_>>();
        let guard = state.lock().unwrap();
        (
            guard.local_is_active(),
            guard.current_track_uri.clone(),
            queue_uris,
            guard.playback_clock.displayed_progress_ms(),
            guard.playback_clock.is_playing,
        )
    };
    clear_local_playback_engine(&state);
    ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await?;

    let (true, Some(track_uri)) = (was_active, current_track) else {
        return Ok(());
    };
    // The new player is told directly, playing or paused as the old one was. This used to
    // wait for Spotify to list the new player, up to ten seconds of silence, and then went
    // through Spotify, which began playing a paused song for a moment before pausing it.
    let mut uris = vec![track_uri];
    uris.extend(queue_uris);
    let position_ms = progress_ms.max(0) as u32;
    run_local_player_command(state, |engine| engine.start_songs(uris, position_ms, was_playing))
}

fn clear_local_playback_engine(state: &Arc<StateMutex<AppState>>) {
    let mut guard = state.lock().unwrap();
    let old_local_device_id = guard.local_device_id.clone();
    if let Some(engine) = guard.playback_engine.as_ref() {
        engine.shutdown();
    }
    guard.playback_engine = None;
    guard.local_connect_active = false;
    guard.playback_engine_generation = guard.playback_engine_generation.wrapping_add(1);
    // The old player's events stop here, its Paused included, so the song stops counting.
    guard.play_watch.stopped();
    guard.latest_local_track_uri = None;
    guard.local_device_id = None;
    if old_local_device_id.is_some() && guard.device_id == old_local_device_id {
        guard.device_id = None;
    }
}

fn is_stale_local_player_error(result: &Result<()>) -> bool {
    result
        .as_ref()
        .err()
        .map(|error| {
            let message = error.to_string();
            message.contains("channel closed") || message.contains("local player is not running")
        })
        .unwrap_or(false)
}

async fn wait_for_local_device_refresh(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
) {
    tokio::time::sleep(Duration::from_millis(900)).await;
    let _ = refresh_everything(ui_weak, state, spotify_api, false, true, false).await;
}

/// Errs unless still signed in to the account that was signed in when `session` was read.
fn ensure_same_session(guard: &AppState, session: u64) -> Result<()> {
    if guard.session != session || guard.token.is_none() {
        return Err(anyhow!("not connected to Spotify"));
    }
    Ok(())
}

/// Keeps the player's sign-in, unless the account signed out while it was being fetched.
fn keep_local_playback_token(state: &Arc<StateMutex<AppState>>, session: u64, token: TokenStore) -> Result<TokenStore> {
    let mut guard = state.lock().unwrap();
    ensure_same_session(&guard, session)?;
    guard.local_playback_token = Some(token.clone());
    guard.config.local_playback_token = Some(token.clone());
    config::save_config_background(&guard.config);
    Ok(token)
}

async fn ensure_local_playback(
    state: Arc<StateMutex<AppState>>,
    ui_weak: slint::Weak<AppWindow>,
) -> Result<()> {
    start_local_playback(state, ui_weak, true).await
}

/// Brings this PC back as a device after its player stopped on its own, as when the
/// connection to Spotify drops while idle or asleep. Tries again with growing waits while
/// there's no network, and gives up only on a change of account or if Spotify wants the
/// browser sign-in, which never pops up unasked.
fn restart_local_player_when_it_stops(
    finished: tokio::sync::oneshot::Receiver<()>,
    state: Arc<StateMutex<AppState>>,
    ui_weak: slint::Weak<AppWindow>,
    engine_generation: u64,
    session: u64,
) {
    tokio::spawn(async move {
        // An error only means the player went without saying so; it has stopped all the same.
        let _ = finished.await;
        if state.lock().unwrap().playback_engine_generation != engine_generation {
            return; // Stopped on purpose, by a restart or a sign-out.
        }
        // It stopped with music just asked of it and not begun: the usual end of a player
        // whose connection died while the computer slept. A new one is asked at once.
        if let Some(start) = start_to_ask_again(&state, None) {
            ask_this_player_again(ui_weak.clone(), Arc::clone(&state), start, "this computer's player stopped as it was asked").await;
            if local_player_is_running(&state) {
                return;
            }
        }
        let still_needed = |state: &Arc<StateMutex<AppState>>| {
            let guard = state.lock().unwrap();
            ensure_same_session(&guard, session).is_ok()
                && !guard.playback_engine.as_ref().is_some_and(|engine| !engine.is_finished())
        };
        let mut delay = Duration::from_secs(2);
        loop {
            tokio::time::sleep(delay).await;
            if !still_needed(&state) {
                return;
            }
            match start_local_playback(Arc::clone(&state), ui_weak.clone(), false).await {
                Ok(()) => return,
                Err(error) => {
                    let gave_up = error.downcast_ref::<auth::SignInExpired>().is_some();
                    let message = if gave_up {
                        "This PC's player stopped and needs signing in again. Press play here to sign in.".to_string()
                    } else {
                        format!("This PC's player stopped; trying again in a moment ({error}).")
                    };
                    let ui_weak = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            append_log(&ui, &message);
                        }
                    });
                    if gave_up {
                        return;
                    }
                    delay = (delay * 2).min(Duration::from_secs(300));
                }
            }
        }
    });
}

async fn start_local_playback(
    state: Arc<StateMutex<AppState>>,
    ui_weak: slint::Weak<AppWindow>,
    allow_browser_sign_in: bool,
) -> Result<()> {
    let start_lock = state.lock().unwrap().local_playback_start_lock.clone();
    let _start_guard = start_lock.lock().await;
    let session = state.lock().unwrap().session;
    {
        let mut guard = state.lock().unwrap();
        if let Some(engine) = guard.playback_engine.as_ref() {
            if !engine.is_finished() {
                return Ok(());
            }
        }
        let old_local_device_id = guard.local_device_id.clone();
        guard.playback_engine = None;
        guard.local_connect_active = false;
        guard.playback_engine_generation = guard.playback_engine_generation.wrapping_add(1);
        guard.local_device_id = None;
        if old_local_device_id.is_some() && guard.device_id == old_local_device_id {
            guard.device_id = None;
        }
    }

    let config_snapshot = state.lock().unwrap().config.clone();
    let local_client_id = librespot_core::config::SessionConfig::default().client_id;
    let local_playback_token = {
        let existing = state.lock().unwrap().local_playback_token.clone();
        if let Some(existing) = existing {
            if existing.expires_at_epoch <= config::now_epoch() {
                match auth::refresh_token(&local_client_id, &existing.refresh_token).await {
                    Ok(refreshed) => keep_local_playback_token(&state, session, refreshed)?,
                    // Only a turned-down token needs the browser. No network yet, as just after
                    // the PC wakes, is tried again with the next play.
                    Err(error) if error.downcast_ref::<auth::SignInExpired>().is_none() => return Err(error),
                    Err(error) if !allow_browser_sign_in => return Err(error),
                    Err(_) => {
                        let local_token = auth::login_for_local_playback(&local_client_id).await?;
                        keep_local_playback_token(&state, session, local_token)?
                    }
                }
            } else {
                existing
            }
        } else {
            if !allow_browser_sign_in {
                return Err(auth::SignInExpired::needed().into());
            }
            let local_token = auth::login_for_local_playback(&local_client_id).await?;
            keep_local_playback_token(&state, session, local_token)?
        }
    };

    // The volume as it is now, which a new player carries on with. The saved one is only where
    // the app starts: a player restarted mid-run, as after the connection drops, jumped back
    // to it, undoing a mute or a change made from a phone, and to full when volumes aren't
    // remembered.
    let startup_volume = state.lock().unwrap().local_volume_percent.clamp(0, 100);
    let (events, finished, engine_generation) = loop {
        // The settings a player is made with and keeps for as long as it runs.
        let made_with = |config: &AppConfig| (config.audio_quality.clone(), config.normalize_volume, config.volume_from.clone(), config.similar_songs, config.song_cache_gb);
        let (audio_quality, normalize_volume, volume_from, similar_songs, song_cache_gb) = made_with(&state.lock().unwrap().config);
        let song_cache = (song_cache_gb > 0)
            .then(|| song_cache_dir().ok())
            .flatten()
            .map(|folder| (folder, u64::from(song_cache_gb) * 1024 * 1024 * 1024));
        let mut engine = match playback::PlaybackEngine::start(
            local_playback_token.access_token.clone(),
            local_client_id.clone(),
            config_snapshot.device_name.clone(),
            audio_quality.clone(),
            normalize_volume,
            startup_volume as u16,
            &volume_from,
            similar_songs,
            song_cache,
        )
        .await {
            Ok(engine) => engine,
            Err(error) => {
                let message = error.to_string();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_connection_status("Connected".into());
                        ui.set_player_status("Local player failed".into());
                        append_log(&ui, &format!("Local playback failed to start: {message}"));
                    }
                });
                return Err(error);
            }
        };
        let events = engine.take_player_events();
        let finished = engine.take_finished_signal();
        let taken_on = {
            let mut guard = state.lock().unwrap();
            // Signed out while the player was starting: it isn't wanted any more.
            if let Err(error) = ensure_same_session(&guard, session) {
                engine.shutdown();
                return Err(error);
            }
            // One of them changed in Settings meanwhile asked for no restart, as there was no
            // player yet, so this one would carry on with the old one: letting other devices
            // set its volume, say, after that was turned off. Checked under the lock the
            // player is taken on under: Settings writes under it too, and either this sees
            // its change or it sees this player and starts it again.
            if made_with(&guard.config) != (audio_quality, normalize_volume, volume_from, similar_songs, song_cache_gb) {
                Err(engine)
            } else {
                guard.playback_engine_generation = guard.playback_engine_generation.wrapping_add(1);
                let generation = guard.playback_engine_generation;
                guard.playback_engine = Some(engine);
                // A new player registers as a device without becoming the active one.
                guard.local_connect_active = false;
                Ok(generation)
            }
        };
        match taken_on {
            Ok(generation) => break (events, finished, generation),
            // One with the new answer is started.
            Err(engine) => engine.shutdown(),
        }
    };
    if let Some(events) = events {
        tokio::spawn(run_local_player_event_loop(
            events,
            ui_weak.clone(),
            Arc::clone(&state),
            engine_generation,
        ));
    }
    if let Some(finished) = finished {
        restart_local_player_when_it_stops(finished, Arc::clone(&state), ui_weak.clone(), engine_generation, session);
    }
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_connection_status("Connected".into());
            ui.set_player_status("Local player starting".into());
            append_log(&ui, "Local playback engine started. Waiting for Spotify device registration.");
        }
    });

    Ok(())
}

fn full_track_from_audio_item(audio_item: &librespot::metadata::audio::AudioItem) -> FullTrack {
    use librespot::metadata::audio::UniqueFields;

    let (artists, album_name) = match &audio_item.unique_fields {
        UniqueFields::Track { artists, album, .. } => (
            artists
                .iter()
                .map(|artist| crate::models::Artist { id: None, name: artist.name.clone() })
                .collect::<Vec<_>>(),
            album.clone(),
        ),
        UniqueFields::Local { artists, album, .. } => (
            artists
                .iter()
                .filter(|name| !name.is_empty())
                .map(|name| crate::models::Artist { id: None, name: name.clone() })
                .collect::<Vec<_>>(),
            album.clone().unwrap_or_default(),
        ),
        UniqueFields::Episode { show_name, .. } => (
            vec![crate::models::Artist { id: None, name: show_name.clone() }],
            show_name.clone(),
        ),
    };

    FullTrack {
        name: audio_item.name.clone(),
        uri: audio_item.uri.clone(),
        duration_ms: audio_item.duration_ms.min(i32::MAX as u32) as i32,
        album: crate::models::Album {
                id: None,
            name: album_name,
            release_date: None,
            images: audio_item
                .covers
                .iter()
                .map(|cover| crate::models::AlbumImage { url: cover.url.clone() })
                .collect(),
        },
        artists,
    }
}

async fn run_local_player_event_loop(
    mut events: librespot_playback::player::PlayerEventChannel,
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    engine_generation: u64,
) {
    use librespot_playback::player::PlayerEvent;

    while let Some(event) = events.recv().await {
        if state.lock().unwrap().playback_engine_generation != engine_generation {
            break;
        }
        // From here on, what the player decodes is from the new place in the music.
        if matches!(event, PlayerEvent::PlayRequestIdChanged { .. } | PlayerEvent::Seeked { .. }) {
            audio_output::end_skip_once_the_player_has_moved();
        }
        match event {
            PlayerEvent::TrackChanged { audio_item } => {
                // AudioItem already contains the metadata needed by the footer.
                // Publishing it directly keeps the event reader independent of
                // Web API and artwork latency.
                let track = full_track_from_audio_item(&audio_item);
                let track_uri = track.uri.clone();
                let available_formats = audio_item.files.0.keys().map(|format| format!("{format:?}")).collect::<Vec<_>>();
                let stream_quality = stream_quality_label(&available_formats, &state.lock().unwrap().config.audio_quality);
                {
                    let mut guard = state.lock().unwrap();
                    // librespot only loads tracks while it is the active device. Its own id
                    // says which that is, also in the seconds before Spotify lists it.
                    if let Some(own) = guard.own_device_id() {
                        guard.local_device_id = Some(own.clone());
                        guard.active_device_id = Some(own.clone());
                        guard.preferred_device_id = Some(own.clone());
                        guard.device_id = Some(own);
                    }
                    guard.latest_local_track_uri = Some(track_uri.clone());
                    let listener = guard.config.account_id.clone();
                    guard.play_watch.listener(listener);
                    guard.play_watch.song_changed(track.clone());
                    guard.parked = None;
                    guard.missing_playback_since = None;
                    guard.optimistic_track_uri = None;
                    guard.optimistic_track_until = None;
                }
                let art_url = track.album.images.first().map(|image| image.url.clone());
                let ui_state = Arc::clone(&state);
                let ui_weak_track = ui_weak.clone();
                let ui_track_uri = track_uri.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_track.upgrade() {
                        let is_current_event = {
                            let guard = ui_state.lock().unwrap();
                            guard.playback_engine_generation == engine_generation
                                && guard.latest_local_track_uri.as_deref() == Some(ui_track_uri.as_str())
                        };
                        if !is_current_event {
                            return;
                        }
                        set_now_playing_from_track(&ui, &ui_state, &track, NowPlayingUpdate::Authoritative);
                        ui.set_stream_quality(stream_quality.clone().into());
                        repaint_queue(&ui, &ui_state);
                    }
                });
                if let Some(url) = art_url {
                    let ui_weak_art = ui_weak.clone();
                    let ui_state = Arc::clone(&state);
                    tokio::spawn(async move {
                        if let Ok(path) = load_album_art(&url).await {
                            let still_current = {
                                let guard = ui_state.lock().unwrap();
                                guard.playback_engine_generation == engine_generation
                                    && guard.current_track_uri.as_deref() == Some(track_uri.as_str())
                            };
                            if !still_current {
                                return;
                            }
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak_art.upgrade() {
                                    let still_current = {
                                        let guard = ui_state.lock().unwrap();
                                        guard.playback_engine_generation == engine_generation
                                            && guard.current_track_uri.as_deref() == Some(track_uri.as_str())
                                    };
                                    if still_current {
                                        set_album_art_if_changed(&ui, &ui_state, Some(path));
                                    }
                                }
                            });
                        }
                    });
                }
            }
            PlayerEvent::Playing { track_id, position_ms, .. } => {
                let track_uri = track_id.to_string();
                note_local_start_played();
                watch_play(&state, &ui_weak, &track_uri, position_ms);
                apply_local_player_position_event(&ui_weak, &state, track_uri, position_ms as i32, Some(true), engine_generation);
            }
            // Only sent while the song plays.
            PlayerEvent::PositionCorrection { track_id, position_ms, .. }
            | PlayerEvent::PositionChanged { track_id, position_ms, .. } => {
                apply_local_player_position_event(&ui_weak, &state, track_id.to_string(), position_ms as i32, Some(true), engine_generation);
            }
            // Also sent for a seek while paused, which stays paused.
            PlayerEvent::Seeked { track_id, position_ms, .. } => {
                apply_local_player_position_event(&ui_weak, &state, track_id.to_string(), position_ms as i32, None, engine_generation);
            }
            PlayerEvent::Paused { track_id, position_ms, .. } => {
                state.lock().unwrap().play_watch.stopped();
                apply_local_player_position_event(&ui_weak, &state, track_id.to_string(), position_ms as i32, Some(false), engine_generation);
                note_audio_dropouts(&ui_weak);
            }
            PlayerEvent::Stopped { .. } | PlayerEvent::EndOfTrack { .. } | PlayerEvent::Unavailable { .. } => {
                let stopped = matches!(event, PlayerEvent::Stopped { .. });
                let mut guard = state.lock().unwrap();
                guard.play_watch.stopped();
                guard.local_playing = false;
                crash_restart::note_playing_here(false);
                drop(guard);
                if stopped {
                    // Maybe another device took over, which is then shown at once.
                    begin_fast_playback_refresh(&state, Duration::from_secs(4));
                }
                note_audio_dropouts(&ui_weak);
            }
            PlayerEvent::SessionConnected { .. } => {
                state.lock().unwrap().local_connect_active = true;
                file_log("This computer's player is now the active device");
            }
            PlayerEvent::SessionDisconnected { .. } => {
                {
                    let mut guard = state.lock().unwrap();
                    guard.local_connect_active = false;
                    guard.local_playing = false;
                    guard.play_watch.stopped();
                }
                crash_restart::note_playing_here(false);
                file_log("This computer's player is no longer the active device");
                // Another device took over, which is then shown at once.
                begin_fast_playback_refresh(&state, Duration::from_secs(4));
            }
            PlayerEvent::VolumeChanged { volume } => {
                // Set from a phone or another Spotify app, or our own change coming back.
                let percent = playback::spotify_volume_to_percent(volume);
                {
                    let mut guard = state.lock().unwrap();
                    guard.local_volume_percent = percent;
                    // Kept for the next start however it was set, so the app doesn't come
                    // back louder than it was left. A mute isn't kept, as with the slider.
                    if volume_to_remember(&guard.config, percent) {
                        guard.config.last_volume_percent = percent;
                        config::save_config_background(&guard.config);
                    }
                }
                let ui_weak = ui_weak.clone();
                let state = Arc::clone(&state);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        show_local_volume(&ui, &state);
                    }
                });
            }
            _ => {}
        }
    }
}

/// Whether a volume this PC's player reports is one to save for the next start: a new one,
/// when volumes are remembered at all. Silence isn't saved, so the app never starts muted.
fn volume_to_remember(config: &AppConfig, percent: i32) -> bool {
    config.remember_volume && percent > 0 && config.last_volume_percent != percent
}

/// Puts this PC's own volume on the slider while it's the one the slider controls,
/// unless the user moved the slider a moment ago and the player hasn't caught up.
fn show_local_volume(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let volume = {
        let guard = state.lock().unwrap();
        let recently_changed = guard.last_volume_change.is_some_and(|at| at.elapsed() < Duration::from_secs(3));
        if recently_changed || !guard.local_volume_is_target() {
            return;
        }
        guard.local_volume_percent
    };
    if ui.get_volume_percent() != volume {
        ui.set_volume_percent(volume);
        ui.set_muted(volume == 0);
    }
}

fn scrobble_accounts(config: &AppConfig) -> scrobble::Accounts {
    scrobble::Accounts {
        lastfm: config.lastfm.clone().filter(|_| scrobble::lastfm_offered()),
        listenbrainz: config.listenbrainz.clone(),
    }
}

/// Shows in Settings who plays are counted for.
fn show_scrobblers(ui: &AppWindow, config: &AppConfig) {
    ui.set_lastfm_offered(scrobble::lastfm_offered());
    ui.set_lastfm_user(config.lastfm.as_ref().map(|session| session.name.clone()).unwrap_or_default().into());
    ui.set_listenbrainz_user(config.listenbrainz.as_ref().map(|user| user.name.clone()).unwrap_or_default().into());
}

/// A service turned the sign-in down, as when access was taken back on its website: it's
/// dropped, and Settings asks for it again.
fn scrobble_sign_ins_lost(state: &Arc<StateMutex<AppState>>, ui_weak: &slint::Weak<AppWindow>, lost: &[scrobble::Lost]) {
    if lost.is_empty() {
        return;
    }
    let config = {
        let mut guard = state.lock().unwrap();
        for service in lost {
            match service {
                scrobble::Lost::Lastfm => guard.config.lastfm = None,
                scrobble::Lost::ListenBrainz => guard.config.listenbrainz = None,
            }
        }
        config::save_config_background(&guard.config);
        guard.config.clone()
    };
    let names = lost
        .iter()
        .map(|service| match service {
            scrobble::Lost::Lastfm => "Last.fm",
            scrobble::Lost::ListenBrainz => "ListenBrainz",
        })
        .collect::<Vec<_>>()
        .join(" and ");
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            show_scrobblers(&ui, &config);
            show_toast(&ui, &format!("{names} needs connecting again in Settings"), true);
        }
    });
}

/// How the last try to reach the hub went.
#[derive(Clone, Copy, Debug, PartialEq)]
enum HubState {
    /// Not tried yet since Spotlight opened.
    Unknown,
    /// It has this many plays, from every device.
    Reached(usize),
    Away,
    /// It no longer takes the key.
    Refused,
}

fn hub_note(host: &str, state: HubState) -> String {
    match state {
        HubState::Unknown => format!("Every device's plays are kept together on {host}."),
        HubState::Reached(1) => format!("Every device's plays are kept together on {host}: 1 so far."),
        HubState::Reached(plays) => format!("Every device's plays are kept together on {host}: {} so far.", grouped(plays as u64)),
        HubState::Away => format!("{host} isn't answering just now. Plays wait here until it does."),
        HubState::Refused => format!("{host} doesn't take this link any more. Disconnect, and paste its new one."),
    }
}

fn show_hub(ui: &AppWindow, config: &AppConfig, state: HubState) {
    let host = config.hub.as_ref().map(hub::HubLink::host).unwrap_or_default();
    ui.set_hub_note(hub_note(&host, state).into());
    ui.set_hub_host(host.into());
}

/// One exchange with the hub: this computer's log goes, everyone's comes back.
async fn hub_exchange(state: &Arc<StateMutex<AppState>>, ui_weak: &slint::Weak<AppWindow>, was: HubState) -> HubState {
    let (link, account) = {
        let guard = state.lock().unwrap();
        (guard.config.hub.clone(), guard.config.account_id.clone())
    };
    let (Some(link), Some(account)) = (link, account) else { return was };
    let now = match hub::sync(&link, &account).await {
        Ok(plays) => HubState::Reached(plays),
        Err(error) => {
            let refused = error.to_string().contains("take the key");
            let now = if refused { HubState::Refused } else { HubState::Away };
            if now != was {
                file_log(&format!("Hub: {} didn't take the listening log ({error:#}). It waits here.", link.host()));
            }
            now
        }
    };
    if now != was {
        if let HubState::Reached(plays) = now {
            file_log(&format!("Hub: {} has this computer's listening log, and {plays} plays from every device.", link.host()));
        }
        let (state, ui_weak) = (Arc::clone(state), ui_weak.clone());
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                // Only if it's still the hub that was asked.
                let config = state.lock().unwrap().config.clone();
                if config.hub.as_ref() == Some(&link) {
                    show_hub(&ui, &config, now);
                }
            }
        });
    }
    now
}

/// How often the hub is looked at for a log that changed, and how long it may go unasked
/// when nothing did, which still brings in what the other devices played.
const HUB_LOOK: Duration = Duration::from_secs(10 * 60);
const HUB_ASK_ANYWAY: Duration = Duration::from_secs(60 * 60);

/// Sends the listening log to the hub soon after Spotlight opens, and then whenever it has
/// changed.
fn keep_hub_in_step(runtime: &tokio::runtime::Runtime, state: &Arc<StateMutex<AppState>>, ui_weak: &slint::Weak<AppWindow>) {
    let (state, ui_weak) = (Arc::clone(state), ui_weak.clone());
    runtime.spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        let mut was = HubState::Unknown;
        let mut sent: Option<(Option<std::time::SystemTime>, Instant)> = None;
        loop {
            let account = {
                let guard = state.lock().unwrap();
                guard.config.hub.as_ref().and(guard.config.account_id.clone())
            };
            if let Some(account) = account {
                let changed = listening::changed_at(&account);
                let due = sent.is_none_or(|(at, when)| at != changed || when.elapsed() >= HUB_ASK_ANYWAY) || !matches!(was, HubState::Reached(_));
                if due {
                    was = hub_exchange(&state, &ui_weak, was).await;
                    sent = matches!(was, HubState::Reached(_)).then(|| (changed, Instant::now()));
                }
            } else {
                (was, sent) = (HubState::Unknown, None);
            }
            tokio::time::sleep(HUB_LOOK).await;
        }
    });
}

/// Connecting the hub with the link pasted in, once the hub has answered to it.
fn connect_hub(runtime: &tokio::runtime::Runtime, state: &Arc<StateMutex<AppState>>, ui_weak: &slint::Weak<AppWindow>, link: String) {
    if link.trim().is_empty() {
        return;
    }
    let Some((address, key)) = hub::split_link(&link) else {
        if let Some(ui) = ui_weak.upgrade() {
            show_toast(&ui, "That isn't a hub's link", true);
        }
        return;
    };
    if let Some(ui) = ui_weak.upgrade() {
        ui.set_hub_checking(true);
    }
    let (state, ui_weak) = (Arc::clone(state), ui_weak.clone());
    runtime.spawn(async move {
        let result = hub::hello(&address, &key).await;
        let config = result.as_ref().ok().map(|_| {
            let mut guard = state.lock().unwrap();
            let device = hub::device_for(&guard.config.device_name);
            guard.config.hub = Some(hub::HubLink { address: address.clone(), key: key.clone(), device });
            config::save_config_background(&guard.config);
            guard.config.clone()
        });
        if let Err(error) = &result {
            file_log(&format!("Hub: {address} wasn't connected ({error:#})."));
        }
        let connected = config.is_some();
        let (ui_weak_then, message) = (ui_weak.clone(), result.err().map(|error| error.to_string()));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak_then.upgrade() else { return };
            ui.set_hub_checking(false);
            match config {
                Some(config) => {
                    ui.set_hub_entry("".into());
                    show_hub(&ui, &config, HubState::Unknown);
                    show_toast(&ui, "Home hub connected", false);
                }
                None => {
                    let message = message.unwrap_or_default();
                    let words = if message.contains("key") { "The hub doesn't take that link's key" } else if message.contains("isn't a Spotlight hub") { "That isn't a Spotlight hub" } else { "The hub didn't answer" };
                    show_toast(&ui, words, true);
                }
            }
        });
        if connected {
            hub_exchange(&state, &ui_weak, HubState::Unknown).await;
        }
    });
}

// ── Control from other apps ──────────────────────────────────────────────────────────────

/// Shows the control's switch and link, and starts or stops listening to match the setting.
fn apply_remote_control(ui: &AppWindow, runtime: &Arc<Runtime>, state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi) {
    let key = {
        let mut guard = state.lock().unwrap();
        if guard.config.remote_control && guard.config.remote_key.is_empty() {
            guard.config.remote_key = remote::new_key();
            config::save_config_background(&guard.config);
        }
        guard.config.remote_control.then(|| guard.config.remote_key.clone())
    };
    ui.set_remote_control(key.is_some());
    ui.set_remote_link(key.as_deref().map(remote::link).unwrap_or_default().into());
    ui.set_remote_note(SharedString::new());
    let handler = remote_handler(ui.as_weak(), Arc::clone(runtime), Arc::clone(state), spotify_api.clone());
    let ui_weak = ui.as_weak();
    runtime.spawn(async move {
        let on = key.is_some();
        let result = remote::serve(key, handler).await;
        match &result {
            Ok(()) if on => file_log(&format!("Remote: other apps can control Spotlight on port {}", remote::PORT)),
            Ok(()) => {}
            Err(error) => file_log(&format!("Remote: couldn't listen ({error})")),
        }
        let note = match result {
            Ok(()) => String::new(),
            Err(error) => format!("Other apps can't reach Spotlight: {error}."),
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_remote_note(note.into());
            }
        });
    });
}

fn remote_handler(
    ui_weak: slint::Weak<AppWindow>,
    runtime: Arc<Runtime>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
) -> remote::Handler {
    Arc::new(move |request| {
        let ui_weak = ui_weak.clone();
        let runtime = Arc::clone(&runtime);
        let state = Arc::clone(&state);
        let spotify_api = spotify_api.clone();
        Box::pin(async move {
            if request != remote::Request::NowPlaying {
                file_log(&format!("Remote: {request:?}"));
            }
            let answer = remote_request(ui_weak, runtime, state, spotify_api, request).await;
            if let Err(error) = &answer {
                file_log(&format!("Remote: couldn't ({error})"));
            }
            answer
        })
    })
}

/// Runs `f` on the window's thread, where the player bar lives, and brings back its answer.
async fn on_ui<T: Send + 'static>(ui_weak: &slint::Weak<AppWindow>, f: impl FnOnce(&AppWindow) -> T + Send + 'static) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let ui_weak = ui_weak.clone();
    slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            let _ = tx.send(f(&ui));
        }
    })
    .map_err(|_| "Spotlight is closing.".to_string())?;
    rx.await.map_err(|_| "Spotlight is closing.".to_string())
}

/// What an app asked to play, once found.
enum Asked {
    Song(FullTrack),
    Card(home::HomeCard),
    /// Nothing is sure enough to play: these are offered instead, for the app to ask which.
    Choose { note: String, choices: Vec<serde_json::Value> },
}

impl Asked {
    /// How the answer names it.
    fn said(&self) -> String {
        match self {
            Self::Choose { note, .. } => note.clone(),
            Self::Song(track) => format!("{} by {}", track.name, track.artists.iter().map(|artist| artist.name.as_str()).collect::<Vec<_>>().join(", ")),
            Self::Card(card) => match card.kind {
                home::CardKind::Artist => format!("songs by {}", card.title),
                home::CardKind::Album => format!("the album {}", card.title),
                _ => format!("the playlist {}", card.title),
            },
        }
    }
}

fn asked_card(kind: home::CardKind, uri: String, title: String) -> Asked {
    Asked::Card(home::HomeCard { title, subtitle: String::new(), uri, image_url: None, kind })
}

/// One of the user's own playlists, by name: the same name, or with `loosely`, the only one
/// whose name holds the words asked for.
fn own_playlist(state: &StateMutex<AppState>, query: &str, loosely: bool) -> Option<(String, String)> {
    let wanted = remote::playlist_words(query);
    let said = remote::plain(query);
    if wanted.len() < 2 {
        return None;
    }
    let guard = state.lock().unwrap();
    let playlists = &guard.config.library_snapshot.playlists;
    let exact = playlists.iter().find(|playlist| {
        let name = remote::plain(&playlist.name);
        name == wanted || name == said
    });
    let near = || {
        let mut near = playlists.iter().filter(|playlist| remote::name_is_near(&playlist.name, &wanted));
        let first = near.next();
        first.filter(|_| loosely && near.next().is_none())
    };
    exact.or_else(near).map(|playlist| (playlist.uri.clone(), playlist.name.clone()))
}

/// The artists of each song in the library's playlists, as `remote::plain` names, kept by
/// playlist and the version it was read at, so "my NF playlist" reads each playlist once.
static PLAYLIST_ARTISTS: Mutex<Option<HashMap<String, (String, Vec<Vec<String>>)>>> = Mutex::new(None);

fn artists_of(songs: &[FullTrack]) -> Vec<Vec<String>> {
    songs.iter().map(|song| song.artists.iter().map(|artist| remote::plain(&artist.name)).collect()).collect()
}

/// Each library playlist's songs' artists: from the songs already loaded when they're all
/// there, else from what was read for an earlier request, else read now, a few at a time.
async fn playlist_artists(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
) -> Vec<(String, String, Vec<Vec<String>>)> {
    let mut known = Vec::new();
    let mut missing = Vec::new();
    {
        let guard = state.lock().unwrap();
        let kept = PLAYLIST_ARTISTS.lock().unwrap();
        for playlist in &guard.config.library_snapshot.playlists {
            let version = playlist.snapshot_id.clone().unwrap_or_default();
            let loaded = guard.playlist_track_cache.get(&playlist.uri).filter(|songs| playlist.track_count.is_some_and(|total| songs.len() >= total as usize));
            let earlier = kept.as_ref().and_then(|kept| kept.get(&playlist.uri)).filter(|(at, _)| !version.is_empty() && *at == version);
            match (loaded, earlier) {
                (Some(songs), _) => known.push((playlist.uri.clone(), playlist.name.clone(), artists_of(songs))),
                (None, Some((_, artists))) => known.push((playlist.uri.clone(), playlist.name.clone(), artists.clone())),
                (None, None) => missing.push((playlist.uri.clone(), playlist.name.clone(), version)),
            }
        }
    }
    // Reading 100 playlists takes a few seconds the first time; more would keep the app waiting.
    missing.truncate(100);
    for group in missing.chunks(4) {
        let read = spotify::join_in_order(group.iter().map(|(uri, _, _)| async move {
            let id = uri.rsplit(':').next().unwrap_or_default();
            spotify_api.playlist_tracks(token, id, 0, 1000).await.map(|part| artists_of(&part.items))
        }))
        .await;
        let mut kept = PLAYLIST_ARTISTS.lock().unwrap();
        let kept = kept.get_or_insert_with(HashMap::new);
        for ((uri, name, version), artists) in group.iter().zip(read) {
            match artists {
                Ok(artists) => {
                    kept.insert(uri.clone(), (version.clone(), artists.clone()));
                    known.push((uri.clone(), name.clone(), artists));
                }
                Err(error) => file_log(&format!("Remote: couldn't read the songs of the playlist {name}: {error}")),
            }
        }
    }
    known
}

/// For "my NF playlist" when no playlist has that name: the user's playlists whose names hold
/// the words, then those with the most songs by an artist of that name, for the app to offer.
async fn own_playlist_choices(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    query: &str,
) -> Result<Asked, String> {
    let wanted = remote::playlist_words(query);
    let playlists = playlist_artists(state, spotify_api, token).await;
    let by = |artists: &Vec<Vec<String>>| artists.iter().filter(|song| song.iter().any(|artist| *artist == wanted)).count();
    let mut choices: Vec<serde_json::Value> = Vec::new();
    for (uri, name, artists) in playlists.iter().filter(|(_, name, _)| remote::name_is_near(name, &wanted)).take(5) {
        choices.push(serde_json::json!({ "name": name, "uri": uri, "why": "its name", "songs_by_artist": by(artists), "songs": artists.len() }));
    }
    let mut most = playlists.iter().map(|(uri, name, artists)| (by(artists), uri, name, artists.len())).filter(|(count, ..)| *count > 0).collect::<Vec<_>>();
    most.sort_by(|a, b| b.0.cmp(&a.0));
    for (count, uri, name, songs) in most.into_iter().filter(|(_, uri, ..)| !playlists.iter().any(|(near, name, _)| near == *uri && remote::name_is_near(name, &wanted))).take(5) {
        choices.push(serde_json::json!({ "name": name, "uri": uri, "why": "songs by the artist", "songs_by_artist": count, "songs": songs }));
    }
    if choices.is_empty() {
        return Err(format!("There's no playlist called \"{wanted}\" in the library, and none of its playlists has a name like it or songs by an artist called that."));
    }
    let note = format!("There's no playlist called \"{wanted}\" in the library. These might be the one meant: ask which, then play it by its uri.");
    Ok(Asked::Choose { note, choices })
}

fn plain_error(error: anyhow::Error) -> String {
    error.to_string()
}

/// Works out what `query` asks for. Links are exact; the user's own playlists come before
/// Spotify's catalogue; and with no kind given, an artist whose name is the query wins, then
/// the best song.
async fn find_asked(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    query: &str,
    kind: remote::Kind,
) -> Result<Asked, String> {
    use home::CardKind;
    use remote::Kind;
    if let Some((what, id)) = remote::spotify_link(query) {
        return Ok(match what {
            "track" => Asked::Song(spotify_api.track(token, id).await.map_err(plain_error)?),
            "artist" => asked_card(CardKind::Artist, format!("spotify:artist:{id}"), spotify_api.artist_name(token, id).await.map_err(plain_error)?),
            "album" => asked_card(CardKind::Album, format!("spotify:album:{id}"), "from the link".into()),
            _ => asked_card(CardKind::Playlist, format!("spotify:playlist:{id}"), "from the link".into()),
        });
    }
    if matches!(kind, Kind::Any | Kind::Playlist) {
        if remote::means_liked_songs(query) {
            return Ok(asked_card(CardKind::LikedSongs, LIKED_SONGS_PLAYLIST_URI.into(), "Liked Songs".into()));
        }
        let mine = remote::says_mine(query);
        let a_playlist = kind == Kind::Playlist || remote::says_playlist(query);
        if let Some((uri, name)) = own_playlist(state, query, a_playlist && !mine) {
            return Ok(asked_card(CardKind::Playlist, uri, name));
        }
        // A playlist asked for is looked for among the user's own first: the owner wants
        // theirs, and "my NF playlist" never means a stranger's of that name.
        if a_playlist {
            match own_playlist_choices(state, spotify_api, token, query).await {
                Ok(choices) => return Ok(choices),
                Err(error) if mine => return Err(error),
                Err(_) => {}
            }
        }
    }
    let types = match kind {
        Kind::Any => "track,artist,album,playlist",
        Kind::Song => "track",
        Kind::Artist => "artist",
        Kind::Album => "album",
        Kind::Playlist => "playlist",
    };
    // "Animals by Maroon 5" finds more as "Animals Maroon 5".
    let words = format!(" {query} ").replace(" by ", " ");
    let found = spotify_api.search_everything(token, words.trim(), types, 5).await.map_err(plain_error)?;
    let wanted = remote::plain(query);
    let artist = |exact_only: bool| {
        let exact = found.artists.iter().find(|artist| remote::plain(&artist.name) == wanted);
        exact.or(if exact_only { None } else { found.artists.first() }).map(|artist| asked_card(CardKind::Artist, artist.uri.clone(), artist.name.clone()))
    };
    let album = || found.albums.first().map(|album| asked_card(CardKind::Album, album.uri.clone(), album.name.clone()));
    let playlist = || found.playlists.first().map(|playlist| asked_card(CardKind::Playlist, playlist.uri.clone(), playlist.name.clone()));
    let song = || found.tracks.first().cloned().map(Asked::Song);
    let chosen = match kind {
        Kind::Any => artist(true).or_else(song).or_else(|| artist(false)).or_else(album).or_else(playlist),
        Kind::Song => song(),
        Kind::Artist => artist(false),
        Kind::Album => album(),
        Kind::Playlist => playlist(),
    };
    chosen.ok_or_else(|| format!("Nothing on Spotify matches \"{query}\"."))
}

/// A song for the queue: from a link, or the best match.
async fn find_song(spotify_api: &spotify::SpotifyApi, token: &TokenStore, query: &str) -> Result<FullTrack, String> {
    if let Some(("track", id)) = remote::spotify_link(query) {
        return spotify_api.track(token, id).await.map_err(plain_error);
    }
    let words = format!(" {query} ").replace(" by ", " ");
    let found = spotify_api.search_tracks(token, words.trim(), 1).await.map_err(plain_error)?;
    found.into_iter().next().ok_or_else(|| format!("No song on Spotify matches \"{query}\"."))
}

fn song_line(track: &FullTrack) -> String {
    format!("{} – {}", track.name, track.artists.iter().map(|artist| artist.name.as_str()).collect::<Vec<_>>().join(", "))
}

/// The player bar as it stands, and what comes next.
async fn now_playing_answer(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>) -> Result<serde_json::Value, String> {
    let shown = on_ui(ui_weak, |ui| {
        let device = Some(ui.get_playing_device_name()).filter(|name| !name.is_empty()).unwrap_or_else(|| ui.get_active_device_name());
        serde_json::json!({
            "uri": ui.get_current_track_uri().to_string(),
            "song": ui.get_track_title().to_string(),
            "artists": ui.get_track_artists().iter().map(|artist| artist.to_string()).filter(|artist| !artist.is_empty()).collect::<Vec<_>>(),
            "album": ui.get_track_album().to_string(),
            "playing": ui.get_is_playing(),
            "position": format_time(ui.get_progress_ms()),
            "length": format_time(ui.get_progress_max_ms()),
            "device": device.to_string(),
            "volume": ui.get_volume_percent(),
            "shuffle": ui.get_shuffle_enabled(),
            "repeat": match ui.get_repeat_mode().as_str() { "context" => "list", "track" => "song", _ => "off" },
            "liked": ui.get_track_liked(),
        })
    })
    .await?;
    if shown["uri"].as_str().unwrap_or_default().is_empty() {
        return Ok(serde_json::json!({ "playing": false, "song": null, "note": "Nothing is playing or paused in Spotlight." }));
    }
    let mut shown = shown;
    let next: Vec<String> = current_queue_tracks(state).iter().take(5).map(song_line).collect();
    shown["next_up"] = serde_json::json!(next);
    Ok(shown)
}

/// The player bar once a change has had a moment to show: until the song differs from
/// `before`, or a couple of seconds at most.
async fn now_playing_after(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, before: Option<String>) -> Result<serde_json::Value, String> {
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let uri = on_ui(ui_weak, |ui| ui.get_current_track_uri().to_string()).await?;
        if before.as_ref().map_or(true, |before| *before != uri) {
            break;
        }
    }
    now_playing_answer(ui_weak, state).await
}

async fn remote_request(
    ui_weak: slint::Weak<AppWindow>,
    runtime: Arc<Runtime>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    request: remote::Request,
) -> Result<serde_json::Value, String> {
    use remote::{Control, Request};
    use serde_json::json;
    if request == Request::NowPlaying {
        return now_playing_answer(&ui_weak, &state).await;
    }
    if state.lock().unwrap().token.is_none() {
        return Err("Spotlight isn't connected to Spotify. Connect it in Settings → Account.".into());
    }
    let token = || async { current_token(&state).await.map_err(plain_error) };
    let current_uri = || on_ui(&ui_weak, |ui| ui.get_current_track_uri().to_string());
    match request {
        Request::NowPlaying => unreachable!(),
        Request::Play { query, kind } => {
            let asked = find_asked(&state, &spotify_api, &token().await?, &query, kind).await?;
            let said = asked.said();
            if let Asked::Choose { choices, .. } = &asked {
                return Ok(json!({ "started": null, "not_played": said, "choices": choices }));
            }
            let before = current_uri().await?;
            match asked {
                Asked::Song(track) => {
                    let (state, runtime, spotify_api) = (Arc::clone(&state), Arc::clone(&runtime), spotify_api.clone());
                    on_ui(&ui_weak, move |ui| {
                        state.lock().unwrap().playlist_track_cache.insert(ASKED_URI.to_string(), vec![track]);
                        note_playing_source(&state, None);
                        play_from_list(&ui.as_weak(), &runtime, &state, &spotify_api, ASKED_URI.to_string(), 0, PlayFrom::Elsewhere);
                    })
                    .await?;
                }
                Asked::Card(card) => {
                    let (done, started) = tokio::sync::oneshot::channel();
                    let (state, runtime, spotify_api) = (Arc::clone(&state), Arc::clone(&runtime), spotify_api.clone());
                    on_ui(&ui_weak, move |ui| play_card(ui.as_weak(), &runtime, &state, &spotify_api, card, Some(done))).await?;
                    started.await.map_err(|_| "Spotlight is closing.".to_string())??;
                }
                Asked::Choose { .. } => {}
            }
            Ok(json!({ "started": said, "now": now_playing_after(&ui_weak, &state, Some(before)).await? }))
        }
        Request::Control(Control::Next(times)) => {
            let before = current_uri().await?;
            for time in 0..times {
                if time > 0 {
                    // A moment between, so each skip lands on the song the last one reached.
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                on_ui(&ui_weak, |ui| ui.invoke_next_track()).await?;
            }
            Ok(json!({ "done": format!("Skipped {times}"), "now": now_playing_after(&ui_weak, &state, Some(before)).await? }))
        }
        Request::Control(Control::Previous) => {
            let before = current_uri().await?;
            on_ui(&ui_weak, |ui| ui.invoke_previous_track()).await?;
            Ok(json!({ "done": "Went back", "now": now_playing_after(&ui_weak, &state, Some(before)).await? }))
        }
        Request::Control(control) => {
            let done = on_ui(&ui_weak, move |ui| -> Result<String, String> {
                let has_song = !ui.get_current_track_uri().is_empty();
                Ok(match control {
                    Control::Pause => {
                        if ui.get_is_playing() {
                            ui.invoke_play_pause();
                        }
                        "Paused".into()
                    }
                    Control::Resume | Control::PlayPause => {
                        let playing = ui.get_is_playing();
                        if control == Control::PlayPause || !playing {
                            ui.invoke_play_pause();
                        }
                        if control == Control::PlayPause && playing { "Paused".into() } else { "Playing".into() }
                    }
                    Control::Shuffle(on) => {
                        if ui.get_shuffle_enabled() != on {
                            ui.invoke_toggle_shuffle();
                        }
                        format!("Shuffle {}", if on { "on" } else { "off" })
                    }
                    Control::Repeat(mode) => {
                        for _ in 0..3 {
                            if ui.get_repeat_mode().as_str() == mode {
                                break;
                            }
                            ui.invoke_cycle_repeat();
                        }
                        format!("Repeat {}", match mode { "context" => "the list", "track" => "the song", _ => "off" })
                    }
                    Control::Like(like) => {
                        if !has_song {
                            return Err("Nothing is playing to like.".into());
                        }
                        if ui.get_track_liked() != like {
                            ui.invoke_toggle_like();
                        }
                        if like { "Liked".into() } else { "Taken out of Liked Songs".into() }
                    }
                    Control::Next(_) | Control::Previous => unreachable!(),
                })
            })
            .await??;
            Ok(json!({ "done": done }))
        }
        Request::Volume { percent, change } => {
            let volume = on_ui(&ui_weak, move |ui| {
                let target = percent.unwrap_or_else(|| ui.get_volume_percent() + change.unwrap_or(0)).clamp(0, 100);
                ui.set_volume_percent(target);
                ui.set_muted(target == 0);
                ui.invoke_set_volume(target);
                target
            })
            .await?;
            Ok(json!({ "volume": volume }))
        }
        Request::Seek { seconds } => {
            let at = on_ui(&ui_weak, move |ui| -> Result<i32, String> {
                if ui.get_current_track_uri().is_empty() {
                    return Err("Nothing is playing.".into());
                }
                let ms = ((seconds * 1000.0) as i32).min(ui.get_progress_max_ms());
                ui.set_progress_ms(ms);
                ui.set_elapsed(format_time(ms).into());
                ui.invoke_seek_to(ms);
                Ok(ms)
            })
            .await??;
            Ok(json!({ "position": format_time(at) }))
        }
        Request::Queue { query, next } => {
            let token = token().await?;
            let track = find_song(&spotify_api, &token, &query).await?;
            let line = song_line(&track);
            let (here, device_id) = {
                let guard = state.lock().unwrap();
                (guard.local_is_active(), guard.device_id.clone())
            };
            if here {
                let state = Arc::clone(&state);
                on_ui(&ui_weak, move |ui| {
                    edit_queue(ui, &state, |tracks, _| if next { tracks.insert(0, track) } else { tracks.push(track) });
                })
                .await?;
            } else if next {
                return Err("Play next only works while Spotlight itself is playing. Add it to the end instead.".into());
            } else {
                within(REMOTE_COMMAND_LIMIT, spotify_api.add_to_queue(&token, device_id.as_deref(), &track.uri)).await.map_err(plain_error)?;
            }
            Ok(json!({ "queued": line, "next": next }))
        }
        Request::Search { query, kind } => {
            use remote::Kind;
            let types = match kind {
                Kind::Any => "track,artist,album,playlist",
                Kind::Song => "track",
                Kind::Artist => "artist",
                Kind::Album => "album",
                Kind::Playlist => "playlist",
            };
            let found = spotify_api.search_everything(&token().await?, &query, types, 5).await.map_err(plain_error)?;
            let listed = |items: &[spotify::FoundItem]| -> Vec<serde_json::Value> {
                items.iter().map(|item| json!({ "name": item.name, "by": item.by, "uri": item.uri })).collect()
            };
            let yours: Vec<serde_json::Value> = if matches!(kind, Kind::Any | Kind::Playlist) {
                let wanted = remote::playlist_words(&query);
                let guard = state.lock().unwrap();
                guard
                    .config
                    .library_snapshot
                    .playlists
                    .iter()
                    .filter(|playlist| remote::name_is_near(&playlist.name, &wanted))
                    .take(5)
                    .map(|playlist| json!({ "name": playlist.name, "uri": playlist.uri }))
                    .collect()
            } else {
                Vec::new()
            };
            Ok(json!({
                "songs": found.tracks.iter().map(|track| json!({ "name": track.name, "by": song_line(track).split_once(" – ").map(|(_, by)| by.to_string()), "album": track.album.name, "uri": track.uri })).collect::<Vec<_>>(),
                "artists": listed(&found.artists),
                "albums": listed(&found.albums),
                "playlists": listed(&found.playlists),
                "your_playlists": yours,
            }))
        }
        Request::Devices => {
            let guard = state.lock().unwrap();
            let devices: Vec<serde_json::Value> = guard
                .available_device_ids
                .iter()
                .zip(&guard.available_device_names)
                .map(|(id, name)| {
                    json!({
                        "name": name,
                        "playing_here": guard.active_device_id.as_ref() == Some(id),
                        "this_computer": *name == guard.config.device_name,
                    })
                })
                .collect();
            Ok(json!({ "devices": devices }))
        }
        Request::SwitchDevice { name } => {
            let (index, chosen) = {
                let guard = state.lock().unwrap();
                let wanted = remote::plain(&name);
                let this_computer = matches!(wanted.as_str(), "this computer" | "here" | "this pc" | "computer" | "pc" | "spotlight");
                let names = &guard.available_device_names;
                let index = if this_computer {
                    names.iter().position(|known| *known == guard.config.device_name)
                } else {
                    names
                        .iter()
                        .position(|known| remote::plain(known) == wanted)
                        .or_else(|| names.iter().position(|known| remote::plain(known).contains(&wanted) || wanted.contains(&remote::plain(known))))
                };
                let Some(index) = index else {
                    let known = names.join(", ");
                    return Err(format!("No device called \"{name}\". Spotify lists: {known}."));
                };
                (index, names[index].clone())
            };
            on_ui(&ui_weak, move |ui| ui.invoke_activate_device(index as i32)).await?;
            Ok(json!({ "moving_to": chosen }))
        }
    }
}

/// Sends the plays that waited, as when the last ones went while offline.
fn send_waiting_scrobbles(runtime: &tokio::runtime::Runtime, state: &Arc<StateMutex<AppState>>, ui_weak: &slint::Weak<AppWindow>) {
    let accounts = scrobble_accounts(&state.lock().unwrap().config);
    if !accounts.any() {
        return;
    }
    let (state, ui_weak) = (Arc::clone(state), ui_weak.clone());
    runtime.spawn(async move {
        let sent = scrobble::send(&accounts, None).await;
        scrobble_sign_ins_lost(&state, &ui_weak, &sent.lost);
    });
}

/// Connecting Last.fm: approved in the browser, which Spotlight then waits for. Pressed again
/// while it waits, it stops waiting.
fn connect_lastfm(runtime: &tokio::runtime::Runtime, state: &Arc<StateMutex<AppState>>, ui_weak: &slint::Weak<AppWindow>) {
    static ATTEMPT: AtomicU64 = AtomicU64::new(0);
    let attempt = ATTEMPT.fetch_add(1, Ordering::SeqCst) + 1;
    let Some(ui) = ui_weak.upgrade() else { return };
    if ui.get_lastfm_waiting() {
        ui.set_lastfm_waiting(false);
        return;
    }
    ui.set_lastfm_waiting(true);
    let (state, ui_weak) = (Arc::clone(state), ui_weak.clone());
    runtime.spawn(async move {
        let still_wanted = || ATTEMPT.load(Ordering::SeqCst) == attempt;
        let result: Result<Option<scrobble::LastfmSession>> = async {
            let token = scrobble::lastfm_token().await?;
            let _ = webbrowser::open(&scrobble::lastfm_approve_url(&token));
            // Last.fm's tokens last an hour; ten minutes is plenty to press Allow.
            for _ in 0..200 {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if !still_wanted() {
                    return Ok(None);
                }
                if let Some(session) = scrobble::lastfm_session(&token).await? {
                    return Ok(Some(session));
                }
            }
            Err(anyhow!("Spotlight wasn't approved in time"))
        }
        .await;
        if !still_wanted() {
            return;
        }
        let config = match &result {
            Ok(Some(session)) => {
                let mut guard = state.lock().unwrap();
                guard.config.lastfm = Some(session.clone());
                config::save_config_background(&guard.config);
                Some(guard.config.clone())
            }
            _ => None,
        };
        if config.is_some() {
            send_waiting_scrobbles_now(&state, &ui_weak).await;
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_lastfm_waiting(false);
            match (config, result) {
                (Some(config), _) => {
                    show_scrobblers(&ui, &config);
                    show_toast(&ui, "Last.fm connected", false);
                }
                (None, Err(error)) => {
                    append_log(&ui, &format!("Connecting Last.fm failed: {error}"));
                    show_toast(&ui, "Couldn't connect Last.fm", true);
                }
                (None, Ok(_)) => {}
            }
        });
    });
}

async fn send_waiting_scrobbles_now(state: &Arc<StateMutex<AppState>>, ui_weak: &slint::Weak<AppWindow>) {
    let accounts = scrobble_accounts(&state.lock().unwrap().config);
    let sent = scrobble::send(&accounts, None).await;
    scrobble_sign_ins_lost(state, ui_weak, &sent.lost);
}

/// Connecting ListenBrainz with the user token pasted in, checked with ListenBrainz first.
fn connect_listenbrainz(runtime: &tokio::runtime::Runtime, state: &Arc<StateMutex<AppState>>, ui_weak: &slint::Weak<AppWindow>, token: String) {
    let token = token.trim().to_string();
    if token.is_empty() {
        return;
    }
    if let Some(ui) = ui_weak.upgrade() {
        ui.set_listenbrainz_checking(true);
    }
    let (state, ui_weak) = (Arc::clone(state), ui_weak.clone());
    runtime.spawn(async move {
        let result = scrobble::listenbrainz_user(&token).await;
        let config = result.as_ref().ok().map(|name| {
            let mut guard = state.lock().unwrap();
            guard.config.listenbrainz = Some(scrobble::ListenBrainzUser { name: name.clone(), token: token.clone() });
            config::save_config_background(&guard.config);
            guard.config.clone()
        });
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_listenbrainz_checking(false);
            match config {
                Some(config) => {
                    ui.set_listenbrainz_entry("".into());
                    show_scrobblers(&ui, &config);
                    show_toast(&ui, "ListenBrainz connected", false);
                }
                None => show_toast(&ui, "ListenBrainz doesn't know that token", true),
            }
        });
    });
}

fn disconnect_scrobbler(state: &Arc<StateMutex<AppState>>, ui: &AppWindow, service: scrobble::Lost) {
    let config = {
        let mut guard = state.lock().unwrap();
        match service {
            scrobble::Lost::Lastfm => guard.config.lastfm = None,
            scrobble::Lost::ListenBrainz => guard.config.listenbrainz = None,
        }
        config::save_config_background(&guard.config);
        guard.config.clone()
    };
    let _ = std::thread::Builder::new().name("spotlight-scrobble-forget".into()).spawn(move || scrobble::forget_waiting(service));
    show_scrobblers(ui, &config);
}

/// Adds the song this PC is playing to Recently played once it has played long enough.
/// Spotify doesn't count what librespot plays, so Spotlight keeps that list itself.
/// Last.fm and ListenBrainz hear of it too: as it starts, and again once it has played half
/// way, or four minutes.
fn watch_play(state: &Arc<StateMutex<AppState>>, ui_weak: &slint::Weak<AppWindow>, track_uri: &str, position_ms: u32) {
    let (counting, scrobbling, announcing, accounts) = {
        let mut guard = state.lock().unwrap();
        let counting = guard.play_watch.playing(track_uri, position_ms);
        let generation = guard.play_watch.generation();
        let accounts = scrobble_accounts(&guard.config);
        let (scrobbling, announcing) = if accounts.any() {
            (
                guard.play_watch.scrobble_wait(track_uri, position_ms).map(|wait| (wait, generation)),
                guard.play_watch.announce(track_uri),
            )
        } else {
            (None, None)
        };
        (counting, scrobbling, announcing, accounts)
    };
    if let Some(track) = announcing {
        let listen = scrobble::Listen::of(&track, history::now_ms() / 1000);
        let (state, ui_weak, accounts) = (Arc::clone(state), ui_weak.clone(), accounts.clone());
        tokio::spawn(async move {
            let lost = scrobble::now_playing(&accounts, listen).await;
            scrobble_sign_ins_lost(&state, &ui_weak, &lost);
        });
    }
    if let Some((wait, generation)) = scrobbling {
        let (state, ui_weak) = (Arc::clone(state), ui_weak.clone());
        file_log(&format!("Scrobbling this song in {} s, if it plays on.", wait.as_secs()));
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let (track, accounts) = {
                let mut guard = state.lock().unwrap();
                let Some(track) = guard.play_watch.scrobbles(generation) else { return };
                (track, scrobble_accounts(&guard.config))
            };
            file_log(&format!("Scrobbling \"{}\".", track.name));
            // It counts from when it began, which is as far back as it has played.
            let played_s = history::scrobbles_at_ms(track.duration_ms).unwrap_or(0) as i64 / 1000;
            let listen = scrobble::Listen::of(&track, history::now_ms() / 1000 - played_s);
            let sent = scrobble::send(&accounts, Some(listen)).await;
            scrobble_sign_ins_lost(&state, &ui_weak, &sent.lost);
        });
    }
    let Some((wait, generation)) = counting else { return };
    let state = Arc::clone(state);
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        let (track, session) = {
            let mut guard = state.lock().unwrap();
            let Some(track) = guard.play_watch.counts(generation) else { return };
            (track, guard.session)
        };
        let play = history::Play { at_ms: history::now_ms(), track };
        // Asked as it's written, so an account that became known just before has claimed the
        // plays waiting for it. One that signed out since gets nothing.
        let watched = Arc::clone(&state);
        let whose = move || {
            let guard = state.lock().unwrap();
            (guard.session == session).then(|| guard.config.account_id.clone())
        };
        let _ = tokio::task::spawn_blocking(move || history::record(whose, play)).await;
        // The listening log heard of it as it counted. While it plays on, it hears how far.
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if !watched.lock().unwrap().play_watch.plays_on(generation) {
                return;
            }
        }
    });
}

/// Notes in the log when the audio ran out since the last note, which is heard as a click or a
/// gap. Each time, Windows is kept a little more ahead, so it shouldn't happen again soon.
fn note_audio_dropouts(ui_weak: &slint::Weak<AppWindow>) {
    static NOTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let total = audio_output::UNDERRUNS.load(std::sync::atomic::Ordering::Relaxed);
    let new = total.saturating_sub(NOTED.swap(total, std::sync::atomic::Ordering::Relaxed));
    if new == 0 {
        return;
    }
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            let times = if new == 1 { "once".to_string() } else { format!("{new} times") };
            write_log(&ui, &format!("The audio ran out {times} while playing, so Spotlight now keeps a little more ready."));
        }
    });
}

fn apply_local_player_position_event(
    ui_weak: &slint::Weak<AppWindow>,
    state: &Arc<StateMutex<AppState>>,
    track_uri: String,
    position_ms: i32,
    // `None` leaves playing or paused as it was.
    is_playing: Option<bool>,
    engine_generation: u64,
) {
    let is_playing = {
        let mut guard = state.lock().unwrap();
        if guard.playback_engine_generation != engine_generation {
            return;
        }
        let matches_current = guard.current_track_uri.as_deref() == Some(track_uri.as_str())
            || guard.optimistic_track_uri.as_deref() == Some(track_uri.as_str())
            || guard.latest_local_track_uri.as_deref() == Some(track_uri.as_str());
        if !matches_current {
            return;
        }
        let is_playing = is_playing.unwrap_or(guard.local_playing);
        guard.local_playing = is_playing;
        crash_restart::note_playing_here(is_playing);
        if is_playing {
            if let Some(own) = guard.own_device_id() {
                guard.local_device_id = Some(own.clone());
                guard.active_device_id = Some(own.clone());
                guard.preferred_device_id = Some(own.clone());
                guard.device_id = Some(own);
            }
        }
        let duration = guard.playback_clock.duration_ms;
        guard.playback_clock.sync(position_ms, duration, is_playing);
        is_playing
    };
    let ui_weak = ui_weak.clone();
    let state = Arc::clone(state);
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            if state.lock().unwrap().playback_engine_generation != engine_generation {
                return;
            }
            ui.set_is_playing(is_playing);
            if is_playing {
                // Back from another device, the slider shows this PC's volume again.
                show_local_volume(&ui, &state);
            }
            show_progress(&ui, position_ms);
            ui.set_connection_status(if is_playing {
                "Connected - Playing".into()
            } else {
                "Connected - Paused".into()
            });
            // A seek moves nothing else Windows hears about.
            now_playing_changed(&ui, &state);
        }
    });
}

thread_local! {
    static NOW_PLAYING_TIMER: slint::Timer = slint::Timer::default();
}

/// Tells Windows' media controls and the taskbar's buttons about the song. Changes come in
/// bursts, such as the title, the artists and the cover, so this waits for the last of them.
fn now_playing_changed(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let ui_weak = ui.as_weak();
    let state = Arc::clone(state);
    NOW_PLAYING_TIMER.with(|timer| {
        timer.start(slint::TimerMode::SingleShot, Duration::from_millis(40), move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let has_song = !ui.get_current_track_uri().is_empty() && ui.get_track_title() != "Nothing playing";
            let playing = has_song && ui.get_is_playing();
            let (position, art_url) = {
                let guard = state.lock().unwrap();
                (guard.playback_clock.displayed_progress_ms(), guard.current_album_art_url.clone())
            };
            let song = has_song.then(|| media_controls::Song {
                title: ui.get_track_title().to_string(),
                artist: ui.get_track_artists().iter().filter(|name| !name.is_empty()).map(|name| name.to_string()).collect::<Vec<_>>().join(", "),
                album: ui.get_track_album().to_string(),
                art_url,
                duration_ms: ui.get_progress_max_ms(),
            });
            media_controls::show(song.as_ref(), playing, position);
            taskbar::show_playing(has_song, playing);
            note_left_off(&ui, &state);
        });
    });
}

/// Where the music is now, to pick up from next time. Nothing while nothing is in the player bar,
/// so the last place stays.
fn left_off_now(state: &Arc<StateMutex<AppState>>) -> Option<left_off::LeftOff> {
    let upcoming = current_queue_tracks(state);
    let guard = state.lock().ok()?;
    let (shuffle, repeat) = guard.left_off_modes.clone();
    if let Some(parked) = guard.parked.as_ref() {
        // Not played since Spotlight opened, though Next up or the place in the song may have
        // been changed. Its place stays put while it's starting, in case it doesn't.
        return Some(left_off::LeftOff { upcoming, shuffle, repeat, ..parked.clone() });
    }
    let position_ms = guard.playback_clock.displayed_progress_ms().max(0);
    let track = guard.now_playing.clone().filter(|track| guard.current_track_uri.as_deref() == Some(track.uri.as_str()))?;
    let list_uri = guard.active_queue_playlist_uri.clone();
    // A song from search starts by itself, not with its list.
    let rest = if plays_alone(&list_uri) { Vec::new() } else { left_off::rest_of_list(list_as_played(&guard), &track.uri, &upcoming, shuffle) };
    Some(left_off::LeftOff { track, position_ms, upcoming, rest, list_uri, shuffle, repeat })
}

/// Saves where the music is, as the player bar shows it.
fn note_left_off(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    state.lock().unwrap().left_off_modes = (ui.get_shuffle_enabled(), ui.get_repeat_mode().to_string());
    if let Some(left_off) = left_off_now(state) {
        left_off::save_in_background(left_off);
    }
}

/// Puts the song from when Spotlight last closed back in the player bar, paused where it was,
/// with Next up, shuffle and repeat as they were. Playing it carries on from there.
fn show_left_off(ui: &AppWindow, state: &Arc<StateMutex<AppState>>, left_off: left_off::LeftOff) {
    let track = left_off.track.clone();
    let position = left_off.position_ms.clamp(0, track.duration_ms.max(0));
    let repeat = if left_off.repeat.is_empty() { "off".to_string() } else { left_off.repeat.clone() };
    let art_url = track.album.images.first().map(|image| image.url.clone());
    let shuffle = left_off.shuffle;
    {
        let mut guard = state.lock().unwrap();
        guard.now_playing = Some(track.clone());
        guard.current_track_uri = Some(track.uri.clone());
        guard.playback_clock.sync(position, track.duration_ms, false);
        guard.queue_override_tracks = left_off.upcoming.clone();
        guard.queue_override_active = true;
        if !left_off.list_uri.is_empty() {
            guard.active_queue_playlist_uri = left_off.list_uri.clone();
            guard.played_whole = None;
        }
        guard.current_album_art_url = art_url.clone();
        guard.left_off_modes = (shuffle, repeat.clone());
        guard.parked = Some(left_off::LeftOff { position_ms: position, ..left_off });
    }
    ui.set_current_track_uri(track.uri.clone().into());
    ui.set_track_title(track.name.clone().into());
    show_track_artists(ui, &track.artists);
    ui.set_track_album(track.album.name.clone().into());
    ui.set_track_release_date(track.album.release_date.clone().unwrap_or_default().into());
    ui.set_progress_max_ms(track.duration_ms.max(1));
    ui.set_duration(format_time(track.duration_ms).into());
    show_progress(ui, position);
    ui.set_is_playing(false);
    ui.set_shuffle_enabled(shuffle);
    ui.set_repeat_mode(repeat.into());
    set_album_art_if_changed(ui, state, art_url.as_deref().and_then(cached_album_art_path));
    repaint_queue(ui, state);
    now_playing_changed(ui, state);
}

/// Where a song that was left carries on from.
#[derive(Clone, Copy)]
enum PickUp {
    WhereItWas,
    FromTheStart,
    NextSong,
}

/// Plays the music that was left when Spotlight last closed, on this PC.
fn pick_up_left_off(ui_weak: &slint::Weak<AppWindow>, runtime: &Arc<Runtime>, state: &Arc<StateMutex<AppState>>, from: PickUp) {
    /// Long enough for the player to start and sign in, short enough that the bar doesn't claim
    /// to play for long when it can't.
    const GIVE_UP_AFTER: Duration = Duration::from_secs(15);
    let Some(ui) = ui_weak.upgrade() else { return };
    let started = Instant::now();
    {
        let mut guard = state.lock().unwrap();
        // It's on its way: another press would only start it twice.
        if guard.picking_up_since.is_some_and(|since| since.elapsed() < GIVE_UP_AFTER) {
            return;
        }
        let Some(parked) = guard.parked.as_ref() else { return };
        music_asked_for();
        let position = match from {
            PickUp::WhereItWas => parked.position_ms,
            PickUp::FromTheStart | PickUp::NextSong => 0,
        };
        guard.picking_up_since = Some(started);
        let duration_ms = guard.playback_clock.duration_ms;
        guard.playback_clock.sync(position, duration_ms, true);
        drop(guard);
        ui.set_is_playing(true);
        ui.set_connection_status("Connected - Playing".into());
        show_progress(&ui, position);
    }

    // The player says when the song starts, which ends this. Should it never say, the bar goes
    // back to how it was rather than claim to play.
    let ui_weak = ui_weak.clone();
    let state = Arc::clone(state);
    {
        let ui_weak = ui_weak.clone();
        let state = Arc::clone(&state);
        runtime.spawn(async move {
            tokio::time::sleep(GIVE_UP_AFTER).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    put_back_left_off(&ui, &state, started);
                }
            });
        });
    }
    runtime.spawn(async move {
        let result = resume_left_off(ui_weak.clone(), Arc::clone(&state), from).await;
        if result.is_ok() {
            begin_fast_playback_refresh(&state, Duration::from_secs(4));
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            put_back_left_off(&ui, &state, started);
            if let Err(error) = result {
                append_log(&ui, &format!("Playback command failed: {error}"));
            }
        });
    });
}

/// Shows the song paused where it was again, after pressing play on it didn't play it.
fn put_back_left_off(ui: &AppWindow, state: &Arc<StateMutex<AppState>>, started: Instant) {
    let mut guard = state.lock().unwrap();
    if guard.picking_up_since != Some(started) {
        return;
    }
    guard.picking_up_since = None;
    let Some(position) = guard.parked.as_ref().map(|parked| parked.position_ms) else { return };
    let duration_ms = guard.playback_clock.duration_ms;
    guard.playback_clock.sync(position, duration_ms, false);
    drop(guard);
    ui.set_is_playing(false);
    ui.set_connection_status("Connected - Paused".into());
    show_progress(ui, position);
}

async fn resume_left_off(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, from: PickUp) -> Result<()> {
    let upcoming = current_queue_tracks(&state);
    let (left_off, position, (shuffle, repeat)) = {
        let guard = state.lock().unwrap();
        let left_off = guard.parked.clone().ok_or_else(|| anyhow!("nothing to carry on with"))?;
        let position = left_off.position_ms.max(0) as u32;
        (left_off, position, guard.left_off_modes.clone())
    };
    let mut uris = left_off::play_order(&left_off, &upcoming);
    let mut shown = track_uris(&upcoming);
    let position = match from {
        PickUp::WhereItWas => position,
        PickUp::FromTheStart => 0,
        PickUp::NextSong => {
            uris.remove(0);
            if !shown.is_empty() {
                shown.remove(0);
            }
            0
        }
    };
    if uris.is_empty() {
        return Err(anyhow!("nothing comes next"));
    }
    if !local_player_is_running(&state) {
        clear_local_playback_engine(&state);
        ensure_local_playback(Arc::clone(&state), ui_weak).await?;
    }
    audio_output::set_paused(false);
    run_local_player_command(state, |engine| engine.resume_list(uris, position, shuffle, &repeat, shown))
}

/// The lyrics in the panel, for which song, and where the song was when last heard of.
/// Lives on the UI thread, like the model it fills.
#[derive(Default)]
struct LyricsView {
    uri: String,
    lyrics: Option<lyrics::Lyrics>,
    generation: u64,
    /// The position then, when that was, and whether the song was playing.
    heard: Option<(u32, Instant, bool)>,
    /// Goes off as the next line starts. Nothing runs between lines.
    next_line: slint::Timer,
}

thread_local! {
    static LYRICS_VIEW: RefCell<LyricsView> = RefCell::new(LyricsView::default());
}

/// Loads the lyrics for the song playing, unless they're already shown or on the way.
fn show_lyrics(ui: &AppWindow, runtime: &Runtime, state: &Arc<StateMutex<AppState>>) {
    let uri = ui.get_current_track_uri().to_string();
    let generation = LYRICS_VIEW.with(|view| {
        let mut view = view.borrow_mut();
        if view.uri == uri && ui.get_lyrics_state() != "error" {
            return None;
        }
        view.uri = uri.clone();
        view.lyrics = None;
        view.next_line.stop();
        view.generation = view.generation.wrapping_add(1);
        Some(view.generation)
    });
    let Some(generation) = generation else {
        sync_lyrics(ui, None);
        return;
    };
    ui.set_lyrics_lines(ModelRc::default());
    ui.set_lyrics_line(-1);
    ui.set_lyrics_provider("".into());
    if !uri.starts_with("spotify:track:") {
        ui.set_lyrics_state("none".into());
        return;
    }
    ui.set_lyrics_state("loading".into());
    let ui_weak = ui.as_weak();
    let state = Arc::clone(state);
    runtime.spawn(async move {
        let result = match spotify_session(&state).await {
            Ok(session) => lyrics::fetch(&session, &uri).await,
            Err(error) => Err(error),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let current = LYRICS_VIEW.with(|view| view.borrow().generation == generation);
            if !current {
                return;
            }
            match result {
                Ok(Some(found)) => {
                    let lines: Vec<LyricLine> = found
                        .lines
                        .iter()
                        .map(|line| LyricLine { words: line.words.as_str().into(), start_ms: line.start_ms.min(i32::MAX as u32) as i32 })
                        .collect();
                    ui.set_lyrics_lines(ModelRc::from(Rc::new(VecModel::from(lines))));
                    ui.set_lyrics_provider(found.provider.as_str().into());
                    ui.set_lyrics_state(if found.synced { "synced" } else { "unsynced" }.into());
                    LYRICS_VIEW.with(|view| view.borrow_mut().lyrics = Some(found));
                    let position = state.lock().unwrap().playback_clock.displayed_progress_ms();
                    sync_lyrics(&ui, Some((position, ui.get_is_playing())));
                }
                Ok(None) => ui.set_lyrics_state("none".into()),
                Err(error) => {
                    // The lyrics page says so itself, and another page may be open.
                    write_log(&ui, &format!("Lyrics failed: {error}"));
                    ui.set_lyrics_state("error".into());
                }
            }
        });
    });
}

/// Lights the line being sung, and sets a timer for when the next one starts. Given where the
/// song is when that's known, or works it out from when it was last heard of.
fn sync_lyrics(ui: &AppWindow, heard: Option<(i32, bool)>) {
    LYRICS_VIEW.with(|cell| {
        let mut view = cell.borrow_mut();
        if let Some((position, playing)) = heard {
            view.heard = Some((position.max(0) as u32, Instant::now(), playing));
        }
        let Some(lyrics) = view.lyrics.as_ref().filter(|lyrics| lyrics.synced) else { return };
        let position = match view.heard {
            Some((at, when, true)) => at.saturating_add(when.elapsed().as_millis().min(u32::MAX as u128) as u32),
            Some((at, _, false)) => at,
            None => 0,
        };
        let line = lyrics.line_at(position).map_or(-1, |line| line as i32);
        if ui.get_lyrics_line() != line {
            ui.set_lyrics_line(line);
        }
        let playing = view.heard.is_some_and(|(_, _, playing)| playing);
        // Nothing to light while it can't be seen or the song is paused.
        let wait = lyrics
            .next_start_after(position)
            .filter(|_| playing && ui.get_lyrics_open() && !ui.get_mini_mode() && !ui.get_window_hidden())
            .map(|start| Duration::from_millis(u64::from(start - position)));
        match wait {
            Some(wait) => {
                let ui_weak = ui.as_weak();
                view.next_line.start(slint::TimerMode::SingleShot, wait, move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        sync_lyrics(&ui, None);
                    }
                });
            }
            None => view.next_line.stop(),
        }
    });
}

/// Moves the progress bar and the time beside it, unless the window is minimized or in the
/// tray. Each frame drawn then would be thrown away, and the bar catches up from the playback
/// clock when the window is shown again.
fn show_progress(ui: &AppWindow, progress_ms: i32) {
    if ui.get_window_hidden() {
        return;
    }
    ui.set_progress_ms(progress_ms);
    ui.set_elapsed(format_time(progress_ms).into());
    sync_lyrics(ui, Some((progress_ms, ui.get_is_playing())));
}

/// What's wrong with a Client ID as typed, for the setup guide to say. Nothing while it's
/// empty, or once it has the shape of one: 32 letters and digits from 0-9 and a-f.
fn client_id_problem(text: &str) -> String {
    let id = text.trim();
    if id.is_empty() || (id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit())) {
        return String::new();
    }
    "A Client ID is 32 letters and numbers. It's on your app's Settings page.".to_string()
}

/// An error as a sentence: a capital at the start and a full stop at the end.
fn as_sentence(text: &str) -> String {
    let text = text.trim();
    let mut chars = text.chars();
    let Some(first) = chars.next() else { return String::new() };
    let mut sentence: String = first.to_uppercase().chain(chars).collect();
    if !sentence.ends_with(['.', '!', '?']) {
        sentence.push('.');
    }
    sentence
}

fn format_time(ms: i32) -> String {
    let secs = ms.max(0) / 1000;
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn cycle_repeat_mode(current: &str) -> String {
    match current {
        "off" => "context".to_string(),
        "context" => "track".to_string(),
        _ => "off".to_string(),
    }
}

fn hotkey_bindings(config: &AppConfig) -> [String; 5] {
    [
        config.play_pause_hotkey.clone(),
        config.next_hotkey.clone(),
        config.previous_hotkey.clone(),
        config.shuffle_hotkey.clone(),
        config.repeat_hotkey.clone(),
    ]
}

/// Each shortcut in Settings: its action, the name of its row, and its keys.
fn shortcut_settings(ui: &AppWindow) -> [(&'static str, &'static str, SharedString); 5] {
    [
        ("play-pause", "Play or pause", ui.get_play_pause_hotkey()),
        ("next", "Next song", ui.get_next_hotkey()),
        ("previous", "Previous song", ui.get_previous_hotkey()),
        ("shuffle", "Shuffle", ui.get_shuffle_hotkey()),
        ("repeat", "Repeat", ui.get_repeat_hotkey()),
    ]
}

/// Ends listening in a shortcut box. `resume` brings back the shortcuts paused for it, unless
/// saving is about to register them all again.
fn stop_listening_for_shortcut(ui: &AppWindow, hotkeys_guard: &Mutex<Option<MediaKeyGuard>>, resume: bool) {
    ui.set_recording_shortcut("".into());
    ui.set_shortcut_keys("".into());
    ui.set_shortcut_refused(false);
    window_chrome::listen_for_shortcut(false);
    if resume {
        if let Some(guard) = hotkeys_guard.lock().unwrap().as_ref() {
            guard.resume_custom();
        }
    }
}

fn cycle_binding(current: &str, primary: &str, alternate: &str) -> String {
    if current == primary { alternate.to_string() } else { primary.to_string() }
}

fn append_log(ui: &AppWindow, message: &str) {
    let lower = message.to_ascii_lowercase();
    let background_noise = lower.contains("refresh failed") || lower.contains("startup");
    if (lower.contains("failed") && !background_noise) || lower.starts_with("no results") {
        // Strip noisy prefixes so the toast stays short.
        let short = message.split(": spotify request failed").next().unwrap_or(message);
        show_toast(ui, short, lower.contains("failed"));
    } else if message.starts_with("Added") || message.starts_with("Playing next") {
        show_toast(ui, message, false);
    }
    write_log(ui, message);
}

/// Adds a line to the log in Settings, with no toast: for failures already shown where they
/// happened, or not worth interrupting anyone for.
fn write_log(ui: &AppWindow, message: &str) {
    file_log(message);
    if !should_show_log(ui.get_log_level().as_str(), message) {
        return;
    }
    let current = ui
        .get_status_log()
        .lines()
        .take(99)
        .collect::<Vec<_>>()
        .join("\n");
    let now = chrono_like_time();
    let next = format!("[{}] {}\n{}", now, message, current);
    ui.set_status_log(next.into());
}

/// Adds a line to `spotlight.log` in the settings folder. The log in Settings is gone once
/// Spotlight closes, and what led up to a problem is most wanted after it. Everything goes
/// in, whatever level Settings shows, along with what happens between devices.
fn file_log(message: &str) {
    /// The log starts afresh past this size, with the one before kept beside it.
    const LIMIT: u64 = 512 * 1024;
    static WRITING: Mutex<()> = Mutex::new(());
    if cfg!(test) {
        return;
    }
    static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
    let Some(dir) = FOLDER.get_or_init(|| config::config_dir().ok()) else { return };
    let _writing = WRITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = dir.join("spotlight.log");
    if std::fs::metadata(&path).is_ok_and(|file| file.len() > LIMIT) {
        let _ = std::fs::rename(&path, dir.join("spotlight.old.log"));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let (year, month, day, hour, minute, second) = local_now();
        let _ = writeln!(file, "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} {message}");
    }
}

/// Puts what the player says about music moving between devices into `spotlight.log`: the
/// lines written for it, and the warnings and errors of its Spotify Connect side. Nothing
/// else the player logs is kept.
struct PlayerLog;

impl PlayerLog {
    fn keeps(target: &str, level: log::Level) -> bool {
        target == "spotlight" || (level <= log::Level::Warn && target.starts_with("librespot_connect"))
    }
}

impl log::Log for PlayerLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        Self::keeps(metadata.target(), metadata.level())
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // One complaint can come many times in a row. It is written once.
        static LAST: Mutex<String> = Mutex::new(String::new());
        let line = format!("Player: {}", record.args());
        {
            let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if *last == line {
                return;
            }
            last.clone_from(&line);
        }
        file_log(&line);
    }

    fn flush(&self) {}
}

fn should_show_log(level: &str, message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let is_error = lower.contains("failed") || lower.contains("error") || lower.contains("expired");
    let is_warning = is_error || lower.contains("rate") || lower.contains("retry") || lower.contains("not found");
    match level {
        "Error" => is_error,
        "Warn" => is_warning,
        _ => true,
    }
}

/// The time of day on this PC's clock, for the log.
fn chrono_like_time() -> String {
    let (_, _, _, hour, minute, second) = local_now();
    format!("{hour:02}:{minute:02}:{second:02}")
}

/// The date and time on this PC's clock: year, month, day, hour, minute, second.
#[cfg(target_os = "windows")]
fn local_now() -> (i32, u32, u32, u32, u32, u32) {
    let mut now: windows_sys::Win32::Foundation::SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now) };
    (now.wYear.into(), now.wMonth.into(), now.wDay.into(), now.wHour.into(), now.wMinute.into(), now.wSecond.into())
}

#[cfg(not(target_os = "windows"))]
fn local_now() -> (i32, u32, u32, u32, u32, u32) {
    let mut now: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        let seconds = libc::time(std::ptr::null_mut());
        libc::localtime_r(&seconds, &mut now);
    }
    (now.tm_year + 1900, (now.tm_mon + 1) as u32, now.tm_mday as u32, now.tm_hour as u32, now.tm_min as u32, now.tm_sec as u32)
}

/// What tells a second copy of Spotlight that one is already running. On Windows it's a name
/// every copy knows. Anywhere else it's a file only one copy can hold, which goes with the
/// settings, as the folder an app opens in isn't one it can write to.
fn single_instance_name() -> String {
    if cfg!(target_os = "windows") {
        return "SpotlightDesktopSingleton".to_string();
    }
    let folder = config::config_dir().unwrap_or_else(|_| std::env::temp_dir());
    folder.join("running.lock").to_string_lossy().into_owned()
}

#[cfg(target_os = "windows")]
fn spotlight_window_is_foreground() -> bool {
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{GetForegroundWindow, IsIconic, IsWindowVisible},
    };

    let hwnd: HWND = window_chrome::handle();
    if hwnd.is_null() {
        return true;
    }
    if unsafe { IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 } {
        return false;
    }
    let foreground = unsafe { GetForegroundWindow() };
    foreground == hwnd
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn spotlight_window_is_foreground() -> bool {
    window_chrome::is_front()
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn spotlight_window_is_foreground() -> bool {
    true
}

#[cfg(target_os = "windows")]
static SPOTLIGHT_WINDOW_MAXIMIZED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "windows")]
fn toggle_spotlight_window_maximized() {
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{ShowWindow, SW_MAXIMIZE, SW_RESTORE},
    };

    let hwnd: HWND = window_chrome::handle();
    if hwnd.is_null() || window_chrome::in_mini() {
        return;
    }

    let was_maximized = SPOTLIGHT_WINDOW_MAXIMIZED.fetch_xor(true, Ordering::Relaxed);
    let command = if was_maximized { SW_RESTORE } else { SW_MAXIMIZE };
    unsafe {
        ShowWindow(hwnd, command);
    }
}

#[cfg(target_os = "macos")]
fn toggle_spotlight_window_maximized() {
    window_chrome::toggle_full_screen();
}

#[cfg(target_os = "linux")]
fn toggle_spotlight_window_maximized() {
    window_chrome::toggle_maximized();
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn toggle_spotlight_window_maximized() {}

#[cfg(test)]
mod queue_edit_tests {
    use super::*;

    fn track(uri: &str) -> FullTrack {
        serde_json::from_value(serde_json::json!({
            "name": uri,
            "uri": uri,
            "duration_ms": 1000,
            "album": { "name": "", "images": [] },
            "artists": [],
        }))
        .unwrap()
    }

    fn tracks(uris: &[&str]) -> Vec<FullTrack> {
        uris.iter().map(|uri| track(uri)).collect()
    }

    fn painted(uris: &[&str]) -> Vec<String> {
        uris.iter().map(|uri| uri.to_string()).collect()
    }

    fn uris(tracks: &[FullTrack]) -> Vec<&str> {
        tracks.iter().map(|track| track.uri.as_str()).collect()
    }

    #[test]
    fn the_songs_coming_up_are_spotify_s_unless_just_changed_here() {
        let next_two = || Some(tracks(&["b", "c"]));
        assert_eq!(uris(&songs_shown_coming_up(next_two(), Some(tracks(&["z"])), false)), ["b", "c"]);
        // The queue was changed here a moment ago, and Spotify still reports it as it was.
        assert_eq!(uris(&songs_shown_coming_up(next_two(), Some(tracks(&["c", "b"])), true)), ["c", "b"]);
        assert_eq!(uris(&songs_shown_coming_up(next_two(), None, true)), ["b", "c"], "the queue on screen is of another song");
        // No word from Spotify: the queue on screen, if it is of this song.
        assert_eq!(uris(&songs_shown_coming_up(None, Some(tracks(&["b"])), false)), ["b"]);
        assert!(songs_shown_coming_up(None, None, false).is_empty());
        assert!(songs_shown_coming_up(Some(Vec::new()), next_two(), false).is_empty(), "Spotify says nothing follows");
    }

    #[test]
    fn the_songs_behind_the_next_few_move_to_another_device_too() {
        let playlist = tracks(&["a", "b", "c", "d", "e", "f"]);
        let next_two = || tracks(&["b", "c"]);
        // The rest of the playlist follows what Spotify reports of it.
        assert_eq!(uris(&with_the_songs_behind("a", next_two(), &[], &playlist, false, None)), ["b", "c", "d", "e", "f"]);
        assert_eq!(uris(&with_the_songs_behind("a", next_two(), &[], &playlist, true, None)), ["b", "c"], "not in shuffle");
        // The playlist last started here may be other music than what plays: on another
        // device, or brought here from one since.
        assert_eq!(uris(&with_the_songs_behind("x", tracks(&["y", "b"]), &[], &playlist, false, None)), ["y", "b"]);
        assert_eq!(uris(&with_the_songs_behind("a", tracks(&["b", "y"]), &[], &playlist, false, None)), ["b", "y"], "one song in common isn't enough");
        // A song queued to play next doesn't hide that the music is from the playlist.
        assert_eq!(uris(&with_the_songs_behind("a", tracks(&["q", "b", "c", "d", "e"]), &[], &playlist, false, None)), ["q", "b", "c", "d", "e", "f"]);
        // The longer list held here comes first, when what is shown is the start of it.
        let held = tracks(&["y", "b", "z"]);
        assert_eq!(uris(&with_the_songs_behind("x", tracks(&["y", "b"]), &held, &playlist, false, None)), ["y", "b", "z"]);
        assert_eq!(uris(&with_the_songs_behind("a", next_two(), &held, &playlist, true, None)), ["b", "c"], "a list held from other music");
        let held = tracks(&["b", "c", "d"]);
        assert_eq!(uris(&with_the_songs_behind("a", tracks(&["b"]), &held, &playlist, false, None)), ["b", "c", "d", "e", "f"], "and the playlist after it");
        assert!(with_the_songs_behind("a", Vec::new(), &held, &playlist, false, None).is_empty(), "nothing follows");
    }

    #[test]
    fn a_long_playlist_moves_whole() {
        // A device that drops the list is sent it again, and the music must not end early.
        let names: Vec<String> = (0..300).map(|number| format!("song{number}")).collect();
        let playlist = tracks(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let reported = playlist[1..21].to_vec();
        let all = with_the_songs_behind("song0", reported, &playlist[1..51], &playlist, false, None);
        assert_eq!(all.len(), 299);
        assert_eq!(uris(&all), uris(&playlist[1..]));
    }

    #[test]
    fn a_queue_changed_by_hand_moves_as_it_was_left() {
        let playlist = tracks(&["a", "b", "c", "d", "e"]);
        // Its last song was taken off. It ended with that song before, so nothing follows.
        let held = tracks(&["b", "c", "d"]);
        assert_eq!(uris(&with_the_songs_behind("a", held.clone(), &held, &playlist, false, Some("e"))), ["b", "c", "d"]);
        // Its last song was moved up, and isn't there twice.
        let held = tracks(&["b", "e", "c", "d"]);
        assert_eq!(uris(&with_the_songs_behind("a", tracks(&["b", "e"]), &held, &playlist, false, Some("e"))), ["b", "e", "c", "d"]);
        // All the rows were taken off: emptying them ends the list.
        assert!(with_the_songs_behind("a", Vec::new(), &[], &playlist, false, Some("")).is_empty());
        // A song queued after that is all there is, even one from the playlist.
        let held = tracks(&["c"]);
        assert_eq!(uris(&with_the_songs_behind("b", held.clone(), &held, &playlist, false, Some(""))), ["c"]);

        // Only the rows were changed. The songs the playlist has behind them still follow.
        let names: Vec<String> = (0..300).map(|number| format!("song{number}")).collect();
        let playlist = tracks(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let mut held = playlist[1..51].to_vec();
        held.remove(49);
        held.remove(9);
        let all = with_the_songs_behind("song0", held[..20].to_vec(), &held, &playlist, false, Some("song50"));
        assert_eq!(all.len(), 48 + 249);
        assert_eq!(uris(&all[48..]), uris(&playlist[51..]));
        assert!(!all.iter().any(|track| track.uri == "song50" || track.uri == "song10"), "the songs taken off stay off");
        // A change to other music than what is seen coming up says nothing.
        let seen = playlist[1..21].to_vec();
        assert_eq!(with_the_songs_behind("song0", seen, &tracks(&["x", "y"]), &playlist, false, Some("y")).len(), 299);
    }

    #[test]
    fn a_change_to_the_queue_is_still_known_as_its_songs_play() {
        let rows = |uris: &[&str]| uris.iter().map(|uri| uri.to_string()).collect::<Vec<_>>();
        let edit = QueueEdit { rows: rows(&["b", "c", "d"]), ended_with: "e".to_string(), taken_out: Vec::new() };
        assert!(edit.left_these(&rows(&["b", "c", "d"])));
        assert!(edit.left_these(&rows(&["c", "d"])), "a song has played since");
        assert!(!edit.left_these(&rows(&["b", "c"])), "other rows");
        assert!(!edit.left_these(&rows(&["x", "b", "c", "d"])));
        assert!(!edit.left_these(&[]), "no rows say nothing");
    }

    #[test]
    fn a_repeating_playlist_that_came_round_isn_t_sent_twice_over() {
        let playlist = tracks(&["a", "b", "c", "d", "e"]);
        // On its last songs with repeat on, Spotify already shows the start of it coming up.
        assert_eq!(uris(&with_the_songs_behind("d", tracks(&["e", "a", "b"]), &[], &playlist, false, None)), ["e", "a", "b"]);
        assert_eq!(uris(&with_the_songs_behind("b", tracks(&["c"]), &[], &playlist, false, None)), ["c", "d", "e"]);
        // A long one: the songs seen run on into its start, and the rest would pass the song.
        let names: Vec<String> = (0..40).map(|number| format!("song{number}")).collect();
        let playlist = tracks(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let seen: Vec<FullTrack> = playlist[36..].iter().chain(&playlist[..10]).cloned().collect();
        assert_eq!(with_the_songs_behind("song35", seen, &[], &playlist, false, None).len(), 14);
        // A song that is in a playlist twice hasn't come round: the rest still follows.
        let mut twice = playlist.clone();
        twice[30] = playlist[5].clone();
        let all = with_the_songs_behind("song5", twice[6..20].to_vec(), &[], &twice, false, None);
        assert_eq!(uris(&all), uris(&twice[6..]));
    }

    #[test]
    fn a_pick_of_a_device_no_longer_starts_music_once_pause_is_pressed() {
        let pick = DeviceMove { switch_generation: 4, start_generation: 9, pressed_generation: 2, picked_at: Instant::now() };
        assert!(pick.pressed_as_at(4, 9, 2));
        assert!(!pick.pressed_as_at(4, 9, 3), "play or pause was pressed while the music was on its way");
        assert!(!pick.pressed_as_at(4, 10, 2), "other music was started");
        assert!(!pick.pressed_as_at(5, 9, 2), "another device was picked");
    }

    #[test]
    fn dragging_moves_a_song_both_ways() {
        let rows = painted(&["a", "b", "c", "d"]);
        let mut list = tracks(&["a", "b", "c", "d"]);
        move_dragged_track(&mut list, &rows, 0, 2);
        assert_eq!(uris(&list), ["b", "c", "a", "d"]);
        let mut list = tracks(&["a", "b", "c", "d"]);
        move_dragged_track(&mut list, &rows, 3, 1);
        assert_eq!(uris(&list), ["a", "d", "b", "c"]);
    }

    #[test]
    fn dragging_to_the_last_row_stays_above_songs_not_on_screen() {
        let mut list = tracks(&["a", "b", "c", "later"]);
        move_dragged_track(&mut list, &painted(&["a", "b", "c"]), 0, 2);
        assert_eq!(uris(&list), ["b", "c", "a", "later"]);
    }

    #[test]
    fn dragging_the_right_copy_of_a_song_queued_twice() {
        let mut list = tracks(&["a", "b", "a", "c"]);
        move_dragged_track(&mut list, &painted(&["a", "b", "a", "c"]), 2, 0);
        assert_eq!(uris(&list), ["a", "a", "b", "c"]);
        let mut list = tracks(&["a", "b", "a", "c"]);
        move_dragged_track(&mut list, &painted(&["a", "b", "a", "c"]), 2, 3);
        assert_eq!(uris(&list), ["a", "b", "c", "a"]);
    }

    #[test]
    fn a_song_ending_during_a_drag_still_lands_below_the_same_neighbour() {
        // "a" started playing mid-drag, so it left the list.
        let rows = painted(&["a", "b", "c", "d"]);
        let mut list = tracks(&["b", "c", "d"]);
        move_dragged_track(&mut list, &rows, 3, 2);
        assert_eq!(uris(&list), ["b", "d", "c"]);
        let mut list = tracks(&["b", "c", "d"]);
        move_dragged_track(&mut list, &rows, 3, 0);
        assert_eq!(uris(&list), ["d", "b", "c"]);
    }

    #[test]
    fn a_dragged_song_that_has_gone_changes_nothing() {
        let mut list = tracks(&["b", "c"]);
        move_dragged_track(&mut list, &painted(&["a", "b", "c"]), 0, 2);
        assert_eq!(uris(&list), ["b", "c"]);
    }

    #[test]
    fn removing_takes_the_row_clicked_even_if_the_list_moved_on() {
        let rows = painted(&["a", "b", "c"]);
        let mut list = tracks(&["a", "b", "c"]);
        remove_painted_track(&mut list, &rows, 1);
        assert_eq!(uris(&list), ["a", "c"]);
        let mut list = tracks(&["b", "c"]);
        remove_painted_track(&mut list, &rows, 2);
        assert_eq!(uris(&list), ["b"]);
    }

    #[test]
    fn editing_spotifys_rows_keeps_the_list_behind_them() {
        let shown = tracks(&["b", "c"]);
        assert_eq!(uris(&queue_to_edit(&shown, &tracks(&["b", "c", "d"]), &[], false)), ["b", "c", "d"]);
    }

    #[test]
    fn editing_spotifys_rows_carries_on_with_the_playlist_otherwise() {
        let shown = tracks(&["x", "c"]);
        let playlist = tracks(&["a", "b", "c", "d", "e"]);
        assert_eq!(uris(&queue_to_edit(&shown, &tracks(&["q"]), &playlist, false)), ["x", "c", "d", "e"]);
    }

    #[test]
    fn editing_rows_from_outside_the_playlist_keeps_just_them() {
        let shown = tracks(&["x", "y"]);
        assert_eq!(uris(&queue_to_edit(&shown, &[], &tracks(&["a"]), false)), ["x", "y"]);
    }

    #[test]
    fn a_new_song_with_the_old_queue_is_a_late_report() {
        let old = tracks(&["b", "c", "d"]);
        assert!(queue_is_of_the_song_before(Some("a"), &old, Some("x"), &tracks(&["b", "c", "d"])));
        assert!(!queue_is_of_the_song_before(Some("a"), &old, Some("b"), &tracks(&["c", "d"])), "the next song");
        assert!(!queue_is_of_the_song_before(Some("a"), &old, Some("b"), &tracks(&["c", "d", "e"])), "the next song of a longer list");
        assert!(!queue_is_of_the_song_before(Some("a"), &old, Some("a"), &old), "the same song asked about again");
        assert!(!queue_is_of_the_song_before(Some("a"), &[], Some("x"), &[]), "nothing comes up either time");
        assert!(!queue_is_of_the_song_before(None, &old, Some("x"), &old), "nothing known of before");
    }

    #[test]
    fn spotifys_list_replaces_ours_only_when_they_differ() {
        let ours = tracks(&["a", "b", "c"]);
        assert!(!spotify_queue_replaces_ours(&tracks(&["a", "b"]), &ours, false), "the start of ours");
        assert!(spotify_queue_replaces_ours(&tracks(&["x", "a"]), &ours, false), "someone added a song");
        assert!(spotify_queue_replaces_ours(&tracks(&["a", "b", "c", "d"]), &ours, false), "ours has run out");
        assert!(spotify_queue_replaces_ours(&[], &ours, false), "nothing is coming up");
    }

    #[test]
    fn spotifys_list_waits_until_it_can_have_heard_of_an_edit() {
        assert!(!spotify_queue_replaces_ours(&tracks(&["x"]), &tracks(&["a"]), true));
        assert!(!spotify_queue_replaces_ours(&[], &tracks(&["a"]), true));
    }

    #[test]
    fn the_list_to_edit_never_grows_past_the_limit() {
        let playlist: Vec<FullTrack> = (0..200).map(|n| track(&format!("t{n}"))).collect();
        assert_eq!(queue_to_edit(&playlist[..1], &[], &playlist, false).len(), MAX_LOCAL_QUEUE_TRACKS);
    }

    #[test]
    fn editing_in_shuffle_leaves_the_playlists_order_out_of_it() {
        let shown = tracks(&["d", "b"]);
        let playlist = tracks(&["a", "b", "c", "d", "e"]);
        assert_eq!(uris(&queue_to_edit(&shown, &[], &playlist, true)), ["d", "b"]);
    }

    #[test]
    fn editing_again_in_shuffle_keeps_the_list_already_held() {
        let shown = tracks(&["d", "b"]);
        assert_eq!(uris(&queue_to_edit(&shown, &tracks(&["d", "b", "n"]), &[], true)), ["d", "b", "n"]);
    }
}

#[cfg(test)]
mod your_year_tests {
    use super::*;

    #[test]
    fn the_hub_row_and_the_pages_last_line_say_which_devices_count() {
        assert_eq!(hub_note("192.168.1.20", HubState::Unknown), "Every device's plays are kept together on 192.168.1.20.");
        assert_eq!(hub_note("homeserver", HubState::Reached(12_480)), "Every device's plays are kept together on homeserver: 12,480 so far.");
        assert!(hub_note("homeserver", HubState::Away).starts_with("homeserver isn't answering just now."));
        assert!(year_note("5 December 2026", false).contains("this computer since 5 December 2026"));
        assert_eq!(year_note("5 December 2026", true), "Counted since 5 December 2026, on every device that sends its plays to your home hub.");
    }

    #[test]
    fn figures_read_as_people_write_them() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_000), "1,000");
        assert_eq!(grouped(12_480), "12,480");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(listened_text(20), "1 min");
        assert_eq!(listened_text(42 * 60 + 59), "42 min");
        assert_eq!(listened_text(3 * 3600), "3 h");
        assert_eq!(listened_text(3 * 3600 + 12 * 60), "3 h 12 min");
        assert_eq!(hub_device_label(""), "This computer");
        assert_eq!(hub_device_label("SpotlightPC-7545fe"), "Spotlight PC");
        assert_eq!(hub_device_label("SeansiPhone-1a2b3c"), "Seans iPhone");
        assert_eq!(hub_device_label("iPhone-1a2b3c"), "iPhone");
        assert_eq!(hub_device_label("MacBookPro-abcdef"), "Mac Book Pro");
        assert_eq!(hub_device_label("ListenBrainz-import"), "Brought in from ListenBrainz");
        assert_eq!(hub_device_label("mia-laptop"), "mia laptop");
        assert_eq!(plays_text(1), "1 play");
        assert_eq!(plays_text(1_200), "1,200 plays");
    }

    #[test]
    fn the_page_offers_the_years_with_listening_and_all_time_when_there_are_several() {
        // A year is 1000 seconds long here, from 2026.
        let date = |at_s: i64| (2026 + (at_s / 1000) as i32, 1);
        let empty = year_numbers(&listening::Log::default(), 0, 1500, &date);
        assert_eq!(empty.choices, ["2027"]);
        assert_eq!((empty.choice, empty.summary.plays, empty.since_s), (0, 0, None));
    }
}

#[cfg(test)]
mod volume_tests {
    use super::volume_to_remember;

    #[test]
    fn a_volume_set_from_another_device_is_kept_for_the_next_start() {
        let mut config = crate::config::new_config();
        config.remember_volume = true;
        config.last_volume_percent = 100;
        assert!(volume_to_remember(&config, 30));
        // The player's echo of a volume already saved writes nothing.
        assert!(!volume_to_remember(&config, 100));
        // A mute isn't kept, so the app never starts silent.
        assert!(!volume_to_remember(&config, 0));
        config.remember_volume = false;
        assert!(!volume_to_remember(&config, 30));
    }
}

#[cfg(test)]
mod device_and_queue_tests {
    use super::{
        list_after_switch, pick_start_device, picker_matches, queue_tail_start, remote_start_shows, spotify_has_the_list, uris_from_queue_click, ListAfterSwitch,
        PlaybackState, QueueResponse, Unanswered, UNANSWERED_DEVICE_SETTLE,
    };
    use std::time::{Duration, Instant};

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    /// Spotify's report of `song` on `device`, `progress_ms` in.
    fn report(device: &str, song: &str, progress_ms: i32, is_playing: bool) -> PlaybackState {
        serde_json::from_value(serde_json::json!({
            "is_playing": is_playing,
            "progress_ms": progress_ms,
            "item": { "name": song, "uri": song, "duration_ms": 200_000, "album": { "name": "", "images": [] }, "artists": [] },
            "device": { "id": device, "is_active": true, "name": device },
        }))
        .unwrap()
    }

    #[test]
    fn a_device_that_took_the_music_shows_it_starting() {
        let before = report("phone", "old", 60_000, true);
        assert!(remote_start_shows(Some(&before), &report("phone", "new", 300, true), "phone", 900), "another song");
        assert!(remote_start_shows(Some(&before), &report("phone", "old", 400, true), "phone", 900), "the same song from its start");
        assert!(remote_start_shows(None, &report("phone", "new", 300, true), "phone", 900), "nothing was playing");
        let paused = report("phone", "old", 60_000, false);
        assert!(remote_start_shows(Some(&paused), &report("phone", "old", 61_000, true), "phone", 900), "it was paused there");
        let elsewhere = report("speaker", "old", 60_000, true);
        assert!(remote_start_shows(Some(&elsewhere), &report("phone", "old", 61_000, true), "phone", 900), "it played somewhere else");
        // Asked as the command went, the report from before can already be the new music.
        let already = report("phone", "new", 100, true);
        assert!(remote_start_shows(Some(&already), &report("phone", "new", 1_500, true), "phone", 1_600));
    }

    #[test]
    fn a_device_left_out_comes_back_once_it_shows_it_s_there() {
        let old = Some(Some("old".to_string()));
        let a_while_ago = Instant::now() - UNANSWERED_DEVICE_SETTLE - Duration::from_secs(1);
        let left_out = Unanswered { at: a_while_ago, had_on: old.clone() };
        assert!(!left_out.answers_again(Some("old"), false), "still reported as playing what it had on");
        assert!(left_out.answers_again(Some("new"), false), "another song");
        assert!(left_out.answers_again(Some("old"), true), "it took the music from another device");
        let idle = Unanswered { at: a_while_ago, had_on: Some(None) };
        assert!(idle.answers_again(Some("new"), false), "it had nothing on, and plays now");
        let unknown = Unanswered { at: a_while_ago, had_on: None };
        assert!(!unknown.answers_again(Some("new"), false), "what it had on isn't known");
        let just_now = Unanswered { at: Instant::now(), had_on: old };
        assert!(!just_now.answers_again(Some("new"), true), "Spotify may still describe things as they were");
    }

    #[test]
    fn a_device_that_has_gone_doesn_t_show_the_music_starting() {
        let before = report("phone", "old", 60_000, true);
        assert!(!remote_start_shows(Some(&before), &report("phone", "old", 61_000, true), "phone", 900), "still reported as playing what it had on");
        assert!(!remote_start_shows(Some(&before), &report("phone", "old", 66_000, true), "phone", 6_000), "and further in later");
        assert!(!remote_start_shows(Some(&before), &report("phone", "new", 0, false), "phone", 900), "loaded but not playing");
        assert!(!remote_start_shows(Some(&before), &report("speaker", "new", 300, true), "phone", 900), "something else is playing");
    }

    #[test]
    fn music_stays_on_the_current_device() {
        let (desktop, local, phone) = ("desktop".to_string(), "local".to_string(), "phone".to_string());
        let available = ids(&["desktop", "local", "phone"]);
        assert_eq!(pick_start_device(Some(&desktop), Some(&phone), &available), Some(desktop.clone()), "what is playing wins");
        assert_eq!(pick_start_device(None, Some(&phone), &available), Some(phone.clone()), "paused long enough for the session to lapse");
        assert_eq!(pick_start_device(None, Some(&local), &available), Some(local));
        assert_eq!(pick_start_device(None, Some(&phone), &ids(&["desktop"])), None, "last device has gone");
        assert_eq!(pick_start_device(None, None, &available), None);
    }

    #[test]
    fn clicking_a_queue_row_plays_on_from_there() {
        let queue = ids(&["b", "c", "d"]);
        let source = ids(&["a", "b", "c", "d", "e", "f"]);
        assert_eq!(uris_from_queue_click(&queue, 1, &source, None, false), ids(&["c", "d", "e", "f"]));
        assert_eq!(uris_from_queue_click(&queue, 2, &source, None, false), ids(&["d", "e", "f"]));
        assert_eq!(uris_from_queue_click(&queue, 1, &[], None, false), ids(&["c", "d"]), "queue from another app");
        assert!(uris_from_queue_click(&queue, 3, &source, None, false).is_empty());
        let mixed_up = ids(&["e", "b", "c"]);
        assert_eq!(uris_from_queue_click(&mixed_up, 1, &source, None, true), ids(&["b", "c", "d", "f"]), "no row twice in shuffle");
        // Started whole at c, so a and b come last and nothing comes after them.
        let from_c = ids(&["c", "d", "e", "f", "a", "b"]);
        assert_eq!(uris_from_queue_click(&from_c[1..], 3, &from_c, None, false), ids(&["a", "b"]));
        // d was dragged above b: it isn't played again after c.
        let moved = ids(&["d", "b", "c"]);
        assert_eq!(uris_from_queue_click(&moved, 0, &source, Some("d"), false), ids(&["d", "b", "c", "e", "f"]));
        assert_eq!(uris_from_queue_click(&moved, 0, &source, Some(""), false), moved, "an emptied list has nothing behind it");
    }

    #[test]
    fn the_queue_carries_on_from_the_new_song() {
        let queue = ["b", "c", "d"];
        assert_eq!(queue_tail_start(queue.into_iter(), "b"), Some(1), "skipped to the next song");
        assert_eq!(queue_tail_start(queue.into_iter(), "c"), Some(2), "skipped two");
        assert_eq!(queue_tail_start(queue.into_iter(), "d"), Some(3), "last one: nothing left");
        assert_eq!(queue_tail_start(queue.into_iter(), "z"), None, "something else started");
    }

    /// Spotify's report of the songs coming up after `song`.
    fn coming_up(song: &str, next: &[&str]) -> QueueResponse {
        let track = |uri: &str| serde_json::json!({ "name": uri, "uri": uri, "duration_ms": 200_000, "album": { "name": "", "images": [] }, "artists": [] });
        serde_json::from_value(serde_json::json!({ "currently_playing": track(song), "queue": next.iter().map(|uri| track(uri)).collect::<Vec<_>>() })).unwrap()
    }

    #[test]
    fn a_list_that_came_along_to_the_other_device_is_left_alone() {
        let list = ids(&["a", "b", "c", "d", "e", "f"]);
        let playing = |song: &str| report("phone", song, 61_000, true);
        assert_eq!(list_after_switch(&list, &playing("a"), &coming_up("a", &["b", "c", "d", "e"]), "phone"), ListAfterSwitch::Kept);
        assert_eq!(list_after_switch(&list, &playing("b"), &coming_up("b", &["c", "d", "e"]), "phone"), ListAfterSwitch::Kept, "a song ended meanwhile");
        assert_eq!(list_after_switch(&list, &playing("e"), &coming_up("e", &["f"]), "phone"), ListAfterSwitch::Kept, "near the end");
        assert_eq!(list_after_switch(&list, &playing("f"), &coming_up("f", &[]), "phone"), ListAfterSwitch::Kept, "the last song has nothing after it");
        assert_eq!(list_after_switch(&list, &playing("e"), &coming_up("e", &["f", "a", "b"]), "phone"), ListAfterSwitch::Kept, "on repeat it begins again");
        let twice = ids(&["a", "b", "a", "c"]);
        assert_eq!(list_after_switch(&twice, &playing("a"), &coming_up("a", &["c"]), "phone"), ListAfterSwitch::Kept, "a song that is in the list twice");
    }

    #[test]
    fn a_list_the_other_device_dropped_is_noticed() {
        let list = ids(&["a", "b", "c", "d"]);
        let playing = |song: &str| report("phone", song, 61_000, true);
        assert_eq!(list_after_switch(&list, &playing("a"), &coming_up("a", &[]), "phone"), ListAfterSwitch::Lost { from: 0 }, "the song alone");
        assert_eq!(list_after_switch(&list, &playing("a"), &coming_up("a", &["x", "y", "z"]), "phone"), ListAfterSwitch::Lost { from: 0 }, "similar songs filled in");
        assert_eq!(list_after_switch(&list, &playing("a"), &coming_up("a", &["a", "a", "a"]), "phone"), ListAfterSwitch::Lost { from: 0 }, "the song alone, with repeat on");
        assert_eq!(list_after_switch(&list, &playing("b"), &coming_up("b", &[]), "phone"), ListAfterSwitch::Lost { from: 1 }, "a song ended meanwhile");
        assert_eq!(list_after_switch(&list, &playing("x"), &coming_up("x", &["y"]), "phone"), ListAfterSwitch::Replaced, "other music");
    }

    #[test]
    fn a_list_isn_t_called_lost_before_spotify_describes_the_device() {
        let list = ids(&["a", "b", "c"]);
        let lost = coming_up("a", &[]);
        assert_eq!(list_after_switch(&list, &report("desktop", "a", 61_000, true), &lost, "phone"), ListAfterSwitch::NotYet, "still shown on the device it left");
        assert_eq!(list_after_switch(&list, &report("phone", "a", 61_000, false), &lost, "phone"), ListAfterSwitch::NotYet, "not playing there yet");
        assert_eq!(list_after_switch(&list, &report("phone", "b", 300, true), &coming_up("a", &["b", "c"]), "phone"), ListAfterSwitch::NotYet, "the queue is from the song before");
    }

    #[test]
    fn a_list_the_device_has_its_own_way_isn_t_sent_again() {
        // Sending it again would start the song again and undo what was done there.
        let list = ids(&["a", "b", "c", "d", "e"]);
        let playing = report("phone", "a", 61_000, true);
        assert_eq!(list_after_switch(&list, &playing, &coming_up("a", &["x", "b", "c"]), "phone"), ListAfterSwitch::Kept, "a song was queued there since");
        assert_eq!(list_after_switch(&list, &playing, &coming_up("a", &["c", "d"]), "phone"), ListAfterSwitch::Kept, "a song was taken out there since");
        assert_eq!(list_after_switch(&list, &playing, &coming_up("a", &["d", "b", "e"]), "phone"), ListAfterSwitch::Kept, "a shuffle dealt again");
        let mut repeating_it = report("phone", "a", 61_000, true);
        repeating_it.repeat_state = "track".to_string();
        assert_eq!(list_after_switch(&list, &repeating_it, &coming_up("a", &["a", "a", "a"]), "phone"), ListAfterSwitch::Kept, "one song on repeat hides the rest");
    }

    #[test]
    fn only_spotify_s_own_lists_are_left_to_the_device_to_fetch() {
        for kept_by_spotify in ["spotify:playlist:37i9dQZF1DXcBWIGoYBM5M", "spotify:album:4aawyAB9vmqN3uQ7FjRGTy", "spotify:artist:0OdUWJ0sBjDrqHygGUXeCF", "spotify:user:someone:collection"] {
            assert!(spotify_has_the_list(Some(kept_by_spotify)), "{kept_by_spotify}");
        }
        for plain in ["", "-", "spotify:web-api", "spotify:search:house", "spotify:user:someone"] {
            assert!(!spotify_has_the_list(Some(plain)), "{plain}");
        }
        assert!(!spotify_has_the_list(None), "songs started as a plain list have none");
    }

    #[test]
    fn the_picker_never_offers_liked_songs_and_ignores_case() {
        let titles = ["Liked Songs", "Deep House", "gym", "House Party"];
        assert_eq!(picker_matches(titles.into_iter(), ""), vec![1, 2, 3]);
        assert_eq!(picker_matches(titles.into_iter(), "  HOUSE "), vec![1, 3]);
        assert_eq!(picker_matches(titles.into_iter(), "liked"), Vec::<i32>::new());
    }
}

#[cfg(test)]
mod this_pc_as_a_device_tests {
    use super::{local_device_in, own_player_is_reported, without_this_pcs_old_players};
    use crate::models::Device;

    fn device(id: &str, name: &str, is_active: bool) -> Device {
        Device { id: Some(id.to_string()), is_active, name: name.to_string(), device_type: "Computer".to_string(), volume_percent: None }
    }

    fn ids(devices: &[Device]) -> Vec<&str> {
        devices.iter().filter_map(|device| device.id.as_deref()).collect()
    }

    #[test]
    fn this_pc_is_the_device_with_its_players_id_not_an_old_one_of_the_same_name() {
        // The player before this one is still listed, and first.
        let devices = [device("old", "Spotlight PC", false), device("phone", "iPhone", true), device("own", "Spotlight PC", false)];
        assert_eq!(local_device_in(&devices, Some("own"), "Spotlight PC").as_deref(), Some("own"));
    }

    #[test]
    fn this_pc_goes_by_its_name_when_its_players_id_isn_t_listed() {
        let devices = [device("phone", "iPhone", true), device("listed", "Spotlight PC", false)];
        assert_eq!(local_device_in(&devices, Some("own"), "Spotlight PC").as_deref(), Some("listed"));
        assert_eq!(local_device_in(&devices, None, "Spotlight PC").as_deref(), Some("listed"));
        assert_eq!(local_device_in(&devices, Some("own"), "Another PC"), None);
    }

    #[test]
    fn an_old_player_of_this_pc_is_left_out_of_the_device_list() {
        let listed = || vec![device("old", "Spotlight PC", false), device("phone", "iPhone", false), device("own", "Spotlight PC", false)];
        assert_eq!(ids(&without_this_pcs_old_players(listed(), Some("own"), Some("own"), "Spotlight PC")), ["phone", "own"]);
        // Not when this PC's player isn't the one known by its id: the name is all there is.
        assert_eq!(ids(&without_this_pcs_old_players(listed(), Some("old"), Some("own"), "Spotlight PC")).len(), 3);
        assert_eq!(ids(&without_this_pcs_old_players(listed(), Some("old"), None, "Spotlight PC")).len(), 3);
        // Another computer given the same name is playing: it stays.
        let namesake = vec![device("other", "Spotlight PC", true), device("own", "Spotlight PC", false)];
        assert_eq!(ids(&without_this_pcs_old_players(namesake, Some("own"), Some("own"), "Spotlight PC")), ["other", "own"]);
    }

    #[test]
    fn spotify_s_report_is_set_aside_only_for_this_pc_s_own_active_player() {
        assert!(own_player_is_reported(true, Some("own"), Some("own")));
        // Another device has the music, or this PC's player isn't the active one.
        assert!(!own_player_is_reported(true, Some("own"), Some("phone")));
        assert!(!own_player_is_reported(false, Some("own"), Some("own")));
        assert!(!own_player_is_reported(true, None, None));
        assert!(!own_player_is_reported(true, Some("own"), None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_song_that_had_played_out_starts_from_the_top() {
        assert_eq!(parked_position(83_000, 200_000), 83_000);
        assert_eq!(parked_position(-5, 200_000), 0);
        assert_eq!(parked_position(198_499, 200_000), 198_499);
        assert_eq!(parked_position(198_500, 200_000), 0, "its last moments");
        assert_eq!(parked_position(250_000, 200_000), 0, "past its end");
        assert_eq!(parked_position(40_000, 0), 0, "a song of unknown length");
    }

    #[test]
    fn saved_songs_are_counted_and_described() {
        let folder = std::env::temp_dir().join(format!("spotlight-song-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("ab")).unwrap();
        std::fs::create_dir_all(folder.join("cd")).unwrap();
        std::fs::write(folder.join("ab").join("one"), vec![0u8; 3000]).unwrap();
        std::fs::write(folder.join("cd").join("two"), vec![0u8; 2000]).unwrap();
        assert_eq!(song_cache_usage(&folder), (2, 5000));
        assert_eq!(song_cache_usage(&folder.join("missing")), (0, 0));
        let _ = std::fs::remove_dir_all(&folder);

        const MB: u64 = 1024 * 1024;
        assert_eq!(song_cache_note(0, 0, 5), "None saved yet. Songs are kept as you play them.");
        assert_eq!(song_cache_note(1, 9 * MB, 5), "1 song, 9 MB of 5 GB. The ones played longest ago make room.");
        assert_eq!(song_cache_note(300, 2560 * MB, 5), "300 songs, 2.5 GB of 5 GB. The ones played longest ago make room.");
        assert_eq!(song_cache_note(4, 30 * MB, 0), "4 songs (30 MB) still saved.");
    }

    #[test]
    fn the_guide_only_questions_a_client_id_that_cant_be_one() {
        assert_eq!(client_id_problem(""), "");
        assert_eq!(client_id_problem("0123456789abcdef0123456789ABCDEF"), "");
        assert_eq!(client_id_problem("  0123456789abcdef0123456789abcdef\n"), "", "pasted with a line break");
        assert_ne!(client_id_problem("0123456789abcdef"), "", "too short");
        assert_ne!(client_id_problem("http://127.0.0.1:5543/callback/"), "", "the redirect URI by mistake");
        assert_ne!(client_id_problem("0123456789abcdef0123456789abcdeg"), "", "not hex");
    }

    #[test]
    fn album_tints_come_out_evenly_bright() {
        let luminance = |(r, g, b): (f32, f32, f32)| {
            let linear = |c: f32| if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
            0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
        };
        let yellow = hsl_to_rgb(1.0 / 6.0, 0.48, 0.22);
        let blue = hsl_to_rgb(2.0 / 3.0, 0.48, 0.22);
        assert!(luminance(yellow) > 0.07, "the problem this is for");
        assert!(luminance(even_brightness(yellow, false)) <= 0.0401);
        assert_eq!(even_brightness(blue, false), blue, "already dark enough");
        let pale_blue = hsl_to_rgb(2.0 / 3.0, 0.55, 0.86);
        assert!(luminance(even_brightness(pale_blue, true)) >= 0.719);
        let pale_yellow = hsl_to_rgb(1.0 / 6.0, 0.55, 0.86);
        assert_eq!(even_brightness(pale_yellow, true), pale_yellow, "already light enough");
        // The hue stays: yellow is still more red and green than blue.
        let (r, g, b) = even_brightness(yellow, false);
        assert!(r > b * 1.5 && g > b * 1.5);
    }

    #[test]
    fn a_volume_is_asked_for_again_only_while_its_mark_still_counts() {
        let ms = Duration::from_millis;
        // A quick failure: once more, half a second on or when Spotify says.
        assert_eq!(wait_to_ask_again(ms(300), None), Some(ms(500)));
        assert_eq!(wait_to_ask_again(ms(300), Some(2)), Some(ms(2000)));
        assert_eq!(wait_to_ask_again(ms(2000), None), Some(ms(500)));
        // Too late for the mark: after a slow failure, or a long wait asked for.
        assert_eq!(wait_to_ask_again(ms(2100), None), None);
        assert_eq!(wait_to_ask_again(ms(6000), None), None, "a request that ran out of time");
        assert_eq!(wait_to_ask_again(ms(300), Some(3)), None);
        assert_eq!(wait_to_ask_again(ms(300), Some(u64::MAX / 2)), None);
        assert_eq!(wait_to_ask_again(ms(1500), Some(u64::MAX)), None, "a wait too long to add up");
    }

    #[test]
    fn errors_read_as_sentences() {
        assert_eq!(as_sentence("you didn't agree in the browser"), "You didn't agree in the browser.");
        assert_eq!(as_sentence("Already one."), "Already one.");
        assert_eq!(as_sentence(""), "");
    }

    #[test]
    fn crash_log_times_are_calendar_dates_in_utc() {
        let at = |seconds: u64| utc_timestamp(std::time::UNIX_EPOCH + Duration::from_secs(seconds));
        assert_eq!(at(0), "1970-01-01 00:00:00");
        // The crash this log was added for.
        assert_eq!(at(1_794_251_288), "2026-11-09 19:08:08");
        assert_eq!(at(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(at(4_107_542_399), "2100-02-28 23:59:59");
    }

    #[test]
    fn each_artist_link_opens_that_artist_not_the_first() {
        let artist = |id: &str, name: &str| models::Artist { id: Some(id.to_string()), name: name.to_string() };
        let song = || vec![artist("leon", "Leon Thomas"), artist("masego", "Masego")];
        assert_eq!(clicked_artist(song(), "Masego").id.as_deref(), Some("masego"));
        assert_eq!(clicked_artist(song(), "Leon Thomas").id.as_deref(), Some("leon"));
        // Spelled differently in Spotify's details: still the name that was clicked.
        let unknown = clicked_artist(song(), "MASEGO");
        assert_eq!((unknown.id, unknown.name.as_str()), (None, "MASEGO"));
    }

    #[test]
    fn pending_track_blocks_different_observation_only_until_deadline() {
        let now = Instant::now();
        assert!(pending_track_blocks_observation(
            Some("spotify:track:expected"),
            Some(now + Duration::from_secs(1)),
            "spotify:track:old",
            now,
        ));
        assert!(!pending_track_blocks_observation(
            Some("spotify:track:expected"),
            Some(now),
            "spotify:track:old",
            now,
        ));
    }

    #[test]
    fn stream_quality_reports_the_format_actually_used() {
        let all = ["OGG_VORBIS_96", "OGG_VORBIS_160", "OGG_VORBIS_320"].map(String::from);
        assert_eq!(stream_quality_label(&all, "High"), "320 kbps Ogg Vorbis");
        assert_eq!(stream_quality_label(&all, "Normal"), "160 kbps Ogg Vorbis");
        // No 320 file for this track: the badge must not claim High.
        let no_320 = ["OGG_VORBIS_96", "OGG_VORBIS_160"].map(String::from);
        assert_eq!(stream_quality_label(&no_320, "High"), "160 kbps Ogg Vorbis");
        assert_eq!(stream_quality_label(&["MP3_320".to_string()], "High"), "320 kbps MP3");
        assert_eq!(stream_quality_label(&[], "High"), "");
    }

    #[test]
    fn local_player_overrides_stale_spotify_report_only_while_active() {
        // Hearing Price Tag while Spotify still reports the old session.
        assert!(local_track_conflict(true, Some("spotify:track:price-tag"), "spotify:track:old-session"));
        assert!(!local_track_conflict(true, Some("spotify:track:price-tag"), "spotify:track:price-tag"));
        // Another device took over, so Spotify is right again.
        assert!(!local_track_conflict(false, Some("spotify:track:price-tag"), "spotify:track:other"));
        // Nothing has loaded locally yet.
        assert!(!local_track_conflict(true, None, "spotify:track:other"));
    }

    #[test]
    fn pending_track_never_blocks_matching_confirmation() {
        let now = Instant::now();
        assert!(!pending_track_blocks_observation(
            Some("spotify:track:expected"),
            Some(now + Duration::from_secs(30)),
            "spotify:track:expected",
            now,
        ));
    }
}

#[cfg(test)]
mod list_page_tests {
    use super::*;

    #[test]
    fn the_playlist_typed_in_full_comes_before_ones_that_only_hold_the_word() {
        let mut names = ["Ren and NF singing", "Confetti", "NF Hope", "NF"];
        names.sort_by_key(|name| name_match(name, "nf"));
        assert_eq!(names, ["NF", "NF Hope", "Ren and NF singing", "Confetti"]);
        assert_eq!(name_match("Gym", "nf"), None);
    }

    #[test]
    fn a_later_word_counts_even_when_the_letters_come_up_earlier() {
        assert_eq!(name_match("Info NF", "nf"), Some(2));
        assert_eq!(name_match("Été 2024", "été"), Some(1));
    }

    #[test]
    fn back_retraces_the_pages_and_asking_again_is_no_step() {
        let list = |uri: &str| Place::List(uri.to_string());
        let mut trail = Trail::default();
        assert!(trail.back().is_none());
        for place in [Place::Home, list("a"), list("a"), Place::Search("nf".into()), list("b")] {
            trail.arrive(place);
        }
        assert!(trail.back() == Some(Place::Search("nf".into())));
        // Opening the page gone back to doesn't add it again.
        trail.arrive(Place::Search("nf".into()));
        assert!(trail.back() == Some(list("a")));
        assert!(trail.back() == Some(Place::Home));
        assert!(trail.back().is_none());
    }

    #[test]
    fn a_page_that_has_gone_leaves_no_steps_to_it() {
        let gone = Place::List("gone".into());
        let mut trail = Trail::default();
        for place in [Place::Home, gone.clone(), Place::Home, gone.clone()] {
            trail.arrive(place);
        }
        trail.forget(&gone);
        trail.arrive(Place::Home);
        assert!(trail.here == Some(Place::Home));
        assert!(trail.back().is_none());
    }

    #[test]
    fn a_whole_list_started_part_way_still_plays_every_song() {
        let songs: Vec<FullTrack> = ["a", "b", "c"].iter().map(|uri| FullTrack { uri: uri.to_string(), ..Default::default() }).collect();
        let order = |index, whole| songs_from(&songs, index, whole).map(|song| song.uri.as_str()).collect::<String>();
        assert_eq!(order(2, true), "cab");
        assert_eq!(order(0, true), "abc");
        assert_eq!(order(1, false), "bc");
        assert_eq!(order(9, false), "");
    }

    #[test]
    fn a_page_card_is_known_by_its_spotify_link() {
        let similar = |id: Option<&str>| home::Similar { artist: models::Artist { id: id.map(str::to_string), name: "NF".into() }, image_url: None };
        let mut extras = ArtistExtras { found_artists: vec![similar(Some("1")), similar(None)], similar: vec![similar(Some("2"))], ..Default::default() };
        assert_eq!(page_card(&extras, -1, 0).unwrap().uri, "spotify:artist:1");
        assert!(page_card(&extras, -1, 1).is_none());
        assert!(page_card(&extras, -2, 0).is_none());
        assert_eq!(page_card(&extras, -3, 0).unwrap().uri, "spotify:artist:2");
        extras.playlists = vec![home::HomeCard { title: "Gym".into(), subtitle: String::new(), uri: "spotify:playlist:3".into(), image_url: None, kind: home::CardKind::Playlist }];
        assert_eq!(page_card(&extras, -3, 0).unwrap().uri, "spotify:playlist:3");
    }

    #[test]
    fn an_albums_artists_are_those_on_every_song() {
        let song = |names: &[&str]| FullTrack {
            name: "Song".into(),
            uri: "spotify:track:x".into(),
            duration_ms: 1,
            album: models::Album { id: None, name: "Album".into(), release_date: None, images: Vec::new() },
            artists: names.iter().map(|name| models::Artist { id: None, name: name.to_string() }).collect(),
        };
        let names = |songs: &[FullTrack]| album_artists(songs).into_iter().map(|artist| artist.name).collect::<Vec<_>>();
        assert_eq!(names(&[song(&["Rihanna", "JAŸ-Z"]), song(&["Rihanna"])]), ["Rihanna"]);
        assert!(names(&[song(&["Adele"]), song(&["NF"])]).is_empty());
        assert!(names(&[]).is_empty());
    }
}
