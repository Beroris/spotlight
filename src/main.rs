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
mod elsewhere;
mod hearts;
mod history;
mod home;
mod hub;
mod left_off;
mod listening;
mod lyrics;
mod machine;
mod media_controls;
mod media_keys;
mod memory_trim;
mod mix;
mod models;
mod only_copy;
mod own_player;
mod playback;
mod premium;
mod remote;
mod report;
mod saved_mixes;
mod scrobble;
mod spotify;
mod start_over;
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
use models::{AppConfig, CachedLikedSong, CachedPlaylist, Device, FullTrack, LIKED_SONGS_PLAYLIST_URI, Modes, PlaybackState, QueueResponse, TokenStore};
use rand::Rng;
use state_lock::StateMutex;
use only_copy::SingleInstance;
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
/// Library rows whose covers are read before the rows are shown: as many as a tall window has
/// room for.
const COVERS_IN_VIEW: usize = 28;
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
    /// The app's own icons by file name, from `Drawings` in app.slint.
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
    /// When a player this PC had before went: the last one before Spotlight opened, or one that
    /// was started afresh since.
    old_player_went_at: Instant,
    token: Option<TokenStore>,
    local_playback_token: Option<TokenStore>,
    /// Device that playback commands target. Follows whatever device Spotify
    /// reports as active; falls back to the user's pick, then this PC.
    device_id: Option<String>,
    local_device_id: Option<String>,
    /// Device Spotify currently reports as active (may be another app).
    active_device_id: Option<String>,
    preferred_device_id: Option<String>,
    /// Where music another app asked for starts. With `wanted` as it was asked for, once it's
    /// being started. Taken by that start, and by no other.
    start_on_once: Option<(AskedOn, Option<u64>)>,
    /// Another app waits to hear how that music begins, with `wanted` as above. Told by
    /// `start_on_best_device`.
    hears_how_it_begins: Option<(Option<u64>, tokio::sync::oneshot::Sender<Result<(), String>>)>,
    /// Another app is pressing play or pause, and hears here how it went. Taken by that press.
    pressed_from_afar: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    /// `wanted` as another app asked for music, or pressed play, without naming this computer.
    from_afar: Option<u64>,
    /// The last music another app asked for isn't for this computer, and none has been here since.
    /// So nothing begins here at such an app's word, unless it names this computer.
    not_for_here: bool,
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
    /// Goes up whenever the music asked for until then is no longer what should play: other
    /// music was started, play or pause pressed, another device picked, or it was given up on.
    /// A start keeps the count it was asked for at, and isn't sent once that is out of date.
    wanted: u64,
    /// Music on its way to this PC's own player, until it's heard.
    starting_here: Option<StartingHere>,
    /// Music that was dropped after the player had it, which may still begin before the player
    /// gets to the pause.
    dropped_start: Option<DroppedStart>,
    /// The song this PC's player is on and that Spotify won't hand over just now.
    held_up: Option<HeldUp>,
    /// Music asked for and not heard yet, on this PC or another device.
    asked_for: Option<AskedFor>,
    /// The browser is open to sign in for this PC's player, which waits for that.
    signing_in_player: bool,
    /// Whether Spotify's last report had music playing on another device.
    plays_elsewhere: bool,
    /// When this PC's player last stopped being the active device.
    lost_the_music_at: Option<Instant>,
    /// Shuffle and repeat as the player bar last showed them.
    left_off_modes: (bool, String),
    missing_playback_since: Option<Instant>,
    /// When Spotify last said what plays where.
    playback_reported_at: Option<Instant>,
    /// What this PC's player hears of the other devices.
    elsewhere: elsewhere::Followed,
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
    /// The settings that player was made with.
    player_made_with: Option<MadeWith>,
    local_playback_start_lock: Arc<tokio::sync::Mutex<()>>,
    /// Spotify said that the account has no Premium, so this computer's player is only started
    /// when asked for, in case that changed.
    no_premium: bool,
    /// The next sign-in is to be with another account than the browser's.
    ask_who_signs_in: bool,
    track_start_generation: u64,
    track_start_lock: Arc<tokio::sync::Mutex<()>>,
    /// The session whose library refresh is under way. One left over from an account that
    /// signed out doesn't hold up the next.
    library_refresh_in_flight: Option<u64>,
    /// When a library that has gone stale was last fetched by itself, whether or not it worked.
    library_tries: LibraryTries,
    /// Whether songs asked about lately are in Liked Songs, and when Spotify said so.
    liked_answers: HashMap<String, (bool, Instant)>,
    /// The hearts pressed here that Spotify hasn't answered yet.
    heart_presses: hearts::Presses,
    /// Spotify's own list of what was played, which session's, and when it came.
    recent_from_spotify: Option<(u64, Instant, Vec<(i64, FullTrack)>)>,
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
    /// What the list of devices on screen was painted from. `None` when it has to be painted anew.
    last_device_display: Option<Vec<String>>,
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
    /// What this PC's own player has on, until the window shows it.
    own_player_news: Option<own_player::News>,
    /// The song this PC's own player is in and where it is in it, also while the player bar shows
    /// another song.
    own_player_clock: Option<(String, PlaybackClock)>,
    /// The songs above came from this PC's own player, in its order and to where it has them.
    /// From Spotify they are only the next few.
    rows_from_own_player: bool,
    /// When Spotify last said that something changed on a device.
    change_told_at: Option<Instant>,
    playback_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    spotify_queue_current_uri: Option<String>,
    last_spotify_queue_refresh: Option<Instant>,
    device_switch_generation: u64,
    /// The device picked last, while the music from before is on its way there. Music started
    /// meanwhile goes to it, not to where that music still is.
    being_picked: Option<BeingPicked>,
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
    /// As Spotlight opens with `config`, before anything has been heard from Spotify.
    fn new(config: AppConfig, saved_mixes: Vec<saved_mixes::SavedMix>) -> Self {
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
        Self {
            token: config.token.clone(),
            local_playback_token: config.local_playback_token.clone(),
            config,
            device_id: None,
            local_device_id: None,
            active_device_id: None,
            preferred_device_id: None,
            start_on_once: None,
            hears_how_it_begins: None,
            pressed_from_afar: None,
            from_afar: None,
            not_for_here: false,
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
            saved_mixes,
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
            wanted: 0,
            starting_here: None,
            dropped_start: None,
            held_up: None,
            asked_for: None,
            signing_in_player: false,
            plays_elsewhere: false,
            lost_the_music_at: None,
            left_off_modes: (false, "off".to_string()),
            missing_playback_since: None,
            playback_reported_at: None,
            elsewhere: elsewhere::Followed::default(),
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
            player_made_with: None,
            local_playback_start_lock: Arc::new(tokio::sync::Mutex::new(())),
            no_premium: false,
            ask_who_signs_in: false,
            track_start_generation: 0,
            track_start_lock: Arc::new(tokio::sync::Mutex::new(())),
            library_refresh_in_flight: None,
            library_tries: LibraryTries::default(),
            old_player_went_at: Instant::now(),
            liked_answers: HashMap::new(),
            heart_presses: Default::default(),
            recent_from_spotify: None,
            next_allowed_library_refresh_at_epoch,
            last_device_display: None,
            last_queue_display: Vec::new(),
            last_queue_summary: "Queue unavailable until playback starts".to_string(),
            queue_override_tracks: Vec::new(),
            queue_override_active: false,
            queue_painted_uris: Vec::new(),
            queue_edited_at: None,
            queue_edit: None,
            spotify_queue_tracks: None,
            own_player_news: None,
            own_player_clock: None,
            rows_from_own_player: false,
            change_told_at: None,
            playback_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            spotify_queue_current_uri: None,
            last_spotify_queue_refresh: None,
            device_switch_generation: 0,
            being_picked: None,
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
        }
    }

    /// True when this PC's librespot player is the active Spotify device, so
    /// commands can go straight to it. librespot silently ignores commands
    /// while it is not active, so anything else must use the Web API.
    /// True when the volume slider acts on this PC: it's playing here, or nothing is
    /// playing anywhere, so the next play starts here.
    fn local_volume_is_target(&self) -> bool {
        self.local_playing || self.local_is_active() || (self.active_device_id.is_none() && self.config.plays_here)
    }

    /// `devices` without this PC when no music plays on it, and without what is left of a player
    /// it had before, with which of them is this PC.
    fn devices_to_pick(&self, mut devices: Vec<Device>) -> (Vec<Device>, Option<String>) {
        let (own, name) = (self.own_device_id(), self.config.device_name.as_str());
        if !self.config.plays_here {
            // Another computer can go by the same name, and is no player this one had.
            let old_ones_linger = self.old_player_went_at.elapsed() < OLD_PLAYER_LINGERS;
            devices.retain(|device| (own.is_none() || device.id != own) && !(old_ones_linger && device.name == name));
            return (devices, None);
        }
        let local = local_device_in(&devices, own.as_deref(), name);
        (without_this_pcs_old_players(devices, local.as_deref(), own.as_deref(), name), local)
    }

    /// Notes that music plays on another device, for when no music plays on this computer and
    /// none is on anywhere: that's where it then begins. Says whether that is news.
    fn note_played_on(&mut self, name: &str) -> bool {
        const KEPT: usize = 5;
        let known = &mut self.config.last_played_on;
        if name.is_empty() || name == self.config.device_name || known.first().is_some_and(|last| last == name) {
            return false;
        }
        known.retain(|other| other != name);
        known.insert(0, name.to_string());
        known.truncate(KEPT);
        true
    }

    /// The device that had music on last and is there now, by id and name. One that didn't answer
    /// a moment ago is passed over.
    fn last_device_there(&self) -> Option<(String, String)> {
        let answers = |id: &String| !id.is_empty() && !self.unanswered_devices.get(id).is_some_and(Unanswered::still_left_out);
        self.config.last_played_on.iter().find_map(|name| {
            let there = self.available_device_ids.iter().zip(&self.available_device_names);
            there.into_iter().find(|(id, known_as)| *known_as == name && answers(id)).map(|(id, name)| (id.clone(), name.clone()))
        })
    }

    /// This computer, which went by the ids `own`, isn't one to pick any more, nor the one new
    /// music goes to. Gives the rows it had in the list on screen.
    fn is_no_device_any_more(&mut self, own: [Option<String>; 2]) -> Vec<usize> {
        self.local_playing = false;
        self.local_device_id = None;
        self.start_on_once.take_if(|(on, _)| *on == AskedOn::ThisPc);
        self.being_picked.take_if(|picked| picked.is_this_pc);
        for id in own.iter().flatten() {
            for known in [&mut self.active_device_id, &mut self.preferred_device_id, &mut self.device_id] {
                known.take_if(|known| known == id);
            }
            if let Some(at) = self.available_device_ids.iter().position(|known| known == id) {
                self.available_device_ids.remove(at);
                self.available_device_names.remove(at);
            }
        }
        let is_own = |(id, _): &(String, String)| own.iter().flatten().any(|own| own == id);
        let rows = (0..self.shown_devices.len()).filter(|row| is_own(&self.shown_devices[*row])).collect();
        self.shown_devices.retain(|device| !is_own(device));
        self.last_device_display = None;
        rows
    }

    fn local_is_active(&self) -> bool {
        self.local_connect_active && self.playback_engine.as_ref().is_some_and(|engine| !engine.is_finished())
    }

    /// Whether this PC's player runs and is of the kind the settings ask for: one from while no
    /// music played on this computer only listens, and refuses what it's asked to play.
    fn own_player_runs(&self) -> bool {
        self.playback_engine.as_ref().is_some_and(|engine| !engine.is_finished() && engine.takes_music() == self.config.plays_here)
    }

    /// Whether that player was made with the settings as they are now, so that none has to take
    /// its place.
    fn own_player_is_up_to_date(&self) -> bool {
        self.own_player_runs() && self.player_made_with.as_ref() == Some(&made_with(&self.config))
    }

    /// Whether Spotify tells this PC's player when something changes on any device.
    fn told_of_changes(&self) -> bool {
        librespot_connect::changes_told() > 0 && self.playback_engine.as_ref().is_some_and(|engine| !engine.is_finished())
    }

    /// What was asked for until now isn't wanted any more. Gives the new count, for what is.
    fn want_anew(&mut self) -> u64 {
        self.wanted = self.wanted.wrapping_add(1);
        self.wanted
    }

    /// Music of its own was started, in place of whatever was playing or on its way.
    fn other_music_started(&mut self) -> u64 {
        self.track_start_generation = self.track_start_generation.wrapping_add(1);
        let wanted = self.want_anew();
        // This is the music another app asked for just now. If that was being started already,
        // this is other music, which takes its place.
        self.start_on_once = self.start_on_once.take().filter(|(_, of)| of.is_none()).map(|(on, _)| (on, Some(wanted)));
        self.hears_how_it_begins = self.hears_how_it_begins.take().filter(|(of, _)| of.is_none()).map(|(_, hears)| (Some(wanted), hears));
        wanted
    }

    /// Music on its way to this PC's player that is still wanted and hasn't been heard yet.
    fn on_its_way_here(&self) -> Option<&StartingHere> {
        self.starting_here.as_ref().filter(|starting| starting.wanted == self.wanted)
    }

    /// Keeps what was asked for at `wanted` until it's heard, for a device picked meanwhile to
    /// be asked for it instead.
    fn ask_for(&mut self, start: &Start, wanted: u64) {
        if self.wanted == wanted {
            self.asked_for = Some(AskedFor { wanted, start: start.clone(), bar_song: self.current_track_uri.clone(), of_picked_device: false, sent_to: Vec::new() });
        }
    }

    /// The same, of this PC's own player. If the song was dropped here a moment ago, as another
    /// device was picked that then didn't answer, it's wanted here again.
    fn ask_this_pc_for(&mut self, start: &Start, wanted: u64) {
        self.ask_for(start, wanted);
        if self.wanted == wanted {
            self.dropped_start = None;
        }
    }

    /// The music asked for at `wanted` goes to another device now.
    fn is_sent_to(&mut self, device_id: &str, wanted: u64) {
        if let Some(asked) = self.asked_for.as_mut().filter(|asked| asked.wanted == wanted && !asked.sent_to.iter().any(|id| id == device_id)) {
            asked.sent_to.push(device_id.to_string());
        }
    }

    /// The music asked for at `wanted`, once it was sent to another device and while none is known
    /// to play it yet.
    fn sent_elsewhere(&self, wanted: u64) -> Option<&AskedFor> {
        self.asked_for.as_ref().filter(|asked| asked.wanted == wanted && !asked.sent_to.is_empty())
    }

    /// This PC's player is done with the music that was dropped at `wanted`. Any dropped after
    /// that is another matter, and may only just have been sent to it.
    fn has_let_go(&mut self, wanted: u64) {
        if let Some(dropped) = self.dropped_start.as_mut().filter(|dropped| dropped.wanted == wanted) {
            dropped.gone = Some(Instant::now());
        }
    }

    /// The music asked for at `wanted` was heard, or never will be.
    fn no_longer_asked_for(&mut self, wanted: u64) {
        if self.asked_for.as_ref().is_some_and(|asked| asked.wanted == wanted) {
            self.asked_for = None;
        }
    }

    /// Music taken back from where it was asked for first, for another device picked meanwhile.
    /// Its song waits in the bar, paused, until that device plays it.
    fn on_its_way_to_a_picked_device(&self) -> bool {
        self.asked_for.as_ref().is_some_and(|asked| asked.of_picked_device && asked.wanted == self.wanted)
    }

    /// The song that waited in the player bar gives way to `song`, which plays now.
    fn unpark_for(&mut self, song: &str) {
        if !self.unpark() {
            return;
        }
        // The saved Next up belonged to the parked song. What's playing now brings its own, so
        // ask for that next time rather than waiting out the usual gap.
        self.queue_override_active = false;
        self.queue_override_tracks.clear();
        if self.spotify_queue_current_uri.as_deref() != Some(song) {
            self.last_spotify_queue_refresh = None;
        }
    }

    /// The song from last time is no longer what waits in the player bar.
    fn unpark(&mut self) -> bool {
        self.picking_up_since = None;
        self.elsewhere.plays_on_there = None;
        self.parked.take().is_some()
    }

    /// Whether another device began to play since `starting` was asked for here. One that
    /// played before, as when its music is moved here, counts once this PC had the music and
    /// lost it again.
    fn taken_elsewhere(&self, starting: &StartingHere) -> bool {
        self.plays_elsewhere && (!starting.played_elsewhere || self.lost_the_music_since(starting))
    }

    fn lost_the_music_since(&self, starting: &StartingHere) -> bool {
        self.lost_the_music_at.is_some_and(|at| at >= starting.began)
    }

    /// Whether another device has the music asked for here by now, playing or paused, so that
    /// asking this PC's player again would take it back from there.
    fn gone_elsewhere(&self, starting: &StartingHere) -> bool {
        // A player that ends says the same as one that is told another device has the music.
        let was_told = self.lost_the_music_since(starting) && self.playback_engine.as_ref().is_some_and(|engine| !engine.is_finished());
        // While Spotify can't be asked what took the music, another device may well have it.
        self.taken_elsewhere(starting) || (was_told && (self.another_is_active() || spotify::rate_limited().is_some()))
    }

    /// Whether the active device, as far as is known, is another than this PC.
    fn another_is_active(&self) -> bool {
        let Some(active) = self.active_device_id.as_ref() else { return false };
        let name = self.available_device_ids.iter().position(|id| id == active).and_then(|at| self.available_device_names.get(at));
        Some(active) != self.local_device_id.as_ref() && Some(active) != self.own_device_id().as_ref() && name != Some(&self.config.device_name)
    }

    /// The id this PC's player goes by at Spotify, while there is a player. Known from the
    /// moment the player starts, before Spotify lists it.
    fn own_device_id(&self) -> Option<String> {
        #[cfg(test)]
        if let Some(own) = &self.elsewhere.own_id {
            return Some(own.clone());
        }
        self.playback_engine.as_ref().map(|engine| engine.device_id())
    }

    /// This PC's own player has the music, by its own word.
    fn music_is_here(&mut self) {
        if let Some(own) = self.own_device_id() {
            self.music_is_on_this_pc(own);
        }
    }

    /// The same, with `own` the id Spotify knows that player by.
    fn music_is_on_this_pc(&mut self, own: String) {
        self.local_device_id = Some(own.clone());
        self.active_device_id = Some(own.clone());
        self.preferred_device_id = Some(own.clone());
        self.device_id = Some(own);
        self.plays_elsewhere = false;
        self.playback_reported_at = Some(Instant::now());
        // This PC was picked, and has the music now. Taken to another device from there, the next
        // song mustn't come back here for that pick.
        self.being_picked.take_if(|picked| picked.is_this_pc);
        // Wherever it was asked for from, this is where the music is now.
        self.from_afar = None;
        self.not_for_here = false;
    }

    /// True when the selected target is this PC (active or idle).
    fn local_is_selected(&self) -> bool {
        self.device_id.is_some() && self.device_id == self.local_device_id
    }

    /// The bar's time stands still where it is, on a song that hasn't been heard yet: one on its
    /// way, or one that waits for play.
    fn stand_still(&mut self, on_its_way: bool) {
        let (at, duration_ms) = (self.playback_clock.displayed_progress_ms(), self.playback_clock.duration_ms);
        if on_its_way {
            self.playback_clock.on_its_way(at, duration_ms, HOLD_THE_TIME_HERE);
        } else {
            self.playback_clock.sync(at, duration_ms, false);
        }
    }

    /// Whether the songs in Next up can be moved, taken out and cleared. Those of a song that
    /// waits in the player bar are kept here and by no player. After a restart no device is
    /// picked yet, so they couldn't be until something played.
    fn next_up_can_be_changed(&self) -> bool {
        self.parked.is_some() || self.local_is_selected()
    }

    /// The song that waits in the player bar, with `upcoming` as Next up shows it by now, and
    /// without the songs taken off it since.
    fn parked_as_it_is(&self, upcoming: Vec<FullTrack>) -> Option<left_off::LeftOff> {
        let parked = self.parked.as_ref()?;
        let (shuffle, repeat) = self.left_off_modes.clone();
        let mut rest = parked.rest.clone();
        if let Some(edit) = self.queue_edit.as_ref() {
            edit.keep_out_of(&mut rest, &track_uris(&upcoming));
        }
        let emptied = upcoming.is_empty() && self.queue_edit.as_ref().map_or(parked.emptied, |edit| edit.emptied);
        Some(left_off::LeftOff { upcoming, rest, emptied, shuffle, repeat, ..parked.clone() })
    }

    /// Next up was emptied by hand before Spotlight closed, which still goes once the song plays.
    /// It came back filled after the restart that followed.
    fn keep_emptied(&mut self, emptied: bool) {
        if emptied {
            self.queue_edit = Some(QueueEdit { rows: Vec::new(), ended_with: String::new(), taken_out: Vec::new(), emptied });
        }
    }

    /// The device new music goes to, leaving out one that didn't answer a moment ago.
    fn start_device(&self) -> Option<String> {
        pick_start_device(self.active_device_id.as_ref(), self.preferred_device_id.as_ref(), &self.available_device_ids)
            .filter(|id| !self.unanswered_devices.get(id).is_some_and(Unanswered::still_left_out))
    }

    /// The device Spotify last said has the music, unless it didn't answer a moment ago.
    fn device_with_the_music(&self) -> Option<String> {
        self.active_device_id.clone().filter(|id| !self.unanswered_devices.get(id).is_some_and(Unanswered::still_left_out))
    }

    /// Whether this PC was the last to have the music, playing or paused, or to be asked for it.
    fn was_last_here(&self) -> bool {
        let last = self.preferred_device_id.as_ref();
        !self.not_for_here && (self.local_is_active() || last.is_some_and(|last| Some(last) == self.own_device_id().as_ref() || Some(last) == self.local_device_id.as_ref()))
    }

    /// Another app wants the music on another device. Should that not come to anything, its next
    /// press mustn't play here what was meant for there, nor what waits here.
    fn keep_away_from_here(&mut self) {
        if own_player_is_playing(self) {
            return;
        }
        self.not_for_here = true;
        // Kept through a restart.
        if let Some(parked) = self.parked.as_mut() {
            parked.here = false;
        }
    }

    /// This PC was picked, by hand or by another app, so whatever begins here now is wanted here,
    /// the song that waits in the bar included.
    fn this_pc_is_picked(&mut self) {
        self.dropped_start = None;
        self.from_afar = None;
        self.not_for_here = false;
        if let Some(parked) = self.parked.as_mut() {
            parked.here = true;
        }
    }

    /// The device picked last, while it's still on its way to having the music.
    fn picked_now(&self) -> Option<&BeingPicked> {
        self.being_picked.as_ref().filter(|picked| picked.at.elapsed() < PICK_STANDS_FOR)
    }

    /// Spotify lists the device that went by `before` under the id `now`.
    fn goes_by_another_id(&mut self, before: &str, now: &str) {
        let known = [&mut self.active_device_id, &mut self.preferred_device_id, &mut self.device_id].into_iter().flatten();
        let sent_to = self.asked_for.iter_mut().flat_map(|asked| &mut asked.sent_to);
        for id in known.chain(&mut self.available_device_ids).chain(self.shown_devices.iter_mut().map(|(id, _)| id)).chain(sent_to) {
            if id == before {
                *id = now.to_string();
            }
        }
        if let Some(picked) = self.being_picked.as_mut().filter(|picked| picked.device_id == before) {
            picked.device_id = now.to_string();
        }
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

#[derive(Clone, Debug)]
struct BeingPicked {
    device_id: String,
    is_this_pc: bool,
    at: Instant,
}

/// How long new music follows a pick whose own move has ended without it, at most. Longer than a
/// device is given to get ready, and short enough that a pick left over is soon forgotten.
const PICK_STANDS_FOR: Duration = Duration::from_secs(30);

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
    /// The song was asked for and hasn't been heard yet: the time stands still until then, or
    /// until this passes.
    held_until: Option<Instant>,
    /// Since when it isn't known any more where the song is.
    stopped_at: Option<Instant>,
}

/// Music asked of this PC's own player, until it's heard, paused or given up on.
#[derive(Clone, Debug)]
struct StartingHere {
    began: Instant,
    /// `AppState::wanted` as it was asked for.
    wanted: u64,
    /// The player has it. Until then the player itself is still being started.
    sent: bool,
    /// The player has turned to it. What it said before that was about other music.
    reached: bool,
    /// The player has loaded it, and says next whether it plays.
    loaded: bool,
    /// Where in which song the listener has moved meanwhile. A player can't be told while it's
    /// still loading the song, so it goes there once that song plays.
    seek_to: Option<(String, i32)>,
    /// Whether another device was playing as this was asked for.
    played_elsewhere: bool,
}

/// Music dropped before it was heard, by a pause or as it was given up on, though the player
/// had been given it.
#[derive(Clone, Debug)]
struct DroppedStart {
    at: Instant,
    /// When the player had let the music go altogether. What it said before that may still be
    /// on its way here, for a moment.
    gone: Option<Instant>,
    /// `AppState::wanted` from then on.
    wanted: u64,
    song: Option<String>,
}

/// A song this PC's player is on and can't play yet, for a reason that isn't about the song:
/// Spotify refuses it for now, or doesn't answer. The player stays on it, and the bar with it.
#[derive(Clone, Debug, PartialEq)]
struct HeldUp {
    song: String,
    /// The player's own number for this load, to tell another try from another press.
    request: u64,
    why: librespot_playback::player::NotNow,
    /// The player asks again by itself. Otherwise the song is paused until play is pressed.
    tries_again: bool,
}

/// Music asked for, until it's heard.
#[derive(Clone, Debug)]
struct AskedFor {
    /// `AppState::wanted` as it was asked for.
    wanted: u64,
    start: Start,
    /// The song in the player bar at the time.
    bar_song: Option<String>,
    /// Asked of another device than at first, which was picked before the music was heard.
    of_picked_device: bool,
    /// The other devices it was sent to so far. One picked before the last may still begin it.
    sent_to: Vec<String>,
}

/// How long the bar's time waits for a song asked of another device, which Spotify may never
/// say a word about.
const HOLD_THE_TIME: Duration = Duration::from_secs(30);
/// And of this PC's own player. It always says when a song starts, so in effect until then.
const HOLD_THE_TIME_HERE: Duration = Duration::from_secs(60 * 60);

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
            held_until: None,
            stopped_at: None,
        }
    }
}

impl PlaybackClock {
    fn displayed_progress_ms(&self) -> i32 {
        if !self.is_playing {
            return self.progress_ms.clamp(0, self.duration_ms.max(0));
        }
        let counts_from = self.held_until.map_or(self.last_sync, |until| until.max(self.last_sync));
        let counts_to = self.stopped_at.unwrap_or_else(Instant::now);
        let elapsed = counts_to.saturating_duration_since(counts_from).as_millis().min(i32::MAX as u128) as i32;
        self.progress_ms.saturating_add(elapsed).clamp(0, self.duration_ms.max(0))
    }

    /// How long until the time shown changes, or a second while it stands still. Waiting a second
    /// each time comes a little later every time, until the time shown jumps by two.
    fn until_the_next_second(&self) -> Duration {
        if !self.is_playing || self.is_held() || self.stopped_at.is_some() {
            return Duration::from_secs(1);
        }
        // At the very end of a song the time stops short of a whole second, which is not to be
        // waited for over and over.
        let left = 1_000 - self.displayed_progress_ms().rem_euclid(1_000);
        Duration::from_millis(left.max(250) as u64 + 10)
    }

    /// Shows a song that was just asked for: playing, with its time standing still until it's
    /// heard. The time used to run from the press, also when no music ever came.
    fn on_its_way(&mut self, progress_ms: i32, duration_ms: i32, wait: Duration) {
        self.sync(progress_ms, duration_ms, true);
        self.held_until = Some(Instant::now() + wait);
    }

    /// Whether the time stands still because the song hasn't been heard yet.
    fn is_held(&self) -> bool {
        self.is_playing && self.held_until.is_some_and(|until| until > Instant::now())
    }

    /// Where the song is by now isn't known any more, so its time doesn't go on from here. The
    /// next report starts it again.
    fn stop_where_it_is(&mut self) {
        self.stopped_at.get_or_insert_with(Instant::now);
    }

    /// Another place in the song was picked. Its time goes on standing still if it did.
    fn move_to(&mut self, progress_ms: i32) {
        let (held_until, stands_still) = (self.held_until, self.stopped_at.is_some());
        self.sync(progress_ms, self.duration_ms, self.is_playing);
        self.held_until = held_until;
        if stands_still {
            self.stop_where_it_is();
        }
    }

    /// The song that was asked for plays, so its time runs.
    fn is_heard(&mut self) {
        if self.held_until.take().is_some() {
            self.last_sync = Instant::now();
        }
    }

    fn sync(&mut self, progress_ms: i32, duration_ms: i32, is_playing: bool) {
        self.progress_ms = progress_ms.max(0);
        self.duration_ms = duration_ms.max(0);
        self.is_playing = is_playing;
        self.last_sync = Instant::now();
        self.held_until = None;
        self.stopped_at = None;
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
    // From here on Windows' DLLs come from Windows' own folder, never from beside a copy of
    // Spotlight run from the downloads. `build.rs` sees to those loaded before this.
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::System::LibraryLoader::{SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32};
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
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
    let reset_trouble = start_over::if_asked();
    #[cfg(target_os = "windows")]
    window_chrome::load_graphics_driver();
    memory_trim::start();

    let runtime = Arc::new(tokio::runtime::Builder::new_multi_thread().worker_threads(3).enable_all().build()?);
    let _ = RUNTIME_HANDLE.set(runtime.handle().clone());
    let config = config::load_config()?;
    spotify::requests_are_for(&config.client_id);
    let state = Arc::new(StateMutex::new(AppState::new(config, saved_mixes::load())));

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    window_chrome::prepare()?;
    let ui = AppWindow::new()?;
    keep_icons(&ui);
    if let Some(trouble) = reset_trouble {
        append_log(&ui, &trouble);
    }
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
        ui.set_plays_here(guard.config.plays_here);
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
            const STARTUP_INTERVAL: Duration = Duration::from_secs(3);
            let opened_at = Instant::now();
            let mut last_poll = Instant::now();
            // Checks that failed in a row, and what the title bar says about it.
            let mut misses = 0u32;
            let mut trouble_shown = "";
            // Spotify tells this PC's player when something changes on any device, so it's asked
            // soon after that, and otherwise only now and then. Asking every few seconds all day,
            // on each of a person's computers, used up what Spotify allows, and it then refused
            // everything for hours.
            let mut changes_seen = librespot_connect::changes_told();
            let mut checks_due: Vec<Instant> = Vec::new();
            loop {
                let changes = librespot_connect::changes_told();
                if changes != changes_seen {
                    changes_seen = changes;
                    let now = Instant::now();
                    let said_here = {
                        let mut guard = state.lock().unwrap();
                        guard.change_told_at = Some(now);
                        own_player::speaks_for_itself(&guard)
                    };
                    // What the player heard costs nothing to read, so that isn't put off.
                    let heard = elsewhere::has_word(&state.lock().unwrap());
                    let shortest_between = if heard { Duration::from_millis(300) } else { SHORTEST_BETWEEN_TOLD_CHECKS };
                    // One check soon, which more changes don't put off, and one once they stop.
                    let soon = checks_due.iter().min().copied();
                    checks_due = checks_after_a_change(said_here, heard || spotlight_window_is_foreground())
                        .iter()
                        .map(|&after| (now + after).max(last_poll + shortest_between))
                        .collect();
                    if let (Some(soon), Some(first)) = (soon, checks_due.first_mut()) {
                        *first = soon.min(*first);
                    }
                }
                let (interval, playback_only, said_here, told) = {
                    let guard = state.lock().unwrap();
                    let said_here = own_player::speaks_for_itself(&guard);
                    let told = guard.told_of_changes();
                    let interval = if guard.token.is_none() {
                        Duration::from_secs(30)
                    } else {
                        time_to_next_check(&Watching {
                            said_here,
                            misses,
                            waiting_for_a_change: guard.fast_playback_refresh_until.is_some_and(|until| Instant::now() < until),
                            // Spotify named no music. Asked once more, it shows whether that holds.
                            just_went_quiet: guard.missing_playback_since.is_some(),
                            told,
                            playing: guard.playback_clock.is_playing,
                            foreground: spotlight_window_is_foreground(),
                        })
                    };
                    (interval, guard.token.is_some(), said_here, told)
                };
                let interval = if playback_only && !told && misses == 0 && opened_at.elapsed() < STARTUP_WATCH {
                    interval.min(STARTUP_INTERVAL)
                } else {
                    interval
                };
                // The wait is worked out again every second, so bringing the window to the
                // front catches up at once rather than sitting out a long background wait.
                let mut remaining = interval.saturating_sub(last_poll.elapsed());
                if let Some(due) = checks_due.iter().min() {
                    remaining = remaining.min(due.saturating_duration_since(Instant::now()));
                }
                if !remaining.is_zero() {
                    tokio::time::sleep(remaining.min(Duration::from_millis(500))).await;
                    continue;
                }
                let signed_in = state.lock().unwrap().token.is_some();
                // Asking again before Spotify said to, for this or any other request, only
                // makes it wait longer.
                if let Some(wait) = spotify::rate_limit_wait() {
                    if signed_in {
                        show_sync_trouble(&ui_weak, &mut trouble_shown, RATE_LIMITED);
                    }
                    // This PC's own player says what it has on, and what it hears of the other
                    // devices, for which nothing is asked.
                    let heard = elsewhere::has_word(&state.lock().unwrap());
                    if !said_here && !(signed_in && heard) {
                        elsewhere::say_if_the_bar_is_old(&ui_weak, &state, true);
                        // Looked at again soon: signing in with another Client ID ends the wait.
                        tokio::time::sleep(wait.min(Duration::from_secs(1))).await;
                        continue;
                    }
                }
                last_poll = Instant::now();
                checks_due.retain(|due| *due > last_poll);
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
                if opened_at.elapsed() > STARTUP_WATCH && result.is_ok() && library_is_owed(&state) {
                    tokio::spawn(fetch_owed_library(ui_weak.clone(), Arc::clone(&state), spotify_api.clone()));
                }
                if let Some(failed) = elsewhere::came_to_nothing(&result, misses) {
                    elsewhere::say_if_the_bar_is_old(&ui_weak, &state, failed);
                }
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
                let (low_resource, next_second) = {
                    let guard = state.lock().unwrap();
                    (guard.config.low_resource_mode, guard.playback_clock.until_the_next_second())
                };
                tokio::time::sleep(if foreground {
                    Duration::from_millis(if low_resource { 500 } else { 250 })
                } else {
                    next_second
                }).await;
                let (progress_ms, held, duration_ms, is_playing, told_of_next) = {
                    let guard = state.lock().unwrap();
                    (
                        guard.playback_clock.displayed_progress_ms(),
                        guard.playback_clock.is_held(),
                        guard.playback_clock.duration_ms,
                        guard.playback_clock.is_playing,
                        own_player_is_playing(&guard) || guard.told_of_changes(),
                    )
                };
                if !is_playing || (duration_ms <= 0 && progress_ms <= 0) {
                    continue;
                }
                // This PC's player says itself when the next song starts, and hears of one on
                // another device, so Spotify isn't asked. Nor is it to save resources.
                let should_refresh_transition = !told_of_next
                    && (foreground || !low_resource)
                    && duration_ms > 0
                    && duration_ms.saturating_sub(progress_ms) <= 250;
                // The time goes on beside another window, and stands still where it can't be seen,
                // as behind a game that fills the screen.
                if !should_refresh_transition && !foreground && !spotlight_window_can_be_seen() {
                    continue;
                }
                let _ = slint::invoke_from_event_loop({
                    let ui_weak = ui_weak.clone();
                    let state = Arc::clone(&state);
                    move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            if should_refresh_transition {
                                begin_fast_playback_refresh(&state, Duration::from_secs(4));
                            } else {
                                show_time(&ui, progress_ms, !held);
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
                    guard.playback_clock.move_to(value);
                    guard.elsewhere.place_picked_at = Some(elsewhere::now());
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
                        // The setup guide says so.
                        if error.is::<premium::NoPremium>() {
                            return;
                        }
                        ui.set_player_status("Local player failed".into());
                        append_log(&ui, &format!("Startup local playback restore failed: {error}"));
                    }
                });
            }

            if let Err(error) = restore_result {
                // The title bar says what Spotify is up to. This PC's own player needs none of
                // it, so music that was to carry on still does.
                file_log(&format!("Opening: Spotify wasn't read ({error:#})"));
                let waiting = error.is::<spotify::RateLimitError>();
                let ui_weak = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_connection_status(if waiting { "Connected - refresh delayed".into() } else { "Restore failed".into() });
                    }
                });
                if !waiting {
                    return;
                }
            }

            // It never becomes a device, so there is nothing to wait for, nor to resume here.
            if !state.lock().unwrap().config.plays_here {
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
                        pick_up_left_off(&ui_weak, &state, PickUp::WhereItWas);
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
            let (progress_ms, held, duration_ms) = {
                let guard = state.lock().unwrap();
                let clock = &guard.playback_clock;
                (clock.displayed_progress_ms(), clock.is_held(), clock.duration_ms)
            };
            if duration_ms > 0 || progress_ms > 0 {
                show_time(&ui, progress_ms, !held);
            }
            // Neither is asked for while nobody can see the answer.
            ui.invoke_check_liked();
            if ui.get_recent_shown() {
                ui.invoke_recent_wanted(false);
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
            spotify::keep_count();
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

/// The accent dark enough to read on the light theme, where the accents themselves come to between
/// 1.7:1 and 2.7:1. These are about 5.6:1 on its background.
fn light_accent_ink(accent: &str) -> Color {
    match accent {
        "Blue" => rgb(20, 92, 190),
        "Purple" => rgb(110, 66, 200),
        "White" => rgb(24, 24, 24),
        _ => rgb(0, 112, 45),
    }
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
    let accent = if mono_on_light { rgb(24, 24, 24) } else { accent };
    let accent_ink = if light { light_accent_ink(ui.get_accent_color().as_str()) } else { accent };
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
        theme.set_window_bg(rgb(242, 242, 242));
        theme.set_panel(Color::from_argb_u8(170, 255, 255, 255));
        theme.set_card_bg(rgb(250, 250, 250));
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
    theme.set_text(if light { rgb(18, 18, 18) } else { rgb(246, 246, 246) });
    theme.set_secondary_text(ink(if light { 190 } else { 200 }));
    // The faintest text still reads at about 4.5:1 on the plain background.
    theme.set_subtle_text(ink(if light { 160 } else { 158 }));
    theme.set_muted_text(ink(if light { 150 } else { 128 }));
    theme.set_track_bg(ink(if light { 40 } else { 56 }));
    theme.set_control_fg(if light { rgb(18, 18, 18) } else { rgb(246, 246, 246) });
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
    theme.set_accent_ink(accent_ink);
    theme.set_warning(if light { rgb(138, 82, 0) } else { rgb(245, 165, 36) });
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
    let ui_weak = ui.as_weak();
    ui.on_set_up_player({
        let state = Arc::clone(&state);
        let runtime = Arc::clone(&runtime);
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            // Signed in already, it only looks again. The browser opens if that sign-in has run
            // out, and the guide then says so.
            let signed_in = state.lock().unwrap().local_playback_token.is_some();
            ui.set_connect_stage(if signed_in { "checking" } else { "player" }.into());
            runtime.spawn(premium::set_up_player(ui_weak.clone(), Arc::clone(&state)));
        }
    });
    let ui_weak = ui.as_weak();
    ui.on_use_another_account({
        let state = Arc::clone(&state);
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.invoke_sign_out();
            // The app made with the account before only lets that one in, and Spotify takes no
            // app from an account without Premium.
            ui.set_client_id("".into());
            {
                let mut guard = state.lock().unwrap();
                guard.ask_who_signs_in = true;
                guard.config.client_id.clear();
                config::save_config_background(&guard.config);
            }
            ui.set_onboarding_step(2);
        }
    });
    ui.on_client_id_problem(|text| client_id_problem(text.as_str()).into());

    let ui_weak = ui.as_weak();
    ui.on_save_settings({
        let state = Arc::clone(&state);
        let media_tx = media_tx.clone();
        let hotkeys_guard = Arc::clone(&hotkeys_guard);
        let runtime = Arc::clone(&runtime);
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                let (audio_settings_changed, plays_here_changed, settings_before, playlists, liked_count, artwork_enabled, selected_playlist_uri, settings_now, song_cache_clear_now) = {
                    let mut guard = state.lock().unwrap();
                    // Decided under the same lock the settings are written under. A player
                    // being started checks them under it too as it is taken on, so either it
                    // sees the new ones or this sees it and starts it again.
                    let plays_here_changed = guard.config.plays_here != ui.get_plays_here();
                    let audio_settings_changed = guard.playback_engine.is_some()
                        && (plays_here_changed
                            || guard.config.audio_quality != ui.get_audio_quality().as_str()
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
                    guard.config.plays_here = ui.get_plays_here();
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
                        plays_here_changed,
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
                if plays_here_changed {
                    file_log(if ui.get_plays_here() { "From now on music plays on this computer" } else { "From now on no music plays on this computer" });
                    if !ui.get_plays_here() {
                        no_more_music_here(&ui, &state);
                    }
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
                        // Play, pressed right after the change, may have brought one by now.
                        let is_up_to_date = state.lock().unwrap().own_player_is_up_to_date();
                        let result = if is_up_to_date { Ok(()) } else { restart_local_player(ui_weak.clone(), Arc::clone(&state)).await };
                        if state.lock().unwrap().config.song_cache_gb == 0 {
                            show_song_cache_size(ui_weak.clone(), true, true);
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                match result {
                                    // The switch says it all.
                                    Ok(()) if plays_here_changed => {}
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
                    guard.no_premium = false;
                    // The next account's player would wait for this one's sign-in to end.
                    if guard.signing_in_player {
                        auth::cancel_player_sign_in();
                    }
                    guard.play_watch.stopped();
                    guard.liked_answers.clear();
                    guard.heart_presses = Default::default();
                    guard.recent_from_spotify = None;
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
                    guard.starting_here = None;
                    guard.want_anew();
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
                ui.set_no_premium(false);
                ui.set_connect_stage("".into());
                ui.set_connect_error("".into());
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
            // The rest goes as Spotlight opens again, when nothing has a file open or writes one
            // more. The theme, the window and the shortcuts start from the defaults then too.
            if let Err(error) = start_over::ask() {
                append_log(&ui, &format!("Reset failed after your settings and sign-in: {error}"));
                return;
            }
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe)
                    .arg(updates::AFTER_UPDATE_ARG)
                    .arg(std::process::id().to_string())
                    .spawn();
            }
            // Also when it couldn't be opened again: whatever is done here from now on would go
            // too, the next time it opens.
            config::exit_after_saving();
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
                spotify::requests_are_for(&config_snapshot.client_id);
                let ask_who = state.lock().unwrap().ask_who_signs_in;
                match auth::login(&config_snapshot, ask_who).await {
                    Ok(token) => {
                        // Signed in to another account this time: the one before signs out
                        // first, so its player, library and Next up don't carry over to this one.
                        // Only an account known to be the same one keeps them. If either can't
                        // be told, it signs out too: signing the player in again is better than
                        // playing on someone else's.
                        let asked = spotify_api.account_id(&token).await;
                        if asked.as_ref().is_err_and(spotify::wants_premium) {
                            file_log("Connect: Spotify takes nothing from this Client ID, as its owner has no Premium");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    ui.set_connection_status("Connect failed".into());
                                    ui.set_connect_error(premium::OWNER_WITHOUT_PREMIUM.into());
                                    ui.set_connect_stage("failed".into());
                                    ui.invoke_show_account_trouble();
                                }
                            });
                            return;
                        }
                        let now_signed_in = asked.ok();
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
                            guard.liked_answers.clear();
                            guard.heart_presses = Default::default();
                            guard.recent_from_spotify = None;
                            guard.mix.clear();
                            guard.playing_source = None;
                            guard.token = Some(token.clone());
                            guard.ask_who_signs_in = false;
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
                        premium::set_up_player(ui_weak.clone(), Arc::clone(&state)).await;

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
                                    ui.set_connect_error(connect_trouble(&error).into());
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
            let before = {
                let guard = state.lock().unwrap();
                let due = guard.next_allowed_library_refresh_at_epoch <= config::now_epoch() && guard.library_refresh_in_flight != Some(guard.session);
                due.then_some(guard.config.library_snapshot.fetched_at_epoch)
            };
            runtime.spawn(async move {
                let result = refresh_everything(ui_weak.clone(), Arc::clone(&state), spotify_api, true, true, false).await;
                // One too soon after the last has nothing new to bring, which is no failure.
                let failed = result.is_err() || before.is_some_and(|before| state.lock().unwrap().config.library_snapshot.fetched_at_epoch == before);
                if failed {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            show_toast(&ui, &format!("Couldn't refresh your library. {}", list_trouble()), true);
                        }
                    });
                }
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
                                // Kept already, as the one that was open.
                                if guard.playlist_uris.contains(&item.uri) {
                                    continue;
                                }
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
                let names = std::iter::once(("Liked Songs".to_string(), songs_text(liked_count(&guard.config.library_snapshot) as u64)))
                    .chain(guard.config.library_snapshot.playlists.iter().map(|playlist| {
                        (
                            playlist.name.clone(),
                            playlist.track_count.map(|count| songs_text(count as u64)).unwrap_or_else(|| "Playlist".to_string()),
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
                let is_local_device = guard.config.plays_here && device_name == guard.config.device_name;
                guard.device_switch_generation = guard.device_switch_generation.wrapping_add(1);
                if is_local_device {
                    guard.this_pc_is_picked();
                }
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
                state.lock().unwrap().being_picked = None;
                return;
            }
            if let Some(device_id) = device_id.clone() {
                state.lock().unwrap().being_picked = Some(BeingPicked { device_id, is_this_pc: is_local_device, at: Instant::now() });
            }
            // This PC was picked while it's getting to the music already: moving what played
            // before here would put that in its place.
            let comes_here_already = is_local_device && {
                let guard = state.lock().unwrap();
                guard.on_its_way_here().is_some_and(|starting| !guard.taken_elsewhere(starting))
            };
            // Music not heard yet is asked of the device picked, and mustn't take over from it
            // here. Its song waits in the bar, paused, until that device plays it.
            let to_start = if comes_here_already { None } else { ui_weak.upgrade().and_then(|ui| take_back_the_start(&ui, &state, is_local_device)) };
            if !is_local_device && to_start.is_none() {
                state.lock().unwrap().want_anew();
            }
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            let started = state.lock().unwrap().track_start_generation;
            runtime.spawn(async move {
                let token = token.expect("validated device switch token");
                let device_id = device_id.expect("validated device id");
                let result = if comes_here_already {
                    file_log("Device picked: this computer, which is getting to the music already");
                    let own = state.lock().unwrap().own_device_id();
                    Ok(own.unwrap_or(device_id))
                } else if let Some(asked) = to_start {
                    start_on_picked_device(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), token, device_id, is_local_device, asked).await
                } else {
                    switch_playback_device(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), token, device_id, is_local_device).await
                };
                let is_current = {
                    let mut guard = state.lock().unwrap();
                    if guard.device_switch_generation != generation {
                        false
                    } else {
                        // Music started meanwhile still has to get there, and any after it
                        // follows. It ends the pick once it plays (`start_on_best_device`).
                        if guard.track_start_generation == started {
                            guard.being_picked = None;
                        }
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
                                let message = if error.to_string().contains(NOTHING_STARTED) {
                                    error.to_string()
                                } else if device_is_gone(&error) {
                                    format!("{device_name} didn't answer, so the music stayed where it was")
                                } else {
                                    format!("Couldn't move the music to {device_name}")
                                };
                                show_toast(&ui, &message, true);
                                remote::press_refused(&message);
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
        move |opened| {
            // Nobody can see it. `window_shown` asks again.
            if ui_weak.upgrade().is_none_or(|ui| ui.get_window_hidden()) {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_recent_state("loading".into());
            }
            let turn = RECENT_ASKS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let result = recently_played_songs(&state, &spotify_api, opened).await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    if RECENT_ASKS.load(Ordering::Relaxed) != turn {
                        return;
                    }
                    match result {
                        Ok(songs) => {
                            state.lock().unwrap().playlist_track_cache.insert(RECENT_ALL_URI.to_string(), songs);
                            ui.set_recent_state("".into());
                            paint_recent_rows(&ui, &state);
                        }
                        // What was shown stays.
                        Err(error) => {
                            ui.set_recent_state("failed".into());
                            file_log(&format!("Couldn't load Recently played for the right column: {error}"));
                        }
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
                known_liked(&guard, &song.uri).unwrap_or_else(|| {
                    (list == 0 && guard.selected_playlist_uri == LIKED_SONGS_PLAYLIST_URI)
                        || guard.config.library_snapshot.liked_songs.iter().any(|liked| liked.uri == song.uri)
                })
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
                    let (session, mut turn) = {
                        let mut guard = state.lock().unwrap();
                        (guard.session, guard.heart_presses.pressed(&song.uri, liked))
                    };
                    runtime.spawn(async move {
                        turn.comes().await;
                        let place = {
                            let guard = state.lock().unwrap();
                            if guard.session != session {
                                return;
                            }
                            if liked { None } else { liked_place(&guard, &song.uri) }
                        };
                        let mut added_at = None;
                        let mut result = async {
                            let token = current_token(&state).await?;
                            if let Some(place) = place {
                                added_at = spotify_api.liked_added_at(&token, place, &song.uri).await;
                            }
                            spotify_api.set_in_library(&token, &song.uri, liked).await
                        }
                        .await;
                        let heart = {
                            // As with the heart: only for the account that asked.
                            let mut guard = state.lock().unwrap();
                            if ensure_same_session(&guard, session).is_err() {
                                return;
                            }
                            let answered = guard.heart_presses.answered(&song.uri, result.is_ok());
                            if answered.worked {
                                result = Ok(());
                                remember_liked(&mut guard, &song.uri, liked.then_some(&song));
                            }
                            hearts::settle(&mut guard, &song.uri, &answered)
                        };
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(ui) = ui_weak.upgrade() else { return };
                            if state.lock().unwrap().session != session {
                                return;
                            }
                            show_heart(&ui, &state, &song.uri, heart);
                            refresh_liked_songs(&ui, &state);
                            match result {
                                Ok(()) => {
                                    if liked {
                                        show_toast(&ui, "Added to Liked Songs", false);
                                    } else {
                                        offer_undo(&ui, "Removed from Liked Songs", Undo::Unliked(UnlikedSong { song: song.clone(), place, added_at, session }));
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
                refresh_home(ui_weak.clone(), Arc::clone(&state));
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
        let ui_weak = ui.as_weak();
        move || refresh_home(ui_weak.clone(), Arc::clone(&state))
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
            let known = known_liked(&state.lock().unwrap(), &uri);
            ui.set_track_liked(known == Some(true));
            // Each time this asks is a request, so only what isn't known is asked, and only while
            // the heart can be seen. `window_shown` makes up for it.
            if uri.is_empty() || known.is_some() || ui.get_window_hidden() {
                return;
            }
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            let session = current_session(&state);
            runtime.spawn(async move {
                let Ok(token) = current_token(&state).await else { return };
                // Songs skipped past quickly aren't asked about.
                tokio::time::sleep(Duration::from_millis(400)).await;
                if state.lock().unwrap().current_track_uri.as_deref().is_some_and(|now| now != uri) {
                    return;
                }
                let coming = current_queue_tracks(&state);
                let asked = songs_to_ask_about(&state.lock().unwrap(), &uri, &coming);
                let Ok(answers) = spotify_api.library_contains(&token, &asked).await else { return };
                {
                    let mut guard = state.lock().unwrap();
                    if ensure_same_session(&guard, session).is_err() {
                        return;
                    }
                    for (song, liked) in asked.iter().zip(answers) {
                        // Pressed while Spotify was asked: the press is the newer word.
                        if known_liked(&guard, song).is_none() {
                            note_liked(&mut guard, song, liked);
                        }
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        show_heart(&ui, &state, &uri, Some(false));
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
            let turn = {
                let mut guard = state.lock().unwrap();
                // After a Reconnect its answer isn't looked at, so it would wait for good.
                (guard.session == unliked.session).then(|| guard.heart_presses.pressed(&unliked.song.uri, true))
            };
            runtime.spawn(async move {
                let UnlikedSong { song, place, added_at, session } = unliked;
                let mut turn = turn;
                if let Some(turn) = &mut turn {
                    turn.comes().await;
                    if state.lock().unwrap().session != session {
                        return;
                    }
                }
                let mut result = async {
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
                let heart = {
                    let mut guard = state.lock().unwrap();
                    if ensure_same_session(&guard, session).is_err() {
                        return;
                    }
                    let answered = guard.heart_presses.answered(&song.uri, result.is_ok());
                    if answered.worked {
                        result = result.or(Ok(false));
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
                    hearts::settle(&mut guard, &song.uri, &answered)
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    if state.lock().unwrap().session != session {
                        return;
                    }
                    show_heart(&ui, &state, &song.uri, heart);
                    refresh_liked_songs(&ui, &state);
                    match result {
                        Ok(in_place) => {
                            append_log(&ui, if in_place { "Undo: the song is back at its place in Liked Songs." } else { "Undo: the song is back in Liked Songs, at the top." });
                            show_toast(&ui, "Back in Liked Songs", false);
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
            let (session, playing, mut turn) = {
                let mut guard = state.lock().unwrap();
                let playing = guard.now_playing.clone().filter(|song| song.uri == uri);
                (guard.session, playing, guard.heart_presses.pressed(&uri, liked))
            };
            runtime.spawn(async move {
                turn.comes().await;
                // An unliked song is kept for a moment, so the toast can offer to put it back.
                let gone = {
                    let guard = state.lock().unwrap();
                    // It may be another account by now.
                    if guard.session != session {
                        return;
                    }
                    let place = liked_place(&guard, &uri);
                    let song = place
                        .and_then(|place| guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI)?.get(place).cloned())
                        .or(playing);
                    song.filter(|_| !liked).map(|song| (song, place))
                };
                let mut added_at = None;
                let mut result = async {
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
                let heart = {
                    // Signed out or into another account meanwhile: this was for the one before.
                    // Checked in the same hold of the lock as the change, so a sign-out can't
                    // come in between.
                    let mut guard = state.lock().unwrap();
                    if ensure_same_session(&guard, session).is_err() {
                        return;
                    }
                    let answered = guard.heart_presses.answered(&uri, result.is_ok());
                    if answered.worked {
                        result = result.or(Ok(None));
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
                    hearts::settle(&mut guard, &uri, &answered)
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    if state.lock().unwrap().session != session {
                        return;
                    }
                    show_heart(&ui, &state, &uri, heart);
                    refresh_liked_songs(&ui, &state);
                    match result {
                        Ok(_) => {
                            match gone {
                                Some((song, place)) => offer_undo(&ui, "Removed from Liked Songs", Undo::Unliked(UnlikedSong { song, place, added_at, session })),
                                None => show_toast(&ui, if liked { "Added to Liked Songs" } else { "Removed from Liked Songs" }, false),
                            }
                        }
                        Err(error) => {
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
            let session = current_session(&state);
            let state = Arc::clone(&state);
            let spotify_api = spotify_api.clone();
            runtime.spawn(async move {
                let result = async {
                    let token = current_token(&state).await?;
                    spotify_api.add_tracks_to_playlist(&token, &playlist_id, &[uri]).await
                }
                .await;
                if let Ok(version) = &result {
                    note_added_to_playlist(&state, session, &playlist_uri, version.clone());
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        match result {
                            Ok(_) => {
                                show_toast(&ui, &format!("Added to {playlist_name}"), false);
                                let guard = state.lock().unwrap();
                                apply_playlist_rows(
                                    &ui,
                                    &guard.config.library_snapshot.playlists,
                                    liked_count(&guard.config.library_snapshot),
                                    guard.config.artwork_enabled,
                                    Some(guard.selected_playlist_uri.as_str()),
                                );
                            }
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
            let queue = current_queue_tracks(&state);
            // The songs can have changed since the rows were drawn. The click is on what they show.
            let painted = state.lock().unwrap().queue_painted_uris.clone();
            let Some(index) = where_painted(&queue, &painted, index as usize) else { return };
            let selected = queue[index].clone();
            music_asked_for();
            let queue_uris = queue.iter().map(|track| track.uri.clone()).collect::<Vec<_>>();
            let shuffled = ui_weak.upgrade().is_some_and(|ui| ui.get_shuffle_enabled());
            let generation = {
                let mut guard = state.lock().unwrap();
                let source = track_uris(list_as_played(&guard));
                guard.queue_override_tracks = queue[index + 1..].to_vec();
                guard.queue_override_active = true;
                guard.pressed_generation = guard.pressed_generation.wrapping_add(1);
                guard.other_music_started();
                // Rows moved or taken out by hand don't come round again behind the others.
                let edit = guard.queue_edit.as_ref().filter(|edit| edit.left_these(&queue_uris));
                let ended_with = edit.map(|edit| edit.ended_with.clone());
                // In shuffle a song taken out can be further on in the list's own order.
                let taken_out = edit.map(|edit| edit.taken_out.clone()).unwrap_or_default();
                let source = if shuffled { source.into_iter().filter(|uri| !taken_out.contains(uri) || ended_with.as_ref() == Some(uri)).collect() } else { source };
                (guard.track_start_generation, source, ended_with)
            };
            let (generation, source, ended_with) = generation;
            // On this PC's own player the song is gone on to, as with Next. Started as a list of
            // its own it lost the shuffle and the repeat (SPOT-93), so those are only sent along
            // to another device.
            let modes = ui_weak.upgrade().map(|ui| Modes { shuffle: ui.get_shuffle_enabled(), repeat: ui.get_repeat_mode().to_string() });
            let uris = uris_from_queue_click(&queue_uris, index, &source, ended_with.as_deref(), shuffled);
            let start = Start::ComingUp {
                uri: selected.uri.clone(),
                nth: own_player::which_of_them(&queue, index),
                otherwise: Box::new(Start::Songs { uris, position_ms: 0, modes }),
            };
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
                start,
                generation,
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
    let (songs, position_ms) = {
        let mut guard = state.lock().unwrap();
        let position_ms = if keep.is_some() { guard.playback_clock.displayed_progress_ms() } else { 0 };
        let songs = mix::deal(&guard.mix, keep.as_ref());
        guard.playlist_track_cache.insert(mix::MIX_URI.to_string(), songs.clone());
        guard.active_queue_playlist_uri = mix::MIX_URI.to_string();
        guard.queue_override_tracks = songs.iter().skip(1).take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect();
        guard.queue_override_active = true;
        guard.queue_edit = None;
        guard.queue_edited_at = None;
        (songs, position_ms)
    };
    let Some(first) = songs.first() else { return };
    if keep.is_none() {
        state.lock().unwrap().other_music_started();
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
        runtime.spawn(async move {
            warm_queue_art_and_repaint(ui_weak, state).await;
        });
    }
    spawn_start_command(ui.as_weak(), Arc::clone(runtime), Arc::clone(state), spotify_api.clone(), Start::Songs { uris, position_ms, modes: Some(modes) });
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

/// Whether the next song can start on this PC while Spotify can't be asked: the music is
/// paused, so none is taken from another device, and a song comes next.
fn next_can_start_here(state: &Arc<StateMutex<AppState>>) -> bool {
    let paused = {
        let guard = state.lock().unwrap();
        guard.config.plays_here && !guard.playback_clock.is_playing
    };
    paused && left_off_now(state).is_some_and(|left_off| !left_off.upcoming.is_empty() || !left_off.rest.is_empty())
}

/// Tells this PC's own player something, if it has the music. Says whether it took it.
fn told_own_player(state: &Arc<StateMutex<AppState>>, command: impl FnOnce(&playback::PlaybackEngine) -> Result<()>) -> bool {
    let guard = state.lock().unwrap();
    guard.local_is_active() && guard.playback_engine.as_ref().is_some_and(|engine| command(engine).is_ok())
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
            let (told, before) = {
                let mut guard = state.lock().unwrap();
                (guard.pressed_from_afar.take(), guard.wanted)
            };
            let from_afar = told.is_some();
            if ui_weak.upgrade().is_some_and(|ui| pause_before_it_is_heard(&ui, &state)) {
                // Looked up now that it isn't wanted any more: from here on it's sent nowhere.
                let (sent, wanted) = {
                    let guard = state.lock().unwrap();
                    (guard.sent_elsewhere(before).cloned(), guard.wanted)
                };
                if let Some(sent) = sent {
                    runtime.spawn(pause_where_it_was_sent(Arc::clone(&state), spotify_api.clone(), sent, wanted));
                }
                return;
            }
            // Play, pressed while the device just picked is getting to the music: it would start
            // here as well.
            let shown_paused = ui_weak.upgrade().is_some_and(|ui| !ui.get_is_playing());
            if shown_paused && state.lock().unwrap().on_its_way_to_a_picked_device() {
                return;
            }
            if state.lock().unwrap().parked.is_some() {
                pick_up_left_off_and_tell(&ui_weak, &state, PickUp::WhereItWas, told);
                return;
            }
            let mut want_playing = false;
            let wanted = {
                let mut guard = state.lock().unwrap();
                let wanted = guard.want_anew();
                if from_afar {
                    guard.from_afar = Some(wanted);
                }
                wanted
            };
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
                if next_is_playing && guard.local_is_active() && guard.held_up.is_some() {
                    // The player only asks for it now.
                    guard.playback_clock.on_its_way(current_progress, duration_ms, HOLD_THE_TIME_HERE);
                } else {
                    guard.playback_clock.sync(current_progress, duration_ms, next_is_playing);
                }
                guard.optimistic_is_playing = Some(next_is_playing);
                guard.optimistic_playback_until = Some(Instant::now() + Duration::from_secs(1));
            }
            let ui_weak_inner = ui_weak.clone();
            let state_inner = Arc::clone(&state);
            let spotify_api_inner = spotify_api.clone();
            runtime.spawn(async move {
                let command_result = set_playing(ui_weak_inner.clone(), Arc::clone(&state_inner), spotify_api_inner.clone(), want_playing, wanted).await;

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
                        play_current_here(ui_weak_inner.clone(), Arc::clone(&state_inner), spotify_api_inner.clone(), None, None, &error, wanted).await
                    }
                    // Another device has the music and can't be told to pause. The bar can't be
                    // told how it goes on there either, so the song is kept, paused, and play
                    // carries on with it here. Not when another app paused it: the music goes on
                    // there, and that app's next word would have it play here as well.
                    Err(error) if !want_playing && may_carry_on_here(&error, from_afar || !state_inner.lock().unwrap().config.plays_here) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(ui) = ui_weak_inner.upgrade() else { return };
                            if state_inner.lock().unwrap().wanted != wanted {
                                return;
                            }
                            let device = ui.get_playing_device_name().to_string();
                            let is_kept = park_now_playing(&ui, &state_inner);
                            if is_kept {
                                state_inner.lock().unwrap().elsewhere.plays_on_there = Some(elsewhere::now());
                            }
                            if is_kept && !device.is_empty() {
                                show_toast(&ui, &format!("Can't reach {device} just now. Play carries on here."), true);
                            }
                        });
                        return;
                    }
                    // Nothing that answers is playing it, so it's as good as paused.
                    Err(error) if !want_playing && error.to_string().to_ascii_lowercase().contains("no active device") => Ok(()),
                    other => other,
                };
                if let Some(told) = told {
                    let _ = told.send(result.as_ref().map(|_| ()).map_err(|error| error.to_string()));
                }
                if result.is_ok() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    {
                        let mut guard = state_inner.lock().unwrap();
                        // Pressed again meanwhile, that press is the one the bar goes by.
                        if guard.wanted == wanted {
                            guard.optimistic_is_playing = None;
                            guard.optimistic_playback_until = None;
                        }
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
                            append_log(&ui, &format!("Playback command failed: {error}"));
                            // Something else was pressed since, or the music was given up on:
                            // the bar shows that by now.
                            if state_inner.lock().unwrap().wanted != wanted {
                                return;
                            }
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
            stop_waiting_for_the_player(&ui_weak, &state);
            if state.lock().unwrap().parked.is_some() {
                pick_up_left_off(&ui_weak, &state, PickUp::FromTheStart);
                return;
            }
            // Paused elsewhere, while Spotify can't be asked to pass anything on.
            let plays_here = {
                let guard = state.lock().unwrap();
                spotify::rate_limited().is_some() && guard.config.plays_here && !guard.local_is_active() && !guard.playback_clock.is_playing
            };
            if plays_here && carry_on_here(&ui_weak, &state, PickUp::FromTheStart) {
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
            stop_waiting_for_the_player(&ui_weak, &state);
            if state.lock().unwrap().parked.is_some() {
                pick_up_left_off(&ui_weak, &state, PickUp::NextSong);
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
            } else if spotify::rate_limited().is_some() && next_can_start_here(&state) {
                carry_on_here(&ui_weak, &state, PickUp::NextSong);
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
                guard.optimistic_shuffle_until = Some(Instant::now() + Duration::from_secs(if guard.local_is_active() { 2 } else { 1 }));
                next
            } else {
                true
            };
            // This PC's own player takes it straight, and shows the new order as it has it.
            if told_own_player(&state, |engine| engine.set_shuffle(enabled)) {
                return;
            }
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
                guard.optimistic_repeat_until = Some(Instant::now() + Duration::from_secs(if guard.local_is_active() { 2 } else { 1 }));
                (previous, next)
            } else {
                ("off".to_string(), "context".to_string())
            };
            if told_own_player(&state, |engine| engine.set_repeat(&next_mode)) {
                return;
            }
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
                          spawn_start_command(ui_weak.clone(), Arc::clone(&runtime), Arc::clone(&state), spotify_api.clone(), Start::Songs { uris: track_uris, position_ms: 0, modes });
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
                  spawn_start_command(ui_weak.clone(), Arc::clone(&runtime), Arc::clone(&state), spotify_api.clone(), Start::List { uri: context_uri, first: first_track, modes });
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
                    // A song kept in the player bar has its queue here too.
                    guard.local_is_active() || guard.parked.is_some(),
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
    note_liked(guard, uri, song.is_some());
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
        saved.insert(0, CachedLikedSong::of(song));
    }
}

/// How long Spotify's word on whether a song is in Liked Songs holds. It can also be liked on a
/// phone. Long enough for the songs coming up to have had their turn.
const LIKED_ANSWER_HOLDS: Duration = Duration::from_secs(60 * 60);

/// The songs to ask about in one request: the one playing, and those coming up that aren't known
/// yet. One request per song made up a good part of all that Spotlight asks for.
fn songs_to_ask_about(guard: &AppState, playing: &str, coming: &[FullTrack]) -> Vec<String> {
    /// About as many as play before the answers are forgotten. Spotify takes 40.
    const AT_ONCE: usize = 20;
    let mut asked = vec![playing.to_string()];
    for song in coming {
        if asked.len() == AT_ONCE {
            break;
        }
        if song.uri.starts_with("spotify:track:") && !asked.contains(&song.uri) && known_liked(guard, &song.uri).is_none() {
            asked.push(song.uri.clone());
        }
    }
    asked
}

/// Notes whether a song is in Liked Songs, so it isn't asked again each time it comes round.
fn note_liked(guard: &mut AppState, uri: &str, liked: bool) {
    guard.liked_answers.retain(|_, (_, at)| at.elapsed() < LIKED_ANSWER_HOLDS);
    guard.liked_answers.insert(uri.to_string(), (liked, Instant::now()));
}

/// Whether a song is in Liked Songs, as far as is known without asking.
fn known_liked(guard: &AppState, uri: &str) -> Option<bool> {
    if let Some(pressed) = guard.heart_presses.waiting(uri) {
        return Some(pressed);
    }
    if let Some((liked, _)) = guard.liked_answers.get(uri).filter(|(_, at)| at.elapsed() < LIKED_ANSWER_HOLDS) {
        return Some(*liked);
    }
    let listed = guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI)?.iter().any(|track| track.uri == uri);
    // Not in the part loaded so far says nothing about the rest.
    listed.then_some(true)
}

/// Shows a song's heart in the player bar, if that is the song there: as it is known by now, or as
/// `otherwise` when it isn't.
fn show_heart(ui: &AppWindow, state: &Arc<StateMutex<AppState>>, uri: &str, otherwise: Option<bool>) {
    let known = known_liked(&state.lock().unwrap(), uri);
    if let Some(liked) = known.or(otherwise).filter(|_| ui.get_current_track_uri() == uri) {
        ui.set_track_liked(liked);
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
    let mut subtitles = vec![SharedString::from(songs_text(liked_count as u64))];

    titles.extend(playlists.iter().map(|playlist| SharedString::from(playlist.name.clone())));
    subtitles.extend(playlists.iter().map(|playlist| {
        SharedString::from(
            playlist
                .track_count
                .map(|count| songs_text(count as u64))
                .unwrap_or_else(|| "Playlist".to_string()),
        )
    }));
    let covers = playlists
        .iter()
        .enumerate()
        .map(|(index, playlist)| {
            let should_load_art =
                index < MAX_EAGER_PLAYLIST_ARTWORK_ROWS || selected_playlist_uri.is_some_and(|uri| uri == playlist.uri);
            playlist.image_url.as_deref().filter(|_| artwork_enabled && should_load_art).and_then(cached_album_art_path)
        })
        .collect::<Vec<_>>();
    PLAYLIST_COVERS.with(|cached| {
        let in_use = covers.iter().flatten().collect::<HashSet<_>>();
        cached.borrow_mut().retain(|path, _| in_use.contains(path));
    });
    // The rows in view have theirs from the start. The others' come a moment later: reading
    // every one first held the window up as it opened, by half a second the first time after
    // the computer starts.
    let size = (PLAYLIST_COVER_PX * ui.window().scale_factor()).round() as u32;
    let in_view = |index: usize| index < COVERS_IN_VIEW || selected_playlist_uri.is_some_and(|uri| uri == playlists[index].uri);
    let missing = |path: &PathBuf| PLAYLIST_COVERS.with(|cached| !cached.borrow().contains_key(path));
    let (now, later): (Vec<_>, Vec<_>) =
        covers.iter().enumerate().filter_map(|(index, path)| Some((index, path.clone()?))).filter(|(_, path)| missing(path)).partition(|(index, _)| in_view(*index));
    keep_playlist_covers(read_playlist_covers(now.into_iter().map(|(_, path)| path).collect(), size));
    let later = later.into_iter().filter(|(_, path)| missing(path)).collect();
    let mut images = vec![load_icon("liked-songs.svg")];
    PLAYLIST_COVERS.with(|cached| {
        let cached = cached.borrow();
        images.extend(covers.iter().map(|path| path.as_ref().and_then(|path| cached.get(path)).cloned().unwrap_or_default()));
    });

    ui.set_playlist_titles(ModelRc::from(Rc::new(VecModel::from(titles))));
    ui.set_playlist_subtitles(ModelRc::from(Rc::new(VecModel::from(subtitles))));
    let images = ModelRc::from(Rc::new(VecModel::from(images)));
    ui.set_playlist_images(images.clone());
    bring_in_playlist_covers(ui, images, later, size);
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

/// Reads the covers of the library rows further down, off the UI thread, and puts each in its
/// row of `rows`. Newer rows have been given their own by then.
fn bring_in_playlist_covers(ui: &AppWindow, rows: ModelRc<slint::Image>, later: Vec<(usize, PathBuf)>, size: u32) {
    let Some(runtime) = RUNTIME_HANDLE.get().filter(|_| !later.is_empty()) else { return };
    /// The rows, and which of them get which cover.
    type Late = (ModelRc<slint::Image>, Vec<(usize, PathBuf)>);
    thread_local! {
        static WAITING: RefCell<(u64, Option<Late>)> = const { RefCell::new((0, None)) };
    }
    let paths = later.iter().map(|(_, path)| path.clone()).collect::<Vec<_>>();
    let turn = WAITING.with(|waiting| {
        let mut waiting = waiting.borrow_mut();
        waiting.0 += 1;
        waiting.1 = Some((rows, later));
        waiting.0
    });
    let ui_weak = ui.as_weak();
    runtime.spawn_blocking(move || {
        let read = read_playlist_covers(paths, size);
        let _ = ui_weak.upgrade_in_event_loop(move |_| {
            let Some((rows, later)) = WAITING.with(|waiting| {
                let mut waiting = waiting.borrow_mut();
                if waiting.0 == turn { waiting.1.take() } else { None }
            }) else {
                return;
            };
            keep_playlist_covers(read);
            PLAYLIST_COVERS.with(|cached| {
                let cached = cached.borrow();
                for (index, path) in later {
                    if let Some(cover) = cached.get(&path) {
                        // Liked Songs has the first row.
                        rows.set_row_data(index + 1, cover.clone());
                    }
                }
            });
        });
    });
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
fn list_trouble() -> String {
    match spotify::rate_limited() {
        Some(wait) => format!("{wait}."),
        None => "Check the connection and try again.".to_string(),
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

/// The songs search finds by an artist: from the first pages of it, or from as many as there are.
/// Kept for a while, as going back and forth between artists asks for the same ones again, and
/// each page is a request.
async fn songs_found_by(spotify_api: &spotify::SpotifyApi, token: &TokenStore, artist: &str, all: bool) -> Result<Vec<FullTrack>> {
    const KEPT_FOR: Duration = Duration::from_secs(30 * 60);
    const KEPT: usize = 20;
    static FOUND: Mutex<Vec<(Instant, String, bool, Vec<FullTrack>)>> = Mutex::new(Vec::new());
    let kept = |name: &str, all: bool| {
        let mut found = FOUND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        found.retain(|(at, ..)| at.elapsed() < KEPT_FOR);
        found.iter().find(|(_, by, had_all, _)| by == name && (*had_all || !all)).map(|(.., songs)| songs.clone())
    };
    if let Some(songs) = kept(artist, all) {
        return Ok(songs);
    }
    let mut songs = kept(artist, false).unwrap_or_default();
    // The first few pages are known by now, and an artist with few songs has no more.
    if !all || !songs.is_empty() {
        songs.extend(spotify_api.artist_tracks(token, artist, if all { 3..10 } else { 0..3 }).await?);
    }
    let mut found = FOUND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    found.retain(|(_, by, ..)| by != artist);
    found.insert(0, (Instant::now(), artist.to_string(), all, songs.clone()));
    found.truncate(KEPT);
    Ok(songs)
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
    // The parts of the page don't wait on each other. One after another they did, and the page
    // took as long as all of them together.
    let most_played = async {
        match (artist.id.as_deref(), session) {
            (Some(id), Some(session)) => home::artist_page(&session, id).await.unwrap_or_default(),
            _ => home::ArtistPage::default(),
        }
    };
    let (page, found) = tokio::join!(most_played, songs_found_by(spotify_api, token, &artist.name, false));
    let home::ArtistPage { mut songs, releases, similar, image_url } = page;
    // Without the artist's own songs, search is all there is, so more of it is read.
    let found = if songs.is_empty() && found.is_ok() { songs_found_by(spotify_api, token, &artist.name, true).await } else { found };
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
    // A missing photo shouldn't lose the page.
    let image_url = match (image_url, artist.id.as_deref()) {
        _ if !with_photo => None,
        (Some(url), _) => Some(url),
        (None, Some(artist_id)) => spotify_api.artist_image_url(token, artist_id).await.ok().flatten(),
        (None, None) => None,
    };
    let photo = match image_url {
        Some(url) => load_album_art(&url).await.ok(),
        None => None,
    };
    Ok((artist.name, "Artist", songs, photo, ArtistExtras { releases, similar, ..Default::default() }))
}

/// Recently played: Spotify's list and this PC's own, newest first.
async fn recently_played_songs(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi, opened: bool) -> Result<Vec<FullTrack>> {
    let (session, account, kept) = {
        let guard = state.lock().unwrap();
        let kept = guard.recent_from_spotify.as_ref().filter(|(session, ..)| *session == guard.session);
        // What this PC plays Spotlight notes itself. Spotify's list only grows from another
        // device, so it's asked for again when the list opens, or now and then while the music
        // is elsewhere.
        let holds = Duration::from_secs(if opened || !own_player::speaks_for_itself(&guard) { 60 } else { 15 * 60 });
        (guard.session, guard.config.account_id.clone(), kept.map(|(_, at, songs)| (at.elapsed() < holds, songs.clone())))
    };
    let (fresh, before) = kept.map_or((false, None), |(fresh, songs)| (fresh, Some(songs)));
    let from_spotify = if fresh { Ok(before.unwrap_or_default()) } else { played_as_spotify_has_it(state, spotify_api, session).await.or_else(|error| before.ok_or(error)) };
    // Spotify leaves out what this PC's player plays, so those come from Spotlight's own list.
    let played_here = tokio::task::spawn_blocking(move || history::load(account.as_deref())).await.unwrap_or_default();
    let from_spotify = match from_spotify {
        Ok(songs) => songs,
        Err(_) if !played_here.is_empty() => Vec::new(),
        Err(error) => return Err(error),
    };
    Ok(history::merge(from_spotify, played_here))
}

/// Spotify's own list of the songs played, kept for `recently_played_songs`.
async fn played_as_spotify_has_it(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi, session: u64) -> Result<Vec<(i64, FullTrack)>> {
    let token = current_token(state).await?;
    let songs = match spotify_api.recently_played(&token).await {
        // A login from before history came didn't ask Spotify for it. The player's own login
        // can, without signing in again.
        Err(error) if error.to_string().contains("Reconnect Spotify") => recently_played_through_player(state, spotify_api).await.map_err(|_| error)?,
        songs => songs?,
    };
    let mut guard = state.lock().unwrap();
    if guard.session == session {
        guard.recent_from_spotify = Some((session, Instant::now(), songs.clone()));
    }
    Ok(songs)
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

/// "1 song", or "12,480 songs".
fn songs_text(count: u64) -> String {
    if count == 1 { "1 song".to_string() } else { format!("{} songs", grouped(count)) }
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

/// An album's songs, over the player's connection, or from Spotify's web service if that
/// doesn't give them.
async fn album_songs(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi, token: &TokenStore, album: &models::Album) -> Result<Vec<FullTrack>> {
    /// Longer than any album. Audiobooks and box sets run to a few hundred.
    const MOST: usize = 2_000;
    if let (Some(id), Ok(session)) = (album.id.as_deref(), spotify_session(state).await) {
        if let Ok(part) = home::songs_in(&session, &format!("spotify:album:{id}"), 0, MOST).await {
            if !part.items.is_empty() {
                return Ok(part.items);
            }
        }
    }
    spotify_api.album_tracks(token, album).await
}

async fn load_detail_page(
    source: DetailSource,
    playing_uri: &str,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
) -> Result<DetailPage> {
    let token = current_token(state).await?;
    let playing = || async {
        // The song playing is known here, ids and all. Otherwise it's looked up, over the
        // player's connection first: that works while Spotify's web service wants no requests.
        let known = state.lock().unwrap().now_playing.clone().filter(|track| track.uri == playing_uri && track.album.id.is_some());
        if let Some(track) = known.filter(|track| track.artists.iter().all(|artist| artist.id.is_some())) {
            return Ok(track);
        }
        if let Ok(session) = spotify_session(state).await {
            if let Some(track) = home::songs_by_uri(&session, &[playing_uri.to_string()]).await.pop() {
                return Ok(track);
            }
        }
        let id = track_id_from_uri(playing_uri).ok_or_else(|| anyhow!("no song playing"))?;
        spotify_api.track(&token, &id).await
    };
    match source {
        DetailSource::PlayingAlbum => {
            let track = playing().await?;
            let tracks = album_songs(state, spotify_api, &token, &track.album).await?;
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
            let tracks = album_songs(state, spotify_api, &token, &album).await?;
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
    from_afar: Option<CardFromAfar>,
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
            let (on, hears, done) = from_afar.map_or((None, None, None), |asked| (Some(asked.on), Some(asked.hears), Some(asked.done)));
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
            // Only now that it starts: other music may have been asked for while the songs came.
            if let Some(on) = on.filter(|_| loaded.is_ok()) {
                state.lock().unwrap().music_asked_from_afar(on.as_ref(), hears, Instant::now());
            }
            // Its row now: the library may have changed while the songs came.
            match (loaded, library_index_of(&chosen, &state)) {
                (Ok(()), Some(index)) => {
                    ui.invoke_activate_playlist(index);
                    state.lock().unwrap().started_from_afar();
                    tell(Ok(()));
                }
                (Ok(()), None) => {
                    let source = home_card_source(&state.lock().unwrap(), &chosen);
                    play_whole_list(&ui_weak, &player_runtime, &state, &spotify_api, chosen.uri, source);
                    state.lock().unwrap().started_from_afar();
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
/// Spotify's own mixes. With none saved there is no row, and with no Home yet it isn't shown by
/// itself, unless it already is because Home couldn't load.
fn with_saved_mixes(mut sections: Vec<home::HomeSection>, saved: Vec<home::HomeCard>) -> Vec<home::HomeSection> {
    let waiting = sections.is_empty();
    sections.retain(|section| section.title != saved_mixes::ROW_TITLE);
    if !saved.is_empty() && !waiting {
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

const HOME_FAILED: &str = "Couldn't load Home";

fn refresh_home(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>) {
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
            home::fetch_home(&session).await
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
                Ok(_) => {
                    ui.set_home_error_detail("It fills up as you listen.".into());
                    ui.set_home_error("Nothing on Home yet".into());
                }
                Err(error) => {
                    write_log(&ui, &format!("Home failed to load: {error}"));
                    let trouble = list_trouble();
                    // The mixes kept on this PC don't need Spotify's page.
                    let saved = HOME_VIEW.with(|view| if view.borrow().sections.is_empty() { view.borrow().saved.clone() } else { Vec::new() });
                    // Said on the page itself, unless something is on it. Anywhere else it can wait:
                    // going to Home asks again.
                    let on_home = ui.get_show_home() && !ui.get_year_open() && !ui.get_show_settings() && !ui.get_mini_mode();
                    if on_home && (ui.get_home_sections().row_count() > 0 || !saved.is_empty()) {
                        show_toast(&ui, &format!("Couldn't load Home. {trouble}"), true);
                    }
                    ui.set_home_error_detail(trouble.into());
                    ui.set_home_error(HOME_FAILED.into());
                    if !saved.is_empty() {
                        show_home_sections(&ui, vec![home::HomeSection { title: saved_mixes::ROW_TITLE.to_string(), cards: saved, tiles: false }]);
                        // The rest is still to come, so going to Home asks for it again.
                        HOME_VIEW.with(|view| view.borrow_mut().fetched_at = None);
                    }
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
        format!("{} hr {} min", grouped(minutes.unsigned_abs() / 60), minutes % 60)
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

/// Shows Liked Songs as it is now, when that is the list on screen.
fn refresh_liked_songs(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let songs = {
        let guard = state.lock().unwrap();
        (guard.selected_playlist_uri == LIKED_SONGS_PLAYLIST_URI)
            .then(|| guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI).cloned())
            .flatten()
    };
    if let Some(songs) = songs {
        refresh_tracks_in_place(ui, songs);
    }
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
        let songs = |n: usize| songs_text(n as u64);
        let shown_text = grouped(shown as u64);
        match view.in_spotify {
            // Only part is loaded, which says why the list ends where it does.
            Some(in_spotify) => format!("{shown_text} of {}", songs(in_spotify)),
            None if shown == total && total_ms > 0 => format!("{} • {}", songs(total), format_total_duration(total_ms)),
            None if shown == total => songs(total),
            None => format!("{shown_text} of {}", songs(total)),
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

/// About `count` of a library list's songs from `from` on. When Spotify's web service doesn't
/// give them, as while it wants no requests, they come over the player's own connection.
async fn fetch_songs(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    list_uri: &str,
    from: usize,
    count: usize,
) -> Result<spotify::Part<FullTrack>> {
    let error = match fetch_songs_from_web(state, spotify_api, token, list_uri, from, count).await {
        Ok(part) => return Ok(part),
        Err(error) => error,
    };
    let list = match (list_uri == LIKED_SONGS_PLAYLIST_URI, state.lock().unwrap().config.account_id.clone()) {
        (false, _) => list_uri.to_string(),
        (true, Some(account)) => format!("spotify:user:{account}:collection"),
        (true, None) => return Err(error),
    };
    let Ok(session) = spotify_session(state).await else { return Err(error) };
    match home::songs_in(&session, &list, from, count).await {
        // An empty answer may be a list it can't read, so the first answer stands.
        Ok(part) if !part.items.is_empty() => {
            file_log(&format!("Spotify's web service didn't give a list's songs ({error}), so they came over the player's connection"));
            Ok(part)
        }
        _ => Err(error),
    }
}

async fn fetch_songs_from_web(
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
    ui.set_report_note(report::hint(updates::CURRENT_VERSION, &report::system_name()).into());
    ui.on_report_problem(|| {
        let _ = webbrowser::open(&report::form_url(updates::CURRENT_VERSION, &report::system_name()));
    });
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
    config.library_snapshot.liked_songs.iter().map(CachedLikedSong::as_track).collect()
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

/// Takes the rows `gone` out of the list of devices on screen.
fn take_out_device_rows(ui: &AppWindow, gone: &[usize]) {
    fn left<T: Clone + 'static>(rows: ModelRc<T>, gone: &[usize]) -> ModelRc<T> {
        let left = rows.iter().enumerate().filter(|(row, _)| !gone.contains(row)).map(|(_, shown)| shown);
        ModelRc::from(Rc::new(VecModel::from(left.collect::<Vec<_>>())))
    }
    if gone.is_empty() {
        return;
    }
    ui.set_device_titles(left(ui.get_device_titles(), gone));
    ui.set_device_subtitles(left(ui.get_device_subtitles(), gone));
    ui.set_device_badges(left(ui.get_device_badges(), gone));
    ui.set_device_images(left(ui.get_device_images(), gone));
    ui.set_device_is_active(left(ui.get_device_is_active(), gone));
    ui.set_device_is_local(left(ui.get_device_is_local(), gone));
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
            } else if guard.rows_from_own_player && guard.spotify_queue_current_uri.as_ref() == Some(current_track_uri) {
                // The player has nothing coming up.
                return false;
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
        guard.next_up_can_be_changed()
    };
    apply_queue_rows(ui, state, reorder_enabled);
    true
}

fn optimistic_previous(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) -> bool {
    let shuffled = ui.get_shuffle_enabled();
    let previous_track = {
        let mut guard = state.lock().unwrap();
        if guard.playback_clock.displayed_progress_ms() > 3_000 {
            guard.playback_clock.move_to(0);
            guard.elsewhere.place_picked_at = Some(elsewhere::now());
            guard.optimistic_playback_until = Some(Instant::now() + Duration::from_secs(2));
            ui.set_progress_ms(0);
            ui.set_elapsed("0:00".into());
            return true;
        }
        // In shuffle the one before it in the list isn't the one that played before.
        if shuffled {
            return false;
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
const RATE_LIMITED: &str = spotify::ASKED_TO_WAIT;
const RECONNECT: &str = "Reconnect Spotify in Settings";
const OFFLINE: &str = "Offline · trying again";
const RECONNECTING: &str = "Reconnecting to Spotify…";

/// The least time between two checks made because Spotify said something changed. A volume
/// slider dragged on a phone says so many times a second.
const SHORTEST_BETWEEN_TOLD_CHECKS: Duration = Duration::from_secs(2);

/// When to ask what plays after Spotify said something changed. Its answer can lag behind its
/// own word, and the songs coming up lag most, so it's asked once more a little later. While
/// this PC's own player has the music it says itself what changed.
fn checks_after_a_change(said_here: bool, foreground: bool) -> &'static [Duration] {
    const ELSEWHERE: [Duration; 2] = [Duration::from_millis(300), Duration::from_secs(4)];
    const BEHIND: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(6)];
    match (said_here, foreground) {
        (true, _) => &[],
        (false, true) => &ELSEWHERE,
        (false, false) => &BEHIND,
    }
}

/// How things stand as Spotlight works out when to look again at what plays.
#[derive(Clone, Copy, Default)]
struct Watching {
    /// This PC's own player has the music and says itself what it has on.
    said_here: bool,
    /// Checks that failed in a row.
    misses: u32,
    /// Something was pressed, or a song ended, and Spotify hasn't said so yet.
    waiting_for_a_change: bool,
    just_went_quiet: bool,
    /// Spotify says when something changes on any device.
    told: bool,
    playing: bool,
    foreground: bool,
}

/// How long to go without asking Spotify what plays. It allows only so many requests, counted
/// for all of a person's computers and phones together, and refuses everything for hours
/// afterwards. So it's asked often only where nothing else would tell.
fn time_to_next_check(now: &Watching) -> Duration {
    if now.said_here {
        // Nothing is sent then. It only tidies up what a press left behind.
        return Duration::from_secs(1);
    }
    if now.misses > 0 {
        return Duration::from_secs(1 << now.misses.min(6));
    }
    if now.waiting_for_a_change {
        return Duration::from_millis(if now.foreground { 1_000 } else { 1_500 });
    }
    if now.just_went_quiet {
        return MISSING_PLAYBACK_GRACE;
    }
    Duration::from_secs(match (now.told, now.foreground, now.playing) {
        (true, true, true) => 30,
        (true, true, false) | (true, false, true) => 60,
        (true, false, false) => 180,
        (false, true, true) => 5,
        (false, true, false) => 10,
        (false, false, true) => 30,
        (false, false, false) => 60,
    })
}

/// What keeps Spotlight from keeping up with Spotify, after a background check, or "" for
/// nothing. A single miss passes unremarked, since the next check usually works.
fn sync_trouble(result: &Result<()>, misses: &mut u32) -> &'static str {
    let Err(error) = result else {
        *misses = 0;
        // This PC's own player answers for itself, also while Spotify wants no requests.
        return if spotify::rate_limit_wait().is_some() { RATE_LIMITED } else { "" };
    };
    *misses = misses.saturating_add(1);
    let offline = error
        .chain()
        .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some_and(|error| error.is_connect() || error.is_timeout()));
    if error.downcast_ref::<spotify::RateLimitError>().is_some() || spotify::rate_limit_wait().is_some() {
        RATE_LIMITED
    } else if error.downcast_ref::<auth::SignInExpired>().is_some() {
        RECONNECT
    } else if *misses < 2 {
        ""
    } else if offline {
        OFFLINE
    } else {
        RECONNECTING
    }
}

/// `trouble` in fewer words, for a window with little room beside the search box.
fn short_trouble(trouble: &'static str) -> &'static str {
    match trouble {
        RATE_LIMITED => "Waiting on Spotify",
        RECONNECT => "Reconnect Spotify",
        OFFLINE => "Offline",
        RECONNECTING => "Reconnecting…",
        other => other,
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
            ui.set_sync_trouble_short(short_trouble(trouble).into());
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

async fn warm_queue_art_and_repaint(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>) {
    let enriched_any = enrich_visible_queue_metadata(Arc::clone(&state), QUEUE_ARTWORK_WARM_LIMIT).await;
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
                guard.next_up_can_be_changed()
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
            // An empty playlist has no cover, and asking again won't bring one.
            .filter(|playlist| playlist.image_url.as_deref().unwrap_or_default().is_empty() && playlist.track_count != Some(0))
            .filter_map(|playlist| spotify_playlist_id_from_uri(&playlist.uri).map(|id| (playlist.uri.clone(), id)))
            .take(limit)
            .collect::<Vec<_>>()
    };

    if missing.is_empty() {
        return false;
    }

    // Each is a request of its own, so one without a cover isn't asked about twice in a run.
    static ASKED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut found = Vec::new();
    for (uri, playlist_id) in missing {
        if !ASKED.lock().unwrap().get_or_insert_with(HashSet::new).insert(uri.clone()) {
            continue;
        }
        match spotify_api.playlist_image_url(token, &playlist_id).await {
            Ok(Some(image_url)) => found.push((uri, image_url)),
            Ok(None) => {}
            Err(error) => {
                // Not answered, so it may be asked again.
                if let Some(asked) = ASKED.lock().unwrap().as_mut() {
                    asked.remove(&uri);
                }
                // The others would be refused too.
                if error.is::<spotify::RateLimitError>() {
                    break;
                }
            }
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

async fn enrich_visible_queue_metadata(state: Arc<StateMutex<AppState>>, limit: usize) -> bool {
    let incomplete = current_queue_tracks(&state)
        .into_iter()
        .take(limit)
        .filter(|track| track.uri.starts_with("spotify:track:"))
        .filter(|track| track.duration_ms <= 0 || track.album.images.is_empty() || track.album.name.is_empty())
        .map(|track| track.uri)
        .collect::<Vec<_>>();
    if incomplete.is_empty() {
        return false;
    }
    let Ok(session) = spotify_session(&state).await else { return false };
    let found = home::songs_by_uri(&session, &incomplete).await;
    if found.is_empty() {
        return false;
    }
    let mut guard = state.lock().unwrap();
    for track in found {
        update_track_metadata_in_state(&mut guard, track);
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
    warm_album_art(current_queue_tracks(&state).iter().take(limit)).await
}

/// Fetches the row covers these songs don't have here yet. Says whether any came.
async fn warm_album_art<'a>(tracks: impl Iterator<Item = &'a FullTrack>) -> bool {
    let image_urls = tracks
        .filter_map(|track| row_art_url(track).map(str::to_string))
        .filter(|url| cached_album_art_path(url).is_none())
        .collect::<HashSet<_>>();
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
    let (progress_ms, is_playing) = {
        let mut guard = state.lock().unwrap();
        guard.current_track_uri = Some(track.uri.clone());
        guard.now_playing = Some(track.clone());
        if guard.parked.as_ref().is_some_and(|parked| parked.track.uri != track.uri) {
            guard.unpark();
        }
        guard.missing_playback_since = None;
        if matches!(update, NowPlayingUpdate::Optimistic) {
            let wait = if guard.local_is_active() { HOLD_THE_TIME_HERE } else { HOLD_THE_TIME };
            guard.playback_clock.on_its_way(0, track.duration_ms, wait);
        } else {
            // Where the song is has been said already, by the player's own events or as it was
            // asked for. The player can have paused by the time this is shown.
            guard.playback_clock.duration_ms = track.duration_ms.max(0);
        }
        match update {
            NowPlayingUpdate::Optimistic => {
                guard.optimistic_track_uri = Some(track.uri.clone());
                guard.optimistic_track_until = Some(Instant::now() + OPTIMISTIC_TRACK_TTL);
            }
            NowPlayingUpdate::Authoritative => {
                guard.elsewhere.bar_shows_theirs = false;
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
        (guard.playback_clock.displayed_progress_ms(), guard.playback_clock.is_playing)
    };
    ui.set_current_track_uri(track.uri.clone().into());
    if matches!(update, NowPlayingUpdate::Authoritative) {
        // Authoritative updates come from the local librespot player.
        ui.set_playing_device_name("".into());
        ui.set_active_device_name(ui.get_local_device_name());
        ui.set_device_icon(load_icon(own_icon()));
    }
    ui.set_is_playing(is_playing);
    ui.set_connection_status(if is_playing { "Connected - Playing".into() } else { "Connected - Paused".into() });
    ui.set_track_title(track.name.clone().into());
    show_track_artists(ui, &track.artists);

    ui.set_track_album(track.album.name.clone().into());
    ui.set_track_release_date(track.album.release_date.clone().unwrap_or_default().into());
    ui.set_progress_ms(progress_ms);
    ui.set_progress_max_ms(track.duration_ms.max(1));
    ui.set_elapsed(format_time(progress_ms).into());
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

/// How long Spotify's word on the songs coming up is taken as still right when it hasn't said
/// that anything changed.
const QUEUE_ASKED_ANYWAY: Duration = Duration::from_secs(3 * 60);
/// The same, while the song is paused, when they seldom change by themselves.
const PAUSED_QUEUE_ASKED_ANYWAY: Duration = Duration::from_secs(60 * 60);
/// How long after a change the songs coming up are asked for: Spotify's answer lags behind.
const QUEUE_SETTLES_IN: Duration = Duration::from_secs(2);

/// Whether to ask Spotify for the songs coming up, along with what plays. That is a request of
/// its own, so it goes by whether they can have changed. `asked` is how long ago they were asked
/// for last, and `told` how long ago Spotify said that something changed, if it says so at all.
fn queue_is_due(another_song: bool, asked: Option<Duration>, told: Option<Duration>, is_told: bool, is_playing: bool) -> bool {
    let Some(asked) = asked else { return true };
    if another_song {
        return asked >= Duration::from_secs(1);
    }
    let changed_since = told.is_some_and(|told| told >= QUEUE_SETTLES_IN && asked > told.saturating_sub(QUEUE_SETTLES_IN));
    match (is_told, is_playing) {
        (true, true) => changed_since || asked >= QUEUE_ASKED_ANYWAY,
        (true, false) => changed_since || asked >= PAUSED_QUEUE_ASKED_ANYWAY,
        (false, _) => asked >= Duration::from_secs(30),
    }
}

/// Whether the songs coming up are to be asked for now, which is then noted as done.
/// `song` is the one Spotify just said is on, and `is_playing` whether it isn't paused.
fn reserve_spotify_queue_refresh(state: &Arc<StateMutex<AppState>>, song: Option<&str>, is_playing: bool) -> bool {
    let Some(song) = song.filter(|_| spotify::rate_limit_wait().is_none()) else {
        return false;
    };
    let mut guard = state.lock().unwrap();
    if own_player::speaks_for_itself(&guard) {
        return false;
    }
    // A song change shouldn't wait out the usual gap for its new queue.
    let due = queue_is_due(
        guard.spotify_queue_current_uri.as_deref() != Some(song),
        guard.last_spotify_queue_refresh.map(|at| at.elapsed()),
        guard.change_told_at.map(|at| at.elapsed()),
        guard.told_of_changes(),
        is_playing,
    );
    if due {
        // Reserve the slot before starting I/O. A rejected/mismatched response must
        // not cause every fast playback poll to issue another queue request.
        guard.last_spotify_queue_refresh = Some(Instant::now());
    }
    due
}

/// Brings Next up along with what `playback` says is on: with the songs `coming_up` that its
/// device named itself, or else with Spotify's answer to what comes up.
fn next_up_follows(
    ui_weak: &slint::Weak<AppWindow>,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    session: u64,
    playback: Option<PlaybackState>,
    coming_up: Vec<FullTrack>,
) {
    let song = playback.as_ref().and_then(|playback| playback.item.as_ref());
    if let Some(song) = song.filter(|_| !coming_up.is_empty()) {
        let is_shown = {
            let guard = state.lock().unwrap();
            guard.spotify_queue_current_uri.as_ref() == Some(&song.uri) && guard.spotify_queue_tracks.as_ref() == Some(&coming_up)
        };
        let queue = QueueResponse { currently_playing: Some(song.clone()), queue: coming_up.clone() };
        update_spotify_queue(state, session, playback.as_ref(), queue, true);
        repaint_queue_on_event_loop(ui_weak.clone(), Arc::clone(state));
        if !is_shown {
            tokio::spawn(own_player::fetch_covers(coming_up, ui_weak.clone(), Arc::clone(state)));
        }
        state.lock().unwrap().last_spotify_queue_refresh = Some(Instant::now());
        return;
    }
    let is_playing = playback.as_ref().is_some_and(|playback| playback.is_playing);
    if reserve_spotify_queue_refresh(state, song.map(|song| song.uri.as_str()), is_playing) {
        // On its own, so a slow queue doesn't hold up what's playing or the next refresh.
        let (ui_weak, state, spotify_api) = (ui_weak.clone(), Arc::clone(state), spotify_api.clone());
        tokio::spawn(async move {
            let Ok(token) = current_token(&state).await else { return };
            if let Ok(queue) = spotify_api.queue(&token).await {
                update_spotify_queue(&state, session, playback.as_ref(), queue, false);
                repaint_queue_on_event_loop(ui_weak, state);
            }
        });
    }
}

/// `said_together` is whether the song and its queue came in one report, so that the queue can't
/// be the one of the song before.
fn update_spotify_queue(
    state: &Arc<StateMutex<AppState>>,
    session: u64,
    playback: Option<&PlaybackState>,
    queue: crate::models::QueueResponse,
    said_together: bool,
) {
    let playback_uri = playback.and_then(|p| p.item.as_ref()).map(|track| track.uri.as_str());
    let queue_uri = queue.currently_playing.as_ref().map(|track| track.uri.as_str());
    let mut guard = state.lock().unwrap();
    // Asked for the account that has since signed out.
    if ensure_same_session(&guard, session).is_err() {
        return;
    }
    // This PC's own player says itself what comes up, and this was asked before it had the music.
    if own_player::speaks_for_itself(&guard) {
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
    if !said_together && queue_is_of_the_song_before(guard.spotify_queue_current_uri.as_deref(), before, queue_uri, &queue.queue) {
        file_log("Spotify named the new song with the queue of the one before, so that queue was left out");
        return;
    }
    let just_edited = guard.queue_edited_at.is_some_and(|at| at.elapsed() < QUEUE_EDIT_SETTLE);
    if spotify_queue_replaces_ours(&queue.queue, &guard.queue_override_tracks, just_edited) {
        guard.queue_override_active = false;
    }
    guard.rows_from_own_player = false;
    guard.spotify_queue_current_uri = queue_uri.map(str::to_string);
    guard.spotify_queue_tracks = Some(queue.queue);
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

/// Where the song a row shows is in the songs coming up, which can have changed since the rows
/// were drawn. A song in there more than once is taken as the one nearest the row.
fn where_painted(tracks: &[FullTrack], painted: &[String], index: usize) -> Option<usize> {
    let uri = painted.get(index)?;
    (0..tracks.len()).filter(|at| &tracks[*at].uri == uri).min_by_key(|at| at.abs_diff(index))
}

fn remove_painted_track(tracks: &mut Vec<FullTrack>, painted: &[String], index: usize) {
    if let Some(at) = where_painted(tracks, painted, index) {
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
    /// This change took every song off, which ends the music after the one playing.
    emptied: bool,
}

impl QueueEdit {
    /// Whether `rows` are what is left of the rows this change made: they go off the front
    /// as they play.
    fn left_these(&self, rows: &[String]) -> bool {
        !rows.is_empty() && self.rows.ends_with(rows)
    }

    /// Takes what this change took off Next up out of `rest`, the list's songs behind the rows
    /// `shown`, so it doesn't come back after a restart. Taking every song off ends the list, and
    /// nothing of it comes back then (SPOT-95).
    fn keep_out_of(&self, rest: &mut Vec<String>, shown: &[String]) {
        if !self.left_these(shown) && !(self.rows.is_empty() && shown.is_empty()) {
            return;
        }
        if self.ended_with.is_empty() {
            rest.clear();
        } else {
            rest.retain(|uri| !self.taken_out.contains(uri));
        }
    }

    /// The same change with the rows as the player has them now, or `None` once they are other
    /// music's. Songs play off the front, and as they do the player shows more of the list at
    /// the end, which are the songs that were behind the rows.
    fn followed_to(self, now: &[String]) -> Option<Self> {
        if self.rows.is_empty() || now.is_empty() {
            // Emptied rows stay empty until something is put into them. Rows that ran out
            // have nothing behind them either.
            return now.is_empty().then(|| Self { rows: Vec::new(), ..self });
        }
        let still_there = (0..self.rows.len()).find(|&played| {
            let left = &self.rows[played..];
            let both = left.len().min(now.len());
            left[..both] == now[..both]
        })?;
        let brought_in = now.len() > self.rows.len() - still_there;
        let ended_with = if brought_in { now.last().cloned().unwrap_or_default() } else { self.ended_with };
        Some(Self { rows: now.to_vec(), ended_with, taken_out: self.taken_out, emptied: false })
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
        let held = if guard.queue_override_active { guard.queue_override_tracks.as_slice() } else { &[] };
        // This PC's own player gave these rows, as far as they go, and keeps what is behind them.
        let playlist = if guard.rows_from_own_player && !guard.queue_override_active { &[] } else { list_as_played(&guard) };
        let mut tracks = queue_to_edit(&shown, held, playlist, shuffled);
        let before = track_uris(&tracks);
        edit(&mut tracks, &guard.queue_painted_uris);
        let after = track_uris(&tracks);
        // Rows changed before still end where they did before the first change. Emptying
        // them ends the list in the player, so nothing follows them from then on.
        let earlier = guard.queue_edit.take().filter(|earlier| earlier.left_these(&before) || (earlier.rows.is_empty() && before.is_empty()));
        let (ended_with, mut taken_out) = match earlier {
            Some(earlier) => (earlier.ended_with, earlier.taken_out),
            None => (before.last().cloned().unwrap_or_default(), Vec::new()),
        };
        let ended_with = if after.is_empty() { String::new() } else { ended_with };
        taken_out.extend(before.iter().filter(|uri| !after.contains(uri)).cloned());
        guard.queue_edit = Some(QueueEdit { rows: after.clone(), ended_with, taken_out, emptied: after.is_empty() });
        guard.queue_override_tracks = tracks;
        guard.queue_override_active = true;
        guard.rows_from_own_player = false;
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
        guard.next_up_can_be_changed()
    };
    paint_queue_rows(ui, state, editable, may_slide);
}

fn device_type_badge(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "computer" => "PC",
        "laptop" => "LAP",
        "speaker" => "SPK",
        "smartphone" => "PHN",
        "castvideo" | "tv" | "avr" => "TV",
        _ => "DEV",
    }
}

/// The icon for this computer.
fn own_icon() -> &'static str {
    device_type_icon(if machine::is_laptop() { elsewhere::LAPTOP } else { "Computer" })
}

fn device_type_icon(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "computer" => "computer.svg",
        "laptop" => "laptop.svg",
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

/// Whether an older Spotlight kept these songs, without their lengths, covers and album names. It
/// left them out for all of them. One song without a length is one Spotify has taken down: it
/// comes back the same each time, and the whole library was fetched every 15 minutes over it.
fn songs_lack_details(songs: &[models::CachedLikedSong]) -> bool {
    !songs.is_empty() && (songs.iter().all(|song| song.duration_ms <= 0) || songs.iter().all(|song| song.image_url.is_none()))
}

fn should_refresh_library_at_startup(state: &Arc<StateMutex<AppState>>) -> bool {
    let guard = state.lock().unwrap();
    let snapshot = &guard.config.library_snapshot;
    let now = config::now_epoch();
    let cache_empty = snapshot.playlists.is_empty() && snapshot.liked_songs.is_empty();
    let stale = snapshot.fetched_at_epoch == 0 || now.saturating_sub(snapshot.fetched_at_epoch) > 21_600;
    let needs_repair = songs_lack_details(&snapshot.liked_songs);
    // Spotlight 1.1.0 kept no totals, so whether there's more to load isn't known yet.
    let missing_totals = (snapshot.liked_songs_total == 0 && snapshot.liked_songs.len() >= spotify::SONGS_PER_PART)
        || (snapshot.playlists_total == 0 && snapshot.playlists.len() >= spotify::PLAYLISTS_PER_PART);
    let rate_limited = now < guard.next_allowed_library_refresh_at_epoch && !needs_repair;
    (cache_empty || stale || needs_repair || missing_totals) && !rate_limited
}

/// The last time the library was fetched without being asked for. One that fails is tried again
/// a while later. If Spotify refused it for a wait, it's tried once more as soon as that is over,
/// and only once, so refusals can't have it asked for over and over.
#[derive(Default)]
struct LibraryTries {
    last: Option<Instant>,
    was_second: bool,
    was_refused: bool,
}

impl LibraryTries {
    const BETWEEN: Duration = Duration::from_secs(15 * 60);

    /// Whether it's time for another, which is then noted as begun.
    fn begins(&mut self, now: Instant) -> bool {
        let is_first = self.last.is_none_or(|at| now.saturating_duration_since(at) >= Self::BETWEEN);
        if !is_first && !self.was_refused {
            return false;
        }
        *self = Self { last: Some(now), was_second: !is_first, was_refused: false };
        true
    }

    /// Spotify refused the last one for a wait.
    fn refused(&mut self) {
        self.was_refused = !self.was_second;
    }
}

/// Whether the library is to be fetched now without being asked for: it has gone stale, or
/// Spotify wanted no requests when Spotlight opened. It used to stay as it was until the next
/// start then.
fn library_is_owed(state: &Arc<StateMutex<AppState>>) -> bool {
    if spotify::rate_limited().is_some() || !should_refresh_library_at_startup(state) {
        return false;
    }
    let mut guard = state.lock().unwrap();
    guard.library_refresh_in_flight.is_none() && guard.library_tries.begins(Instant::now())
}

/// Fetches the library that is owed, and the list of devices with it.
async fn fetch_owed_library(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, spotify_api: spotify::SpotifyApi) {
    let before = state.lock().unwrap().config.library_snapshot.fetched_at_epoch;
    let refused_before = spotify::times_refused();
    let result = refresh_everything(ui_weak, Arc::clone(&state), spotify_api, true, false, false).await;
    // Refused part of the way, it doesn't fail as a whole.
    let refused = spotify::times_refused() > refused_before || spotify::rate_limited().is_some() || result.is_err_and(|error| error.is::<spotify::RateLimitError>());
    let mut guard = state.lock().unwrap();
    if refused && guard.config.library_snapshot.fetched_at_epoch == before {
        guard.library_tries.refused();
    }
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

/// Puts a song picked to play now in front of those coming up. One that was coming up anyway
/// moves there. It used to be left in its place as well, as a song queued by hand: it then came
/// round again, and stayed when a playlist was started, right behind that one's first song.
fn put_in_front(tracks: &mut Vec<FullTrack>, track: FullTrack) {
    if let Some(at) = tracks.iter().position(|coming_up| coming_up.uri == track.uri) {
        tracks.remove(at);
    }
    tracks.insert(0, track);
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
        edit_queue(ui, state, |tracks, _| put_in_front(tracks, track));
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
    // While Spotify has Spotlight wait, no other device can be told anything: the song starts
    // here by itself.
    if !elsewhere || spotify::rate_limited().is_some() {
        return false;
    }
    // Another device's queue can only be added to, after any songs queued by hand there, and
    // Spotify takes a moment to show it. Skipping before this song is next would play another.
    let track_uri = track.uri;
    let ui_weak = ui.as_weak();
    let state_for_command = Arc::clone(state);
    let wanted = state.lock().unwrap().want_anew();
    spawn_device_command(ui.as_weak(), Arc::clone(runtime), Arc::clone(state), spotify_api.clone(), move |api, token, device| async move {
        if let Err(error) = within(REMOTE_COMMAND_LIMIT, api.add_to_queue(&token, device.as_deref(), &track_uri)).await {
            // The device with the music has closed or gone to sleep: the song plays here.
            let Some(gone) = device.filter(|_| device_is_gone(&error)) else { return Err(error) };
            let had_on = state_for_command.lock().unwrap().current_track_uri.clone();
            let name = forget_unanswered_device(&state_for_command, &gone, Some(had_on));
            may_begin_here_after(&state_for_command, wanted, &name)?;
            file_log(&format!("Play from search: {name} didn't answer ({error}), so it starts on this computer"));
            if start_here(ui_weak.clone(), Arc::clone(&state_for_command), &Start::song(track_uri), wanted).await? {
                tell_playing_here(ui_weak, name, error.to_string());
            }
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
    let modes = if starts_list {
        start_play_modes(ui_weak, state, &list_uri)
    } else {
        // It used to go on without shuffle and repeat, whatever the player bar showed (SPOT-93).
        ui_weak
            .upgrade()
            .filter(|_| !plays_alone(&list_uri))
            .map(|ui| Modes { shuffle: ui.get_shuffle_enabled(), repeat: ui.get_repeat_mode().to_string() })
    };
    // In shuffle the songs before this one still get their turn.
    let whole = from == PlayFrom::Whole || modes.as_ref().is_some_and(|modes| modes.shuffle);
    let (selected_track, track_start_generation) = {
        let mut guard = state.lock().unwrap();
        let selected_track = guard
            .playlist_track_cache
            .get(&list_uri)
            .and_then(|tracks| tracks.get(index))
            .cloned();
        if selected_track.is_some() {
            guard.other_music_started();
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
            let played_whole = (from == PlayFrom::Whole).then(|| {
                let songs = guard.playlist_track_cache.get(&list_uri).map_or(&[][..], Vec::as_slice);
                (list_uri.clone(), songs_from(songs, index, true).cloned().collect())
            });
            let override_tracks = if rest_follows {
                let songs = guard.playlist_track_cache.get(&list_uri).map_or(&[][..], Vec::as_slice);
                songs_from(songs, index, whole).skip(1).take(MAX_LOCAL_QUEUE_TRACKS).cloned().collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            guard.active_queue_playlist_uri = list_uri.clone();
            guard.played_whole = played_whole;
            guard.queue_override_tracks = override_tracks;
            guard.queue_override_active = true;
        }
        if let Some(ui) = ui_weak.upgrade() {
            set_now_playing_from_track(&ui, &state, &selected_track, NowPlayingUpdate::Optimistic);
            ui.set_queue_summary(queue_summary_text(current_queue_tracks(&state).len()).into());
            let reorder_enabled = {
                let guard = state.lock().unwrap();
                guard.next_up_can_be_changed()
            };
            apply_queue_rows(&ui, &state, reorder_enabled);
        }
        {
            let ui_weak = ui_weak.clone();
            let state = Arc::clone(&state);
            runtime.spawn(async move {
                warm_queue_art_and_repaint(ui_weak, state).await;
            });
        }
        if selected_track.duration_ms <= 0 || selected_track.album.images.is_empty() || selected_track.album.name.is_empty() {
            let (ui_weak, state, track_uri) = (ui_weak.clone(), Arc::clone(state), track_uri.clone());
            runtime.spawn(async move {
                let Ok(session) = spotify_session(&state).await else { return };
                let Some(track) = home::songs_by_uri(&session, &[track_uri]).await.pop() else { return };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else { return };
                    let still_starting = state.lock().unwrap().optimistic_track_uri.as_deref() == Some(track.uri.as_str());
                    if still_starting {
                        set_now_playing_from_track(&ui, &state, &track, NowPlayingUpdate::Enrichment);
                    }
                });
            });
        }
        let mut uris: Vec<String> = if rest_follows {
            let guard = state.lock().unwrap();
            let songs = guard.playlist_track_cache.get(&list_uri).map_or(&[][..], Vec::as_slice);
            songs_from(songs, index, whole).map(|song| song.uri.clone()).collect()
        } else {
            Vec::new()
        };
        if uris.is_empty() {
            uris.push(track_uri.clone());
        }
        spawn_track_start_command(
            ui_weak.clone(),
            Arc::clone(runtime),
            Arc::clone(state),
            spotify_api.clone(),
            track_uri,
            Start::Songs { uris, position_ms: 0, modes },
            track_start_generation,
        );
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
            let why = "No shuffle or repeat while Autoplay picks the songs";
            show_toast(&ui, why, false);
            remote::press_refused(why);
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
/// A song was added to a playlist from here: one more in it, and its songs are read again the
/// next time it opens. `version` is the playlist's new one, as Spotify gave it.
fn note_added_to_playlist(state: &Arc<StateMutex<AppState>>, session: u64, playlist_uri: &str, version: Option<String>) {
    let mut guard = state.lock().unwrap();
    if ensure_same_session(&guard, session).is_err() {
        return;
    }
    let Some(at) = guard.config.library_snapshot.playlists.iter().position(|playlist| playlist.uri == playlist_uri) else { return };
    let playlist = &mut guard.config.library_snapshot.playlists[at];
    playlist.track_count = playlist.track_count.map(|count| count + 1);
    // Any version but the one its songs came from will do.
    playlist.snapshot_id = Some(version.unwrap_or_else(|| format!("changed-{}", history::now_ms())));
    let count = playlist.track_count;
    if guard.playlist_uris.get(at).is_some_and(|uri| uri == playlist_uri) {
        if let Some(kept) = guard.playlist_track_counts.get_mut(at) {
            *kept = count;
        }
    }
    config::save_config_background(&guard.config);
}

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
        let fetched = match current_token(state).await {
            Ok(token) => fetch_list_songs(state, spotify_api, &token, session, &playlist_uri).await,
            Err(error) => Err(error),
        };
        let tracks = match fetched {
            Ok(tracks) => tracks,
            Err(error) => {
                // The songs as they were before the last change are better than none.
                let guard = state.lock().unwrap();
                ensure_same_session(&guard, session)?;
                let older = guard.playlist_track_cache.get(&playlist_uri).filter(|songs| !songs.is_empty()).cloned();
                let Some(older) = older else { return Err(error) };
                file_log(&format!("A list's songs couldn't be read again ({error}), so it shows them as they were"));
                return Ok((playlist_uri, older));
            }
        };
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
    start: Start,
    generation: u64,
) {
    let wanted = {
        let mut guard = state.lock().unwrap();
        let wanted = guard.wanted;
        // From now on, as it may have to wait its turn below.
        guard.ask_for(&start, wanted);
        wanted
    };
    runtime.spawn(async move {
        let start_lock = state.lock().unwrap().track_start_lock.clone();
        let result = {
            let turn = start_lock.lock_owned().await;
            if state.lock().unwrap().track_start_generation != generation {
                return;
            }
            start_on_best_device(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), &start, wanted, Some(turn)).await
        };
        if state.lock().unwrap().track_start_generation != generation {
            return;
        }
        if matches!(result, Ok(StartedOn::ThisPc)) {
            return;
        }
        if result.is_ok() {
            if let Some(modes) = start.modes() {
                tokio::time::sleep(Duration::from_millis(400)).await;
                apply_play_modes(&state, &spotify_api, modes).await;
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
                    stop_showing_a_failed_start(&ui, &state, wanted);
                    append_log(&ui, &format!("Playback command failed: {error}"));
                }
            }
        });
    });
}

/// Music to start, on whichever device it ends up.
#[derive(Clone, Debug, PartialEq)]
enum Start {
    /// A plain list of songs, from `position_ms` into the first. In shuffle the first plays and
    /// the others are dealt.
    Songs { uris: Vec<String>, position_ms: i32, modes: Option<Modes> },
    /// A playlist or album Spotify has, from its start, or shuffled from the song `first`.
    List { uri: String, first: Option<String>, modes: Option<Modes> },
    /// The song in the player bar with what follows it, in that very order also in shuffle.
    /// `shown` are the ones on screen, or `None` if they were all taken off by hand.
    AsLeft { uris: Vec<String>, position_ms: i32, playing: bool, modes: Modes, shown: Option<Vec<String>> },
    /// A song that is coming up on this PC's own player, passing over the ones before it: the
    /// list goes on, with its shuffle and repeat. `nth` says which, counted from 0, when it is
    /// coming up more than once. `otherwise` is for a device or player where it isn't.
    ComingUp { uri: String, nth: usize, otherwise: Box<Start> },
}

/// The most songs Spotify is sent in one request to play them.
const MOST_SONGS_SENT: usize = 500;

impl Start {
    /// One song by itself.
    fn song(uri: String) -> Self {
        Self::Songs { uris: vec![uri], position_ms: 0, modes: None }
    }

    /// Whether `song` is the one this starts with, as far as that's known.
    fn begins_with(&self, song: &str) -> bool {
        match self {
            Self::Songs { uris, .. } | Self::AsLeft { uris, .. } => uris.first().is_some_and(|first| first == song),
            Self::ComingUp { uri, .. } => uri == song,
            Self::List { .. } => false,
        }
    }

    /// Shuffle and repeat to set once another device has begun this. The player here takes
    /// them with the music.
    fn modes(&self) -> Option<&Modes> {
        match self {
            Self::Songs { modes, .. } | Self::List { modes, .. } => modes.as_ref(),
            Self::AsLeft { modes, .. } => Some(modes),
            Self::ComingUp { otherwise, .. } => otherwise.modes(),
        }
    }

    /// Through Spotify, which passes it on to `device_id`.
    async fn on_device(&self, spotify_api: &spotify::SpotifyApi, token: &TokenStore, device_id: &str) -> Result<()> {
        let start = if let Self::ComingUp { otherwise, .. } = self { otherwise } else { self };
        match start {
            Self::Songs { uris, position_ms, .. } | Self::AsLeft { uris, position_ms, .. } => {
                let uris = &uris[..uris.len().min(MOST_SONGS_SENT)];
                match uris {
                    _ if *position_ms > 0 => spotify_api.play_tracks_at(token, device_id, uris, *position_ms).await,
                    [only] => spotify_api.play_track(token, device_id, only).await,
                    _ => spotify_api.play_tracks(token, device_id, uris).await,
                }
            }
            Self::List { uri, first: Some(first), .. } => spotify_api.play_context_from_track(token, device_id, uri, first).await,
            Self::List { uri, first: None, .. } => spotify_api.play_playlist(token, device_id, uri).await,
            Self::ComingUp { .. } => Err(anyhow!("nothing to start")),
        }
    }

    /// The same music from `position_ms` into `song`, when that is the one it starts with.
    /// `None` when it starts with another, or it isn't known with which.
    fn moved_to(&self, song: &str, position_ms: i32) -> Option<Self> {
        let mut moved = self.clone();
        let from = match &mut moved {
            Self::Songs { uris, position_ms, .. } | Self::AsLeft { uris, position_ms, .. } if uris.first().is_some_and(|first| first == song) => position_ms,
            _ => return None,
        };
        *from = position_ms.max(0);
        Some(moved)
    }

    /// Straight to this PC's own player.
    fn here(&self, engine: &playback::PlaybackEngine) -> Result<()> {
        let shuffle_and_repeat = |modes: &Option<Modes>| modes.as_ref().map_or((false, "off".to_string()), |modes| (modes.shuffle, modes.repeat.clone()));
        match self {
            Self::Songs { uris, position_ms, modes } => {
                let (shuffle, repeat) = shuffle_and_repeat(modes);
                engine.start_songs(uris.clone(), (*position_ms).max(0) as u32, true, shuffle, &repeat)
            }
            // A first song is only named to start a shuffled list anywhere in it. The player
            // picks one itself, from the whole list: it may not have the named one to hand yet
            // in a long list, and would then begin at the top every time.
            Self::List { uri, first, modes } => {
                let (shuffle, repeat) = shuffle_and_repeat(modes);
                engine.start_list(uri.clone(), shuffle || first.is_some(), &repeat)
            }
            Self::AsLeft { uris, position_ms, playing, modes, shown } => {
                engine.resume_list(uris.clone(), (*position_ms).max(0) as u32, *playing, modes.shuffle, &modes.repeat, shown.clone())
            }
            Self::ComingUp { uri, nth, otherwise } => {
                let coming_up = engine.on_here().borrow().as_ref().is_some_and(|on| on.coming_up.iter().filter(|next| *next == uri).count() > *nth);
                if coming_up { engine.skip_to(uri.clone(), *nth) } else { otherwise.here(engine) }
            }
        }
    }
}

/// Where music that was started went.
#[derive(Clone, Copy, Debug, PartialEq)]
enum StartedOn {
    /// This PC's own player, which says itself how it goes, and took shuffle and repeat along.
    ThisPc,
    AnotherDevice,
}

/// The song in the player bar and all that follows it, to carry on with on this PC or another
/// device. `None` with no song in the bar.
fn bar_song_as_left(state: &Arc<StateMutex<AppState>>, playing: bool) -> Option<Start> {
    let left_off = left_off_now(state)?;
    Some(Start::AsLeft {
        uris: left_off::play_order(&left_off, &left_off.upcoming),
        position_ms: parked_position(left_off.position_ms, left_off.track.duration_ms),
        playing,
        shown: (!left_off.emptied).then(|| track_uris(&left_off.upcoming)),
        modes: Modes { shuffle: left_off.shuffle, repeat: left_off.repeat },
    })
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
    /// `AppState::wanted` as it was asked for. A pause since, or other music, means it's no
    /// longer wanted.
    wanted: u64,
    /// The song in the player bar at the time. Next or Previous may have been pressed since.
    bar_song: Option<String>,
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
/// once, a moment ago, with nothing pressed since that would stop it, and no other device
/// playing by now. Taken, so it's asked again only once. With the count it was asked for at.
fn start_to_ask_again(state: &Arc<StateMutex<AppState>>, only_sent_at: Option<Instant>) -> Option<(Start, u64)> {
    let (wanted, bar_song, gone_elsewhere) = {
        let guard = state.lock().unwrap();
        let gone = guard.on_its_way_here().is_some_and(|starting| guard.gone_elsewhere(starting));
        (guard.wanted, guard.current_track_uri.clone(), gone)
    };
    let asked = {
        let mut asked = asked_of_this_player();
        let still_wanted = asked.as_ref().is_some_and(|asked| {
            !asked.again
                && asked.sent.elapsed() < ASK_AGAIN_WITHIN
                && asked.wanted == wanted
                && only_sent_at.is_none_or(|sent| sent == asked.sent)
        });
        if !still_wanted || gone_elsewhere {
            return None;
        }
        asked.take()?
    };
    let start = if asked.bar_song == bar_song {
        asked.start
    } else {
        // Next was pressed on it meanwhile, so it starts from the song the bar went on to.
        bar_song_as_left(state, true).unwrap_or(asked.start)
    };
    Some((start, wanted))
}

/// Starts this PC's player afresh and asks it again for `start`. Boxed: it is reached from
/// inside `start_here_attempt`, which it calls.
fn ask_this_player_again(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    (start, wanted): (Start, u64),
    why: &'static str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        file_log(&format!("Start: {why}, so its player is started afresh and asked again"));
        *local_start_sent() = None;
        clear_local_playback_engine(&state);
        if let Err(error) = start_here_attempt(ui_weak.clone(), Arc::clone(&state), &start, wanted, None).await {
            file_log(&format!("Start: asking again failed ({error})"));
            say_it_never_began(ui_weak, state, wanted);
        }
    })
}

/// Pause, pressed on music this PC was asked for and that hasn't been heard yet. Its song waits
/// in the bar, paused, and play then asks for it afresh. The player was only told to pause and
/// go on before, which gets no music out of one that has gone quiet, and with play and pause
/// pressed meanwhile it was never asked again either. True when there was such music.
fn pause_before_it_is_heard(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) -> bool {
    let on_its_way = {
        let guard = state.lock().unwrap();
        let picking_up = guard.parked.is_some() && guard.picking_up_since.is_some_and(|since| since.elapsed() < PICK_UP_WITHIN);
        picking_up || (guard.on_its_way_here().is_some() && guard.playback_clock.is_playing)
    };
    if !on_its_way {
        return false;
    }
    if let Some(sent) = *local_start_sent() {
        file_log(&format!("Start: paused after {} ms, before it was heard", sent.elapsed().as_millis()));
    }
    // A song already in the output's buffer would play its last moment out.
    if state.lock().unwrap().local_is_active() {
        audio_output::set_paused(true);
    }
    stop_the_start(ui, state);
    true
}

/// Pause, pressed on music that was sent to other devices and that none was seen to play yet. One
/// may be about to begin it, or have begun it a moment ago, and only the player bar went back.
/// Looked at for as long as the music can still be on its way there. Other music that plays there
/// by then is left alone, and so is everything once anything else is pressed, which `wanted` tells.
async fn pause_where_it_was_sent(state: Arc<StateMutex<AppState>>, spotify_api: spotify::SpotifyApi, sent: AskedFor, wanted: u64) {
    file_log("Pause: the music was sent to another device already, so that one is told too");
    // The command there can take `REMOTE_COMMAND_LIMIT`, and the device some seconds to wake.
    for wait_ms in [0, 800, 1_500, 2_500, 3_000, 4_000] {
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        if state.lock().unwrap().wanted != wanted || spotify::rate_limited().is_some() {
            return;
        }
        let Ok(token) = current_token(&state).await else { return };
        let Ok(Some(playback)) = spotify_api.current_playback(&token).await else { continue };
        let is_it = playback.is_playing && playback.item.as_ref().is_some_and(|song| sent.start.begins_with(&song.uri));
        let there = playback.device.and_then(|device| device.id).filter(|id| is_it && sent.sent_to.contains(id));
        let Some(there) = there.filter(|_| state.lock().unwrap().wanted == wanted) else { continue };
        if within(REMOTE_COMMAND_LIMIT, spotify_api.pause(&token, Some(&there))).await.is_ok() {
            return;
        }
    }
}

/// The music that was asked for and hasn't been heard yet, as it's wanted by now: from the place
/// it was moved to, or from the song the bar went on to when Next was pressed on it. `None` when
/// there is none, or another device began to play since.
fn asked_for_now(state: &Arc<StateMutex<AppState>>) -> Option<Start> {
    let (start, went_on) = {
        let guard = state.lock().unwrap();
        let asked = guard.asked_for.as_ref().filter(|asked| asked.wanted == guard.wanted)?;
        let starting = guard.on_its_way_here();
        if starting.is_some_and(|starting| guard.taken_elsewhere(starting)) {
            return None;
        }
        let moved = starting.and_then(|starting| starting.seek_to.as_ref()).and_then(|(song, to)| asked.start.moved_to(song, *to));
        let bar_song = guard.current_track_uri.as_ref();
        let went_on = asked.bar_song.as_ref() != bar_song && bar_song.is_some_and(|song| !asked.start.begins_with(song));
        (moved.unwrap_or_else(|| asked.start.clone()), went_on)
    };
    if went_on { bar_song_as_left(state, true).or(Some(start)) } else { Some(start) }
}

/// Takes back music that was asked for and hasn't been heard yet, as a device is picked, which
/// is then to be asked for it. Gives it with the `AppState::wanted` it goes by from now on. It
/// stays asked for until that device plays it, so that picking yet another one in the meantime
/// takes it there. `None` when there is no such music.
fn take_back_the_start(ui: &AppWindow, state: &Arc<StateMutex<AppState>>, for_this_pc: bool) -> Option<(Start, u64)> {
    let asked = asked_for_now(state);
    let sent_to = {
        let guard = state.lock().unwrap();
        guard.asked_for.as_ref().filter(|asked| asked.wanted == guard.wanted).map(|asked| asked.sent_to.clone())
    };
    if for_this_pc {
        asked.as_ref()?;
        state.lock().unwrap().want_anew();
    } else if !pause_before_it_is_heard(ui, state) {
        asked.as_ref()?;
        let shown_as_playing = {
            let guard = state.lock().unwrap();
            guard.on_its_way_here().is_some() || guard.playback_clock.is_playing
        };
        if shown_as_playing {
            stop_the_start(ui, state);
        } else {
            // Taken back before, for another device. This PC may still begin what it was sent.
            let mut guard = state.lock().unwrap();
            let before = guard.wanted;
            let wanted = guard.want_anew();
            if let Some(dropped) = guard.dropped_start.as_mut().filter(|dropped| dropped.wanted == before) {
                dropped.wanted = wanted;
            }
        }
    }
    let start = asked.or_else(|| bar_song_as_left(state, true))?;
    let mut guard = state.lock().unwrap();
    let wanted = guard.wanted;
    guard.ask_for(&start, wanted);
    if let Some(asked) = guard.asked_for.as_mut() {
        asked.of_picked_device = !for_this_pc;
        asked.sent_to = sent_to.unwrap_or_default();
    }
    Some((start, wanted))
}

/// Next or Previous, pressed while this PC's player is still being started for some music: it
/// can't pass over a song it hasn't been given. The song waits in the bar instead, from where
/// the button goes on or back.
fn stop_waiting_for_the_player(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>) {
    let waits = state.lock().unwrap().on_its_way_here().is_some_and(|starting| !starting.sent);
    if let Some(ui) = ui_weak.upgrade().filter(|_| waits) {
        pause_before_it_is_heard(&ui, state);
    }
}

/// Drops the music on its way to this PC's player, wherever it has got to, and shows its song
/// paused in the bar.
fn stop_the_start(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let picking_up = {
        let mut guard = state.lock().unwrap();
        // One still on its way to the player is never sent.
        let wanted = guard.want_anew();
        guard.pressed_generation = guard.pressed_generation.wrapping_add(1);
        let was_sent = guard.starting_here.take().is_some_and(|starting| starting.sent);
        guard.dropped_start = was_sent.then(|| DroppedStart { at: Instant::now(), gone: None, wanted, song: guard.current_track_uri.clone() });
        guard.local_playing = false;
        // One it was sent it may be loading, and then holds paused rather than plays at last.
        if let Some(engine) = guard.playback_engine.as_ref() {
            let _ = engine.pause();
        }
        guard.picking_up_since.filter(|_| guard.parked.is_some())
    };
    *local_start_sent() = None;
    *asked_of_this_player() = None;
    match picking_up {
        Some(started) => put_back_left_off(ui, state, started),
        None => {
            park_now_playing(ui, state);
        }
    }
}

/// No music plays on this computer from now on. What plays here stops, and its song is kept in the
/// player bar, paused, for whichever device it goes on with. The player that could play goes at
/// once, and one that only listens takes its place a moment later.
fn no_more_music_here(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let is_on_its_way = state.lock().unwrap().on_its_way_here().is_some();
    if is_on_its_way {
        stop_the_start(ui, state);
    }
    let (had_it, own) = {
        let guard = state.lock().unwrap();
        (guard.local_is_active(), [guard.own_device_id(), guard.local_device_id.clone()])
    };
    clear_local_playback_engine(state);
    let rows = state.lock().unwrap().is_no_device_any_more(own);
    take_out_device_rows(ui, &rows);
    if had_it && !is_on_its_way {
        park_now_playing(ui, state);
    }
}

/// The music that was asked for at `wanted` never came, though the player was asked twice. The
/// bar shows its song paused, ready for another press of play, and says so: it went on as if
/// the song played before. Nothing of the kind when something else was pressed since, or when
/// another device took the music, which the bar then shows.
fn say_it_never_began(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, wanted: u64) {
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        let taken_elsewhere = {
            let mut guard = state.lock().unwrap();
            let plays_after_all = guard.on_its_way_here().is_none() && own_player_is_playing(&guard);
            if guard.wanted != wanted || plays_after_all {
                return;
            }
            let taken = guard.on_its_way_here().is_some_and(|starting| guard.taken_elsewhere(starting));
            if taken {
                guard.want_anew();
                guard.starting_here = None;
                guard.picking_up_since = None;
            }
            taken
        };
        if taken_elsewhere {
            *local_start_sent() = None;
            *asked_of_this_player() = None;
            file_log("Start: another device has the music by now, so it's left there");
            begin_fast_playback_refresh(&state, Duration::from_secs(4));
            return;
        }
        file_log("Start: given up on. The song waits in the player bar.");
        stop_the_start(&ui, &state);
        show_toast(&ui, "The music didn't start. Press play to try again.", true);
    });
}

/// A start that failed outright, before this PC's player or another device took it. The bar
/// showed its song as playing from the press on.
fn stop_showing_a_failed_start(ui: &AppWindow, state: &Arc<StateMutex<AppState>>, wanted: u64) {
    let shown_as_playing = {
        let guard = state.lock().unwrap();
        guard.wanted == wanted && guard.playback_clock.is_held()
    };
    if shown_as_playing {
        stop_the_start(ui, state);
    }
}

/// Whether `song` begins on this PC's player though it was dropped a moment ago. The player
/// gets to a pause only after it has told Spotify of the song, and a song that has loaded by
/// then begins for that long. Not once anything else was pressed. The time is short, as the
/// same song may next be played from a phone.
fn came_after_it_was_dropped(state: &Arc<StateMutex<AppState>>, song: &str) -> bool {
    const WITHIN: Duration = Duration::from_secs(5);
    const STILL_ON_ITS_WAY: Duration = Duration::from_millis(500);
    let guard = state.lock().unwrap();
    guard.dropped_start.as_ref().is_some_and(|dropped| {
        // The same song sent back here from the other device is no longer the one dropped.
        let is_past = dropped.at.elapsed() >= WITHIN || dropped.gone.is_some_and(|gone| gone.elapsed() >= STILL_ON_ITS_WAY);
        dropped.wanted == guard.wanted && !is_past && dropped.song.as_deref() == Some(song)
    })
}

/// The song on its way to this PC's player has loaded, and is paused there: by a phone, say, as
/// a pause here drops it. So it isn't waited for any longer. It counted as a player that stays
/// silent, which was asked again and then played. Gives the place it was moved to, if it was.
fn paused_as_it_loaded(state: &Arc<StateMutex<AppState>>, song: &str) -> Option<i32> {
    if !state.lock().unwrap().on_its_way_here().is_some_and(|starting| starting.loaded) {
        return None;
    }
    *local_start_sent() = None;
    *asked_of_this_player() = None;
    file_log("Start: the song is loaded and paused, not by this computer");
    go_where_it_was_moved(state, song)
}

/// A song that was moved in before it was heard goes to that place, now that this PC's player
/// has it. Gives the place.
fn go_where_it_was_moved(state: &Arc<StateMutex<AppState>>, song: &str) -> Option<i32> {
    let (_, to) = {
        let mut guard = state.lock().unwrap();
        let moved = guard.on_its_way_here().and_then(|starting| starting.seek_to.clone());
        guard.starting_here = None;
        guard.asked_for = None;
        moved.filter(|(moved, _)| moved == song)?
    };
    // Its first moment isn't let out.
    audio_output::begin_skip();
    let (state, song) = (Arc::clone(state), song.to_string());
    tokio::spawn(async move {
        // The player notes that the song has begun first, and the place it began at with it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let still_on = state.lock().unwrap().latest_local_track_uri.as_ref() == Some(&song);
        if !still_on || run_local_player_command(state, |engine| engine.seek(to.max(0) as u32)).is_err() {
            audio_output::end_skip();
        }
    });
    Some(to)
}

/// How long music asked of this PC's player may take to be heard, with the player started
/// first, started again and asked a second time if it stays silent. Then it's given up on.
const GIVE_UP_AFTER: Duration = Duration::from_secs(30);

/// Starts `start` on this PC's own player, which is started first if it isn't running. The
/// player takes it directly. It used to go to Spotify and come back, which took a request
/// there and back before the song began to load, and couldn't be done at all until Spotify
/// listed this PC as a device, some seconds after Spotlight opens.
///
/// `wanted` is `AppState::wanted` as the music was asked for. False when that had changed by
/// the time the player could be told: pause was pressed, say, and the music is then not sent.
async fn start_here(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, start: &Start, wanted: u64) -> Result<bool> {
    let began = Instant::now();
    state.lock().unwrap().ask_this_pc_for(start, wanted);
    {
        let (ui_weak, state) = (ui_weak.clone(), Arc::clone(&state));
        tokio::spawn(async move {
            const LOOK_EVERY: Duration = Duration::from_secs(1);
            let mut waited = Duration::ZERO;
            while waited < GIVE_UP_AFTER {
                tokio::time::sleep(LOOK_EVERY).await;
                let guard = state.lock().unwrap();
                if guard.on_its_way_here().is_none_or(|starting| starting.began != began) {
                    return;
                }
                // Signing in takes as long as it takes, and the music has its time after that.
                waited = if guard.signing_in_player { Duration::ZERO } else { waited + LOOK_EVERY };
            }
            say_it_never_began(ui_weak, state, wanted);
        });
    }
    let result = start_here_attempt(ui_weak.clone(), Arc::clone(&state), start, wanted, Some(began)).await;
    if result.is_err() {
        // Before whoever asked says why, so that the bar has stopped showing it as playing.
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                stop_showing_a_failed_start(&ui, &state, wanted);
            }
        });
    }
    result
}

async fn start_here_attempt(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    start: &Start,
    wanted: u64,
    // `None` when it's asked for again.
    began: Option<Instant>,
) -> Result<bool> {
    /// Long enough for a song to load on a slow connection.
    const SHOULD_PLAY_WITHIN: Duration = Duration::from_secs(10);
    let not_wanted = || file_log("Start: something else was pressed meanwhile, so it isn't sent");
    {
        let mut guard = state.lock().unwrap();
        if guard.wanted != wanted {
            drop(guard);
            not_wanted();
            return Ok(false);
        }
        // Every way music comes to begin here passes by, also when the device it was sent to
        // didn't answer.
        if !guard.config.plays_here {
            guard.no_longer_asked_for(wanted);
            drop(guard);
            file_log("Start: not on this computer, where no music plays by its settings");
            return Err(anyhow!(NOT_PLAYED_HERE));
        }
        if began.is_some() {
            if let Err(error) = guard.may_begin_here(wanted, spotify::rate_limited()) {
                guard.no_longer_asked_for(wanted);
                drop(guard);
                file_log(&format!("Start: not on this computer, which the app that asked didn't name ({error})"));
                return Err(error);
            }
        }
        let played_elsewhere = guard.plays_elsewhere;
        let starting = match (guard.starting_here.take(), began) {
            // Asked again, it's the same start: it goes by when it was first asked for.
            (Some(starting), None) if starting.wanted == wanted => StartingHere { sent: false, reached: false, loaded: false, ..starting },
            _ => StartingHere { began: began.unwrap_or_else(Instant::now), wanted, sent: false, reached: false, loaded: false, seek_to: None, played_elsewhere },
        };
        let moved_to = starting.seek_to.as_ref().filter(|(song, _)| guard.current_track_uri.as_ref() == Some(song)).map(|(_, to)| *to);
        hold_the_time_for(&mut guard.playback_clock, start, moved_to);
        guard.starting_here = Some(starting);
        guard.held_up = None;
    }
    let forget = || {
        let mut guard = state.lock().unwrap();
        if guard.starting_here.as_ref().is_some_and(|starting| starting.wanted == wanted) {
            guard.starting_here = None;
        }
        guard.no_longer_asked_for(wanted);
    };
    let mut retried = false;
    loop {
        if !local_player_is_running(&state) {
            clear_local_playback_engine(&state);
            if let Err(error) = ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await {
                forget();
                return Err(error);
            }
        }
        // Looked at and sent in one go, so that a pause comes either before, and it isn't sent,
        // or after, and the player is told of both in turn.
        //
        // A pause made here is left for the player's output to lift as the new song starts.
        // It drops what the paused song still had waiting, which lifting the pause now would
        // let out for a moment first.
        let sent = Instant::now();
        let result = {
            let mut guard = state.lock().unwrap();
            if guard.wanted != wanted {
                drop(guard);
                not_wanted();
                return Ok(false);
            }
            // Moved in the song while the player was being started: it starts from there.
            let moved = guard.starting_here.as_ref().and_then(|starting| starting.seek_to.as_ref()).and_then(|(song, to)| start.moved_to(song, *to));
            let start = moved.as_ref().unwrap_or(start);
            let result = guard.playback_engine.as_ref().ok_or_else(|| anyhow!("local player is not running")).and_then(|engine| start.here(engine));
            if result.is_ok() {
                if let Some(starting) = guard.starting_here.as_mut() {
                    starting.sent = true;
                    if moved.is_some() {
                        starting.seek_to = None;
                    }
                }
                *local_start_sent() = Some(sent);
                // The player takes commands without answering, so one that never plays is
                // said here: it would otherwise show nowhere.
                let bar_song = guard.current_track_uri.clone();
                *asked_of_this_player() = Some(AskedOfThisPlayer { sent, start: start.clone(), wanted, bar_song, again: began.is_none() });
            }
            result
        };
        // A player that stopped between the check and the command is started again, once.
        if !retried && is_stale_local_player_error(&result) {
            retried = true;
            clear_local_playback_engine(&state);
            continue;
        }
        if let Err(error) = result {
            file_log(&format!("Start: this computer didn't take it ({error})"));
            forget();
            return Err(error);
        }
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
            if !silent {
                return;
            }
            file_log(&format!("Start: this computer still isn't playing {} s after it was asked", SHOULD_PLAY_WITHIN.as_secs()));
            // A player that takes commands and plays nothing has lost its connection without
            // noticing yet.
            match start_to_ask_again(&state, Some(sent)) {
                Some(asked) => ask_this_player_again(ui_weak, state, asked, "this computer stayed silent").await,
                None => say_it_never_began(ui_weak, state, wanted),
            }
        });
        return Ok(true);
    }
}

/// The bar's time stands still while `start` is on its way to this PC's player. From where it
/// starts, if that's known and was not moved since.
fn hold_the_time_for(clock: &mut PlaybackClock, start: &Start, moved_to: Option<i32>) {
    let from = match start {
        Start::AsLeft { position_ms, .. } => moved_to.unwrap_or(*position_ms),
        // The bar can still show a song that sits paused, until the player says what plays.
        _ if !clock.is_playing => return,
        _ => clock.displayed_progress_ms(),
    };
    clock.on_its_way(from, clock.duration_ms, HOLD_THE_TIME_HERE);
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
///
/// Another app that asked for it hears how that went.
async fn start_on_best_device(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    start: &Start,
    wanted: u64,
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<StartedOn> {
    let result = start_where_it_goes(ui_weak, Arc::clone(&state), spotify_api, start, wanted, turn).await;
    state.lock().unwrap().tell_how_it_began(wanted, &result);
    result
}

async fn start_where_it_goes(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    start: &Start,
    // `AppState::wanted` as it was asked for.
    wanted: u64,
    // Keeps two starts sent to other devices in order. Given back before the music starts on
    // this PC, which can wait on a sign-in, and whose starts are kept apart by `wanted`: a
    // song picked after one that never started waited for it without end.
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<StartedOn> {
    state.lock().unwrap().ask_for(start, wanted);
    let no_longer_asked_for = || state.lock().unwrap().no_longer_asked_for(wanted);
    let other_device = other_device_to_start_on(&state, &spotify_api, wanted, spotify::rate_limited).await.inspect_err(|error| {
        file_log(&format!("Start: not on this computer, as another app asked for it where the music is ({error})"));
        no_longer_asked_for();
    })?;
    let Some(mut device_id) = other_device else {
        drop(turn);
        file_log("Start: on this computer");
        return start_here(ui_weak, state, start, wanted).await.map(|_| StartedOn::ThisPc);
    };
    // Finding the device can take a request, and pause can be pressed in that time.
    let not_wanted = || file_log("Start: something else was pressed meanwhile, so it isn't sent");
    if state.lock().unwrap().wanted != wanted {
        not_wanted();
        return Ok(StartedOn::ThisPc);
    }
    let token = current_token(&state).await.inspect_err(|_| no_longer_asked_for())?;
    // Noted under the same lock, so that a pause either comes before, and it isn't sent, or knows
    // which device to tell.
    let is_wanted = {
        let mut guard = state.lock().unwrap();
        let is_wanted = guard.wanted == wanted;
        if is_wanted {
            guard.is_sent_to(&device_id, wanted);
        }
        is_wanted
    };
    if !is_wanted {
        not_wanted();
        return Ok(StartedOn::ThisPc);
    }
    file_log(&format!("Start: on {}", device_label(&state, &device_id)));
    // What Spotify says of the device as the command goes, to tell new music from what it had
    // on. Asked alongside, so the music isn't held up: an answer from just after still reads
    // right, as new music is then no further in than the time since.
    let sent = Instant::now();
    // One that was just picked is given time to get ready. With any other the music isn't held
    // up: it plays here if the device isn't there under another id either.
    let picked = state.lock().unwrap().picked_now().is_some_and(|picked| picked.device_id == device_id);
    let pick_is_over = || {
        let mut guard = state.lock().unwrap();
        if guard.wanted == wanted {
            guard.being_picked = None;
        }
    };
    let give_up_after = if picked { READY_WITHIN } else { Duration::ZERO };
    let (before, (answers_to, started)) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(3), spotify_api.current_playback(&token)),
        on_device_once_ready(&state, &spotify_api, &token, &device_id, give_up_after, || state.lock().unwrap().wanted == wanted, |id| {
            start_on_ready_device(&spotify_api, &token, start, id)
        }),
    );
    device_id = answers_to;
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
        Ok(()) if remote_start_confirmed(&spotify_api, &token, &device_id, before.as_ref(), sent).await => {
            let mut guard = state.lock().unwrap();
            guard.no_longer_asked_for(wanted);
            guard.playback_clock.is_heard();
            // The song that waited in the player bar plays there now, so pause is for that device.
            if let (Start::AsLeft { uris, .. }, true) = (start, guard.wanted == wanted) {
                guard.unpark_for(&uris[0]);
            }
            drop(guard);
            pick_is_over();
            return Ok(StartedOn::AnotherDevice);
        }
        Ok(()) => anyhow!("it took the command but didn't start playing"),
        Err(error) if device_may_be_gone(&error) => error,
        Err(error) => {
            file_log(&format!("Start: failed ({error})"));
            no_longer_asked_for();
            pick_is_over();
            return Err(error);
        }
    };
    // Something else was pressed before the device was ready, which ended the asking. That says
    // nothing against the device: it was then left out for the next song too.
    if state.lock().unwrap().wanted != wanted {
        file_log("Start: something else was pressed meanwhile, so it's no longer asked");
        return Ok(StartedOn::ThisPc);
    }
    pick_is_over();
    let name = forget_unanswered_device(&state, &device_id, had_on);
    may_begin_here_after(&state, wanted, &name)?;
    file_log(&format!("Start: {name} didn't answer ({error}), so it starts on this computer"));
    drop(turn);
    if start_here(ui_weak.clone(), state, start, wanted).await? {
        tell_playing_here(ui_weak, name, error.to_string());
    }
    Ok(StartedOn::ThisPc)
}

/// How long after one another a device that was just sent music is looked at, in ms, to see
/// whether it plays. Speakers can take a few seconds to wake.
static LOOK_AFTER: [u64; 5] = [400, 600, 1000, 1500, 2500];

/// How a device takes music it was just sent.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RemoteStart {
    Plays,
    /// It has the music, and doesn't play it: not yet, or it was paused there.
    HasIt,
    /// Spotify doesn't name it as the device with the music, or only with what it had on.
    HasNothing,
    /// Music plays on yet another device, where it wasn't before. Someone put it there since.
    Elsewhere,
}

/// Music sent to a device, for telling from Spotify's reports how the device took it.
struct SentMusic<'a> {
    device_id: &'a str,
    at: Instant,
    /// What was on before, or `Some(None)` for nothing. `None` when Spotify didn't say.
    before: Option<Option<&'a PlaybackState>>,
    /// `None` when it's only about whether something new began.
    asked: Option<&'a Start>,
    /// Where music can be reported without anyone having put it there since, by id or name:
    /// this PC, and the devices it was sent to first.
    not_moved_to: &'a [String],
}

impl SentMusic<'_> {
    /// How the device took it, going by Spotify's report `now`.
    fn how_it_took(&self, now: &PlaybackState) -> RemoteStart {
        if remote_start_shows(self.before.flatten(), now, self.device_id, self.at.elapsed().as_millis() as i64) {
            return RemoteStart::Plays;
        }
        let on = |playback: &PlaybackState, id: &str| playback.device.as_ref().and_then(|device| device.id.as_deref()) == Some(id);
        let song = |playback: &PlaybackState| playback.item.as_ref().map(|track| track.uri.clone());
        let is_asked_for = song(now).is_some_and(|song| self.asked.is_some_and(|asked| asked.begins_with(&song)));
        if !on(now, self.device_id) {
            return if self.was_moved_on(now, is_asked_for) { RemoteStart::Elsewhere } else { RemoteStart::HasNothing };
        }
        // Asked for the song it has on already, as when it's picked twice, it may not begin anew.
        // Going by that, the music was taken from a device that played it.
        if is_asked_for {
            return if now.is_playing { RemoteStart::Plays } else { RemoteStart::HasIt };
        }
        let as_it_was = match self.before {
            Some(before) => before.is_some_and(|before| on(before, self.device_id) && song(before) == song(now)),
            // Spotify didn't say what it had on. Another song than the one asked for may be just
            // that, unless it's from a playlist: which song that begins with isn't known.
            None => !matches!(self.asked, Some(Start::List { .. })),
        };
        if as_it_was { RemoteStart::HasNothing } else { RemoteStart::HasIt }
    }

    /// Whether what plays on another device, by the report `now`, was put there since the music
    /// was sent. A device that had other music on all along can be on to its next song.
    fn was_moved_on(&self, now: &PlaybackState, is_asked_for: bool) -> bool {
        let (Some(before), Some(device)) = (self.before, now.device.as_ref().filter(|_| now.is_playing)) else { return false };
        let Some(id) = device.id.as_ref() else { return false };
        let before = before.filter(|before| before.is_playing && before.device.as_ref().is_some_and(|device| device.id.as_ref() == Some(id)));
        let song = |playback: &PlaybackState| playback.item.as_ref().map(|track| track.uri.clone());
        !self.not_moved_to.iter().any(|known| known == id || *known == device.name) && before.is_none_or(|before| is_asked_for && song(before) != song(now))
    }
}

/// Whether a device began the music it was just sent, looking so many ms after one another.
/// Spotify can accept a command for a device that has closed or gone to sleep, and nothing ever
/// plays. An answer that can't be read counts as yes: it's no reason to take the music away from
/// the device.
async fn remote_start(spotify_api: &spotify::SpotifyApi, token: &TokenStore, sent: SentMusic<'_>, look_after: &[u64]) -> RemoteStart {
    let mut last = RemoteStart::HasNothing;
    for wait_ms in look_after {
        tokio::time::sleep(Duration::from_millis(*wait_ms)).await;
        last = match spotify_api.current_playback(token).await {
            Ok(Some(now)) => sent.how_it_took(&now),
            Ok(None) => RemoteStart::HasNothing,
            Err(_) => RemoteStart::Plays,
        };
        if last == RemoteStart::Plays {
            break;
        }
    }
    last
}

async fn remote_start_confirmed(
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    device_id: &str,
    before: Option<&PlaybackState>,
    at: Instant,
) -> bool {
    let sent = SentMusic { device_id, at, before: Some(before), asked: None, not_moved_to: &[] };
    remote_start(spotify_api, token, sent, &LOOK_AFTER).await == RemoteStart::Plays
}

/// Asks a picked device for music with `ask`, and sees to it that it plays there. `look` gives
/// how it took it, looking so many ms after one another. One that takes the music and then has
/// nothing on is asked once more: it can have heard late of where the music was before, and
/// stopped. Spotify can take a few seconds to say that music began, so not at once: the song
/// would start over. An error if it still has nothing on, for the music to start elsewhere. A
/// device that has it and doesn't play keeps it, as it may have been paused there. Music that was
/// moved on meanwhile isn't fetched back.
async fn ask_until_it_plays<A, L>(ask: impl Fn() -> A, look: impl Fn(&'static [u64]) -> L, still_wanted: impl Fn() -> bool) -> Result<RemoteStart>
where
    A: std::future::Future<Output = Result<()>>,
    L: std::future::Future<Output = RemoteStart>,
{
    let (soon, later) = LOOK_AFTER.split_at(4);
    ask().await?;
    let mut taken = look(soon).await;
    if taken == RemoteStart::HasIt && still_wanted() {
        taken = look(later).await;
    } else if taken == RemoteStart::HasNothing && still_wanted() {
        file_log("Device picked: it took the music and has nothing on, so it's asked once more");
        ask().await?;
        taken = look(&LOOK_AFTER).await;
    }
    if taken == RemoteStart::HasNothing && still_wanted() {
        return Err(anyhow!("it took the command but didn't start playing"));
    }
    Ok(taken)
}

/// This PC's player stops, and leaves the music to another device. Done once Spotify has been
/// told, or has been out of reach for a while.
async fn let_go_here(state: &Arc<StateMutex<AppState>>, wanted: u64) {
    const WITHIN: Duration = Duration::from_secs(3);
    let done = {
        let guard = state.lock().unwrap();
        // Something else was pressed since, and may be on its way to this player.
        if guard.wanted != wanted {
            return;
        }
        guard.playback_engine.as_ref().and_then(|engine| engine.let_go().ok())
    };
    let Some(done) = done else { return };
    if tokio::time::timeout(WITHIN, done).await.is_err() {
        file_log("Device picked: this computer's player couldn't tell Spotify yet that it's done with the music");
        return;
    }
    state.lock().unwrap().has_let_go(wanted);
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
    let name = device_name(state, device_id);
    state.lock().unwrap().forget_unanswered_device(device_id, had_on);
    name
}

/// What to call `device_id` when speaking of it.
fn device_name(state: &Arc<StateMutex<AppState>>, device_id: &str) -> String {
    let guard = state.lock().unwrap();
    let at = guard.available_device_ids.iter().position(|id| id == device_id);
    at.and_then(|at| guard.available_device_names.get(at).cloned()).unwrap_or_else(|| "The other device".to_string())
}

/// In the words for music another app asked for that began nowhere. Shown as they are.
const NOTHING_STARTED: &str = "so nothing was started";
/// The setting "Play music on this computer" is off, and no device that had music on is there.
const NOT_PLAYED_HERE: &str = "Music doesn't play on this computer, so nothing was started. Pick a device to play on";
const NO_DEVICE_HAS_IT: &str = "No device has the music, so nothing was started. Pick one to play on";
const CANT_ASK_WHERE_IT_IS: &str = "Couldn't ask Spotify what's playing, so nothing was started. Try again in a moment";

fn didnt_answer(name: &str) -> String {
    format!("{name} didn't answer, {NOTHING_STARTED}")
}

/// Whether music may begin on this PC because the device it was meant for didn't answer, or because
/// no device has the music. That's for whoever sits here. Another app may ask from
/// another room, and the music would play out loud in an empty one: it hears about it instead.
///
/// `why` is what it hears, with `NOTHING_STARTED` in it.
fn may_begin_here_instead(state: &Arc<StateMutex<AppState>>, wanted: u64, why: String) -> Result<()> {
    let mut guard = state.lock().unwrap();
    if guard.from_afar != Some(wanted) {
        return Ok(());
    }
    guard.no_longer_asked_for(wanted);
    drop(guard);
    file_log(&format!("Start: not on this computer, which the app that asked didn't name ({why})"));
    Err(anyhow!(why))
}

/// The same for a device, called `name`, that was asked and didn't answer. Where no music plays on
/// this computer, whoever sits here picks another device themselves: moving on to the next would
/// have it come on in some other room.
fn may_begin_here_after(state: &Arc<StateMutex<AppState>>, wanted: u64, name: &str) -> Result<()> {
    if state.lock().unwrap().config.plays_here {
        return may_begin_here_instead(state, wanted, didnt_answer(name));
    }
    state.lock().unwrap().no_longer_asked_for(wanted);
    file_log(&format!("Start: {name} didn't answer, and no music plays on this computer"));
    Err(anyhow!(didnt_answer(name)))
}

/// True only when a failure says the device itself isn't there: it didn't answer in time, or
/// Spotify doesn't know it. Anything else, like a passing fault at Spotify or a song that
/// can't be queued, says nothing about the device.
fn device_is_gone(error: &anyhow::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    took_too_long(error) || ["no active device", "device not found"].iter().any(|sign| message.contains(sign))
}

/// Whether there was no answer in time. What was asked can have been done all the same.
fn took_too_long(error: &anyhow::Error) -> bool {
    error.downcast_ref::<reqwest::Error>().is_some_and(|error| error.is_timeout()) || error.to_string().contains(NO_ANSWER_IN_TIME)
}

fn tell_playing_here(ui_weak: slint::Weak<AppWindow>, name: String, error: String) {
    tell_playing_instead(ui_weak, name, error, None);
}

/// The device called `name` didn't answer, so the music plays on the one called `instead`, or on
/// this computer.
fn tell_playing_instead(ui_weak: slint::Weak<AppWindow>, name: String, error: String, instead: Option<String>) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            write_log(&ui, &format!("{name} didn't answer ({error}), so it's playing on {}", instead.as_deref().unwrap_or("this computer")));
            let there = instead.map_or_else(|| "here".into(), |instead| format!("on {instead}"));
            show_toast(&ui, &format!("{name} didn't answer, so it's playing {there}"), false);
        }
    });
}

/// A picked device has the music and doesn't play it: it was paused there, or is still getting
/// to it. The bar then shows the song as paused, without a word of why.
fn tell_it_waits_there(ui_weak: slint::Weak<AppWindow>, name: String) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            show_toast_for(&ui, &format!("{name} has the music but isn't playing it. Press play to start it there."), false, LONG_TOAST);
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
    // `AppState::wanted` as play was pressed.
    wanted: u64,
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
    if let Some(name) = names.first() {
        may_begin_here_after(&state, wanted, name)?;
    }
    let Some(track) = track else {
        if state.lock().unwrap().wanted != wanted {
            return Ok(());
        }
        return start_current_visible_tracks(state, spotify_api).await;
    };
    let start = match bar_song_as_left(&state, true) {
        Some(Start::AsLeft { uris, modes, shown, .. }) => Start::AsLeft { uris, position_ms: position, playing: true, modes, shown },
        _ => Start::song(track),
    };
    // The devices that didn't answer are left out by now. Another that was last in use still
    // gets the music, as it does for any new music.
    let mut instead = None;
    match other_device_to_start_on(&state, &spotify_api, wanted, spotify::rate_limited).await? {
        // Paused again while the device was waited on.
        _ if state.lock().unwrap().wanted != wanted => return Ok(()),
        Some(device_id) => {
            let token = current_token(&state).await?;
            start.on_device(&spotify_api, &token, &device_id).await?;
            instead = Some(device_name(&state, &device_id));
        }
        None => {
            if !start_here(ui_weak.clone(), Arc::clone(&state), &start, wanted).await? {
                return Ok(());
            }
        }
    }
    if let Some(name) = names.into_iter().next() {
        tell_playing_instead(ui_weak, name, error.to_string(), instead);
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

/// The other device new music goes to, or `None` when it plays on this PC, which it never does
/// where no music plays on this computer. Only clicking a
/// device changes where music plays: every way of starting a song goes to the current device.
///
/// `wanted` is `AppState::wanted` as the music was asked for. An error when another app asked
/// for it where the music is, and Spotify can't be asked where that is: `limit` says so, as
/// `spotify::rate_limited` does.
async fn other_device_to_start_on(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    wanted: u64,
    limit: impl Fn() -> Option<spotify::RateLimitError>,
) -> Result<Option<String>> {
    let not_here = {
        let guard = state.lock().unwrap();
        match &guard.start_on_once {
            Some((on, of)) if *of == Some(wanted) => *on == AskedOn::WhereElseTheMusicIs,
            _ => guard.from_afar == Some(wanted) && guard.not_for_here,
        }
    };
    let target = where_music_goes(state, spotify_api, wanted, limit).await?;
    // Nothing has the music and none can play here, so it's the last device to have had some.
    if target.is_none() && !state.lock().unwrap().config.plays_here {
        let there = state.lock().unwrap().last_device_there();
        file_log(&match &there {
            Some((_, name)) => format!("Start: no music plays on this computer, so on {name}, which had some last"),
            None => "Start: no music plays on this computer, and no device that had some is there".into(),
        });
        return there.map(|(id, _)| Some(id)).ok_or_else(|| anyhow!(NOT_PLAYED_HERE));
    }
    // Whatever led here.
    if target.is_none() && not_here {
        may_begin_here_instead(state, wanted, NO_DEVICE_HAS_IT.into())?;
    }
    Ok(target)
}

async fn where_music_goes(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    wanted: u64,
    limit: impl Fn() -> Option<spotify::RateLimitError>,
) -> Result<Option<String>> {
    let (mut target, local, own, just_asked) = {
        let mut guard = state.lock().unwrap();
        // Another app asked for this music a moment ago.
        let asked_on = guard.start_on_once.take_if(|(_, of)| *of == Some(wanted)).map(|(on, _)| on);
        if asked_on.as_ref().is_some_and(|on| *on != AskedOn::ThisPc) && guard.wanted == wanted {
            guard.from_afar = Some(wanted);
        }
        match asked_on {
            Some(AskedOn::Device(device_id)) => return Ok(Some(device_id)),
            Some(AskedOn::ThisPc) => return Ok(None),
            Some(AskedOn::WhereTheMusicIs | AskedOn::WhereElseTheMusicIs) | None => {}
        }
        // The device just picked, though the music from before may not have left yet. Play and
        // then the phone, one right after the other, left the phone with the old song, and what
        // was asked for played nowhere.
        if let Some(picked) = guard.picked_now() {
            if picked.is_this_pc {
                return Ok(None);
            }
            if limit().is_none() {
                return Ok(Some(picked.device_id.clone()));
            }
        }
        // This PC's own player has the music, by its own word, which is newer than anything
        // Spotify has said: for a moment after music starts here Spotify can still report
        // no device, and the next song would go to whichever device was last in use.
        if guard.local_is_active() {
            return Ok(None);
        }
        // While Spotify has Spotlight wait, no other device can be told anything, nor asked
        // what it plays. This PC's own player needs neither, so the music starts here rather
        // than not at all.
        if let Some(limit) = limit() {
            guard.may_begin_here(wanted, Some(limit))?;
            file_log("Start: Spotify has asked Spotlight to wait, so other devices can't be reached");
            return Ok(None);
        }
        // Another app gets it where the music is now, which isn't always where it was last. Only
        // Spotify can say when no device is known to have it.
        let from_afar = guard.from_afar == Some(wanted);
        let target = if from_afar { guard.device_with_the_music() } else { guard.start_device() };
        let just_asked = !from_afar && guard.playback_reported_at.is_some_and(|at| at.elapsed() < PLAYBACK_REPORT_FRESH);
        (target, guard.local_device_id.clone(), guard.own_device_id(), just_asked)
    };
    // No device is known to have the music, and none was last in use. Spotify is asked rather
    // than music taken from a phone that began playing a moment ago, unless it was just asked:
    // that question held up every first song after opening by a request there and back.
    if target.is_none() && !just_asked {
        let looked = match current_token(state).await {
            Ok(token) => tokio::time::timeout(Duration::from_secs(3), spotify_api.current_playback(&token)).await.ok().and_then(Result::ok),
            Err(_) => None,
        };
        if let Some(Some(playback)) = &looked {
            let guard = state.lock().unwrap();
            // It was on this PC when Spotlight was last closed.
            if is_this_pcs_old_player(&guard, playback) {
                return Ok(None);
            }
            target = playback.device.as_ref().filter(|device| guard.may_have_the_music(device)).and_then(|device| device.id.clone());
        }
        if target.is_none() {
            state.lock().unwrap().may_begin_here(wanted, limit())?;
            // Where no music plays on this computer, it goes to the last device to have had some.
            let goes_elsewhere = looked.is_some() && !state.lock().unwrap().config.plays_here;
            if !state.lock().unwrap().local_is_active() && !goes_elsewhere {
                may_begin_here_instead(state, wanted, if looked.is_some() { NO_DEVICE_HAS_IT } else { CANT_ASK_WHERE_IT_IS }.into())?;
            }
        }
    }
    Ok(target.filter(|id| Some(id) != local.as_ref() && Some(id) != own.as_ref()))
}

fn spawn_start_command(
    ui_weak: slint::Weak<AppWindow>,
    runtime: Arc<Runtime>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    start: Start,
) {
    let wanted = state.lock().unwrap().other_music_started();
    runtime.spawn(async move {
        let result = start_on_best_device(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), &start, wanted, None).await;
        if matches!(result, Ok(StartedOn::AnotherDevice)) {
            begin_fast_playback_refresh(&state, Duration::from_secs(4));
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Some(modes) = start.modes() {
                apply_play_modes(&state, &spotify_api, modes).await;
            }
            let _ = refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api).await;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if let Err(error) = result {
                    stop_showing_a_failed_start(&ui, &state, wanted);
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

/// How long Spotify can go on about a player that has gone.
const OLD_PLAYER_LINGERS: Duration = Duration::from_secs(90);

/// Whether Spotify is speaking of a player this PC had before: from before Spotlight was last
/// closed, or from before the player was started afresh. It goes on calling that one playing for
/// a little while. Taken at its word, the song left off gave way to one that can't be heard, and
/// music that was to play on after a restart didn't (SPOT-89).
fn is_this_pcs_old_player(guard: &AppState, playback: &PlaybackState) -> bool {
    let Some(device) = playback.device.as_ref() else { return false };
    guard.old_player_went_at.elapsed() < OLD_PLAYER_LINGERS
        && !guard.local_is_active()
        && device.name == guard.config.device_name
        // The player this Spotlight has now goes by another id.
        && (device.id.is_none() || device.id != guard.own_device_id())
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
        guard.unpark();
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
    file_log(&format!("Nothing plays any more. Kept \"{title}\" in the player bar, paused where it was."));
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

/// Whether Spotify's report has music playing on a device other than this PC.
fn plays_on_another(guard: &AppState, playback: &PlaybackState) -> bool {
    let Some(device) = playback.device.as_ref().filter(|_| playback.is_playing) else { return false };
    // One of this PC's name with another id is a player it had before.
    device.id.is_some() && device.id != guard.own_device_id() && device.id != guard.local_device_id && device.name != guard.config.device_name
}

fn apply_playback_to_ui(
    ui: &AppWindow,
    state: &Arc<StateMutex<AppState>>,
    playback: Option<PlaybackState>,
    album_art: Option<std::path::PathBuf>,
) {
    {
        // Music is on its way to this PC's own player, which says itself when it begins. Until
        // then Spotify knows only what was on before, unless another device began to play since.
        let guard = state.lock().unwrap();
        let on_its_way = guard.on_its_way_here().is_some_and(|starting| guard.playback_clock.is_held() && !guard.taken_elsewhere(starting));
        // The same goes for a device picked a moment ago, until one plays.
        let on_its_way_there = guard.on_its_way_to_a_picked_device() && !playback.as_ref().is_some_and(|playback| plays_on_another(&guard, playback));
        if on_its_way || on_its_way_there {
            return;
        }
    }
    let Some(playback) = playback else {
        // Nothing is playing anywhere, so where the music was left stays up, ready to play.
        if state.lock().unwrap().parked.is_some() {
            ui.set_connection_status("Connected".into());
            return;
        }
        // This PC's own player has the music, playing or paused, and says so itself. Spotify not
        // knowing of it yet, as in the first seconds after Spotlight opens, or having forgotten
        // it, is no reason to empty the player bar.
        if state.lock().unwrap().local_is_active() {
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
        guard.unpark_for(&track.uri);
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
        guard.elsewhere.bar_shows_theirs = !own_player_has_it && playback.device.as_ref().is_some_and(|device| device.name != guard.config.device_name);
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
        let there = playback.device.as_ref();
        let is_laptop = elsewhere::is_laptop(&state.lock().unwrap(), there.and_then(|device| device.id.as_deref()));
        let kind = if is_laptop { elsewhere::LAPTOP } else { there.map(|device| device.device_type.as_str()).unwrap_or_default() };
        ui.set_device_icon(load_icon(if remote_name.is_empty() { own_icon() } else { device_type_icon(kind) }));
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

    if track_changed && !state.lock().unwrap().told_of_changes() {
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
            guard.next_up_can_be_changed()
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
    clear_expired_optimistic_state(&state);
    {
        // This PC's own player has the music and says itself what it has on.
        let mut guard = state.lock().unwrap();
        elsewhere::follow_devices(&mut guard);
        if own_player::speaks_for_itself(&guard) && (guard.config.account_id.is_some() || spotify::rate_limited().is_some()) {
            return Ok(());
        }
    }
    let refresh_lock = state.lock().unwrap().playback_refresh_lock.clone();
    let _refresh_guard = refresh_lock.lock().await;
    clear_expired_optimistic_state(&state);
    let session = {
        let guard = state.lock().unwrap();
        guard.token.as_ref().ok_or_else(|| anyhow!("not connected to Spotify"))?;
        guard.session
    };
    // On its own, so a slow answer doesn't hold up what's playing, under this lock.
    if spotify::rate_limited().is_none() && state.lock().unwrap().config.account_id.is_none() {
        let (state, spotify_api) = (Arc::clone(&state), spotify_api.clone());
        tokio::spawn(async move {
            if let Ok(token) = current_token(&state).await {
                learn_account(&state, &spotify_api, &token, session).await;
            }
        });
    }

    // Do not collapse a request/parse failure into Spotify's real 204/no-playback
    // state. An error keeps the last confirmed snapshot and the next tick retries.
    let elsewhere::Looked { playback, coming_up, is_here, error } = elsewhere::look(&state, &spotify_api).await?;
    let looked = error.map_or(Ok(()), Err);
    let mut playback = playback.filter(|playback| !is_this_pcs_old_player(&state.lock().unwrap(), playback));
    let mut notes = Vec::new();
    let remote_volume = {
        let mut guard = state.lock().unwrap();
        // Signed out while Spotify answered: the answer was about the account that left.
        ensure_same_session(&guard, session)?;
        elsewhere::follow_devices(&mut guard);
        // Music began here while Spotify answered: the answer is from before that.
        if own_player::speaks_for_itself(&guard) {
            return looked;
        }
        guard.playback_reported_at = Some(Instant::now());
        // Its own player says what it has on.
        if is_here {
            return looked;
        }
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
        guard.plays_elsewhere = playback.as_ref().is_some_and(|playback| plays_on_another(&guard, playback));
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
        if guard.plays_elsewhere {
            let name = playback.as_ref().and_then(|playback| playback.device.as_ref()).map(|device| device.name.clone()).unwrap_or_default();
            if guard.note_played_on(&name) {
                config::save_config_background(&guard.config);
            }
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
        return looked;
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

    next_up_follows(&ui_weak, &state, &spotify_api, session, playback_for_background.clone(), coming_up);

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

    looked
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
    // sooner only makes the wait longer, so the rest waits for the next regular check. Which
    // devices there are and what they play can still be told by what the player hears.
    let heard = elsewhere::word(&state.lock().unwrap()).filter(|_| !include_library && !resume_on_local_device);
    if spotify::rate_limit_wait().is_some() && heard.is_none() {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_connection_status("Connected - refresh delayed".into());
            }
        });
        return Err(spotify::rate_limited().map_or_else(|| anyhow!("waiting, as Spotify asked"), Into::into));
    }

    // Two of these can be under way at once. An answer asked for earlier than the one already
    // shown is older, whichever comes last.
    static DEVICES_ASKED: AtomicU64 = AtomicU64::new(0);
    static DEVICES_SHOWN: AtomicU64 = AtomicU64::new(0);
    let asked = DEVICES_ASKED.fetch_add(1, Ordering::SeqCst) + 1;
    let listed = match spotify::rate_limited() {
        Some(limit) => Err(limit.into()),
        None => spotify_api.devices(&token).await,
    };
    let devices = match (listed, heard) {
        (Ok(devices), _) => devices,
        (Err(_), Some(heard)) => elsewhere::devices(&state.lock().unwrap(), &heard),
        (Err(error), None) => {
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
    let ((mut devices, local_device_id), plays_here) = {
        let guard = state.lock().unwrap();
        (guard.devices_to_pick(devices), guard.config.plays_here)
    };
    // The music may have come here while Spotify answered, and its answer is then from before.
    let music_is_here = own_player::speaks_for_itself(&state.lock().unwrap());
    if music_is_here {
        for device in &mut devices {
            device.is_active = device.id == own_device_id;
        }
    } else {
        elsewhere::name_the_active_one(&state.lock().unwrap(), &mut devices);
    }
    elsewhere::name_the_laptops(&state.lock().unwrap(), &mut devices);
    let active_device_id = if music_is_here {
        own_device_id.clone()
    } else {
        devices.iter().find(|d| d.is_active).and_then(|d| d.id.clone())
    };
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
            format!("{marker} {} ({}){volume}", d.name, d.device_type)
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
        // Nor if this computer was added to the list or taken out of it meanwhile.
        if guard.config.plays_here == plays_here && DEVICES_SHOWN.fetch_max(asked, Ordering::SeqCst) < asked {
            guard.local_device_id = local_device_id.clone();
            guard.active_device_id = active_device_id;
            guard.device_id = selected_device_id;
            guard.available_device_ids = device_ids.clone();
            guard.available_device_names = device_names;
            elsewhere::list_replaced(&mut guard);
        }
    }

    let mut liked_full_tracks: Option<Vec<FullTrack>> = None;
    // How much of Liked Songs and of the playlists there is, as far as this refresh found.
    let mut liked_loaded: Option<Loaded> = None;
    let mut playlists_found: Option<(usize, usize)> = None;
    let mut all_playlists_came = true;
    let mut asked_at_revision = 0;
    let mut library_asked_at = Instant::now();
    let (playlist_uris, playlist_track_hrefs, playlist_track_counts, liked_uris, snapshot) = if include_library {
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
                (None, None, None, None, None)
        } else {
            library_asked_at = Instant::now();
            let (playlists_asked, liked_wanted) = {
                let guard = state.lock().unwrap();
                asked_at_revision = guard.playlists_revision;
                (guard.config.library_snapshot.playlists_wanted.max(spotify::PLAYLISTS_PER_PART), songs_wanted(&guard, LIKED_SONGS_PLAYLIST_URI))
            };
            let playlists = match spotify_api.playlists(&token, 0, playlists_asked).await {
                Ok(part) => {
                    all_playlists_came = part.items.len() >= part.total;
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
            let snapshot = if let (Some(playlists), Some(liked)) = (playlists.as_ref(), liked.as_ref()) {
                Some((
                    playlists.iter().map(cached_playlist).collect::<Vec<_>>(),
                    liked
                        .iter()
                        // The rest loads again when asked for, which keeps the settings file small.
                        .take(spotify::SONGS_PER_PART)
                        .map(CachedLikedSong::of)
                        .collect::<Vec<_>>(),
                    config::now_epoch(),
                ))
            } else {
                None
            };
            (playlist_uris, playlist_track_hrefs, playlist_track_counts, liked_uris, snapshot)
        }
    } else {
        (None, None, None, None, None)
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
    let looked = if resume_on_local_device {
        // Music may be started here if nothing plays, so Spotify itself has to say that.
        elsewhere::ask(&state, &spotify_api).await.map(elsewhere::Looked::at)
    } else {
        elsewhere::look(&state, &spotify_api).await
    };
    let (playback, playback_refresh_error) = match looked {
        Ok(looked) => {
            let playback = looked.playback.filter(|playback| !is_this_pcs_old_player(&state.lock().unwrap(), playback));
            next_up_follows(&ui_weak, &state, &spotify_api, session, playback.clone(), looked.coming_up);
            (playback, None)
        }
        Err(error) => (None, Some(error.to_string())),
    };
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
                        let (mut playlist_uris, mut playlist_track_hrefs, mut playlist_track_counts) = (playlist_uris, playlist_track_hrefs, playlist_track_counts);
                        let mut playlist_snapshot = playlist_snapshot;
                        // Only the first few hundred were asked for. The one that is open can have
                        // been moved past them by another, which isn't being gone.
                        let open = guard.selected_playlist_uri.clone();
                        if !all_playlists_came && !playlist_uris.contains(&open) {
                            if let Some(at) = guard.playlist_uris.iter().position(|uri| *uri == open) {
                                let known = guard.config.library_snapshot.playlists.get(at).cloned();
                                if let (Some(known), Some(href)) = (known, guard.playlist_track_hrefs.get(at).cloned()) {
                                    playlist_uris.push(open);
                                    playlist_track_hrefs.push(href);
                                    playlist_track_counts.push(known.track_count);
                                    playlist_snapshot.push(known);
                                }
                            }
                        }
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
                if liked_uris.is_some() {
                    hearts::list_came(&mut guard, library_asked_at);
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
                if liked_uris.is_some() {
                    refresh_liked_songs(&ui, &state);
                    show_more_to_load(&ui, &state);
                }
            }
            let is_of_now = DEVICES_SHOWN.load(Ordering::SeqCst) == asked && state.lock().unwrap().config.plays_here == plays_here;
            let should_update_devices = is_of_now && {
                let mut guard = state.lock().unwrap();
                guard.shown_devices = shown_devices;
                if guard.last_device_display.as_ref() != Some(&device_display_strings) {
                    guard.last_device_display = Some(device_display_strings.clone());
                    true
                } else {
                    false
                }
            };
            if should_update_devices {
                apply_device_rows(&ui, &ordered_devices, &device_name);
            }
            let (device_ready, plays_here) = {
                let guard = state.lock().unwrap();
                (guard.local_device_id.is_some(), guard.config.plays_here)
            };
            let status = if ui.get_no_premium() { "No Spotify Premium" } else if !plays_here { "Music plays on other devices only" } else if device_ready { "Local player ready" } else { "Waiting for local player" };
            ui.set_player_status(status.into());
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
        warm_queue_art_and_repaint(warm_ui_weak, warm_state).await;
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
    let songs = songs_text(count);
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
/// which takes about half a millisecond, or a few when Windows has to fetch it from the disk.
fn read_playlist_cover(path: &std::path::Path, size: u32) -> Option<image::RgbaImage> {
    let small_copy = path.with_file_name(format!(
        "{}.sidebar-{size}.png",
        path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default()
    ));
    let saved = std::fs::read(&small_copy)
        .ok()
        .and_then(|bytes| image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).ok())
        .map(|decoded| decoded.into_rgba8())
        .filter(|rgba| rgba.width() == size && rgba.height() == size);
    saved.or_else(|| {
        let decoded = image::load_from_memory(&std::fs::read(path).ok()?).ok()?;
        // Same crop as the `image-fit: cover` these are drawn with.
        let rgba = decoded.resize_to_fill(size, size, image::imageops::FilterType::Triangle).into_rgba8();
        save_small_cover(small_copy, rgba.clone());
        Some(rgba)
    })
}

/// Reads several playlist covers at once. Most of the time goes on waiting for the disk.
fn read_playlist_covers(mut paths: Vec<PathBuf>, size: u32) -> Vec<(PathBuf, Option<image::RgbaImage>)> {
    const AT_ONCE: usize = 4;
    paths.sort();
    paths.dedup();
    let share = paths.len().div_ceil(AT_ONCE).max(1);
    std::thread::scope(|scope| {
        let readers = paths
            .chunks(share)
            .map(|paths| scope.spawn(move || paths.iter().map(|path| (path.clone(), read_playlist_cover(path, size))).collect::<Vec<_>>()))
            .collect::<Vec<_>>();
        readers.into_iter().flat_map(|reader| reader.join().unwrap_or_default()).collect()
    })
}

fn keep_playlist_covers(read: Vec<(PathBuf, Option<image::RgbaImage>)>) {
    for (path, rgba) in read {
        let cover = match rgba {
            Some(rgba) => slint::Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height())),
            None => load_image_from_path(&path),
        };
        PLAYLIST_COVERS.with(|cached| cached.borrow_mut().insert(path, cover));
    }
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
        let image = load_icon("spotlight-mark.svg");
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

/// One of the app's own icons. They're part of the program, through app.slint. Each used to be
/// written to the settings folder and read back from there, which took the first start after
/// the computer was turned on a quarter of a second.
fn load_icon(name: &str) -> slint::Image {
    STATIC_ICON_IMAGES.with(|icons| icons.borrow().get(name).cloned().unwrap_or_default())
}

/// Has the icons at hand for `load_icon`, from then on.
fn keep_icons(ui: &AppWindow) {
    STATIC_ICON_IMAGES.with(|icons| {
        let mut icons = icons.borrow_mut();
        icons.extend(Drawings::get(ui).get_all().iter().map(|drawing| (drawing.name.to_string(), drawing.picture)));
    });
}

/// Whether music another device can't be told about, because of `error`, is taken over by this
/// PC. That's for whoever sits at it. Another app may press from another room, and its music
/// would begin in an empty one, maybe while the phone plays on. `not_here` for one of those, and
/// where no music plays on this computer at all.
fn may_carry_on_here(error: &anyhow::Error, not_here: bool) -> bool {
    !not_here && error.is::<spotify::RateLimitError>()
}

/// Plays or pauses, whichever was asked for, on whatever holds the music. It's asked for by
/// name, not as "the other one": Spotify's word on what's playing lags, so a toggle could pause
/// a song that had only just started when play was pressed.
async fn set_playing(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    want_playing: bool,
    // `AppState::wanted` as it was pressed.
    wanted: u64,
) -> Result<()> {
    let (use_local, device, local, own_id, has_bar_song, from_afar, plays_here) = {
        let guard = state.lock().unwrap();
        let from_afar = guard.from_afar == Some(wanted);
        let own_id = guard.playback_engine.as_ref().map(|engine| engine.session().device_id().to_string());
        (guard.local_is_active(), guard.device_id.clone(), guard.local_device_id.clone(), own_id, guard.current_track_uri.is_some(), from_afar, guard.config.plays_here)
    };
    if use_local {
        let action = if want_playing { LocalPlayerAction::Play } else { LocalPlayerAction::Pause };
        return run_local_player_action_with_recovery(state, ui_weak, spotify_api, action).await;
    }
    let asked = match spotify::rate_limited() {
        Some(limit) => Err(limit.into()),
        None => {
            let token = current_token(&state).await?;
            spotify_api.current_playback(&token).await.map(|playback| (token, playback))
        }
    };
    // Pressed again while Spotify was asked: that press does what is wanted now.
    if state.lock().unwrap().wanted != wanted {
        return Ok(());
    }
    let (token, playback) = match asked {
        // Spotify won't say what holds the music, nor pass anything on to another device, maybe
        // for hours. This PC's own player needs neither, so the song carries on here.
        Err(error) if want_playing && has_bar_song && may_carry_on_here(&error, from_afar || !plays_here) => {
            file_log("Play: Spotify has asked Spotlight to wait, so the song in the player bar plays on this computer");
            let _ = slint::invoke_from_event_loop(move || {
                if state.lock().unwrap().wanted == wanted {
                    carry_on_here(&ui_weak, &state, PickUp::WhereItWas);
                }
            });
            return Ok(());
        }
        other => other?,
    };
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
        return play_current_here(ui_weak, state, spotify_api, Some(holder), paused_at, &failure, wanted).await;
    }
    if plays_here && (!held_here || state.lock().unwrap().not_for_here) {
        may_begin_here_instead(&state, wanted, NO_DEVICE_HAS_IT.into())?;
    }
    // Nothing else holds the music, so it plays here. This PC's player isn't the active
    // device, so it has to be told what to play: it can't resume what it doesn't hold.
    if has_bar_song {
        file_log("Play: nothing else holds the music, so the song in the player bar starts here");
        return play_current_here(ui_weak, state, spotify_api, None, paused_at, &anyhow!("no device holds the music"), wanted).await;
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
        Err(_) => Err(anyhow!("it {NO_ANSWER_IN_TIME}")),
    }
}

const NO_ANSWER_IN_TIME: &str = "didn't answer in time";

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
        let had_some_last = || (!guard.config.plays_here).then(|| guard.last_device_there()).flatten().map(|(id, _)| id);
        (
            guard.token.clone(),
            guard.device_id.clone().or_else(had_some_last),
            guard.selected_playlist_uri.clone(),
            queue_tracks,
            first_track,
        )
    };

    let token = token.ok_or_else(|| anyhow!("not connected"))?;
    let plays_here = state.lock().unwrap().config.plays_here;
    let device_id = device_id.ok_or_else(|| anyhow!(if plays_here { "no local Spotify device ready" } else { NOT_PLAYED_HERE }))?;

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

/// The bar shows its song as playing again, with the time standing still until it's heard, as
/// it did before another device was picked. Without this it couldn't be paused meanwhile.
fn show_on_its_way_here(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, wanted: u64) {
    {
        let mut guard = state.lock().unwrap();
        if guard.wanted != wanted || guard.current_track_uri.is_none() {
            return;
        }
        let (at, duration_ms) = (guard.playback_clock.displayed_progress_ms(), guard.playback_clock.duration_ms);
        guard.playback_clock.on_its_way(at, duration_ms, HOLD_THE_TIME_HERE);
    }
    let (ui_weak, state) = (ui_weak.clone(), Arc::clone(state));
    let _ = slint::invoke_from_event_loop(move || {
        // Pause may have been pressed by now.
        let still_so = {
            let guard = state.lock().unwrap();
            guard.wanted == wanted && guard.playback_clock.is_playing
        };
        if let Some(ui) = ui_weak.upgrade().filter(|_| still_so) {
            ui.set_is_playing(true);
        }
    });
}

/// A device was picked while music asked for a moment before hadn't been heard yet: that device
/// is asked for it. Moving the music there instead, as when it plays, moves what Spotify knows
/// of, which may still be what played before.
async fn start_on_picked_device(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    token: TokenStore,
    mut device_id: String,
    is_local_device: bool,
    // With `AppState::wanted` as the device was picked.
    (start, wanted): (Start, u64),
) -> Result<String> {
    if is_local_device {
        file_log("Device picked: this computer, asked for the music that hadn't begun yet");
        show_on_its_way_here(&ui_weak, &state, wanted);
        start_here(ui_weak, Arc::clone(&state), &start, wanted).await?;
        begin_fast_playback_refresh(&state, Duration::from_secs(4));
        let own = state.lock().unwrap().own_device_id();
        return Ok(own.unwrap_or(device_id));
    }
    file_log(&format!("Device picked: {}, asked for the music that hadn't begun yet", device_label(&state, &device_id)));
    // This PC's player is done with the music before the other device is asked for it. Spotify's
    // word of what was on here could reach that device after it had begun, and it then stopped.
    let (before, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(3), spotify_api.current_playback(&token)),
        let_go_here(&state, wanted),
    );
    // What was on, if Spotify said so in time.
    let before = before.ok().and_then(Result::ok);
    if state.lock().unwrap().wanted != wanted {
        file_log("Device picked: something else was pressed meanwhile, so it isn't asked");
        return Ok(device_id);
    }
    // The id it answers to, and when it was last asked.
    let (answers_to, sent) = (Mutex::new(device_id), Mutex::new(Instant::now()));
    let still_wanted = || state.lock().unwrap().wanted == wanted;
    let not_moved_to = {
        let guard = state.lock().unwrap();
        let sent_to = guard.asked_for.as_ref().filter(|asked| asked.wanted == wanted).map(|asked| asked.sent_to.clone());
        let this_pc = [guard.own_device_id(), guard.local_device_id.clone(), Some(guard.config.device_name.clone())];
        sent_to.unwrap_or_default().into_iter().chain(this_pc.into_iter().flatten()).collect::<Vec<_>>()
    };
    let taken = {
        let (state, spotify_api, token, start, answers_to, sent) = (&state, &spotify_api, &token, &start, &answers_to, &sent);
        let (before, not_moved_to) = (before.as_ref().map(Option::as_ref), &not_moved_to);
        let ask = || async move {
            let device_id = answers_to.lock().unwrap().clone();
            *sent.lock().unwrap() = Instant::now();
            state.lock().unwrap().is_sent_to(&device_id, wanted);
            let still_wanted = || state.lock().unwrap().wanted == wanted;
            let (now, taken) =
                on_device_once_ready(state, spotify_api, token, &device_id, READY_WITHIN, still_wanted, |id| start_on_ready_device(spotify_api, token, start, id)).await;
            *answers_to.lock().unwrap() = now;
            taken
        };
        let look = |look_after| async move {
            let (device_id, at) = (answers_to.lock().unwrap().clone(), *sent.lock().unwrap());
            let sent = SentMusic { device_id: &device_id, at, before, asked: Some(start), not_moved_to };
            remote_start(spotify_api, token, sent, look_after).await
        };
        ask_until_it_plays(ask, look, still_wanted).await
    };
    device_id = answers_to.into_inner().unwrap();
    match &taken {
        // It has closed or gone to sleep, so the music plays here, as when music is started on
        // a device that doesn't answer.
        Err(error) if device_may_be_gone(error) && state.lock().unwrap().wanted == wanted => {
            let there = |playback: &PlaybackState| playback.device.as_ref().and_then(|device| device.id.as_deref()) == Some(device_id.as_str());
            let had_on = before.map(|playback| playback.filter(there).and_then(|playback| playback.item).map(|track| track.uri));
            let name = forget_unanswered_device(&state, &device_id, had_on);
            may_begin_here_after(&state, wanted, &name)?;
            file_log(&format!("Device picked: {name} didn't answer ({error}), so it starts on this computer"));
            show_on_its_way_here(&ui_weak, &state, wanted);
            if start_here(ui_weak.clone(), Arc::clone(&state), &start, wanted).await? {
                tell_playing_here(ui_weak, name, error.to_string());
            }
            let own = state.lock().unwrap().own_device_id();
            return Ok(own.unwrap_or(device_id));
        }
        _ => {}
    }
    let still_wanted = {
        let mut guard = state.lock().unwrap();
        guard.no_longer_asked_for(wanted);
        guard.wanted == wanted
    };
    // Pause or other music pressed while the device was getting ready ended the asking, which is
    // no fault of the device's.
    if !still_wanted {
        return Ok(device_id);
    }
    match taken? {
        RemoteStart::Elsewhere => file_log("Device picked: the music was moved on to another device meanwhile, so it's left there"),
        how => {
            if how == RemoteStart::HasIt {
                file_log("Device picked: it took the music but doesn't play it");
                tell_it_waits_there(ui_weak, device_name(&state, &device_id));
            }
            if let Some(modes) = start.modes() {
                apply_play_modes(&state, &spotify_api, modes).await;
            }
        }
    }
    begin_fast_playback_refresh(&state, Duration::from_secs(4));
    Ok(device_id)
}

async fn switch_playback_device(
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    spotify_api: spotify::SpotifyApi,
    token: TokenStore,
    mut device_id: String,
    is_local_device: bool,
) -> Result<String> {
    let this_move = DeviceMove::starting(&state);
    let wanted = state.lock().unwrap().wanted;
    // Whether this PC plays the music as the device is picked. It stops being the player part
    // way through the move.
    let played_here = state.lock().unwrap().local_is_active();
    // Whether the music is still what this pick is to move.
    let still_to_move = || this_move.is_the_last_pick(&state) && !this_move.other_music_started(&state);
    let picked_id = device_id.clone();
    // The music plays on where it is until the device takes it, and can get to the next song in
    // that time, so it's noted again before each try. The first time Spotify's word will do.
    let noted = Mutex::new(None);
    let hand_over = async |note_at_once: bool| {
        let mut to_note = note_at_once;
        let (answers_to, moved) = on_device_once_ready(&state, &spotify_api, &token, &picked_id, READY_WITHIN, still_to_move, |id| {
            if std::mem::replace(&mut to_note, true) {
                *noted.lock().unwrap() = Moving::in_the_bar(&state, played_here);
            }
            let (spotify_api, token) = (&spotify_api, &token);
            async move { or_done_late(spotify_api.transfer(token, &id, false).await, music_is_on(spotify_api, token, &id)).await }
        })
        .await;
        if moved.is_ok() {
            file_log(&format!("Device picked: it has the music, {} ms after the click", this_move.picked_at.elapsed().as_millis()));
        }
        (answers_to, moved)
    };
    // What plays and what follows it, as Spotify has them now. The songs coming up are what
    // has to arrive on the other device too.
    let as_reported = async || tokio::join!(spotify_api.current_playback(&token), spotify_api.queue(&token));
    // Music this PC plays leaves at once: its own player says how things stand with it, and
    // Spotify's word is only for a device that then doesn't carry on by itself.
    let ((playback_before, queue_before), handed_over) = if played_here && !is_local_device {
        let (reported, handed_over) = tokio::join!(as_reported(), hand_over(true));
        (reported, Some(handed_over))
    } else {
        (as_reported().await, None)
    };
    // This PC can take the music without Spotify's word on it, from what the player bar shows.
    let playback_before = match playback_before {
        Err(error) if is_local_device => {
            file_log(&format!("Device picked: Spotify didn't say what plays ({error})"));
            return bar_song_to_this_player(ui_weak, state, device_id, None, wanted).await;
        }
        Err(_) if handed_over.is_some() => None,
        other => other?,
    };
    let reported = playback_before.as_ref().and_then(|playback| Moving::reported(&state, playback, queue_before.ok(), played_here));
    let mut moving = Moving::by_both(noted.lock().unwrap().take(), reported);
    file_log(&format!(
        "Device picked: {} (music was {}, {} coming up)",
        if is_local_device { "this computer".to_string() } else { device_label(&state, &device_id) },
        if moving.as_ref().is_some_and(|music| music.playing) { "playing" } else { "not playing" },
        moving.as_ref().and_then(|music| music.list.as_ref()).map_or(0, |list| list.uris.len().saturating_sub(1)),
    ));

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

    // The questions to Spotify can take longer than those of a device picked after this one,
    // and the music would then end up here after all.
    if !this_move.is_the_last_pick(&state) {
        return Ok(device_id);
    }
    // Music started since the pick goes to the picked device by itself. Moving what played
    // before there as well would put that in its place.
    if this_move.other_music_started(&state) {
        file_log("Device picked: other music was started meanwhile, so that goes there instead");
        return Ok(handed_over.map_or(device_id, |(answers_to, _)| answers_to));
    }
    let mut moved;
    if is_local_device {
        moved = spotify_api.transfer(&token, &device_id, false).await;
        // A player started a moment ago can take a few seconds to be known to Spotify.
        for _ in 0..6 {
            // Not once another device has been picked instead.
            let still_wanted = still_to_move();
            if !moved.as_ref().is_err_and(device_is_gone) || !still_wanted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(600)).await;
            moved = spotify_api.transfer(&token, &device_id, false).await;
        }
        // Spotify couldn't hand the music over: there was none to hand, its own fault, or
        // this PC's player isn't known to it yet. The player is given the song directly.
        if let Err(error) = &moved {
            // Music started here meanwhile has begun, and the bar's song would take its place.
            if this_move.other_music_started(&state) {
                return Ok(device_id);
            }
            if this_move.is_the_last_pick(&state) {
                file_log(&format!("Device picked: Spotify didn't move the music here ({error})"));
                let playing = moving.is_some_and(|music| music.playing);
                return bar_song_to_this_player(ui_weak, state, device_id, Some(playing), wanted).await;
            }
        }
    } else {
        (device_id, moved) = match handed_over {
            Some(handed_over) => handed_over,
            None => {
                let handed_over = hand_over(false).await;
                moving = Moving::by_both(noted.lock().unwrap().take(), moving);
                handed_over
            }
        };
        if moved.is_err() && this_move.other_music_started(&state) {
            return Ok(device_id);
        }
    }
    moved?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Pause pressed, other music started or another device picked while the music was on its
    // way: it is then no longer this pick's to start.
    if let Some(music) = moving.filter(|music| music.playing && this_move.nothing_pressed_since(&state)) {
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
                let list = if this_move.queue_changed_since(&state) { moving_list(&state, &music.song, None, played_here) } else { music.list };
                match &list {
                    Some(list) => {
                        file_log(&format!("Device picked: it didn't carry on by itself, so it's sent the song and the {} after it", list.uris.len() - 1));
                        spotify_api.play_tracks_at(&token, &device_id, &list.uris, music.position_ms).await?;
                    }
                    None => start_current_visible_tracks(Arc::clone(&state), spotify_api.clone()).await?,
                }
            }
        } else if let Some(list) = music.list.filter(|list| !list.from_a_playlist && list.uris.len() > 1) {
            // A playlist or album the device asks Spotify for itself. A plain list of songs
            // has to come over whole, which is checked once the music has settled there. It
            // isn't waited for: the device shows as picked meanwhile.
            tokio::spawn(keep_list_after_switch(Arc::clone(&state), spotify_api.clone(), device_id.clone(), list, this_move));
        }
    }

    begin_fast_playback_refresh(&state, Duration::from_secs(4));
    Ok(device_id)
}

/// How what was asked of a device went. One that took too long to answer can have done it all the
/// same, and asking again would do it twice, so then `done` says.
async fn or_done_late(answer: Result<()>, done: impl std::future::Future<Output = bool>) -> Result<()> {
    if answer.as_ref().is_err_and(took_too_long) && done.await {
        return Ok(());
    }
    answer
}

/// What Spotify says plays on `device_id`, if that's where the music is.
async fn playing_on(spotify_api: &spotify::SpotifyApi, token: &TokenStore, device_id: &str) -> Option<PlaybackState> {
    let playback = tokio::time::timeout(Duration::from_secs(3), spotify_api.current_playback(token)).await.ok()?.ok()??;
    (playback.device.as_ref()?.id.as_deref()? == device_id).then_some(playback)
}

async fn music_is_on(spotify_api: &spotify::SpotifyApi, token: &TokenStore, device_id: &str) -> bool {
    playing_on(spotify_api, token, device_id).await.is_some()
}

/// Starts music on a device that may not be ready for it yet.
async fn start_on_ready_device(spotify_api: &spotify::SpotifyApi, token: &TokenStore, start: &Start, device_id: String) -> Result<()> {
    let sent = Instant::now();
    let answer = within(REMOTE_COMMAND_LIMIT, start.on_device(spotify_api, token, &device_id)).await;
    or_done_late(answer, async {
        playing_on(spotify_api, token, &device_id).await.is_some_and(|now| begun_since(start, &now, sent.elapsed()))
    })
    .await
}

/// Whether `now`, what a device plays, is `start`, sent to it `ago`.
fn begun_since(start: &Start, now: &PlaybackState, ago: Duration) -> bool {
    let song = now.item.as_ref().map(|track| track.uri.as_str()).unwrap_or_default();
    let just_begun = i64::from(now.progress_ms.unwrap_or(0)) <= ago.as_millis() as i64 + 1_500;
    now.is_playing && (start.begins_with(song) || just_begun)
}

/// How long a picked device is given to get ready. A phone's app that was just opened needs a
/// few seconds to reach Spotify.
const READY_WITHIN: Duration = Duration::from_secs(10);

/// Asks `device_id` for something, and again until it's ready: see `ask_until_ready`.
async fn on_device_once_ready<A: std::future::Future<Output = Result<()>>>(
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    token: &TokenStore,
    device_id: &str,
    give_up_after: Duration,
    still_wanted: impl Fn() -> bool,
    ask: impl FnMut(String) -> A,
) -> (String, Result<()>) {
    let device = DeviceByName::of(&state.lock().unwrap(), device_id);
    let look_again = |refused: String| {
        let device = &device;
        async move {
            let devices = tokio::time::timeout(Duration::from_secs(3), spotify_api.devices(token)).await.ok()?.ok()?;
            let now = device.as_ref()?.id_in(&devices, &refused)?;
            if now != refused {
                state.lock().unwrap().goes_by_another_id(&refused, &now);
                file_log(&format!("{} goes by another id now", device_label(state, &now)));
            }
            Some(now)
        }
    };
    ask_until_ready(device_id.to_string(), Duration::from_millis(500), give_up_after, still_wanted, ask, look_again).await
}

/// Asks a device for something (`ask`, with the id it goes by), and again while Spotify says it
/// isn't there, for as long as it's wanted and up to `give_up_after`. Gives the id asked last
/// and how that went.
///
/// `look_again` says what id Spotify lists the device under after it refused one. An app can
/// take a new id each time it's opened, as Spotlight on a phone does, and is then ready under
/// that one at once. The first move to a phone whose app had been restarted always failed.
async fn ask_until_ready<A, L>(
    mut device_id: String,
    mut wait: Duration,
    give_up_after: Duration,
    still_wanted: impl Fn() -> bool,
    mut ask: impl FnMut(String) -> A,
    look_again: impl Fn(String) -> L,
) -> (String, Result<()>)
where
    A: std::future::Future<Output = Result<()>>,
    L: std::future::Future<Output = Option<String>>,
{
    let began = Instant::now();
    let mut refused = Vec::new();
    loop {
        let answer = ask(device_id.clone()).await;
        if !answer.as_ref().is_err_and(device_is_gone) || !still_wanted() {
            return (device_id, answer);
        }
        refused.push(device_id.clone());
        if let Some(now) = look_again(device_id.clone()).await {
            device_id = now;
        }
        if refused.contains(&device_id) {
            if began.elapsed() + wait > give_up_after {
                return (device_id, answer);
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 3 / 2).min(Duration::from_secs(2));
        }
        if !still_wanted() {
            return (device_id, answer);
        }
    }
}

/// A device as the list had it, to know it again by when it goes by another id.
struct DeviceByName {
    name: String,
    /// Other devices of the same name that were in the list with it.
    namesakes: Vec<String>,
}

impl DeviceByName {
    fn of(guard: &AppState, device_id: &str) -> Option<Self> {
        let listed = || guard.available_device_ids.iter().zip(&guard.available_device_names).chain(guard.shown_devices.iter().map(|(id, name)| (id, name)));
        let name = listed().find(|(id, _)| *id == device_id)?.1.clone();
        // Those in the list it was picked from. A newer list can have it under both ids.
        let namesakes = guard.shown_devices.iter().filter(|(id, other)| *other == name && id != device_id).map(|(id, _)| id.clone()).collect();
        Some(Self { name, namesakes })
    }

    /// The id this device has among `devices`, after it didn't answer to `refused`: one that
    /// wasn't there before, or the same as long as it's listed.
    fn id_in(&self, devices: &[Device], refused: &str) -> Option<String> {
        let ids = || devices.iter().filter(|device| device.name == self.name).filter_map(|device| device.id.as_ref());
        let new = ids().find(|id| *id != refused && !self.namesakes.contains(id));
        new.or_else(|| ids().find(|id| *id == refused)).cloned()
    }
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
    // `AppState::wanted` as the device was picked.
    wanted: u64,
) -> Result<String> {
    if !local_player_is_running(&state) {
        clear_local_playback_engine(&state);
        ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await?;
    }
    let device_id = state.lock().unwrap().own_device_id().unwrap_or(device_id);
    let playing = playing.unwrap_or_else(|| state.lock().unwrap().playback_clock.is_playing);
    let Some(as_left) = bar_song_as_left(&state, playing) else {
        file_log("Device picked: nothing to move, so music starts on this computer from now on");
        return Ok(device_id);
    };
    file_log(&format!(
        "Device picked: this computer's player is given the song and what follows it, {}",
        if playing { "playing" } else { "paused" },
    ));
    if playing {
        // Asked again should it stay silent, as any music started here is.
        start_here(ui_weak, Arc::clone(&state), &as_left, wanted).await?;
    } else {
        run_local_player_command(Arc::clone(&state), |engine| as_left.here(engine))?;
    }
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
        spotify::woke();
        let playing_here = {
            let mut guard = state.lock().unwrap();
            let playing_here = guard.local_playing && guard.local_is_active();
            guard.playback_reported_at = None;
            guard.elsewhere.starts_anew();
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
                Some(asked) => ask_this_player_again(ui_weak.clone(), Arc::clone(&state), asked, "the computer had just woken").await,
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
                            // Only an upgrade helps, and a press of play notices one.
                            Err(error) if error.is::<premium::NoPremium>() => break,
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

    /// Whether no other device was picked since.
    fn is_the_last_pick(&self, state: &Arc<StateMutex<AppState>>) -> bool {
        state.lock().unwrap().device_switch_generation == self.switch_generation
    }

    /// Whether music of its own was started since, in place of what this pick was to move.
    fn other_music_started(&self, state: &Arc<StateMutex<AppState>>) -> bool {
        state.lock().unwrap().track_start_generation != self.start_generation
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

/// The song playing when a device is picked.
struct MovingSong {
    uri: String,
    shuffled: bool,
    /// See `MovingList::from_a_playlist`.
    from_a_playlist: bool,
}

impl MovingSong {
    /// By Spotify's word.
    fn reported(playback: &PlaybackState) -> Option<Self> {
        Some(Self {
            uri: playback.item.as_ref()?.uri.clone(),
            shuffled: playback.shuffle_state,
            from_a_playlist: spotify_has_the_list(playback.context.as_ref().and_then(|context| context.uri.as_deref())),
        })
    }

    /// As the player bar has it, which doesn't say whether it's a playlist.
    fn here(state: &Arc<StateMutex<AppState>>) -> Option<Self> {
        let guard = state.lock().unwrap();
        Some(Self { uri: guard.current_track_uri.clone()?, shuffled: guard.left_off_modes.0, from_a_playlist: true })
    }
}

/// The music a picked device is to take, as it stood just before.
struct Moving {
    song: MovingSong,
    list: Option<MovingList>,
    position_ms: i32,
    playing: bool,
}

impl Moving {
    fn in_the_bar(state: &Arc<StateMutex<AppState>>, played_here: bool) -> Option<Self> {
        let song = MovingSong::here(state)?;
        let list = moving_list(state, &song, None, played_here);
        let guard = state.lock().unwrap();
        let clock = &guard.playback_clock;
        Some(Self { song, list, position_ms: clock.displayed_progress_ms(), playing: clock.is_playing })
    }

    fn reported(state: &Arc<StateMutex<AppState>>, playback: &PlaybackState, queue: Option<QueueResponse>, played_here: bool) -> Option<Self> {
        let song = MovingSong::reported(playback)?;
        let list = moving_list(state, &song, queue, played_here);
        Some(Self { song, list, position_ms: playback.progress_ms.unwrap_or_default().max(0), playing: playback.is_playing })
    }

    /// The bar is newer. Spotify says whether it's a playlist, and what follows the song when
    /// the bar doesn't have that.
    fn by_both(in_the_bar: Option<Self>, reported: Option<Self>) -> Option<Self> {
        let (mut music, reported) = match (in_the_bar, reported) {
            (Some(music), Some(reported)) => (music, reported),
            (in_the_bar, reported) => return in_the_bar.or(reported),
        };
        music.song.from_a_playlist = reported.song.from_a_playlist;
        let follows = music.list.as_ref().is_some_and(|list| list.uris.len() > 1);
        if !follows && music.song.uri == reported.song.uri {
            music.list = reported.list;
        } else if let Some(list) = music.list.as_mut() {
            list.from_a_playlist = reported.song.from_a_playlist;
        }
        Some(music)
    }
}

/// `song` and what follows it. `played_here` is whether this PC's own player had the music when
/// the device was picked.
fn moving_list(state: &Arc<StateMutex<AppState>>, song: &MovingSong, queue: Option<QueueResponse>, played_here: bool) -> Option<MovingList> {
    let MovingSong { uri: song, shuffled, from_a_playlist } = song;
    let (song, from_a_playlist) = (song.clone(), *from_a_playlist);
    let reported = queue
        .filter(|queue| queue.currently_playing.as_ref().is_some_and(|playing| playing.uri == song))
        .map(|queue| queue.queue);
    let on_screen = current_queue_tracks(state);
    let guard = state.lock().unwrap();
    // The queue on screen, if it is of this song.
    let on_screen = (guard.current_track_uri.as_deref() == Some(song.as_str())).then_some(on_screen);
    // This PC's own player knows better than Spotify what followed the song in it.
    let said_here = played_here && guard.rows_from_own_player && !guard.queue_override_active && guard.spotify_queue_current_uri.as_deref() == Some(song.as_str());
    let just_edited = said_here || guard.queue_override_active && guard.queue_edited_at.is_some_and(|at| at.elapsed() < QUEUE_EDIT_SETTLE);
    let held = match &guard.spotify_queue_tracks {
        _ if guard.queue_override_active => guard.queue_override_tracks.as_slice(),
        Some(rows) if said_here => rows.as_slice(),
        _ => &[],
    };
    let playlist = list_as_played(&guard);
    let shown = songs_shown_coming_up(reported, on_screen, just_edited);
    // Where the list held ended before it was changed by hand, if it was. Only this PC's own
    // player takes such changes: on another device they are on screen and no more.
    let held_ended_with = guard
        .queue_edit
        .as_ref()
        .filter(|edit| played_here && edit.left_these(&track_uris(held)))
        .map(|edit| edit.ended_with.as_str());
    let upcoming = with_the_songs_behind(&song, shown, held, playlist, *shuffled, held_ended_with);
    let mut uris = vec![song];
    uris.extend(upcoming.into_iter().map(|track| track.uri));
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
        let (wanted, song) = (guard.wanted, guard.current_track_uri.clone().unwrap_or_default());
        let starting = guard.starting_here.as_mut().filter(|starting| starting.wanted == wanted);
        let is_starting = starting.is_some();
        if let Some(starting) = starting {
            starting.seek_to = Some((song, position_ms));
        }
        // Not playing yet: it starts from there.
        if let Some(parked) = guard.parked.as_mut() {
            parked.position_ms = position_ms;
            return Ok(());
        }
        if is_starting {
            return Ok(());
        }
        (
            guard.local_is_active(),
            guard.active_device_id.clone().or_else(|| guard.device_id.clone()),
        )
    };
    // Paused on another device that can't be told: it's kept here, and play starts from there.
    if !use_local && spotify::rate_limited().is_some() && !state.lock().unwrap().playback_clock.is_playing {
        if let Some(left_off) = left_off_now(&state) {
            state.lock().unwrap().parked = Some(left_off::LeftOff { position_ms, ..left_off });
            return Ok(());
        }
    }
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
    state.lock().unwrap().own_player_runs()
}

/// The settings a player is made with and keeps for as long as it runs: its quality, whether it
/// evens out the volume, who may set that, Autoplay, how many GB of songs it saves, and whether
/// it plays music at all.
type MadeWith = (String, bool, String, bool, u32, bool);

fn made_with(config: &AppConfig) -> MadeWith {
    (config.audio_quality.clone(), config.normalize_volume, config.volume_from.clone(), config.similar_songs, config.song_cache_gb, config.plays_here)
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
    let (was_active, was_playing) = {
        let guard = state.lock().unwrap();
        (guard.local_is_active() && guard.parked.is_none(), guard.playback_clock.is_playing)
    };
    let plays_here = state.lock().unwrap().config.plays_here;
    let as_left = bar_song_as_left(&state, was_playing).filter(|_| was_active && plays_here);
    let wanted = state.lock().unwrap().wanted;
    clear_local_playback_engine(&state);
    ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await?;

    // The new player is told directly, playing or paused as the old one was. This used to
    // wait for Spotify to list the new player, up to ten seconds of silence, and then went
    // through Spotify, which began playing a paused song for a moment before pausing it.
    let Some(as_left) = as_left else { return Ok(()) };
    if was_playing {
        // Asked again should it stay silent, as any music started here is.
        return start_here(ui_weak, state, &as_left, wanted).await.map(|_| ());
    }
    run_local_player_command(state, |engine| as_left.here(engine))
}

fn clear_local_playback_engine(state: &Arc<StateMutex<AppState>>) {
    let mut guard = state.lock().unwrap();
    let old_local_device_id = guard.local_device_id.clone();
    if let Some(engine) = guard.playback_engine.take() {
        engine.shutdown();
        guard.old_player_went_at = Instant::now();
    }
    guard.local_connect_active = false;
    guard.playback_engine_generation = guard.playback_engine_generation.wrapping_add(1);
    guard.held_up = None;
    guard.elsewhere.starts_anew();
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

/// Has this PC's player signed in to in the browser. A sign-in nobody finishes ends by itself:
/// it held up every song played on this PC after it, until Spotlight was closed. Errs without
/// opening the browser if the account of `session` has signed out.
async fn sign_in_for_player(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, client_id: &str, session: u64) -> Result<TokenStore> {
    const WITHIN: Duration = Duration::from_secs(10 * 60);
    let music_waits = {
        let mut guard = state.lock().unwrap();
        ensure_same_session(&guard, session)?;
        guard.signing_in_player = true;
        guard.on_its_way_here().is_some()
    };
    {
        let ui_weak = ui_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade().filter(|ui| ui.get_connect_stage() == "checking") {
                ui.set_connect_stage("player".into());
            }
        });
    }
    if music_waits {
        let ui_weak = ui_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                show_toast(&ui, "Sign in to Spotify in your browser, and the music starts here.", false);
            }
        });
    }
    let unfinished = tokio::spawn(async {
        tokio::time::sleep(WITHIN).await;
        auth::give_up_player_sign_in();
    });
    let token = auth::login_for_local_playback(client_id).await;
    unfinished.abort();
    let mut guard = state.lock().unwrap();
    guard.signing_in_player = false;
    // Signing out ended it: that it wasn't finished is no news then.
    ensure_same_session(&guard, session)?;
    token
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
    premium: tokio::sync::watch::Receiver<Option<bool>>,
    state: Arc<StateMutex<AppState>>,
    ui_weak: slint::Weak<AppWindow>,
    engine_generation: u64,
) {
    tokio::spawn(async move {
        // An error only means the player went without saying so; it has stopped all the same.
        let _ = finished.await;
        if *premium.borrow() == Some(false) {
            return; // It would stop at once again. `premium::follow` says so.
        }
        // The session as it is now: Reconnect starts a new one and leaves the player be.
        let session = {
            let guard = state.lock().unwrap();
            if guard.playback_engine_generation != engine_generation {
                return; // Stopped on purpose, by a restart or a sign-out.
            }
            guard.session
        };
        // It stopped with music just asked of it and not begun: the usual end of a player
        // whose connection died while the computer slept. A new one is asked at once.
        if let Some(asked) = start_to_ask_again(&state, None) {
            ask_this_player_again(ui_weak.clone(), Arc::clone(&state), asked, "this computer's player stopped as it was asked").await;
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
                    if error.is::<premium::NoPremium>() {
                        return;
                    }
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
    let (start_lock, session) = {
        let guard = state.lock().unwrap();
        (guard.local_playback_start_lock.clone(), guard.session)
    };
    let _start_guard = start_lock.lock().await;
    {
        let mut guard = state.lock().unwrap();
        // Signed out while it waited for its turn: the browser mustn't open for that account now.
        ensure_same_session(&guard, session)?;
        // One whose account turned out to have no Premium is about to stop.
        if guard.own_player_runs() && !guard.no_premium {
            return Ok(());
        }
        if guard.no_premium && !allow_browser_sign_in {
            return Err(premium::NoPremium.into());
        }
        if let Some(engine) = guard.playback_engine.take() {
            engine.shutdown();
            guard.old_player_went_at = Instant::now();
            guard.elsewhere.starts_anew();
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
    // A new account, or one that had no Premium: whether it has is waited for, as music sent to
    // a player that is about to stop would only go quiet. Others are taken at their last word.
    let mut premium_in_doubt = state.lock().unwrap().no_premium;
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
                        premium_in_doubt = true;
                        let local_token = sign_in_for_player(&ui_weak, &state, &local_client_id, session).await?;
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
            premium_in_doubt = true;
            let local_token = sign_in_for_player(&ui_weak, &state, &local_client_id, session).await?;
            keep_local_playback_token(&state, session, local_token)?
        }
    };

    // The volume as it is now, which a new player carries on with. The saved one is only where
    // the app starts: a player restarted mid-run, as after the connection drops, jumped back
    // to it, undoing a mute or a change made from a phone, and to full when volumes aren't
    // remembered.
    let startup_volume = state.lock().unwrap().local_volume_percent.clamp(0, 100);
    let (events, finished, hearts, on_here, has_premium, engine_generation) = loop {
        let settings = made_with(&state.lock().unwrap().config);
        let (audio_quality, normalize_volume, volume_from, similar_songs, song_cache_gb, plays_here) = settings.clone();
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
            plays_here,
        )
        .await {
            Ok(engine) => engine,
            Err(error) if error.is::<premium::NoPremium>() => {
                premium::account_has_none(&ui_weak, &state, |guard| ensure_same_session(guard, session).is_ok(), false);
                return Err(error);
            }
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
        if premium_in_doubt {
            match premium::is_known(engine.premium(), Duration::from_secs(5)).await {
                Some(true) => {}
                Some(false) => {
                    engine.shutdown();
                    premium::account_has_none(&ui_weak, &state, |guard| ensure_same_session(guard, session).is_ok(), false);
                    return Err(premium::NoPremium.into());
                }
                // One that had none is only taken at its word that it has it now. For a new
                // one, `premium::follow` says so once it's known.
                None if state.lock().unwrap().no_premium => {
                    engine.shutdown();
                    return Err(anyhow!(premium::DIDNT_SAY));
                }
                None => {}
            }
        }
        let has_premium = engine.premium();
        let events = engine.take_player_events();
        let finished = engine.take_finished_signal();
        let hearts = engine.take_hearts();
        let on_here = engine.on_here();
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
            if made_with(&guard.config) != settings {
                Err(engine)
            } else {
                guard.playback_engine_generation = guard.playback_engine_generation.wrapping_add(1);
                let generation = guard.playback_engine_generation;
                guard.playback_engine = Some(engine);
                guard.player_made_with = Some(settings);
                // A new player registers as a device without becoming the active one.
                guard.local_connect_active = false;
                Ok(generation)
            }
        };
        match taken_on {
            Ok(generation) => break (events, finished, hearts, on_here, has_premium, generation),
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
    tokio::spawn(own_player::follow(on_here, ui_weak.clone(), Arc::clone(&state), engine_generation));
    if let Some(hearts) = hearts {
        tokio::spawn(hearts::follow(hearts, ui_weak.clone(), Arc::clone(&state), engine_generation));
    }
    if let Some(finished) = finished {
        restart_local_player_when_it_stops(finished, has_premium.clone(), Arc::clone(&state), ui_weak.clone(), engine_generation);
    }
    tokio::spawn(premium::follow(has_premium, ui_weak.clone(), Arc::clone(&state), engine_generation));
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_connection_status("Connected".into());
            ui.set_player_status("Local player starting".into());
            append_log(&ui, "Local playback engine started. Waiting for Spotify device registration.");
            // Home loads through the player, and gave up while there was none.
            if ui.get_home_error() == HOME_FAILED {
                refresh_home(ui_weak.clone(), Arc::clone(&state));
            }
        }
    });

    Ok(())
}

fn full_track_from_audio_item(audio_item: &librespot_metadata::audio::AudioItem) -> FullTrack {
    use librespot_metadata::audio::UniqueFields;

    let (artists, album_name) = match &audio_item.unique_fields {
        UniqueFields::Track { artists, album, .. } => (
            artists
                .iter()
                .map(|artist| crate::models::Artist { id: artist.id.to_id().ok(), name: artist.name.clone() })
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
        if matches!(event, PlayerEvent::PlayRequestIdChanged { .. }) {
            if let Some(starting) = state.lock().unwrap().starting_here.as_mut() {
                starting.reached = starting.sent;
            }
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
                    guard.music_is_here();
                    guard.latest_local_track_uri = Some(track_uri.clone());
                    let listener = guard.config.account_id.clone();
                    guard.play_watch.listener(listener);
                    guard.play_watch.song_changed(track.clone());
                    guard.unpark();
                    guard.held_up = None;
                    // Set here, not as the window shows the song a moment later: the player
                    // says whether it plays or paused, and where, right after this.
                    guard.playback_clock.on_its_way(0, track.duration_ms, HOLD_THE_TIME_HERE);
                    if let Some(starting) = guard.starting_here.as_mut() {
                        starting.loaded = starting.sent;
                    }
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
                        own_player::show(&ui, &ui_state);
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
                if came_after_it_was_dropped(&state, &track_uri) {
                    // The pause is on its way to the player, behind a word to Spotify.
                    audio_output::set_paused(true);
                    apply_local_player_position_event(&ui_weak, &state, track_uri, position_ms as i32, Some(false), engine_generation);
                    continue;
                }
                note_local_start_played();
                watch_play(&state, &ui_weak, &track_uri, position_ms);
                let position_ms = go_where_it_was_moved(&state, &track_uri).unwrap_or(position_ms as i32);
                apply_local_player_position_event(&ui_weak, &state, track_uri, position_ms, Some(true), engine_generation);
            }
            // Only sent while the song plays.
            PlayerEvent::PositionCorrection { track_id, position_ms, .. }
            | PlayerEvent::PositionChanged { track_id, position_ms, .. } => {
                apply_local_player_position_event(&ui_weak, &state, track_id.to_string(), position_ms as i32, Some(true), engine_generation);
            }
            PlayerEvent::Seeked { track_id, position_ms, .. } if moved_while_held_up(&state, &track_id.to_string(), position_ms as i32) => {
                let ui_weak = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        show_progress(&ui, position_ms as i32);
                    }
                });
            }
            // Also sent for a seek while paused, which stays paused.
            PlayerEvent::Seeked { track_id, position_ms, .. } => {
                apply_local_player_position_event(&ui_weak, &state, track_id.to_string(), position_ms as i32, None, engine_generation);
            }
            PlayerEvent::Paused { track_id, position_ms, .. } => {
                state.lock().unwrap().play_watch.stopped();
                let track_uri = track_id.to_string();
                let position_ms = paused_as_it_loaded(&state, &track_uri).unwrap_or(position_ms as i32);
                apply_local_player_position_event(&ui_weak, &state, track_uri, position_ms, Some(false), engine_generation);
                note_audio_dropouts(&ui_weak);
            }
            PlayerEvent::Stopped { .. } | PlayerEvent::EndOfTrack { .. } | PlayerEvent::Unavailable { .. } => {
                let stopped = matches!(event, PlayerEvent::Stopped { .. });
                let mut guard = state.lock().unwrap();
                guard.play_watch.stopped();
                guard.local_playing = false;
                guard.held_up = None;
                crash_restart::note_playing_here(false);
                drop(guard);
                if stopped {
                    // Maybe another device took over, which is then shown at once.
                    begin_fast_playback_refresh(&state, Duration::from_secs(4));
                    tokio::spawn(keep_song_when_music_ran_out(ui_weak.clone(), Arc::clone(&state), engine_generation));
                }
                note_audio_dropouts(&ui_weak);
            }
            PlayerEvent::Refused { play_request_id, track_id, why, retry_in, paused } => {
                let held = HeldUp { song: track_id.to_string(), request: play_request_id, why, tries_again: retry_in.is_some() };
                {
                    let mut guard = state.lock().unwrap();
                    guard.play_watch.stopped();
                    guard.local_playing = false;
                    crash_restart::note_playing_here(false);
                }
                let next = retry_in.map_or("not asked for again until play is pressed".to_string(), |wait| format!("asked for again in {:.0} s", wait.as_secs_f32()));
                file_log(&format!("The song didn't come from Spotify ({why:?}{}): {next}", if paused { ", paused" } else { "" }));
                if let Some(say) = song_held_up(&state, held, paused) {
                    let (ui_weak, state) = (ui_weak.clone(), Arc::clone(&state));
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            show_held_up(&ui, &state, play_request_id, say);
                        }
                    });
                }
            }
            PlayerEvent::SessionConnected { .. } => {
                {
                    let mut guard = state.lock().unwrap();
                    guard.local_connect_active = true;
                    // It says so once it plays. What the player before it did isn't its doing.
                    guard.local_playing = false;
                    guard.music_is_here();
                }
                file_log("This computer's player is now the active device");
            }
            PlayerEvent::SessionDisconnected { .. } => {
                {
                    let mut guard = state.lock().unwrap();
                    guard.local_connect_active = false;
                    guard.local_playing = false;
                    guard.lost_the_music_at = Some(Instant::now());
                    guard.held_up = None;
                    guard.play_watch.stopped();
                }
                crash_restart::note_playing_here(false);
                file_log("This computer's player is no longer the active device");
                // The same song going on over there changes nothing else in the bar.
                let (ui_weak, shown) = (ui_weak.clone(), Arc::clone(&state));
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        now_playing_changed(&ui, &shown);
                    }
                });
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

/// This PC's player is on a song that Spotify didn't hand over, which says nothing about the
/// song. It used to be skipped, and so was every song after it, for as long as Spotify refused.
///
/// `None` when the bar is about something else by now. Otherwise the bar is to show it, and to
/// say what is given here, if anything.
fn song_held_up(state: &Arc<StateMutex<AppState>>, held: HeldUp, paused: bool) -> Option<Option<&'static str>> {
    use librespot_playback::player::NotNow;
    let moved = {
        let mut guard = state.lock().unwrap();
        let about_this = match guard.on_its_way_here() {
            // Late word of the music before.
            Some(starting) => starting.reached,
            // Pause was pressed on it before it was heard, and it waits in the bar for play. Or
            // Next was pressed since, and the bar is ahead of the player.
            None => guard.parked.is_none() && guard.optimistic_track_uri.as_ref().is_none_or(|asked| *asked == held.song),
        };
        // Play or pause was pressed since the player said this, and it answers that next.
        let pressed = guard.optimistic_is_playing.filter(|_| guard.optimistic_playback_until.is_some_and(|until| until > Instant::now()));
        if !about_this || pressed == Some(paused) {
            return None;
        }
        // Without an answer the player may have lost its connection, which is looked after as for
        // any start here that stays silent: it's asked again, with the player started anew.
        if held.why == NotNow::NoAnswer && !paused && guard.on_its_way_here().is_some() {
            return None;
        }
        // A player that says how it goes isn't one that stays silent. It was started anew after
        // ten seconds, and the song given up on.
        let moved = guard.starting_here.take().and_then(|starting| starting.seek_to).filter(|(song, _)| *song == held.song);
        // The player has the song and what follows it, so it no longer only waits in the bar.
        guard.unpark();
        moved
    };
    *local_start_sent() = None;
    *asked_of_this_player() = None;
    if let Some((_, to)) = moved {
        let _ = run_local_player_command(Arc::clone(state), |engine| engine.seek(to.max(0) as u32));
    }
    let mut guard = state.lock().unwrap();
    // Each try that fails isn't news, only the first and the last.
    let said_already = guard.held_up.as_ref().is_some_and(|before| before.request == held.request && before.tries_again);
    let say = match (held.why, held.tries_again) {
        _ if paused => None,
        (_, true) if said_already => None,
        (NotNow::Refused, true) => Some("Spotify isn't letting songs play right now. Trying again in a moment."),
        (NotNow::Refused, false) => Some("Spotify still isn't letting songs play. Press play to try again."),
        (NotNow::NoAnswer, true) => Some("Spotify didn't answer. Trying again in a moment."),
        (NotNow::NoAnswer, false) => Some("Spotify didn't answer. Press play to try again."),
    };
    guard.held_up = Some(held);
    Some(say)
}

/// Whether `song` is held up and was moved in to `position_ms`. Its time stands still there: it
/// was shown as paused, and then began by itself on the next try.
fn moved_while_held_up(state: &StateMutex<AppState>, song: &str, position_ms: i32) -> bool {
    let mut guard = state.lock().unwrap();
    let held_up = guard.held_up.as_ref().is_some_and(|held| held.song == song);
    if held_up && guard.current_track_uri.as_deref() == Some(song) {
        guard.playback_clock.move_to(position_ms);
    }
    held_up
}

/// Shows the song that is held up in the bar, with its time standing still: on its way while the
/// player asks for it again by itself, else paused.
fn show_held_up(ui: &AppWindow, state: &Arc<StateMutex<AppState>>, request: u64, say: Option<&str>) {
    let is_this = |guard: &AppState| guard.held_up.as_ref().is_some_and(|held| held.request == request);
    if !is_this(&state.lock().unwrap()) {
        return;
    }
    // The player went on to it by itself, and the bar still shows the song before.
    own_player::show(ui, state);
    let (tries_again, position) = {
        let mut guard = state.lock().unwrap();
        let Some(held) = guard.held_up.clone() else { return };
        if guard.current_track_uri.as_ref() == Some(&held.song) {
            guard.stand_still(held.tries_again);
        }
        (held.tries_again, guard.playback_clock.displayed_progress_ms())
    };
    ui.set_is_playing(tries_again);
    ui.set_connection_status(if tries_again { "Connected - Playing".into() } else { "Connected - Paused".into() });
    show_progress(ui, position);
    now_playing_changed(ui, state);
    if let Some(say) = say {
        show_toast(ui, say, true);
    }
}

/// This PC's player stopped. If that was the music running out, with nothing to follow, the last
/// song is kept in the player bar, ready to play again. Spotify was asked before, and until it
/// answered the bar went on as if the song still played.
async fn keep_song_when_music_ran_out(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, engine_generation: u64) {
    let pressed = pressed_now(&state);
    // Another device taking over, or other music starting, says so well within this.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        let ran_out = {
            let guard = state.lock().unwrap();
            guard.playback_engine_generation == engine_generation && guard.local_is_active() && !guard.local_playing && guard.parked.is_none()
        };
        if ran_out && pressed_now(&state) == pressed && local_start_sent().is_none() {
            park_now_playing(&ui, &state);
        }
    });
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
/// there, else from what was read for an earlier request, else read now, a few at a time. Those
/// are read over the player's connection: through Spotify's web service one question could cost
/// hundreds of requests, and it then refused everything for hours.
async fn playlist_artists(state: &Arc<StateMutex<AppState>>) -> Vec<(String, String, Vec<Vec<String>>)> {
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
    /// Enough of a playlist to tell whose songs it has.
    const SONGS_READ: usize = 300;
    // The first question takes a few seconds; more would keep the app that asked waiting.
    missing.truncate(60);
    let session = if missing.is_empty() { None } else { spotify_session(state).await.ok() };
    let Some(session) = session else { return known };
    let began = Instant::now();
    for group in missing.chunks(4) {
        if began.elapsed() > Duration::from_secs(15) {
            break;
        }
        let session = &session;
        let read = spotify::join_in_order(
            group.iter().map(|(uri, _, _)| async move { home::songs_in(session, uri, 0, SONGS_READ).await.map(|part| artists_of(&part.items)) }),
        )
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
async fn own_playlist_choices(state: &Arc<StateMutex<AppState>>, query: &str) -> Result<Asked, String> {
    let wanted = remote::playlist_words(query);
    let playlists = playlist_artists(state).await;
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
        if query.trim() == LIKED_SONGS_PLAYLIST_URI || remote::means_liked_songs(query) {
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
            match own_playlist_choices(state, query).await {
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

/// How many of the songs coming up other apps are given with their covers.
const NEXT_FOR_OTHER_APPS: usize = 10;

/// A cover's web address, at about 300 px, for another app to load by itself.
fn cover_for_another_app(url: Option<&str>) -> Option<String> {
    url.filter(|url| url.starts_with("https://")).map(home::smaller_image_url)
}

/// The player bar as it stands, and what comes next. From what's known here: apps can look
/// several times a second, and Spotify isn't asked for any of it.
async fn now_playing_answer(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>) -> Result<serde_json::Value, String> {
    use serde_json::json;
    let known = Arc::clone(state);
    let mut shown = on_ui(ui_weak, move |ui| {
        let device = Some(ui.get_playing_device_name()).filter(|name| !name.is_empty()).unwrap_or_else(|| ui.get_active_device_name());
        // The bar's own time stands still while the window can't be seen.
        let (position, cover, up_to_date) = {
            let guard = known.lock().unwrap();
            (guard.playback_clock.displayed_progress_ms(), cover_for_another_app(guard.current_album_art_url.as_deref()), !guard.bar_is_old())
        };
        json!({
            "uri": ui.get_current_track_uri().to_string(),
            "song": ui.get_track_title().to_string(),
            "artists": ui.get_track_artists().iter().map(|artist| artist.to_string()).filter(|artist| !artist.is_empty()).collect::<Vec<_>>(),
            "album": ui.get_track_album().to_string(),
            "cover": cover,
            "playing": ui.get_is_playing(),
            "position": format_time(position),
            "position_ms": position,
            "length": format_time(ui.get_progress_max_ms()),
            "length_ms": ui.get_progress_max_ms(),
            "device": device.to_string(),
            "volume": ui.get_volume_percent(),
            "shuffle": ui.get_shuffle_enabled(),
            "repeat": match ui.get_repeat_mode().as_str() { "context" => "list", "track" => "song", _ => "off" },
            "liked": ui.get_track_liked(),
            "up_to_date": up_to_date,
        })
    })
    .await?;
    if shown["uri"].as_str().unwrap_or_default().is_empty() {
        shown = json!({
            "playing": false,
            "song": null,
            "note": "Nothing is playing or paused in Spotlight.",
            "cover": null,
            "position_ms": 0,
            "length_ms": 0,
            "next": [],
        });
    } else {
        let next = current_queue_tracks(state);
        shown["next_up"] = json!(next.iter().take(5).map(song_line).collect::<Vec<_>>());
        shown["next"] = json!(next.iter().take(NEXT_FOR_OTHER_APPS).map(song_for_another_app).collect::<Vec<_>>());
    }
    let devices = {
        let guard = state.lock().unwrap();
        json!([guard.available_device_ids, guard.available_device_names, guard.active_device_id])
    };
    Ok(remote::with_rev(shown, devices))
}

fn song_for_another_app(track: &FullTrack) -> serde_json::Value {
    serde_json::json!({
        "song": track.name,
        "artists": track.artists.iter().map(|artist| artist.name.as_str()).collect::<Vec<_>>(),
        // Largest first.
        "cover": cover_for_another_app(track.album.images.first().map(|image| image.url.as_str())),
        "uri": track.uri,
        "length_ms": track.duration_ms,
    })
}

/// Liked Songs and the playlists of the library, as they were last loaded.
fn playlists_for_another_app(library: &models::LibrarySnapshot) -> Vec<serde_json::Value> {
    use serde_json::json;
    let liked = library.liked_songs_total.max(library.liked_songs.len());
    let liked = json!({ "name": "Liked Songs", "uri": LIKED_SONGS_PLAYLIST_URI, "cover": null, "songs": liked });
    let playlists = library.playlists.iter().map(|playlist| {
        json!({
            "name": playlist.name,
            "uri": playlist.uri,
            "cover": cover_for_another_app(playlist.image_url.as_deref()),
            "songs": playlist.track_count,
        })
    });
    std::iter::once(liked).chain(playlists).collect()
}

/// The player bar once a change has had a moment to show: until the song differs from
/// `before`, or a couple of seconds at most, and no longer than `within`.
async fn now_playing_after(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, before: Option<String>, within: Duration) -> Result<serde_json::Value, String> {
    for _ in 0..(within.as_millis() / 250).clamp(1, 10) {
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
    let asked_at = Instant::now();
    if request == Request::NowPlaying {
        return now_playing_answer(&ui_weak, &state).await;
    }
    if state.lock().unwrap().token.is_none() {
        return Err("Spotlight isn't connected to Spotify. Connect it in Settings → Account.".into());
    }
    // These go by what the player bar shows, and where. If it can't be brought up to date, there's
    // no telling where the music is: a song that waits here would play while the phone plays on.
    // In a wait Spotify asked for, `can_be_steered` has the say.
    let goes_by_the_bar = matches!(request, Request::Play { device: None, .. } | Request::Control(_) | Request::Seek { .. } | Request::Queue { .. });
    if goes_by_the_bar && state.lock().unwrap().last_look_is_old() {
        // On its own, so that a slow answer still brings the bar up to date for the next press.
        let look = tokio::spawn(refresh_playback_only(ui_weak.clone(), Arc::clone(&state), spotify_api.clone()));
        let looked = match tokio::time::timeout(LOOKED_WITHIN, look).await {
            Ok(Ok(looked)) => looked,
            _ => Err(anyhow!("it {NO_ANSWER_IN_TIME}")),
        };
        if let Err(error) = looked {
            if !error.is::<spotify::RateLimitError>() && state.lock().unwrap().last_look_is_old() {
                file_log(&format!("Remote: nothing done, as Spotify couldn't be asked what plays ({error})"));
                return Err(CANT_ASK_WHERE_IT_IS.into());
            }
        }
    }
    let token = || async { current_token(&state).await.map_err(plain_error) };
    let current_uri = || on_ui(&ui_weak, |ui| ui.get_current_track_uri().to_string());
    match request {
        Request::NowPlaying => unreachable!(),
        Request::Play { query, kind, device } => {
            // The device is found first, so a name Spotify doesn't list plays nothing.
            let on = match &device {
                Some(name) => Some(remote_device(&ui_weak, &state, &spotify_api, name).await?),
                None => None,
            };
            // With no device named and none playing or paused anywhere, the user is asked where,
            // rather than the music turning up on whichever computer runs this.
            let mut on = on;
            if on.is_none() && !music_is_somewhere(&state, &spotify_api).await? {
                refresh_everything(ui_weak.clone(), Arc::clone(&state), spotify_api.clone(), false, false, false).await.map_err(plain_error)?;
                // Where no music plays on this computer, it goes to the device that had some last.
                on = state.lock().unwrap().last_device_for_another_app();
                if on.is_none() {
                    let devices = state.lock().unwrap().available_device_names.clone();
                    return Ok(json!({
                        "started": null,
                        "not_played": query,
                        "ask_device": "Nothing is playing anywhere. Ask the user which device to play on, then call play again with device.",
                        "devices": devices,
                    }));
                }
            }
            let asked = find_asked(&state, &spotify_api, &token().await?, &query, kind).await?;
            let said = asked.said();
            if let Asked::Choose { choices, .. } = &asked {
                return Ok(json!({ "started": null, "not_played": said, "choices": choices }));
            }
            match (&on, spotify::rate_limited()) {
                (Some(device), Some(limit)) if !device.this_computer => return Err(limit.to_string()),
                (None, limit) => can_be_steered(&state.lock().unwrap(), limit)?,
                _ => {}
            }
            let before = current_uri().await?;
            let (hears, how_it_begins) = tokio::sync::oneshot::channel();
            match asked {
                Asked::Song(track) => {
                    let (state, runtime, spotify_api) = (Arc::clone(&state), Arc::clone(&runtime), spotify_api.clone());
                    let on = on.clone();
                    on_ui(&ui_weak, move |ui| {
                        state.lock().unwrap().playlist_track_cache.insert(ASKED_URI.to_string(), vec![track]);
                        note_playing_source(&state, None);
                        state.lock().unwrap().music_asked_from_afar(on.as_ref(), Some(hears), Instant::now());
                        play_from_list(&ui.as_weak(), &runtime, &state, &spotify_api, ASKED_URI.to_string(), 0, PlayFrom::Elsewhere);
                        state.lock().unwrap().started_from_afar();
                    })
                    .await?;
                }
                Asked::Card(card) => {
                    let (done, started) = tokio::sync::oneshot::channel();
                    let (state, runtime, spotify_api) = (Arc::clone(&state), Arc::clone(&runtime), spotify_api.clone());
                    let asked = CardFromAfar { on: on.clone(), done, hears };
                    on_ui(&ui_weak, move |ui| play_card(ui.as_weak(), &runtime, &state, &spotify_api, card, Some(asked))).await?;
                    started.await.map_err(|_| "Spotlight is closing.".to_string()).and_then(|result| result)?;
                }
                Asked::Choose { .. } => {}
            }
            // Another device that has gone is only known by its not answering.
            let heard = tokio::time::timeout(left_of(PLAY_ANSWERED_WITHIN, asked_at), how_it_begins).await;
            let not_heard = match &heard {
                // Told nothing, it never began: other music took its place.
                Ok(how_it_began) => how_it_began.clone().unwrap_or_else(|_| Err(OTHER_MUSIC_MEANWHILE.into())).map(|_| None)?,
                Err(_) => not_heard_yet(&state.lock().unwrap()),
            };
            // The bar shows it by now, unless time has run out.
            let now = now_playing_after(&ui_weak, &state, heard.is_ok().then_some(before), left_of(PLAY_ANSWERED_WITHIN, asked_at)).await?;
            Ok(match on {
                Some(device) => {
                    let limit = spotify::rate_limited().map(|limit| limit.to_string());
                    let doubt = limit.or(not_heard).filter(|_| !device.this_computer);
                    with_doubt(json!({ "started": said, "on": device.name, "now": now }), doubt)
                }
                None => with_doubt(sure_or_not(&state, json!({ "started": said, "now": now })), not_heard),
            })
        }
        Request::Control(Control::Next(times)) => {
            let before = current_uri().await?;
            for time in 0..times {
                if time > 0 {
                    // A moment between, so each skip lands on the song the last one reached.
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                let state = Arc::clone(&state);
                on_ui(&ui_weak, move |ui| {
                    can_be_steered(&state.lock().unwrap(), spotify::rate_limited())?;
                    may_press(&state.lock().unwrap())?;
                    ui.invoke_next_track();
                    Ok::<_, String>(())
                })
                .await??;
            }
            let now = now_playing_after(&ui_weak, &state, Some(before), left_of(PRESS_ANSWERED_WITHIN, asked_at)).await?;
            Ok(sure_or_not(&state, json!({ "done": format!("Skipped {times}"), "now": now })))
        }
        Request::Control(Control::Previous) => {
            let before = current_uri().await?;
            let state_now = Arc::clone(&state);
            on_ui(&ui_weak, move |ui| {
                can_be_steered(&state_now.lock().unwrap(), spotify::rate_limited())?;
                may_press(&state_now.lock().unwrap())?;
                ui.invoke_previous_track();
                Ok::<_, String>(())
            })
            .await??;
            let now = now_playing_after(&ui_weak, &state, Some(before), left_of(PRESS_ANSWERED_WITHIN, asked_at)).await?;
            Ok(sure_or_not(&state, json!({ "done": "Went back", "now": now })))
        }
        Request::Control(control @ (Control::Pause | Control::Resume | Control::PlayPause)) => {
            let (tell, told) = tokio::sync::oneshot::channel();
            let state_now = Arc::clone(&state);
            let done = on_ui(&ui_weak, move |ui| -> Result<&str, String> {
                let playing = ui.get_is_playing();
                let to_play = match control {
                    Control::Pause => false,
                    Control::Resume => true,
                    _ => !playing,
                };
                // What the bar shows may be old by now, so "Paused" isn't said of a guess either.
                can_be_steered(&state_now.lock().unwrap(), spotify::rate_limited())?;
                if to_play {
                    may_press(&state_now.lock().unwrap())?;
                }
                if to_play != playing {
                    state_now.lock().unwrap().pressed_from_afar = Some(tell);
                    ui.invoke_play_pause();
                }
                Ok(if to_play { "Playing" } else { "Paused" })
            })
            .await??;
            // Nothing is told when there was nothing to press, or the music only waited here. It
            // can be on its way to another device already, which hasn't begun it.
            let not_heard = match tokio::time::timeout(left_of(PRESS_ANSWERED_WITHIN, asked_at), told).await {
                Ok(Err(_)) if done == "Playing" => {
                    let guard = state.lock().unwrap();
                    guard.sent_elsewhere(guard.wanted).and_then(|_| not_heard_yet(&guard))
                }
                Ok(how_it_went) => how_it_went.unwrap_or(Ok(())).map_err(|error| playback_trouble(&error)).map(|_| None)?,
                Err(_) => not_heard_yet(&state.lock().unwrap()),
            };
            Ok(with_doubt(json!({ "done": done }), not_heard))
        }
        Request::Control(control) => {
            let done = on_ui(&ui_weak, move |ui| -> Result<String, String> {
                let has_song = !ui.get_current_track_uri().is_empty();
                Ok(match control {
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
                    Control::Pause | Control::Resume | Control::PlayPause | Control::Next(_) | Control::Previous => unreachable!(),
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
            let state = Arc::clone(&state);
            let at = on_ui(&ui_weak, move |ui| -> Result<i32, String> {
                if ui.get_current_track_uri().is_empty() {
                    return Err("Nothing is playing.".into());
                }
                can_be_steered(&state.lock().unwrap(), spotify::rate_limited())?;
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
        Request::Playlists => Ok(json!({ "playlists": playlists_for_another_app(&state.lock().unwrap().config.library_snapshot) })),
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
                        "this_computer": guard.config.plays_here && *name == guard.config.device_name,
                    })
                })
                .collect();
            Ok(json!({ "devices": devices }))
        }
        Request::SwitchDevice { name } => {
            let device = remote_device(&ui_weak, &state, &spotify_api, &name).await?;
            if let Some(limit) = spotify::rate_limited().filter(|_| !device.this_computer) {
                return Err(limit.to_string());
            }
            let moving_to = device.name.clone();
            on_ui(&ui_weak, move |ui| {
                let (row, comes_from_elsewhere) = {
                    let mut guard = state.lock().unwrap();
                    let is_here = device.this_computer || guard.local_is_active() || guard.on_its_way_here().is_some();
                    if !device.this_computer {
                        guard.keep_away_from_here();
                    }
                    (guard.shown_row_of(device), !is_here)
                };
                ui.invoke_activate_device(row as i32);
                if comes_from_elsewhere {
                    // Music not heard yet is asked of that device as it is wanted from now on.
                    let mut guard = state.lock().unwrap();
                    guard.from_afar = Some(guard.wanted);
                }
            })
            .await?;
            Ok(json!({ "moving_to": moving_to }))
        }
    }
}

/// Where another app asked for music.
#[derive(Debug, PartialEq)]
enum AskedOn {
    /// A device it named, by its id.
    Device(String),
    /// This computer, by name.
    ThisPc,
    /// It named none, so on whichever has the music.
    WhereTheMusicIs,
    /// The same, with `AppState::not_for_here`: on whichever other device has the music.
    WhereElseTheMusicIs,
}

/// How long after a press from another app Spotify may take to say what plays.
const LOOKED_WITHIN: Duration = Duration::from_millis(2_500);
/// How soon another app hears how play or pause went on another device. An assistant may give up after 4 s.
const PRESS_ANSWERED_WITHIN: Duration = Duration::from_secs(3);
/// The same for music it asked for, which is looked up first, where one may give up after 10 s. A device
/// that's there says in a second or two that it plays. One that isn't can take a good fifteen:
/// the app then hears that it isn't sure, and `/api/changes` tells it what came of it.
const PLAY_ANSWERED_WITHIN: Duration = Duration::from_secs(7);

/// What is left of `within` since `asked_at`, with a moment for what goes at once.
fn left_of(within: Duration, asked_at: Instant) -> Duration {
    within.saturating_sub(asked_at.elapsed()).max(Duration::from_millis(400))
}

const NOTHING_TO_START: &str = "It has no songs that can be played, so nothing was started";

/// Said to an app whose music was asked for and never began.
const OTHER_MUSIC_MEANWHILE: &str = "It didn't start, as something else was asked for meanwhile";

impl AppState {
    /// Another app asked for music, on `device` or, without one, wherever the music is. `hears`
    /// is told how it begins.
    fn music_asked_from_afar(&mut self, device: Option<&RemoteDevice>, hears: Option<tokio::sync::oneshot::Sender<Result<(), String>>>, at: Instant) {
        self.hears_how_it_begins = hears.map(|hears| (None, hears));
        let on = match device {
            None if self.not_for_here => AskedOn::WhereElseTheMusicIs,
            None => AskedOn::WhereTheMusicIs,
            Some(device) => {
                file_log(&format!("Remote: play on {}", device.name));
                self.unanswered_devices.remove(&device.id);
                // The songs after this one, and music started later, go there too, whichever
                // device was picked before and may still be getting ready.
                self.preferred_device_id = Some(device.id.clone());
                self.being_picked = (!device.this_computer).then(|| BeingPicked { device_id: device.id.clone(), is_this_pc: false, at });
                if device.this_computer { AskedOn::ThisPc } else { AskedOn::Device(device.id.clone()) }
            }
        };
        if on != AskedOn::ThisPc && !(on == AskedOn::WhereTheMusicIs && self.local_is_active()) {
            self.keep_away_from_here();
        }
        self.start_on_once = Some((on, None));
    }

    /// Where music another app asks for goes when none is on anywhere, and none plays on this
    /// computer. Otherwise the user is asked.
    fn last_device_for_another_app(&self) -> Option<RemoteDevice> {
        let there = (!self.config.plays_here).then(|| self.last_device_there()).flatten();
        there.map(|(id, name)| RemoteDevice { id, name, this_computer: false })
    }

    /// The music another app asked for has been started, unless there was nothing to start. Music
    /// asked for by hand after that is none of its business.
    fn started_from_afar(&mut self) {
        self.start_on_once.take_if(|(_, of)| of.is_none());
        if let Some((_, hears)) = self.hears_how_it_begins.take_if(|(of, _)| of.is_none()) {
            let _ = hears.send(Err(NOTHING_TO_START.into()));
        }
    }

    /// Music asked for at `wanted` has begun, or won't.
    fn tell_how_it_began(&mut self, wanted: u64, result: &Result<StartedOn>) {
        if let Some((_, hears)) = self.hears_how_it_begins.take_if(|(of, _)| *of == Some(wanted)) {
            let _ = hears.send(match result {
                // It isn't sent once something else was pressed.
                Ok(StartedOn::ThisPc) if self.wanted != wanted => Err(OTHER_MUSIC_MEANWHILE.into()),
                Ok(_) => Ok(()),
                Err(error) => Err(playback_trouble(&error.to_string())),
            });
        }
    }

    /// Whether Spotify's word that `device` has the music is one to go by. It can go on naming
    /// one that has closed or gone to sleep.
    fn may_have_the_music(&self, device: &Device) -> bool {
        device.is_active && !device.id.as_ref().and_then(|id| self.unanswered_devices.get(id)).is_some_and(Unanswered::still_left_out)
    }

    /// Whether music asked for at `wanted` may begin on this PC, with `limit` as the wait Spotify
    /// asked for. In a wait music begins here, as no other device can be told anything. That's
    /// for whoever sits here: another app may ask from another room, where nobody would hear it,
    /// and hears of the wait instead unless it named this computer.
    fn may_begin_here(&self, wanted: u64, limit: Option<spotify::RateLimitError>) -> Result<()> {
        let is_elsewhere = self.from_afar == Some(wanted) && !self.local_is_active();
        limit.filter(|_| is_elsewhere || !self.config.plays_here).map_or(Ok(()), |limit| Err(limit.into()))
    }

    /// Whether what plays, and where, may have changed since Spotify was last asked.
    fn last_look_is_old(&self) -> bool {
        let known = self.local_is_active() || self.on_its_way_here().is_some();
        !known && look_is_old(self.told_of_changes(), self.parked.is_some(), self.playback_reported_at.map(|at| at.elapsed()))
    }

    /// The row to press for `device` in the device list. The list on screen is brought up to
    /// date after the one the device was found in, and only once the library has loaded, so its
    /// place in one says nothing of the other. A device it doesn't have yet is added after it.
    fn shown_row_of(&mut self, device: RemoteDevice) -> usize {
        self.shown_devices.iter().position(|(id, _)| *id == device.id).unwrap_or_else(|| {
            self.shown_devices.push((device.id, device.name));
            self.shown_devices.len() - 1
        })
    }
}

/// Whether a look at Spotify `ago` is too old for another app's press to go by. Spotify says so
/// itself when something changes, while this PC's player is connected (`told`). Otherwise it's
/// only asked now and then, and a pause a minute after the phone began to play would find
/// nothing playing. A song that waits in the player bar (`parked`) can be one that couldn't be
/// started while the phone played on, of which nothing has changed there to be told of.
fn look_is_old(told: bool, parked: bool, ago: Option<Duration>) -> bool {
    let fresh = if parked { Duration::from_secs(1) } else { PLAYBACK_REPORT_FRESH };
    (parked || !told) && !ago.is_some_and(|ago| ago < fresh)
}

/// Music from a playlist, an album or an artist, asked for by another app.
struct CardFromAfar {
    on: Option<RemoteDevice>,
    /// Told once its songs have come and it's being started, or why it isn't.
    done: tokio::sync::oneshot::Sender<Result<(), String>>,
    /// Told how it begins.
    hears: tokio::sync::oneshot::Sender<Result<(), String>>,
}

/// Whether another app can steer the music now. While Spotify has Spotlight wait, no other
/// device can be told anything, and the buttons carry on with its music on this computer. That's
/// for whoever sits at it: asked from another room, music would begin in an empty one.
fn can_be_steered(guard: &AppState, limit: Option<spotify::RateLimitError>) -> Result<(), String> {
    if guard.local_is_active() || guard.on_its_way_here().is_some() {
        return Ok(());
    }
    limit.map_or(Ok(()), |limit| {
        let still = if guard.config.plays_here { " Music can still be played on this computer, with \"this computer\" as the device." } else { "" };
        Err(format!("{limit}. Until then it can't reach other devices.{still}"))
    })
}

/// Whether another app's press may go ahead. What waits in the player bar plays on this computer,
/// as does what this computer's player has, paused. That mustn't be a song another device had
/// last or was asked for: a phone that has gone since, or didn't answer.
fn may_press(guard: &AppState) -> Result<(), String> {
    let plays_here = own_player_is_playing(guard) || guard.on_its_way_here().is_some();
    // Where no music plays on this computer, it goes to the device that had some last.
    let goes_elsewhere = !guard.config.plays_here && guard.last_device_there().is_some();
    let waits_for_here = guard.parked.as_ref().map(|parked| parked.here || guard.local_is_active());
    if plays_here || goes_elsewhere || is_for_here_or_there(waits_for_here, guard.not_for_here, guard.another_is_active()) {
        Ok(())
    } else {
        Err(NO_DEVICE_HAS_IT.into())
    }
}

/// `waits_for_here` is whether the song that waits in the bar, if one does, was last here, and
/// `is_there` whether another device has the music. That one then hears of the press.
fn is_for_here_or_there(waits_for_here: Option<bool>, not_for_here: bool, is_there: bool) -> bool {
    match waits_for_here {
        Some(here) => here && !not_for_here,
        None => is_there || !not_for_here,
    }
}

/// `answer`, with a word of doubt if Spotify had Spotlight wait by the time it was done: a device
/// that couldn't be told may not have done it.
fn sure_or_not(state: &Arc<StateMutex<AppState>>, answer: serde_json::Value) -> serde_json::Value {
    let doubt = can_be_steered(&state.lock().unwrap(), spotify::rate_limited()).err();
    with_doubt(answer, doubt)
}

/// What to say when another device hasn't been heard of in time. This computer's own player says
/// itself how it goes.
fn not_heard_yet(guard: &AppState) -> Option<String> {
    let is_here = guard.local_is_active() || guard.on_its_way_here().is_some();
    (!is_here).then(|| "The device hasn't answered yet.".into())
}

fn with_doubt(mut answer: serde_json::Value, doubt: Option<String>) -> serde_json::Value {
    if let Some(doubt) = doubt {
        answer["not_sure"] = format!("It may not have worked. {doubt}").into();
    }
    answer
}

/// Whether some device has the music now, playing or paused: this computer's own player, or
/// whichever device Spotify says is active.
async fn music_is_somewhere(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi) -> Result<bool, String> {
    let heard = {
        let guard = state.lock().unwrap();
        if guard.local_is_active() {
            return Ok(true);
        }
        elsewhere::music_is_somewhere(&guard)
    };
    if let Some(is_somewhere) = heard {
        return Ok(is_somewhere);
    }
    let token = current_token(state).await.map_err(plain_error)?;
    let playback = spotify_api.current_playback(&token).await.map_err(plain_error)?;
    Ok(playback.and_then(|playback| playback.device).is_some_and(|device| state.lock().unwrap().may_have_the_music(&device)))
}

/// A device another app named, as Spotify lists it now.
#[derive(Clone)]
struct RemoteDevice {
    id: String,
    name: String,
    this_computer: bool,
}

/// The device `name` means. The list kept from the last refresh is tried first, then Spotify
/// is asked again: a phone opened a moment ago, or a window kept hidden, isn't in it yet.
async fn remote_device(
    ui_weak: &slint::Weak<AppWindow>,
    state: &Arc<StateMutex<AppState>>,
    spotify_api: &spotify::SpotifyApi,
    name: &str,
) -> Result<RemoteDevice, String> {
    let find = || {
        let guard = state.lock().unwrap();
        let index = remote::device_named(&guard.available_device_names, &guard.config.device_name, name)?;
        let id = guard.available_device_ids.get(index).filter(|id| !id.is_empty())?.clone();
        let found = guard.available_device_names[index].clone();
        let this_computer = guard.config.plays_here && found == guard.config.device_name;
        Some(RemoteDevice { id, name: found, this_computer })
    };
    if !state.lock().unwrap().config.plays_here && remote::means_this_computer(name) {
        return Err(format!("{NOT_PLAYED_HERE}."));
    }
    if let Some(device) = find() {
        return Ok(device);
    }
    // Spotify needn't list this computer for its own player to be told, which matters while it
    // can't be asked for the list.
    if remote::means_this_computer(name) {
        let guard = state.lock().unwrap();
        if let Some(id) = guard.own_device_id() {
            return Ok(RemoteDevice { id, name: guard.config.device_name.clone(), this_computer: true });
        }
    }
    refresh_everything(ui_weak.clone(), Arc::clone(state), spotify_api.clone(), false, false, false).await.map_err(plain_error)?;
    find().ok_or_else(|| {
        let known = state.lock().unwrap().available_device_names.join(", ");
        format!("No device called \"{name}\". Spotify lists: {known}. A phone shows up while Spotlight or Spotify is open on it.")
    })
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
                guard.play_watch.scrobble_wait(track_uri).map(|wait| (wait, generation)),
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
        let asked_for_another = guard.optimistic_track_uri.as_deref().is_some_and(|asked| asked != track_uri);
        let is_playing = is_playing.unwrap_or(guard.local_playing);
        let mut clock = PlaybackClock::default();
        clock.sync(position_ms, i32::MAX, is_playing);
        guard.own_player_clock = Some((track_uri, clock));
        guard.local_playing = is_playing;
        crash_restart::note_playing_here(is_playing);
        if is_playing {
            guard.music_is_here();
        }
        // Late word of the song before, while the bar waits for the one asked for after it.
        let of_the_song_before = guard.playback_clock.is_held() && asked_for_another;
        if of_the_song_before {
            return;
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
            let (position, art_url, waits_for_spotify) = {
                let guard = state.lock().unwrap();
                let waits = guard.held_up.as_ref().is_some_and(|held| held.tries_again && held.why == librespot_playback::player::NotNow::Refused);
                (guard.playback_clock.displayed_progress_ms(), guard.current_album_art_url.clone(), waits)
            };
            ui.set_waits_for_spotify(waits_for_spotify);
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
    if guard.parked.is_some() {
        // Not played since Spotlight opened, though Next up or the place in the song may have
        // been changed. Its place stays put while it's starting, in case it doesn't.
        return guard.parked_as_it_is(upcoming);
    }
    let (shuffle, repeat) = guard.left_off_modes.clone();
    let position_ms = guard.playback_clock.displayed_progress_ms().max(0);
    let track = guard.now_playing.clone().filter(|track| guard.current_track_uri.as_deref() == Some(track.uri.as_str()))?;
    let list_uri = guard.active_queue_playlist_uri.clone();
    // A song from search starts by itself, not with its list.
    let mut rest = if plays_alone(&list_uri) { Vec::new() } else { left_off::rest_of_list(list_as_played(&guard), &track.uri, &upcoming, shuffle) };
    if let Some(edit) = guard.queue_edit.as_ref() {
        edit.keep_out_of(&mut rest, &track_uris(&upcoming));
    }
    let emptied = upcoming.is_empty() && guard.queue_edit.as_ref().is_some_and(|edit| edit.emptied);
    let here = guard.was_last_here();
    Some(left_off::LeftOff { track, position_ms, upcoming, rest, emptied, list_uri, shuffle, repeat, here })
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
        guard.keep_emptied(left_off.emptied);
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

/// How long the music that was left is waited for. Long enough for the player to start, sign in
/// and be asked again if it stays silent, short enough that the bar doesn't claim to play for
/// long when it can't.
const PICK_UP_WITHIN: Duration = GIVE_UP_AFTER;

/// Plays the music that was left when Spotlight last closed, on this PC.
fn pick_up_left_off(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, from: PickUp) {
    pick_up_left_off_and_tell(ui_weak, state, from, None);
}

/// The same, when another app may have pressed play, which then hears on `told` how it went on
/// the device that was asked. This PC's own player says itself how it goes.
fn pick_up_left_off_and_tell(
    ui_weak: &slint::Weak<AppWindow>,
    state: &Arc<StateMutex<AppState>>,
    from: PickUp,
    told: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
) {
    let (Some(ui), Some(runtime)) = (ui_weak.upgrade(), RUNTIME_HANDLE.get()) else { return };
    let started = Instant::now();
    let told = told.filter(|_| !state.lock().unwrap().config.plays_here);
    let wanted;
    {
        let mut guard = state.lock().unwrap();
        // It's on its way: another press would only start it twice.
        if guard.picking_up_since.is_some_and(|since| since.elapsed() < PICK_UP_WITHIN) {
            return;
        }
        // And on its way to the device just picked, this would take it from there again.
        if matches!(from, PickUp::WhereItWas) && guard.on_its_way_to_a_picked_device() {
            return;
        }
        let Some(parked) = guard.parked.as_ref() else { return };
        music_asked_for();
        let position = match from {
            PickUp::WhereItWas => parked.position_ms,
            PickUp::FromTheStart | PickUp::NextSong => 0,
        };
        wanted = guard.want_anew();
        guard.pressed_generation = guard.pressed_generation.wrapping_add(1);
        guard.picking_up_since = Some(started);
        let duration_ms = guard.playback_clock.duration_ms;
        guard.playback_clock.on_its_way(position, duration_ms, HOLD_THE_TIME_HERE);
        drop(guard);
        ui.set_is_playing(true);
        ui.set_connection_status("Connected - Playing".into());
        show_time(&ui, position, false);
    }

    // The player says when the song starts, which ends this. Should it never say, it's given up
    // on as any start here is, and the bar goes back to how it was rather than claim to play.
    let ui_weak = ui_weak.clone();
    let state = Arc::clone(state);
    runtime.spawn(async move {
        let result = resume_left_off(ui_weak.clone(), Arc::clone(&state), from, wanted).await;
        if let Some(told) = told {
            let still_wanted = state.lock().unwrap().wanted == wanted;
            let _ = told.send(match &result {
                Ok(()) if !still_wanted => Err(OTHER_MUSIC_MEANWHILE.into()),
                Ok(()) => Ok(()),
                Err(error) => Err(error.to_string()),
            });
        }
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

/// Plays the song in the player bar, or the one after it, on this PC while another device was
/// the last to have it and can't be told anything, as while Spotify has Spotlight wait. It's
/// kept first, as it is when Spotify forgets it, and picked up from there with its queue,
/// shuffle and repeat. False with no song in the bar.
fn carry_on_here(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, from: PickUp) -> bool {
    if state.lock().unwrap().parked.is_none() {
        let Some(left_off) = left_off_now(state) else { return false };
        let position_ms = parked_position(left_off.position_ms, left_off.track.duration_ms);
        let mut guard = state.lock().unwrap();
        guard.optimistic_is_playing = None;
        guard.optimistic_playback_until = None;
        guard.parked = Some(left_off::LeftOff { position_ms, ..left_off });
    }
    pick_up_left_off(ui_weak, state, from);
    true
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

async fn resume_left_off(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>, from: PickUp, wanted: u64) -> Result<()> {
    let upcoming = current_queue_tracks(&state);
    let (left_off, position, (shuffle, repeat)) = {
        let guard = state.lock().unwrap();
        let left_off = guard.parked_as_it_is(upcoming.clone()).ok_or_else(|| anyhow!("nothing to carry on with"))?;
        let position = left_off.position_ms.max(0);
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
    let shown = (!left_off.emptied).then_some(shown);
    let start = Start::AsLeft { uris, position_ms: position, playing: true, modes: Modes { shuffle, repeat }, shown };
    if !state.lock().unwrap().config.plays_here {
        file_log("Start: the song in the player bar carries on, on another device");
        let spotify_api = spotify::SpotifyApi::new();
        let started = start_on_best_device(ui_weak, Arc::clone(&state), spotify_api.clone(), &start, wanted, None).await?;
        if let (StartedOn::AnotherDevice, Some(modes)) = (started, start.modes()) {
            apply_play_modes(&state, &spotify_api, modes).await;
        }
        return Ok(());
    }
    audio_output::set_paused(false);
    file_log("Start: the song in the player bar carries on, on this computer");
    start_here(ui_weak, state, &start, wanted).await.map(|_| ())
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
                    let (position, held) = {
                        let guard = state.lock().unwrap();
                        (guard.playback_clock.displayed_progress_ms(), guard.playback_clock.is_held())
                    };
                    sync_lyrics(&ui, Some((position, ui.get_is_playing() && !held)));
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
    show_time(ui, progress_ms, true);
}

/// `show_progress`, for a song that may not have been heard yet: until `runs`, the lyrics stay
/// where they are, as the time does.
fn show_time(ui: &AppWindow, progress_ms: i32, runs: bool) {
    if ui.get_window_hidden() {
        return;
    }
    ui.set_progress_ms(progress_ms);
    ui.set_elapsed(format_time(progress_ms).into());
    sync_lyrics(ui, Some((progress_ms, runs && ui.get_is_playing())));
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
fn connect_trouble(error: &anyhow::Error) -> String {
    let unreachable = error
        .chain()
        .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some_and(|error| error.is_connect() || error.is_timeout() || error.is_request()));
    let said = error.to_string();
    if unreachable {
        "Couldn't reach Spotify. Check your connection and try again.".to_string()
    } else if said.contains("invalid_client") {
        "Spotify doesn't know that Client ID. Copy it again from your app's page.".to_string()
    } else if said.contains("token exchange failed") || said.contains("refresh token") || said.contains("callback") {
        "Spotify didn't finish the sign-in. Try again.".to_string()
    } else if said.contains("failed to open browser") {
        "Couldn't open your browser. Try again.".to_string()
    } else {
        as_sentence(&said)
    }
}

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

/// Why something about the music didn't work, in plain words. What the player or Spotify said
/// goes to the log.
fn playback_trouble(detail: &str) -> String {
    let lower = detail.to_ascii_lowercase();
    let has = |signs: &[&str]| signs.iter().any(|sign| lower.contains(sign));
    if let Some(at) = detail.find(spotify::ASKED_TO_WAIT) {
        return detail[at..].to_string();
    }
    if detail.contains(premium::NO_PREMIUM) {
        return premium::NO_PREMIUM.to_string();
    }
    if detail.contains(premium::DIDNT_SAY) {
        return premium::DIDNT_SAY.to_string();
    }
    if detail.contains(NOTHING_STARTED) || detail == OTHER_MUSIC_MEANWHILE {
        return detail.to_string();
    }
    let words = if has(&["premium"]) {
        "Spotify needs Premium for that"
    } else if has(&["no active device", "device not found", "answer in time", "didn't start playing", "timed out"]) {
        "The device didn't answer. Try again, or pick another one"
    } else if has(&["nothing is currently queued", "nothing comes next", "nothing to", "nothing is playing", "no track selected"]) {
        "Nothing to play yet. Pick a song or a playlist"
    } else if has(&["error sending request", "dns", "connect error", "tcp connect", "network"]) {
        "Couldn't reach Spotify. Check your connection"
    } else if has(&["local playback token"]) {
        "Signing in wasn't finished. Press play to try again"
    } else if has(&["not connected", "sign in", "signed out", "signing in"]) {
        "Connect Spotify in Settings first"
    } else {
        "Couldn't reach the player. Try again"
    };
    words.to_string()
}

fn append_log(ui: &AppWindow, message: &str) {
    if let Some(detail) = message.strip_prefix("Playback command failed: ") {
        let trouble = playback_trouble(detail);
        show_toast(ui, &trouble, true);
        remote::press_refused(&trouble);
        write_log(ui, message);
        return;
    }
    let lower = message.to_ascii_lowercase();
    let background_noise = lower.contains("refresh failed") || lower.contains("startup");
    if (lower.contains("failed") && !background_noise) || lower.starts_with("no results") {
        // Strip noisy prefixes so the toast stays short.
        let short = message.split(": spotify request failed").next().unwrap_or(message);
        // Said whole, and without what it stopped.
        let short = short.find(spotify::ASKED_TO_WAIT).map_or(short, |at| &short[at..]);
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
/// lines written for it, and the player's own warnings and errors. Without those of the part
/// that loads and plays songs, a song that never came left no trace of why.
struct PlayerLog;

impl PlayerLog {
    fn keeps(target: &str, level: log::Level) -> bool {
        target == "spotlight" || (level <= log::Level::Warn && target.starts_with("librespot"))
    }

    /// The first line of what was said, without the keys that a link to a song carries, and
    /// not without end: a message that couldn't be read is repeated whole.
    fn line(said: &str) -> String {
        const LONGEST: usize = 300;
        let mut words = said
            .lines()
            .next()
            .unwrap_or_default()
            .split(' ')
            .map(|word| match word.split_once('?') {
                Some((link, _)) if link.contains("://") => link,
                _ => word,
            })
            .collect::<Vec<_>>()
            .join(" ");
        if let Some((end, _)) = words.char_indices().nth(LONGEST) {
            words.truncate(end);
            words.push('…');
        }
        format!("Player: {words}")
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
        let line = Self::line(&record.args().to_string());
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

/// The time of day on this PC's clock at `epoch`, for the log. An hour off if the clocks have
/// changed for summer or winter since.
fn local_clock(epoch: u64) -> String {
    const DAY: i64 = 24 * 3_600;
    let (_, _, _, hour, minute, second) = local_now();
    let ago = config::now_epoch() as i64 - epoch as i64;
    let at = (i64::from(hour * 3_600 + minute * 60 + second) - ago).rem_euclid(DAY);
    format!("{:02}:{:02}", at / 3_600, at % 3_600 / 60)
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

/// Whether any of the window shows, also beside or partly behind other windows. The Mac counts a
/// window wholly behind others as hidden by itself, and on Linux the desktop asks one for no frames.
fn spotlight_window_can_be_seen() -> bool {
    #[cfg(target_os = "windows")]
    return window_chrome::can_be_seen();
    #[cfg(not(target_os = "windows"))]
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
    fn a_song_picked_to_play_now_is_not_left_coming_up_as_well() {
        let mut coming_up = tracks(&["a", "b", "c", "b"]);
        put_in_front(&mut coming_up, track("b"));
        assert_eq!(uris(&coming_up), ["b", "a", "c", "b"], "one that is in the list twice keeps the other");
        put_in_front(&mut coming_up, track("n"));
        assert_eq!(uris(&coming_up), ["n", "b", "a", "c", "b"]);
    }

    #[test]
    fn a_click_on_a_row_goes_by_the_song_it_shows() {
        let painted = ["a", "b", "c", "b"].map(str::to_string);
        assert_eq!(where_painted(&tracks(&["a", "b", "c", "b"]), &painted, 3), Some(3));
        // The first has begun to play, so the rest have moved up under the pointer.
        assert_eq!(where_painted(&tracks(&["b", "c", "b"]), &painted, 1), Some(0));
        assert_eq!(where_painted(&tracks(&["b", "c", "b"]), &painted, 3), Some(2));
        assert_eq!(where_painted(&tracks(&["x"]), &painted, 0), None);
        assert_eq!(where_painted(&tracks(&["a"]), &painted, 9), None);
    }

    #[test]
    fn a_change_by_hand_follows_the_rows_as_they_play() {
        let edit = |rows: &[&str], ended_with: &str| QueueEdit { rows: painted(rows), ended_with: ended_with.into(), taken_out: painted(&["x"]), emptied: false };
        let followed = |edit: QueueEdit, now: &[&str]| edit.followed_to(&painted(now)).map(|edit| (edit.rows, edit.ended_with, edit.taken_out));
        assert_eq!(followed(edit(&["a", "b", "c"], "c"), &["b", "c"]), Some((painted(&["b", "c"]), "c".into(), painted(&["x"]))), "the first has played");
        assert_eq!(followed(edit(&["a", "b", "c"], "c"), &["b", "c", "d"]), Some((painted(&["b", "c", "d"]), "d".into(), painted(&["x"]))), "with more of the list shown");
        assert_eq!(followed(edit(&["a", "b"], "b"), &["y", "z"]), None, "other music");
        assert_eq!(followed(edit(&[], ""), &[]), Some((Vec::new(), String::new(), painted(&["x"]))), "emptied, and still so");
        assert_eq!(followed(edit(&[], ""), &["y"]), None);
    }

    #[test]
    fn songs_taken_off_next_up_stay_off_after_a_restart() {
        let rest_after = |edit: QueueEdit, shown: &[&str]| {
            let mut rest = painted(&["c", "d", "e"]);
            edit.keep_out_of(&mut rest, &painted(shown));
            rest
        };
        let edit = |rows: &[&str], ended_with: &str| QueueEdit { rows: painted(rows), ended_with: ended_with.into(), taken_out: painted(&["d"]), emptied: false };
        assert_eq!(rest_after(edit(&["a", "b"], "b"), &["b"]), painted(&["c", "e"]), "one taken out");
        assert!(rest_after(edit(&[], ""), &[]).is_empty(), "all of them");
        assert_eq!(rest_after(edit(&["a", "b"], "b"), &["y"]), painted(&["c", "d", "e"]), "a change to other music");
    }

    #[test]
    fn a_library_refused_for_a_wait_is_tried_once_more() {
        let start = Instant::now();
        let mut tries = LibraryTries::default();
        let mut begins_at = |mins: u64, was_refused: bool| {
            if was_refused {
                tries.refused();
            }
            tries.begins(start + Duration::from_secs(mins * 60))
        };
        assert!(begins_at(0, false));
        assert!(!begins_at(1, false), "one that failed for another reason waits");
        assert!(begins_at(2, true), "the wait is over");
        assert!(!begins_at(3, true), "refused again, it isn't asked for over and over");
        assert!(!begins_at(16, false), "15 minutes count from the second one");
        assert!(begins_at(17, false));
        assert!(begins_at(18, true) && !begins_at(19, true));
        // After a wait of hours it's the first one again.
        assert!(begins_at(600, false) && begins_at(601, true) && !begins_at(602, true));
    }

    #[test]
    fn one_song_taken_down_doesnt_make_the_library_look_old() {
        let song = |duration_ms: i32, image: Option<&str>| {
            serde_json::from_value::<models::CachedLikedSong>(serde_json::json!({ "name": "", "artists": [], "uri": "", "duration_ms": duration_ms, "image_url": image })).unwrap()
        };
        let fine = || song(200_000, Some("cover"));
        assert!(!songs_lack_details(&[fine(), song(0, None), fine()]), "a song Spotify no longer has");
        assert!(songs_lack_details(&[song(0, Some("cover")), song(0, Some("cover"))]), "kept without their lengths");
        assert!(songs_lack_details(&[song(200_000, None), song(180_000, None)]), "kept without their covers");
        assert!(!songs_lack_details(&[]));
    }

    #[test]
    fn the_title_bars_note_waits_for_a_second_miss_and_has_a_short_form() {
        let mut misses = 0;
        let missed = Err(anyhow!("no answer"));
        assert_eq!(sync_trouble(&missed, &mut misses), "");
        assert_eq!(sync_trouble(&missed, &mut misses), RECONNECTING);
        assert_eq!((sync_trouble(&Ok(()), &mut misses), misses), ("", 0));
        for trouble in [RATE_LIMITED, RECONNECT, OFFLINE, RECONNECTING] {
            let short = short_trouble(trouble);
            assert!(!short.is_empty() && short.len() < trouble.len(), "{trouble}");
        }
        assert_eq!(short_trouble(""), "");
    }

    #[test]
    fn other_apps_get_covers_and_playlists() {
        assert_eq!(
            cover_for_another_app(Some("https://i.scdn.co/image/ab67616d0000b273aa")).as_deref(),
            Some("https://i.scdn.co/image/ab67616d00001e02aa"),
        );
        // A local file's picture can't be loaded from elsewhere.
        assert_eq!(cover_for_another_app(Some("C:\\Music\\cover.jpg")), None);
        assert_eq!(cover_for_another_app(None), None);

        let mut track = FullTrack { name: "Let You Down".into(), uri: "spotify:track:x".into(), duration_ms: 212_120, ..FullTrack::default() };
        track.artists.push(models::Artist { id: None, name: "NF".into() });
        assert_eq!(
            song_for_another_app(&track),
            serde_json::json!({ "song": "Let You Down", "artists": ["NF"], "cover": null, "uri": "spotify:track:x", "length_ms": 212_120 }),
        );

        let playlist = CachedPlaylist { name: "Gym".into(), uri: "spotify:playlist:gym".into(), image_url: None, track_count: Some(40), snapshot_id: None };
        let library = models::LibrarySnapshot { playlists: vec![playlist], liked_songs_total: 530, ..Default::default() };
        assert_eq!(
            playlists_for_another_app(&library),
            [
                serde_json::json!({ "name": "Liked Songs", "uri": LIKED_SONGS_PLAYLIST_URI, "cover": null, "songs": 530 }),
                serde_json::json!({ "name": "Gym", "uri": "spotify:playlist:gym", "cover": null, "songs": 40 }),
            ],
        );
    }

    /// A heart cost a request for every song played.
    #[test]
    fn hearts_are_asked_about_for_the_songs_coming_up_too() {
        let song = |name: &str| FullTrack { uri: format!("spotify:track:{name}"), ..Default::default() };
        let mut state = AppState::new(AppConfig::default(), Vec::new());
        note_liked(&mut state, "spotify:track:b", false);
        let local = FullTrack { uri: "spotify:local:x".into(), ..Default::default() };
        let coming = [song("a"), song("b"), local, song("c"), song("c"), song("d")];
        assert_eq!(songs_to_ask_about(&state, "spotify:track:a", &coming), ["spotify:track:a", "spotify:track:c", "spotify:track:d"]);
        assert_eq!(songs_to_ask_about(&state, "spotify:track:a", &[]), ["spotify:track:a"]);
        let many = (0..60).map(|n| song(&n.to_string())).collect::<Vec<_>>();
        assert_eq!(songs_to_ask_about(&state, "spotify:track:a", &many).len(), 20);
    }

    #[test]
    fn a_failed_press_is_told_in_plain_words() {
        for (detail, said) in [
            ("error sending request for url (https://api.spotify.com/v1/me/player/play)", "Couldn't reach Spotify. Check your connection"),
            ("spotify request failed (404 Not Found): {\"error\":{\"message\":\"Player command failed: No active device found\"}}", "The device didn't answer. Try again, or pick another one"),
            ("spotify request failed (403 Forbidden): Player command failed: Premium required", "Spotify needs Premium for that"),
            ("channel closed", "Couldn't reach the player. Try again"),
            (NOT_PLAYED_HERE, NOT_PLAYED_HERE),
            (OTHER_MUSIC_MEANWHILE, OTHER_MUSIC_MEANWHILE),
        ] {
            assert_eq!(playback_trouble(detail), said, "{detail}");
        }
        let waiting = format!("{}, about 3 hours to go", spotify::ASKED_TO_WAIT);
        assert_eq!(playback_trouble(&format!("starting the song: {waiting}")), waiting);
    }

    #[test]
    fn saved_mixes_show_with_home_and_by_themselves_only_when_it_couldn_t_load() {
        let row = |title: &str| home::HomeSection { title: title.into(), cards: Vec::new(), tiles: false };
        let card = || vec![home::HomeCard { title: "NF + Adele".into(), subtitle: String::new(), uri: "spotlight:saved-mix:1".into(), image_url: None, kind: home::CardKind::Playlist }];
        let titles = |sections: Vec<home::HomeSection>| sections.into_iter().map(|section| section.title).collect::<Vec<_>>();
        assert_eq!(titles(with_saved_mixes(vec![row(home::ARTISTS_ROW), row("Your top mixes")], card())), [home::ARTISTS_ROW, saved_mixes::ROW_TITLE, "Your top mixes"]);
        assert!(with_saved_mixes(Vec::new(), card()).is_empty(), "Home is still loading");
        assert_eq!(titles(with_saved_mixes(vec![row(saved_mixes::ROW_TITLE)], card())), [saved_mixes::ROW_TITLE], "Home couldn't load");
        assert!(with_saved_mixes(vec![row(saved_mixes::ROW_TITLE)], Vec::new()).is_empty(), "the last one was deleted");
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
        let edit = QueueEdit { rows: rows(&["b", "c", "d"]), ended_with: "e".to_string(), taken_out: Vec::new(), emptied: false };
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
        PlaybackState, QueueResponse, RemoteStart, SentMusic, Start, Unanswered, UNANSWERED_DEVICE_SETTLE,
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

    /// Going by whether it began anew alone, the music was taken from a phone that played it.
    #[test]
    fn a_picked_device_that_has_the_song_keeps_it() {
        use RemoteStart::*;
        let asked = Start::Songs { uris: vec!["asked".into(), "next".into()], position_ms: 60_000, modes: None };
        let took = |before: Option<&PlaybackState>, now: &PlaybackState, asked: &Start| how_it_took(Some(before), now, asked);
        // Picked twice, and playing since the first time.
        let already = report("phone", "asked", 60_300, true);
        assert_eq!(took(Some(&already), &report("phone", "asked", 62_400, true), &asked), Plays);
        // Paused on the phone, before or after it was seen playing.
        assert_eq!(took(Some(&already), &report("phone", "asked", 62_000, false), &asked), HasIt);
        assert_eq!(took(None, &report("phone", "asked", 60_100, false), &asked), HasIt);
        // Of a playlist it isn't known which song it begins with, but that it's not the one before.
        let list = Start::List { uri: "l".into(), first: None, modes: None };
        let before = report("phone", "old", 60_000, true);
        assert_eq!(took(Some(&before), &report("phone", "first", 0, false), &list), HasIt);
        assert_eq!(took(Some(&before), &report("phone", "first", 100, true), &list), Plays);
        // Still with what it had on, nowhere, or elsewhere.
        assert_eq!(took(Some(&before), &report("phone", "old", 62_000, true), &list), HasNothing);
        assert_eq!(took(Some(&before), &report("phone", "old", 60_000, false), &asked), HasNothing);
        assert_eq!(took(Some(&report("speaker", "asked", 0, true)), &report("speaker", "asked", 100, true), &asked), HasNothing);
        // Spotify didn't say what it had on. Another song than the one asked for may be just that.
        assert_eq!(how_it_took(None, &report("phone", "old", 60_000, false), &asked), HasNothing);
        assert_eq!(how_it_took(None, &report("phone", "asked", 60_000, false), &asked), HasIt);
        // Of a playlist that can't be said. Paused on the phone, it isn't started over.
        assert_eq!(how_it_took(None, &report("phone", "first", 2_000, false), &list), HasIt);
    }

    /// Sent to the phone two seconds ago. It was sent to the speaker before that.
    fn how_it_took(before: Option<Option<&PlaybackState>>, now: &PlaybackState, asked: &Start) -> RemoteStart {
        let at = Instant::now() - Duration::from_secs(2);
        let not_moved_to = ["pc".to_string(), "speaker".to_string()];
        SentMusic { device_id: "phone", at, before, asked: Some(asked), not_moved_to: &not_moved_to }.how_it_took(now)
    }

    #[test]
    fn music_moved_on_from_a_picked_device_is_left_there() {
        use RemoteStart::*;
        let asked = Start::Songs { uris: vec!["asked".into(), "next".into()], position_ms: 0, modes: None };
        let took = |before: Option<&PlaybackState>, now: &PlaybackState| how_it_took(Some(before), now, &asked);
        let on_the_tv = report("tv", "asked", 100, true);
        assert_eq!(took(None, &on_the_tv), Elsewhere, "nothing was on before");
        assert_eq!(took(Some(&report("pc", "old", 60_000, true)), &on_the_tv), Elsewhere);
        assert_eq!(took(Some(&report("tv", "old", 60_000, false)), &on_the_tv), Elsewhere, "it was paused there");
        assert_eq!(took(Some(&report("tv", "old", 60_000, true)), &on_the_tv), Elsewhere, "it had other music on");
        // It goes on with what it had on: the phone never took the music.
        assert_eq!(took(Some(&report("tv", "old", 60_000, true)), &report("tv", "old", 62_000, true)), HasNothing);
        assert_eq!(took(Some(&report("tv", "old", 199_000, true)), &report("tv", "after", 800, true)), HasNothing);
        assert_eq!(took(None, &report("tv", "asked", 100, false)), HasNothing, "it doesn't play");
        assert_eq!(how_it_took(None, &on_the_tv, &asked), HasNothing, "it isn't known what was on");
        // Picked first, and late with what it was sent. The phone was picked after it.
        assert_eq!(took(None, &report("speaker", "asked", 100, true)), HasNothing);
        assert_eq!(took(None, &report("pc", "asked", 100, true)), HasNothing);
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
    fn spotify_is_asked_seldom_while_it_says_what_changes() {
        // An hour in the background, nothing playing, for each of a person's computers.
        let quiet = Watching { told: true, ..Watching::default() };
        assert!(3_600 / time_to_next_check(&quiet).as_secs() <= 30);
        // Music on another device, in view, is checked most, and more often when Spotify says
        // nothing of itself.
        let in_view = Watching { told: true, playing: true, foreground: true, ..Watching::default() };
        assert!(time_to_next_check(&in_view) < time_to_next_check(&quiet));
        assert!(time_to_next_check(&Watching { told: false, ..in_view }) < time_to_next_check(&in_view));
        // One that fails is tried again less and less often, but not never.
        let missed = |misses| time_to_next_check(&Watching { misses, ..in_view });
        assert!(missed(1) < missed(2) && missed(2) < missed(6));
        assert_eq!(missed(6), missed(60));
        // This PC's own player says itself what changed, so nothing is asked after a change.
        assert!(checks_after_a_change(true, true).is_empty() && checks_after_a_change(true, false).is_empty());
        // A change on another device shows within a second in view.
        assert!(checks_after_a_change(false, true)[0] < Duration::from_secs(1));
    }

    #[test]
    fn the_songs_coming_up_are_asked_for_only_when_they_can_have_changed() {
        let secs = |seconds| Some(Duration::from_secs(seconds));
        let is_due = |another_song, asked, told, is_told| queue_is_due(another_song, asked, told, is_told, true);
        assert!(is_due(false, None, None, true), "never asked");
        assert!(is_due(true, secs(5), None, true), "another song");
        assert!(!is_due(true, Some(Duration::from_millis(500)), None, true), "asked a moment ago");
        assert!(!is_due(false, secs(60), None, true), "nothing changed");
        assert!(is_due(false, secs(60), secs(3), true), "changed since");
        assert!(!is_due(false, secs(60), secs(1), true), "changed only just now");
        assert!(!is_due(false, secs(2), secs(30), true), "asked since the change");
        assert!(is_due(false, secs(200), None, true), "a while ago");
        assert!(is_due(false, secs(30), None, false) && !is_due(false, secs(10), None, false), "not told of changes");
        let is_due_while_paused = |asked, told| queue_is_due(false, asked, told, true, false);
        assert!(!is_due_while_paused(secs(3_000), None) && is_due_while_paused(secs(3_600), None));
        assert!(is_due_while_paused(secs(60), secs(3)), "changed since, all the same");
    }

    #[test]
    fn the_time_stands_still_until_the_song_is_heard() {
        let long_ago = Instant::now() - Duration::from_secs(8);
        let mut clock = PlaybackClock::default();
        clock.on_its_way(5_000, 200_000, HOLD_THE_TIME);
        clock.last_sync = long_ago;
        assert!(clock.is_playing, "shown as playing");
        assert_eq!(clock.displayed_progress_ms(), 5_000);

        clock.is_heard();
        assert!(clock.displayed_progress_ms() < 6_000, "it runs from when it's heard, not from the press");
        clock.last_sync = long_ago;
        assert!(clock.displayed_progress_ms() >= 13_000);

        // The player's own word of where it is does the same.
        clock.on_its_way(0, 200_000, HOLD_THE_TIME);
        clock.sync(700, 200_000, true);
        clock.last_sync = long_ago;
        assert!(clock.displayed_progress_ms() >= 8_700);

        // Nobody said a word, as with another device while Spotify can't be asked.
        clock.on_its_way(0, 200_000, HOLD_THE_TIME);
        clock.held_until = Some(Instant::now() - Duration::from_secs(3));
        clock.last_sync = Instant::now() - Duration::from_secs(33);
        assert!((3_000..4_000).contains(&clock.displayed_progress_ms()));
    }

    #[test]
    fn the_time_shown_is_looked_at_as_each_second_begins() {
        let mut clock = PlaybackClock::default();
        assert_eq!(clock.until_the_next_second(), Duration::from_secs(1), "nothing plays");
        clock.on_its_way(5_300, 200_000, HOLD_THE_TIME);
        assert_eq!(clock.until_the_next_second(), Duration::from_secs(1), "not heard yet");
        clock.sync(5_300, 200_000, true);
        let wait = clock.until_the_next_second().as_millis();
        assert!((600..=710).contains(&wait), "{wait} ms from 5.3 s to 6 s");
        // Played to the end, the time stands at a part of a second until the next song is on.
        clock.sync(200_995, 200_995, true);
        assert!(clock.until_the_next_second() >= Duration::from_millis(250));
        clock.sync(5_990, 200_000, false);
        assert_eq!(clock.until_the_next_second(), Duration::from_secs(1), "paused");
    }

    #[test]
    fn moving_in_a_song_on_its_way_does_not_start_its_time() {
        let long_ago = Instant::now() - Duration::from_secs(8);
        let mut clock = PlaybackClock::default();
        clock.on_its_way(0, 200_000, HOLD_THE_TIME_HERE);
        clock.move_to(60_000);
        clock.last_sync = long_ago;
        assert!(clock.is_held());
        assert_eq!(clock.displayed_progress_ms(), 60_000);
        // One that plays goes on from there.
        clock.sync(0, 200_000, true);
        clock.move_to(60_000);
        clock.last_sync = long_ago;
        assert!(!clock.is_held() && clock.displayed_progress_ms() >= 68_000);
        // And a paused one stays paused.
        clock.sync(0, 200_000, false);
        clock.move_to(30_000);
        assert!(!clock.is_held() && !clock.is_playing);
        assert_eq!(clock.displayed_progress_ms(), 30_000);
    }

    #[test]
    fn every_start_here_holds_the_time_where_it_starts() {
        let modes = || Modes { shuffle: false, repeat: "off".to_string() };
        let as_left = Start::AsLeft { uris: vec!["a".into()], position_ms: 90_000, playing: true, modes: modes(), shown: None };
        // The bar's clock ran on while another device was waited for.
        let mut clock = PlaybackClock::default();
        clock.sync(97_000, 200_000, true);
        hold_the_time_for(&mut clock, &as_left, None);
        assert!(clock.is_held());
        assert_eq!((clock.displayed_progress_ms(), clock.duration_ms), (90_000, 200_000));
        // Asked again, after it was moved in.
        hold_the_time_for(&mut clock, &as_left, Some(120_000));
        assert_eq!(clock.displayed_progress_ms(), 120_000);

        // A list, from a bar that shows a paused song: that one doesn't look as if it plays.
        let list = Start::List { uri: "spotify:playlist:a".into(), first: None, modes: None };
        let mut clock = PlaybackClock::default();
        clock.sync(5_000, 200_000, false);
        hold_the_time_for(&mut clock, &list, None);
        assert!(!clock.is_playing && !clock.is_held());
        // Over one that plays, its time stops where it is.
        clock.sync(5_000, 200_000, true);
        hold_the_time_for(&mut clock, &list, None);
        assert!(clock.is_held() && clock.displayed_progress_ms() < 6_000);
    }

    #[test]
    fn the_log_keeps_why_a_song_did_not_play_but_no_keys() {
        use log::Level::{Error, Info, Warn};
        assert!(PlayerLog::keeps("spotlight", Info));
        assert!(PlayerLog::keeps("librespot_playback::player", Error));
        assert!(PlayerLog::keeps("librespot_core::http_client", Warn));
        assert!(PlayerLog::keeps("librespot_audio::fetch", Error));
        assert!(!PlayerLog::keeps("librespot_playback::player", Info));
        assert!(!PlayerLog::keeps("hyper::client", Error));

        assert_eq!(PlayerLog::line("Unable to load audio item: timed out"), "Player: Unable to load audio item: timed out");
        assert_eq!(
            PlayerLog::line("Unknown CDN URL format: https://audio.example/abc?verify=1700-secret\nmore"),
            "Player: Unknown CDN URL format: https://audio.example/abc",
        );
        assert_eq!(PlayerLog::line("is it <there?>"), "Player: is it <there?>");
        assert!(PlayerLog::line(&"é".repeat(5_000)).chars().count() < 320);
    }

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
mod start_here_tests {
    use super::*;
    use librespot_playback::player::NotNow;

    /// For the tests that touch what was sent to the player, which there is one of.
    static STARTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// This PC's player has been given `song`, asked for just now.
    fn asked_for(song: &str) -> Arc<StateMutex<AppState>> {
        let config = AppConfig { device_name: "Spotlight PC".into(), plays_here: true, ..AppConfig::default() };
        let mut state = AppState::new(config, Vec::new());
        let wanted = state.want_anew();
        state.current_track_uri = Some(song.into());
        state.starting_here = Some(StartingHere { began: Instant::now(), wanted, sent: true, reached: true, loaded: false, seek_to: None, played_elsewhere: false });
        state.playback_clock.on_its_way(0, 200_000, HOLD_THE_TIME_HERE);
        Arc::new(StateMutex::new(state))
    }

    fn report(id: &str, name: &str, is_playing: bool) -> PlaybackState {
        serde_json::from_value(serde_json::json!({ "is_playing": is_playing, "device": { "id": id, "is_active": true, "name": name } })).unwrap()
    }

    #[test]
    fn a_player_this_pc_had_before_is_no_other_device() {
        let state = asked_for("a");
        let guard = state.lock().unwrap();
        assert!(plays_on_another(&guard, &report("phone", "iPhone", true)));
        assert!(!plays_on_another(&guard, &report("phone", "iPhone", false)), "paused there");
        assert!(!plays_on_another(&guard, &report("old", "Spotlight PC", true)), "Spotify goes on about it for a while");
        assert!(is_this_pcs_old_player(&guard, &report("old", "Spotlight PC", true)));
        assert!(!is_this_pcs_old_player(&guard, &report("phone", "iPhone", true)));
    }

    #[test]
    fn music_that_another_device_took_is_not_asked_for_again() {
        let state = asked_for("a");
        let mut guard = state.lock().unwrap();
        let gone = |guard: &AppState| guard.on_its_way_here().is_some_and(|starting| guard.gone_elsewhere(starting));
        assert!(!gone(&guard));
        guard.plays_elsewhere = true;
        assert!(gone(&guard), "it began to play there after this was asked for");
        // It played there all along, as Spotify last said, and the music is to move here.
        guard.starting_here.as_mut().unwrap().played_elsewhere = true;
        assert!(!gone(&guard));
        guard.lost_the_music_at = Some(Instant::now());
        assert!(gone(&guard), "this PC had it by then, and lost it again");

        guard.active_device_id = Some("phone".into());
        assert!(guard.another_is_active());
        guard.available_device_ids = vec!["old".into(), "phone".into()];
        guard.available_device_names = vec!["Spotlight PC".into(), "iPhone".into()];
        assert!(guard.another_is_active());
        guard.active_device_id = Some("old".into());
        assert!(!guard.another_is_active(), "a player this PC had before");
    }

    #[test]
    fn music_is_asked_for_again_once_and_only_while_wanted() {
        let _one_at_a_time = STARTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = asked_for("a");
        let sent = Instant::now();
        let ask = |again: bool| {
            let wanted = state.lock().unwrap().wanted;
            *asked_of_this_player() = Some(AskedOfThisPlayer { sent, start: Start::song("a".into()), wanted, bar_song: Some("a".into()), again });
            wanted
        };
        let wanted = ask(false);
        assert_eq!(start_to_ask_again(&state, Some(sent)), Some((Start::song("a".into()), wanted)));
        assert_eq!(start_to_ask_again(&state, Some(sent)), None, "taken, so it isn't asked twice at once");
        ask(true);
        assert_eq!(start_to_ask_again(&state, Some(sent)), None, "asked again already");
        ask(false);
        state.lock().unwrap().want_anew();
        assert_eq!(start_to_ask_again(&state, Some(sent)), None, "pause was pressed since");

        // A phone pauses it as it loads: that isn't a player that stays silent.
        ask(false);
        *local_start_sent() = Some(sent);
        {
            let mut guard = state.lock().unwrap();
            let wanted = guard.wanted;
            let starting = guard.starting_here.as_mut().unwrap();
            (starting.wanted, starting.loaded) = (wanted, false);
        }
        assert_eq!(paused_as_it_loaded(&state, "a"), None);
        assert!(state.lock().unwrap().starting_here.is_some(), "late word of the song before");
        state.lock().unwrap().starting_here.as_mut().unwrap().loaded = true;
        assert_eq!(paused_as_it_loaded(&state, "a"), None);
        assert!(state.lock().unwrap().starting_here.is_none());
        assert!(local_start_sent().is_none() && asked_of_this_player().is_none());
    }

    fn held(request: u64, why: NotNow, tries_again: bool) -> HeldUp {
        HeldUp { song: "a".into(), request, why, tries_again }
    }

    #[test]
    fn a_refused_song_is_kept_and_told_once() {
        let _one_at_a_time = STARTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = asked_for("a");
        *local_start_sent() = Some(Instant::now());
        let first = song_held_up(&state, held(1, NotNow::Refused, true), false);
        assert!(first.unwrap().unwrap().ends_with("Trying again in a moment."));
        assert!(state.lock().unwrap().starting_here.is_none(), "or it's given up on after 30 s");
        assert!(local_start_sent().is_none(), "or the player is started anew after 10 s");
        assert_eq!(song_held_up(&state, held(1, NotNow::Refused, true), false), Some(None), "the second try");
        let last = song_held_up(&state, held(1, NotNow::Refused, false), false);
        assert!(last.unwrap().unwrap().ends_with("Press play to try again."));
        // Play is pressed: that is news again.
        assert!(song_held_up(&state, held(1, NotNow::Refused, true), false).unwrap().is_some());
        // So is another song picked.
        assert!(song_held_up(&state, held(2, NotNow::Refused, true), false).unwrap().is_some());
        // And pausing it isn't.
        assert_eq!(song_held_up(&state, held(2, NotNow::Refused, false), true), Some(None));
        assert_eq!(state.lock().unwrap().held_up, Some(held(2, NotNow::Refused, false)));
    }

    #[test]
    fn word_from_before_the_last_press_is_passed_over() {
        let _one_at_a_time = STARTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = asked_for("a");
        let pressed = |play: bool, until: Instant| {
            let mut guard = state.lock().unwrap();
            (guard.optimistic_is_playing, guard.optimistic_playback_until) = (Some(play), Some(until));
        };
        let soon = Instant::now() + Duration::from_secs(60);
        pressed(false, soon);
        assert_eq!(song_held_up(&state, held(1, NotNow::Refused, true), false), None, "pause was pressed since");
        pressed(true, soon);
        assert_eq!(song_held_up(&state, held(1, NotNow::Refused, false), true), None, "play was pressed since");
        assert!(state.lock().unwrap().held_up.is_none());

        assert!(song_held_up(&state, held(1, NotNow::Refused, true), false).unwrap().is_some(), "the answer to that press");
        // A press from a while ago has nothing left to be answered.
        pressed(true, Instant::now());
        assert_eq!(song_held_up(&state, held(1, NotNow::Refused, false), true), Some(None));
    }

    #[test]
    fn moving_in_a_held_up_song_leaves_it_held_up() {
        let state = asked_for("a");
        assert!(!moved_while_held_up(&state, "a", 61_000), "it isn't held up");
        {
            let mut guard = state.lock().unwrap();
            guard.current_track_uri = Some("a".into());
            guard.held_up = Some(held(1, NotNow::Refused, true));
        }
        assert!(!moved_while_held_up(&state, "b", 61_000), "another song");
        assert!(moved_while_held_up(&state, "a", 61_000));
        let guard = state.lock().unwrap();
        assert_eq!(guard.playback_clock.displayed_progress_ms(), 61_000);
        assert_eq!(guard.held_up, Some(held(1, NotNow::Refused, true)));
    }

    #[test]
    fn late_word_of_a_refused_song_changes_nothing() {
        let _one_at_a_time = STARTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = asked_for("b");
        state.lock().unwrap().starting_here.as_mut().unwrap().reached = false;
        assert_eq!(song_held_up(&state, held(1, NotNow::Refused, true), false), None, "another was started since");
        assert!(state.lock().unwrap().starting_here.is_some());

        state.lock().unwrap().starting_here = None;
        state.lock().unwrap().optimistic_track_uri = Some("b".into());
        assert_eq!(song_held_up(&state, held(1, NotNow::Refused, true), false), None, "Next was pressed since");

        state.lock().unwrap().optimistic_track_uri = None;
        state.lock().unwrap().parked = Some(left_off::LeftOff::default());
        assert_eq!(song_held_up(&state, held(1, NotNow::Refused, false), true), None, "paused before it was heard");
        assert!(state.lock().unwrap().parked.is_some());
        assert!(state.lock().unwrap().held_up.is_none());
    }

    /// A player that has lost its connection gets no answer. It's started anew, as before.
    #[test]
    fn no_answer_to_a_start_is_still_a_player_that_stays_silent() {
        let _one_at_a_time = STARTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = asked_for("a");
        assert_eq!(song_held_up(&state, held(1, NotNow::NoAnswer, true), false), None);
        assert!(state.lock().unwrap().starting_here.is_some());
        // One the player went on to by itself has nothing else looking after it.
        state.lock().unwrap().starting_here = None;
        assert!(song_held_up(&state, held(1, NotNow::NoAnswer, true), false).unwrap().is_some());
    }

    #[test]
    fn the_time_stands_still_on_a_held_up_song() {
        let state = asked_for("a");
        let mut guard = state.lock().unwrap();
        guard.playback_clock.sync(61_000, 200_000, true);
        guard.stand_still(true);
        assert!(guard.playback_clock.is_held());
        guard.stand_still(false);
        assert!(!guard.playback_clock.is_playing);
        assert!((61_000..61_500).contains(&guard.playback_clock.displayed_progress_ms()));
    }

    /// After a restart no device is picked, and Next up is only kept here (SPOT-109).
    #[test]
    fn next_up_of_a_song_that_waits_can_be_cleared() {
        let state = asked_for("a");
        let mut guard = state.lock().unwrap();
        assert!(!guard.next_up_can_be_changed());
        guard.parked = Some(left_off::LeftOff { rest: vec!["y".into(), "z".into()], ..Default::default() });
        assert!(guard.next_up_can_be_changed());
        assert_eq!(guard.parked_as_it_is(Vec::new()).unwrap().rest, ["y", "z"]);
        assert!(!guard.parked_as_it_is(Vec::new()).unwrap().emptied);
        guard.queue_edit = Some(QueueEdit { rows: Vec::new(), ended_with: String::new(), taken_out: vec!["x".into()], emptied: true });
        let cleared = guard.parked_as_it_is(Vec::new()).unwrap();
        assert!(cleared.rest.is_empty(), "or the rest of the list plays all the same");
        assert!(cleared.emptied, "or similar songs follow");
        // Closed and opened again, it's still so, until a song is put in.
        guard.queue_edit = None;
        guard.parked = Some(cleared);
        assert!(guard.parked_as_it_is(Vec::new()).unwrap().emptied);
        assert!(!guard.parked_as_it_is(vec![FullTrack::default()]).unwrap().emptied);
        // It plays, and no longer waits in the bar.
        guard.now_playing = Some(FullTrack { uri: "a".into(), ..Default::default() });
        guard.keep_emptied(true);
        guard.parked = None;
        drop(guard);
        assert!(left_off_now(&state).unwrap().emptied);
    }

    #[test]
    fn the_devices_music_was_sent_to_are_known() {
        let state = asked_for("a");
        let mut guard = state.lock().unwrap();
        let wanted = guard.wanted;
        guard.ask_for(&Start::song("a".into()), wanted);
        guard.is_sent_to("speaker", wanted);
        guard.is_sent_to("speaker", wanted);
        guard.is_sent_to("phone", wanted - 1);
        assert_eq!(guard.asked_for.as_ref().unwrap().sent_to, ["speaker"]);
        guard.ask_for(&Start::song("b".into()), wanted);
        assert!(guard.asked_for.as_ref().unwrap().sent_to.is_empty(), "other music");
    }

    #[test]
    fn a_song_that_begins_after_it_was_dropped_is_known() {
        let state = asked_for("a");
        assert!(!came_after_it_was_dropped(&state, "a"));
        {
            let mut guard = state.lock().unwrap();
            let wanted = guard.want_anew();
            guard.dropped_start = Some(DroppedStart { at: Instant::now(), gone: None, wanted, song: Some("a".into()) });
        }
        assert!(came_after_it_was_dropped(&state, "a"));
        assert!(!came_after_it_was_dropped(&state, "b"), "another, from a phone");
        // The player is done with what it had before, not with this.
        let wanted = state.lock().unwrap().wanted;
        state.lock().unwrap().has_let_go(wanted - 1);
        assert!(state.lock().unwrap().dropped_start.as_ref().unwrap().gone.is_none());
        state.lock().unwrap().has_let_go(wanted);
        assert!(state.lock().unwrap().dropped_start.as_ref().unwrap().gone.is_some());
        // The player has let it go: a word of it can still be on its way, for a moment. After
        // that it's the same song sent back here, and the sound output stayed paused for it.
        state.lock().unwrap().dropped_start.as_mut().unwrap().gone = Some(Instant::now());
        assert!(came_after_it_was_dropped(&state, "a"));
        state.lock().unwrap().dropped_start.as_mut().unwrap().gone = Some(Instant::now() - Duration::from_secs(1));
        assert!(!came_after_it_was_dropped(&state, "a"));
        state.lock().unwrap().dropped_start.as_mut().unwrap().gone = None;
        state.lock().unwrap().want_anew();
        assert!(!came_after_it_was_dropped(&state, "a"), "play was pressed again");

        // Dropped for a device that then didn't answer, so this PC is asked for it after all.
        let wanted = {
            let mut guard = state.lock().unwrap();
            let wanted = guard.want_anew();
            guard.dropped_start = Some(DroppedStart { at: Instant::now(), gone: None, wanted, song: Some("a".into()) });
            wanted
        };
        state.lock().unwrap().ask_this_pc_for(&Start::song("a".into()), wanted - 1);
        assert!(came_after_it_was_dropped(&state, "a"), "a start from before is still dropped");
        state.lock().unwrap().ask_this_pc_for(&Start::song("a".into()), wanted);
        assert!(!came_after_it_was_dropped(&state, "a"));
    }

    #[test]
    fn music_not_heard_yet_can_be_asked_of_a_device_picked_meanwhile() {
        let state = asked_for("a");
        let ask = |start: &Start| {
            let mut guard = state.lock().unwrap();
            let wanted = guard.wanted;
            guard.ask_for(start, wanted);
            wanted
        };
        assert_eq!(asked_for_now(&state), None);
        // As it was asked for, with what follows it, from the place it was moved to.
        let songs = |position_ms| Start::Songs { uris: vec!["a".into(), "b".into()], position_ms, modes: None };
        ask(&songs(0));
        assert_eq!(asked_for_now(&state), Some(songs(0)));
        state.lock().unwrap().starting_here.as_mut().unwrap().seek_to = Some(("a".into(), 60_000));
        assert_eq!(asked_for_now(&state), Some(songs(60_000)));

        // A playlist leaves the song before it in the bar until this PC plays it.
        let list = Start::List { uri: "l".into(), first: None, modes: None };
        state.lock().unwrap().current_track_uri = Some("before".into());
        let wanted = ask(&list);
        assert_eq!(asked_for_now(&state), Some(list.clone()));

        // Another device took over by itself, so the music there is what is moved.
        state.lock().unwrap().plays_elsewhere = true;
        assert_eq!(asked_for_now(&state), None);
        state.lock().unwrap().plays_elsewhere = false;

        // Word of something older changes nothing. Once it's heard, it is moved as it plays.
        state.lock().unwrap().no_longer_asked_for(wanted - 1);
        assert_eq!(asked_for_now(&state), Some(list.clone()));
        go_where_it_was_moved(&state, "first of the list");
        assert_eq!(asked_for_now(&state), None);

        // Pause, or other music, and it isn't wanted any more.
        let wanted = ask(&list);
        state.lock().unwrap().want_anew();
        assert_eq!(asked_for_now(&state), None);
        state.lock().unwrap().ask_for(&list, wanted);
        assert_eq!(asked_for_now(&state), None, "asked for before that");
    }

    #[test]
    fn the_song_waits_in_the_bar_while_a_picked_device_is_asked_for_it() {
        let state = asked_for("a");
        let mut guard = state.lock().unwrap();
        let wanted = guard.want_anew();
        guard.ask_for(&Start::song("a".into()), wanted);
        assert!(!guard.on_its_way_to_a_picked_device(), "where it was asked for first");
        guard.asked_for.as_mut().unwrap().of_picked_device = true;
        assert!(guard.on_its_way_to_a_picked_device());
        // That device didn't answer, so this PC is asked for it.
        guard.ask_for(&Start::song("a".into()), wanted);
        assert!(!guard.on_its_way_to_a_picked_device());
        guard.asked_for.as_mut().unwrap().of_picked_device = true;
        guard.want_anew();
        assert!(!guard.on_its_way_to_a_picked_device(), "other music was asked for since");
    }

    #[tokio::test]
    async fn a_song_moved_in_before_it_is_heard_goes_there() {
        let state = asked_for("a");
        apply_seek_change(Arc::clone(&state), spotify::SpotifyApi::new(), 60_000).await.unwrap();
        {
            let guard = state.lock().unwrap();
            assert!(guard.playback_clock.is_held(), "it isn't heard yet");
            assert_eq!(guard.starting_here.as_ref().unwrap().seek_to, Some(("a".to_string(), 60_000)));
        }
        // The song before it, heard for a moment yet, isn't moved.
        assert_eq!(go_where_it_was_moved(&state, "before"), None);

        // Not sent yet, it starts there. In a list it isn't known with which song.
        assert_eq!(Start::song("a".into()).moved_to("a", 60_000), Some(Start::Songs { uris: vec!["a".into()], position_ms: 60_000, modes: None }));
        assert_eq!(Start::song("a".into()).moved_to("b", 60_000), None);
        assert_eq!(Start::List { uri: "l".into(), first: Some("a".into()), modes: None }.moved_to("a", 60_000), None);
    }
}

#[cfg(test)]
mod picked_device_tests {
    use super::*;

    fn gone() -> Result<()> {
        Err(anyhow!("no active device: Device not found"))
    }

    /// Asks a device that answers to the ids in `ready`, each from the given try on, and that
    /// Spotify lists as `listed` says. Gives the ids asked, and how it ended.
    async fn asked_until_ready(ready: &[(&str, usize)], listed: &[&str], give_up_after: Duration, wanted_for: usize) -> (Vec<String>, Result<String>) {
        let asked = RefCell::new(Vec::new());
        let looked = Cell::new(0);
        let (id, answer) = ask_until_ready(
            "old".into(),
            Duration::from_millis(5),
            give_up_after,
            || asked.borrow().len() < wanted_for,
            |id: String| {
                asked.borrow_mut().push(id.clone());
                let tries = asked.borrow().len();
                let there = ready.iter().any(|(known, from)| *known == id && tries >= *from);
                async move { if there { Ok(()) } else { gone() } }
            },
            |_| {
                let now = listed.get(looked.get()).or(listed.last()).map(|id| id.to_string());
                looked.set(looked.get() + 1);
                async move { now }
            },
        )
        .await;
        (asked.into_inner(), answer.map(|()| id))
    }

    /// Asks a device that takes the music as `how` says, look after look. Gives how often it was
    /// asked, how long it was looked at in all, and how that went.
    async fn asked_until_it_plays(how: &[RemoteStart], wanted: bool) -> (usize, u64, Result<RemoteStart>) {
        let (asked, looks, looked_for) = (Cell::new(0), Cell::new(0), Cell::new(0));
        let answer = ask_until_it_plays(
            || {
                asked.set(asked.get() + 1);
                std::future::ready(Ok(()))
            },
            |look_after| {
                looked_for.set(looked_for.get() + look_after.iter().sum::<u64>());
                looks.set(looks.get() + 1);
                std::future::ready(how[looks.get() - 1])
            },
            || wanted,
        )
        .await;
        (asked.get(), looked_for.get(), answer)
    }

    #[tokio::test]
    async fn a_picked_device_that_dropped_the_music_is_asked_once_more() {
        use RemoteStart::*;
        let (asked, _, answer) = asked_until_it_plays(&[Plays], true).await;
        assert!(asked == 1 && answer.is_ok());
        // The iPhone on 27 December: it took the music, and nothing was on 0.1 s later.
        let (asked, looked_for, answer) = asked_until_it_plays(&[HasNothing, Plays], true).await;
        assert!(asked == 2 && answer.is_ok());
        assert!(looked_for >= 3_000, "Spotify can take that long to say that music began");
        // A speaker that takes its time isn't started over.
        let (asked, looked_for, answer) = asked_until_it_plays(&[HasIt, Plays], true).await;
        assert!(asked == 1 && answer.is_ok());
        assert_eq!(looked_for, LOOK_AFTER.iter().sum::<u64>());
        // Nor is one that has the music and was paused there, or takes longer still.
        for how in [[HasIt, HasIt], [HasNothing, HasIt]] {
            assert_eq!(asked_until_it_plays(&how, true).await.2.unwrap(), HasIt);
        }
    }

    #[tokio::test]
    async fn music_that_was_moved_on_isnt_fetched_back() {
        use RemoteStart::*;
        let (asked, _, answer) = asked_until_it_plays(&[Elsewhere], true).await;
        assert_eq!((asked, answer.unwrap()), (1, Elsewhere));
        for how in [[HasNothing, Elsewhere], [HasIt, Elsewhere]] {
            assert_eq!(asked_until_it_plays(&how, true).await.2.unwrap(), Elsewhere, "nor started here");
        }
    }

    #[tokio::test]
    async fn music_a_picked_device_never_plays_starts_here() {
        use RemoteStart::*;
        for how in [[HasNothing, HasNothing], [HasIt, HasNothing]] {
            let (asked, _, answer) = asked_until_it_plays(&how, true).await;
            assert!(asked <= 2);
            // As when music is started on a device that doesn't answer.
            assert!(device_may_be_gone(&answer.unwrap_err()));
        }
        // Not once something else was pressed: that plays then.
        let (asked, _, answer) = asked_until_it_plays(&[HasNothing], false).await;
        assert!(asked == 1 && answer.is_ok());
    }

    #[tokio::test]
    async fn a_device_that_answers_is_asked_once() {
        let (asked, answer) = asked_until_ready(&[("old", 1)], &["old"], READY_WITHIN, 99).await;
        assert_eq!((asked.len(), answer.unwrap().as_str()), (1, "old"));
    }

    #[tokio::test]
    async fn an_app_opened_anew_is_asked_under_its_new_id_at_once() {
        let began = Instant::now();
        let (asked, answer) = asked_until_ready(&[("new", 1)], &["new"], Duration::ZERO, 99).await;
        assert_eq!(asked, ["old", "new"]);
        assert_eq!(answer.unwrap(), "new");
        assert!(began.elapsed() < Duration::from_millis(500), "nothing is waited for");
    }

    #[tokio::test]
    async fn a_device_still_getting_ready_is_waited_for() {
        let (asked, answer) = asked_until_ready(&[("new", 5)], &["old", "old", "new"], READY_WITHIN, 99).await;
        assert_eq!(asked, ["old", "old", "old", "new", "new"]);
        assert_eq!(answer.unwrap(), "new");
    }

    #[tokio::test]
    async fn a_device_that_never_answers_is_given_up_on() {
        let (asked, answer) = asked_until_ready(&[], &["old"], Duration::from_millis(60), 99).await;
        assert!(answer.is_err());
        assert!((2..=8).contains(&asked.len()), "{asked:?}");
        // One that wasn't just picked holds nothing up.
        assert_eq!(asked_until_ready(&[], &["old"], Duration::ZERO, 99).await.0, ["old"]);
        // Two ids listed in turn aren't asked without end.
        let (asked, _) = asked_until_ready(&[], &["new", "old", "new", "old"], Duration::ZERO, 99).await;
        assert_eq!(asked, ["old", "new"]);
    }

    #[tokio::test]
    async fn a_device_isn_t_asked_again_once_something_else_is_wanted() {
        let (asked, answer) = asked_until_ready(&[("old", 9)], &["old"], READY_WITHIN, 2).await;
        assert_eq!(asked.len(), 2);
        assert!(answer.is_err());
    }

    fn device(id: &str, name: &str) -> Device {
        Device { id: Some(id.into()), is_active: false, name: name.into(), device_type: "Smartphone".into(), volume_percent: None }
    }

    fn with_devices(devices: &[(&str, &str)]) -> AppState {
        let mut state = AppState::new(AppConfig { device_name: "Spotlight PC".into(), plays_here: true, ..AppConfig::default() }, Vec::new());
        state.shown_devices = devices.iter().map(|(id, name)| (id.to_string(), name.to_string())).collect();
        (state.available_device_ids, state.available_device_names) = state.shown_devices.iter().cloned().unzip();
        state
    }

    #[test]
    fn a_device_is_known_again_by_its_name() {
        let state = with_devices(&[("old", "iPhone"), ("tv", "TV")]);
        let phone = DeviceByName::of(&state, "old").unwrap();
        let id_in = |devices: &[Device]| phone.id_in(devices, "old");
        assert_eq!(id_in(&[device("tv", "TV"), device("new", "iPhone")]).as_deref(), Some("new"));
        // Spotify can go on listing the old one beside it.
        assert_eq!(id_in(&[device("old", "iPhone"), device("new", "iPhone")]).as_deref(), Some("new"));
        assert_eq!(id_in(&[device("old", "iPhone")]).as_deref(), Some("old"));
        assert_eq!(id_in(&[device("tv", "TV")]), None);
        assert!(DeviceByName::of(&state, "unknown").is_none());
    }

    #[test]
    fn another_device_of_the_same_name_isn_t_taken_for_the_picked_one() {
        let state = with_devices(&[("old", "iPhone"), ("other", "iPhone")]);
        let phone = DeviceByName::of(&state, "old").unwrap();
        assert_eq!(phone.id_in(&[device("other", "iPhone")], "old"), None);
        assert_eq!(phone.id_in(&[device("other", "iPhone"), device("new", "iPhone")], "old").as_deref(), Some("new"));
    }

    #[test]
    fn a_new_id_takes_the_old_one_s_place() {
        let mut state = with_devices(&[("old", "iPhone"), ("tv", "TV")]);
        state.preferred_device_id = Some("old".into());
        state.active_device_id = Some("tv".into());
        state.being_picked = Some(BeingPicked { device_id: "old".into(), is_this_pc: false, at: Instant::now() });
        let wanted = state.wanted;
        state.ask_for(&Start::song("a".into()), wanted);
        state.is_sent_to("tv", wanted);
        state.is_sent_to("old", wanted);
        state.goes_by_another_id("old", "new");
        assert_eq!(state.asked_for.as_ref().unwrap().sent_to, ["tv", "new"]);
        assert_eq!(state.available_device_ids, ["new", "tv"]);
        assert_eq!(state.shown_devices[0], ("new".to_string(), "iPhone".to_string()));
        assert_eq!(state.preferred_device_id.as_deref(), Some("new"));
        assert_eq!(state.active_device_id.as_deref(), Some("tv"));
        assert_eq!(state.being_picked.unwrap().device_id, "new");
    }

    /// Where music starts now, with `limit` seconds of a wait Spotify asked for.
    async fn starts_on(state: &Arc<StateMutex<AppState>>, limit: Option<u64>) -> Result<Option<String>> {
        let limit = move || limit.map(|retry_after_secs| spotify::RateLimitError { retry_after_secs });
        let wanted = state.lock().unwrap().wanted;
        other_device_to_start_on(state, &spotify::SpotifyApi::new(), wanted, limit).await
    }

    /// A computer where no music plays: "play X" with nothing on anywhere goes to the device
    /// that had some last, and never begins on it.
    #[tokio::test]
    async fn where_no_music_plays_it_goes_to_the_last_device_there() {
        let mut state = with_devices(&[("pc", "Desk"), ("phone", "iPhone")]);
        state.config.plays_here = false;
        state.playback_reported_at = Some(Instant::now());
        for name in ["iPhone", "Desk", "TV"] {
            assert!(state.note_played_on(name));
        }
        let state = Arc::new(StateMutex::new(state));
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("pc"), "the TV is off");
        // It didn't answer a moment ago.
        state.lock().unwrap().forget_unanswered_device("pc", None);
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("phone"));
        assert_eq!(state.lock().unwrap().last_device_for_another_app().unwrap().id, "phone");
        assert!(may_press(&state.lock().unwrap()).is_ok());
        assert!(starts_on(&state, Some(60)).await.unwrap_err().is::<spotify::RateLimitError>(), "in a wait nothing can be told");
        // The music is on one that never had any before.
        state.lock().unwrap().active_device_id = Some("speaker".into());
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("speaker"));
        let mut guard = state.lock().unwrap();
        guard.active_device_id = None;
        guard.config.last_played_on = vec!["TV".into()];
        assert!(guard.last_device_for_another_app().is_none());
        drop(guard);
        assert_eq!(starts_on(&state, None).await.unwrap_err().to_string(), NOT_PLAYED_HERE);
        // Where music does play, the user is asked, as before.
        let mut plays = with_devices(&[("phone", "iPhone")]);
        plays.note_played_on("iPhone");
        assert!(plays.last_device_for_another_app().is_none());
    }

    /// On a computer where no music plays, the song in the bar carries on on the phone. Pause, pressed before the
    /// phone was seen to play it, only put the bar back, and the phone played on.
    #[test]
    fn a_pause_knows_where_the_music_was_sent() {
        let mut state = with_devices(&[("phone", "iPhone")]);
        let wanted = state.want_anew();
        assert!(state.sent_elsewhere(wanted).is_none(), "nothing was asked for");
        state.ask_for(&Start::song("a".into()), wanted);
        assert!(state.sent_elsewhere(wanted).is_none(), "it isn't sent yet");
        state.is_sent_to("phone", wanted);
        // Pause is pressed.
        let now = state.want_anew();
        let sent = state.sent_elsewhere(wanted).unwrap();
        assert_eq!(sent.sent_to, ["phone"]);
        assert!(sent.start.begins_with("a") && !sent.start.begins_with("b"), "only the song that was sent is paused there");
        assert!(state.sent_elsewhere(now).is_none());
    }

    #[test]
    fn a_song_that_plays_elsewhere_now_waits_here_no_longer() {
        let mut state = with_devices(&[("phone", "iPhone")]);
        let waits = |state: &mut AppState| {
            state.parked = Some(left_off::LeftOff::default());
            state.queue_override_active = true;
            state.last_spotify_queue_refresh = Some(Instant::now());
        };
        waits(&mut state);
        state.unpark_for("a");
        assert!(state.parked.is_none() && !state.queue_override_active);
        assert!(state.last_spotify_queue_refresh.is_none(), "what comes next there is asked for");
        // Known already.
        state.spotify_queue_current_uri = Some("a".into());
        waits(&mut state);
        state.unpark_for("a");
        assert!(state.last_spotify_queue_refresh.is_some());
        // A list made by hand since isn't touched when nothing waited.
        state.queue_override_active = true;
        state.unpark_for("b");
        assert!(state.queue_override_active);
    }

    #[test]
    fn the_devices_that_had_music_are_kept_with_the_last_one_first() {
        let mut state = with_devices(&[]);
        for (name, is_news) in [("iPhone", true), ("iPhone", false), ("", false), ("Spotlight PC", false), ("TV", true), ("iPhone", true)] {
            assert_eq!(state.note_played_on(name), is_news, "{name}");
        }
        assert_eq!(state.config.last_played_on, ["iPhone", "TV"]);
        for name in ["a", "b", "c", "d"] {
            state.note_played_on(name);
        }
        assert_eq!(state.config.last_played_on, ["d", "c", "b", "a", "iPhone"]);
    }

    /// The device list offered a laptop nobody plays music from.
    #[test]
    fn a_computer_where_no_music_plays_is_in_no_list() {
        let listed = || vec![device("pc", "Spotlight PC"), device("phone", "iPhone"), device("other", "Spotlight PC")];
        let names = |state: &AppState| {
            let (devices, own) = state.devices_to_pick(listed());
            (devices.into_iter().filter_map(|device| device.id).collect::<Vec<_>>(), own)
        };
        let mut state = with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone")]);
        state.old_player_went_at = Instant::now().checked_sub(OLD_PLAYER_LINGERS).unwrap();
        state.elsewhere.own_id = Some("pc".into());
        assert_eq!(names(&state).1.as_deref(), Some("pc"));
        state.config.plays_here = false;
        assert_eq!(names(&state), (vec!["phone".into(), "other".into()], None), "another computer of the same name stays");
        // What is left of the player it had until just now, though Spotify still calls it the
        // active one.
        state.old_player_went_at = Instant::now();
        assert_eq!(names(&state), (vec!["phone".into()], None));
        let old = Device { is_active: true, ..device("old", "Spotlight PC") };
        assert_eq!(state.devices_to_pick(vec![old]).0.len(), 0);

        // It goes at once, wherever it was the one to play on.
        let own = || Some("pc".to_string());
        (state.active_device_id, state.preferred_device_id, state.device_id, state.local_device_id) = (own(), own(), own(), own());
        state.being_picked = Some(BeingPicked { device_id: "pc".into(), is_this_pc: true, at: Instant::now() });
        state.local_playing = true;
        assert_eq!(state.is_no_device_any_more([own(), own()]), [0], "its row goes from the screen too");
        assert_eq!(state.shown_devices, [("phone".to_string(), "iPhone".to_string())]);
        assert_eq!((&state.active_device_id, &state.preferred_device_id, &state.device_id, &state.local_device_id), (&None, &None, &None, &None));
        assert!(state.being_picked.is_none() && !state.local_playing && !state.local_volume_is_target());
        assert_eq!((state.available_device_ids.as_slice(), state.available_device_names.as_slice()), (&["phone".to_string()][..], &["iPhone".to_string()][..]));
    }

    /// Play, and the phone picked before the songs had come: the music started where it had
    /// been, and the phone took the song from before instead.
    #[tokio::test]
    async fn music_started_while_the_last_is_on_its_way_goes_to_the_picked_device() {
        let mut state = with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone")]);
        state.active_device_id = Some("phone".into());
        state.playback_reported_at = Some(Instant::now());
        let state = Arc::new(StateMutex::new(state));
        let picked = |id: &str, is_this_pc| state.lock().unwrap().being_picked = Some(BeingPicked { device_id: id.into(), is_this_pc, at: Instant::now() });

        picked("pc", true);
        assert_eq!(starts_on(&state, None).await.unwrap(), None);
        state.lock().unwrap().active_device_id = Some("tv".into());
        picked("phone", false);
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("phone"));
        state.lock().unwrap().being_picked = None;
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("tv"));
    }

    /// "Play it on the phone", from an assistant. Only that music goes there regardless.
    #[tokio::test]
    async fn music_another_app_asks_for_goes_to_the_device_it_named() {
        let mut state = with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone"), ("tv", "TV")]);
        state.active_device_id = Some("tv".into());
        state.playback_reported_at = Some(Instant::now());
        // Another device was picked by hand just before.
        state.being_picked = Some(BeingPicked { device_id: "tv".into(), is_this_pc: false, at: Instant::now() });
        let state = Arc::new(StateMutex::new(state));
        let named = |id: Option<&str>| {
            let mut guard = state.lock().unwrap();
            guard.start_on_once = Some((id.map_or(AskedOn::ThisPc, |id| AskedOn::Device(id.into())), None));
            guard.other_music_started();
        };

        named(Some("phone"));
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("phone"));
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("tv"), "the next one goes where the music is");
        named(None);
        assert_eq!(starts_on(&state, None).await.unwrap(), None, "this computer");
        // Other music picked in the window while that one waited for its turn.
        named(Some("phone"));
        let before = state.lock().unwrap().wanted;
        state.lock().unwrap().other_music_started();
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("tv"), "it isn't what was asked for on the phone");
        let late = other_device_to_start_on(&state, &spotify::SpotifyApi::new(), before, || None).await.unwrap();
        assert_eq!((late.as_deref(), state.lock().unwrap().from_afar == Some(before)), (Some("tv"), false));
        // There was nothing to start.
        let (hears, how_it_began) = tokio::sync::oneshot::channel();
        state.lock().unwrap().start_on_once = Some((AskedOn::Device("phone".into()), None));
        state.lock().unwrap().hears_how_it_begins = Some((None, hears));
        state.lock().unwrap().started_from_afar();
        assert_eq!(how_it_began.await.unwrap().unwrap_err(), NOTHING_TO_START);
        state.lock().unwrap().other_music_started();
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("tv"));
    }

    /// "Play my gym playlist", with the music on the phone. Its songs had to be read again and
    /// Spotify said to wait, so it began on a computer nobody sat at.
    #[tokio::test]
    async fn music_asked_for_from_afar_doesn_t_begin_here_for_want_of_an_answer() {
        let mut state = with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone")]);
        state.active_device_id = Some("phone".into());
        let state = Arc::new(StateMutex::new(state));
        let asked = |device: Option<RemoteDevice>| {
            let mut guard = state.lock().unwrap();
            guard.music_asked_from_afar(device.as_ref(), None, Instant::now());
            guard.other_music_started()
        };
        let named = |id: &str, name: &str| Some(RemoteDevice { id: id.into(), name: name.into(), this_computer: id == "pc" });

        asked(None);
        assert!(starts_on(&state, Some(60)).await.unwrap_err().is::<spotify::RateLimitError>());
        assert!(starts_on(&state, Some(60)).await.is_err(), "the same music, once the phone hasn't answered");
        state.lock().unwrap().want_anew();
        assert_eq!(starts_on(&state, Some(60)).await.unwrap(), None, "pressed at this computer, it plays here");
        asked(None);
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("phone"));
        state.lock().unwrap().want_anew();
        asked(named("pc", "Spotlight PC"));
        assert_eq!(starts_on(&state, Some(60)).await.unwrap(), None, "asked for here by name");
        asked(named("phone", "iPhone"));
        assert_eq!(starts_on(&state, Some(60)).await.unwrap().as_deref(), Some("phone"));
        {
            // The phone didn't answer, and Spotify said to wait as it was looked for.
            let guard = state.lock().unwrap();
            let limit = || Some(spotify::RateLimitError { retry_after_secs: 60 });
            assert!(guard.may_begin_here(guard.wanted, limit()).is_err());
            assert!(guard.may_begin_here(guard.wanted, None).is_ok());
            assert!(guard.may_begin_here(guard.wanted + 1, limit()).is_ok(), "pressed at this computer since");
        }
        {
            // The phone plays it. Then this computer is picked, which moves what plays: nothing
            // new is wanted.
            let mut guard = state.lock().unwrap();
            guard.this_pc_is_picked();
            assert!(guard.may_begin_here(guard.wanted, Some(spotify::RateLimitError { retry_after_secs: 60 })).is_ok());
        }

        // Nothing is known to have the music any more, though it had just before.
        state.lock().unwrap().active_device_id = None;
        state.lock().unwrap().being_picked = None;
        state.lock().unwrap().preferred_device_id = None;
        let wanted = asked(None);
        let told = std::cell::Cell::new(false);
        let as_it_asks = || told.replace(true).then_some(spotify::RateLimitError { retry_after_secs: 60 });
        assert!(other_device_to_start_on(&state, &spotify::SpotifyApi::new(), wanted, as_it_asks).await.is_err(), "told to wait as it was asked");
        state.lock().unwrap().music_is_on_this_pc("pc".into());
        assert!(state.lock().unwrap().from_afar.is_none(), "this computer has the music now");
    }

    /// "Play NF on my iPhone", and the phone had gone: it played out loud on another computer,
    /// and the answer said it was on the phone.
    #[tokio::test]
    async fn another_app_hears_that_its_device_didn_t_answer() {
        let mut state = with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone")]);
        state.active_device_id = Some("phone".into());
        let state = Arc::new(StateMutex::new(state));
        let asked = |device: Option<RemoteDevice>| {
            let (hears, how_it_began) = tokio::sync::oneshot::channel();
            let mut guard = state.lock().unwrap();
            guard.music_asked_from_afar(device.as_ref(), Some(hears), Instant::now());
            guard.other_music_started();
            how_it_began
        };
        let wanted = || state.lock().unwrap().wanted;
        let phone = || Some(RemoteDevice { id: "phone".into(), name: "iPhone".into(), this_computer: false });

        for device in [phone(), None] {
            let mut how_it_began = asked(device);
            assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("phone"));
            let name = forget_unanswered_device(&state, "phone", None);
            let now = wanted();
            let result = may_begin_here_instead(&state, now, didnt_answer(&name)).map(|_| StartedOn::ThisPc);
            state.lock().unwrap().tell_how_it_began(now + 1, &Ok(StartedOn::ThisPc));
            assert!(how_it_began.try_recv().is_err(), "that was other music");
            state.lock().unwrap().tell_how_it_began(now, &result);
            assert_eq!(how_it_began.await.unwrap().unwrap_err(), "iPhone didn't answer, so nothing was started");
            let mut guard = state.lock().unwrap();
            guard.active_device_id = Some("phone".into());
            guard.unanswered_devices.clear();
            // It's over by now, as `start_on_best_device` sees to.
            guard.being_picked = None;
        }
        // The same at this computer: it plays here instead.
        state.lock().unwrap().want_anew();
        assert!(may_begin_here_instead(&state, wanted(), didnt_answer("iPhone")).is_ok());

        // Another start took its place, or it was pressed away before it was sent.
        let how_it_began = asked(None);
        state.lock().unwrap().other_music_started();
        assert!(how_it_began.await.is_err());
        let how_it_began = asked(None);
        let now = wanted();
        state.lock().unwrap().want_anew();
        state.lock().unwrap().tell_how_it_began(now, &Ok(StartedOn::ThisPc));
        assert_eq!(how_it_began.await.unwrap().unwrap_err(), OTHER_MUSIC_MEANWHILE);

        // Asked again with no device named, the phone still counts as gone, and nothing else has
        // the music. This computer had it last, before the phone, which is no reason to play here.
        let active = |id: &str, name: &str| Device { is_active: true, ..device(id, name) };
        forget_unanswered_device(&state, "phone", None);
        assert!(!state.lock().unwrap().may_have_the_music(&active("phone", "iPhone")));
        assert!(state.lock().unwrap().may_have_the_music(&active("tv", "TV")));
        state.lock().unwrap().local_device_id = Some("pc".into());
        state.lock().unwrap().preferred_device_id = Some("pc".into());
        state.lock().unwrap().playback_reported_at = Some(Instant::now());
        let _hears = asked(None);
        let error = starts_on(&state, None).await.unwrap_err().to_string();
        assert_eq!(error, CANT_ASK_WHERE_IT_IS, "there's no sign-in here to ask with");
        assert_eq!(playback_trouble(&error), error, "shown as it is");
        state.lock().unwrap().want_anew();
        assert_eq!(starts_on(&state, None).await.unwrap(), None, "pressed at this computer, it plays here");
        // Music that is here goes on being asked for here.
        state.lock().unwrap().music_is_on_this_pc("pc".into());
        let _hears = asked(None);
        assert_eq!(starts_on(&state, None).await.unwrap(), None);
    }

    /// The phone had gone, so nothing was started, and the song waited in the laptop's bar. "Try
    /// again" then played it there.
    #[test]
    fn another_app_doesn_t_pick_up_a_song_the_phone_had() {
        let mut state = with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone")]);
        state.local_device_id = Some("pc".into());
        assert!(may_press(&state).is_ok(), "nothing waits");
        state.now_playing = Some(FullTrack { uri: "spotify:track:x".into(), ..FullTrack::default() });
        state.current_track_uri = Some("spotify:track:x".into());
        let state = Arc::new(StateMutex::new(state));
        for (last, is_ok) in [(Some("pc"), true), (None, false), (Some("phone"), false)] {
            state.lock().unwrap().parked = None;
            state.lock().unwrap().preferred_device_id = last.map(Into::into);
            let left_off = left_off_now(&state).unwrap();
            let mut guard = state.lock().unwrap();
            // Kept through a restart.
            guard.parked = serde_json::from_str(&serde_json::to_string(&left_off).unwrap()).unwrap();
            guard.preferred_device_id = None;
            assert_eq!(may_press(&guard).is_ok(), is_ok, "{last:?} had it last");
        }
        let mut guard = state.lock().unwrap();
        let wanted = guard.wanted;
        guard.starting_here = Some(StartingHere { began: Instant::now(), wanted, sent: false, reached: false, loaded: false, seek_to: None, played_elsewhere: false });
        assert!(may_press(&guard).is_ok(), "play was pressed at this computer a moment ago");
    }

    /// The same with a song this computer had last: the app asked for that very one on the phone,
    /// or for any other, and heard that nothing was started.
    #[test]
    fn a_song_that_was_not_for_here_isn_t_picked_up_here() {
        let on = |id: &str| RemoteDevice { id: id.into(), name: id.into(), this_computer: id == "pc" };
        let fresh = || {
            let mut state = with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone")]);
            state.local_device_id = Some("pc".into());
            state.preferred_device_id = Some("pc".into());
            state.now_playing = Some(FullTrack { uri: "spotify:track:x".into(), ..FullTrack::default() });
            state.current_track_uri = Some("spotify:track:x".into());
            state
        };
        let parked_now = |state: AppState| {
            let state = Arc::new(StateMutex::new(state));
            let left_off = left_off_now(&state).unwrap();
            let mut state = std::mem::replace(&mut *state.lock().unwrap(), with_devices(&[]));
            state.parked = Some(left_off);
            state.active_device_id = None;
            state
        };
        for device in [None, Some(on("phone"))] {
            // It waited in the bar already, or it's put there once nothing plays.
            let mut waited = parked_now(fresh());
            assert!(may_press(&waited).is_ok(), "this computer had it last");
            waited.music_asked_from_afar(device.as_ref(), None, Instant::now());
            let mut later = fresh();
            later.music_asked_from_afar(device.as_ref(), None, Instant::now());
            for mut state in [parked_now(waited), parked_now(later)] {
                assert!(may_press(&state).is_err());
                state.this_pc_is_picked();
                assert!(may_press(&state).is_ok(), "this computer was picked for it");
            }
        }
        // Spotify still has it on this computer, whose player has let go of it, so no song waits
        // in the bar. The same goes for a move to the phone that came to nothing.
        let mut state = fresh();
        assert!(may_press(&state).is_ok());
        state.keep_away_from_here();
        assert!(may_press(&state).is_err());
        state.active_device_id = Some("phone".into());
        assert!(may_press(&state).is_ok(), "the phone has it, and hears of the press");
        // Paused in this computer's player, or by it.
        assert!(is_for_here_or_there(Some(true), false, false) && !is_for_here_or_there(Some(true), true, false));

        let mut state = fresh();
        state.music_asked_from_afar(Some(&on("phone")), None, Instant::now());
        state.music_is_on_this_pc("pc".into());
        assert!(may_press(&parked_now(state)).is_ok(), "it was played here since");
        let mut state = fresh();
        state.music_asked_from_afar(Some(&on("pc")), None, Instant::now());
        assert!(may_press(&parked_now(state)).is_ok(), "this computer was named");
    }

    /// Nothing was started on the phone. Asked again with no device named, or told to resume, it
    /// goes to another device that has the music by now, and not here, whatever Spotify says.
    #[tokio::test]
    async fn music_that_was_not_for_here_begins_here_only_by_name() {
        let state = Arc::new(StateMutex::new(with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone")])));
        state.lock().unwrap().local_device_id = Some("pc".into());
        let asked = |device: Option<&RemoteDevice>| {
            let mut guard = state.lock().unwrap();
            guard.music_asked_from_afar(device, None, Instant::now());
            guard.other_music_started()
        };
        let pc = RemoteDevice { id: "pc".into(), name: "Spotlight PC".into(), this_computer: true };
        let phone = RemoteDevice { id: "phone".into(), name: "iPhone".into(), this_computer: false };
        asked(Some(&phone));
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("phone"));
        forget_unanswered_device(&state, "phone", None);
        state.lock().unwrap().being_picked = None;

        // Spotify has the music on this computer.
        state.lock().unwrap().active_device_id = Some("pc".into());
        asked(None);
        assert_eq!(starts_on(&state, None).await.unwrap_err().to_string(), NO_DEVICE_HAS_IT);
        let resumed = state.lock().unwrap().want_anew();
        state.lock().unwrap().from_afar = Some(resumed);
        assert_eq!(starts_on(&state, None).await.unwrap_err().to_string(), NO_DEVICE_HAS_IT);
        state.lock().unwrap().want_anew();
        assert_eq!(starts_on(&state, None).await.unwrap(), None, "pressed at this computer");
        state.lock().unwrap().active_device_id = Some("tv".into());
        asked(None);
        assert_eq!(starts_on(&state, None).await.unwrap().as_deref(), Some("tv"));
        state.lock().unwrap().active_device_id = Some("pc".into());
        asked(Some(&pc));
        assert_eq!(starts_on(&state, None).await.unwrap(), None, "named");
        state.lock().unwrap().music_is_on_this_pc("pc".into());
        asked(None);
        assert_eq!(starts_on(&state, None).await.unwrap(), None, "it has been here since");
    }

    #[test]
    fn another_app_is_answered_before_it_gives_up() {
        let asked = |ago: u64| Instant::now().checked_sub(Duration::from_secs(ago));
        let Some((just_now, long_ago)) = asked(0).zip(asked(9)) else { return };
        assert!(left_of(PLAY_ANSWERED_WITHIN, just_now) > Duration::from_secs(6));
        assert_eq!(left_of(PLAY_ANSWERED_WITHIN, long_ago), Duration::from_millis(400));
        assert!(LOOKED_WITHIN + left_of(PRESS_ANSWERED_WITHIN, long_ago) < Duration::from_secs(4));
    }

    #[test]
    fn another_app_doesn_t_press_on_while_other_devices_can_t_be_told() {
        let limit = || Some(spotify::RateLimitError { retry_after_secs: 60 });
        let mut state = with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone")]);
        state.active_device_id = Some("phone".into());
        assert!(can_be_steered(&state, None).is_ok());
        assert!(can_be_steered(&state, limit()).unwrap_err().starts_with(spotify::ASKED_TO_WAIT));
        let wanted = state.wanted;
        state.starting_here = Some(StartingHere { began: Instant::now(), wanted, sent: true, reached: true, loaded: false, seek_to: None, played_elsewhere: false });
        assert!(can_be_steered(&state, limit()).is_ok(), "the music is on its way to this computer's own player");

        let error = anyhow::Error::from(limit().unwrap());
        assert!(may_carry_on_here(&error, false));
        assert!(!may_carry_on_here(&error, true), "the first word of a wait can come as the answer to the press");
        assert!(!may_carry_on_here(&anyhow!("no active device"), false));
    }

    #[test]
    fn another_app_s_press_goes_by_a_fresh_look_when_nothing_tells_of_changes() {
        let mut state = with_devices(&[("phone", "iPhone")]);
        assert!(state.last_look_is_old(), "never asked");
        state.playback_reported_at = Some(Instant::now());
        assert!(!state.last_look_is_old());
        let Some(before) = Instant::now().checked_sub(PLAYBACK_REPORT_FRESH) else { return };
        state.playback_reported_at = Some(before);
        assert!(state.last_look_is_old());
        let wanted = state.wanted;
        state.starting_here = Some(StartingHere { began: Instant::now(), wanted, sent: true, reached: true, loaded: false, seek_to: None, played_elsewhere: false });
        assert!(!state.last_look_is_old(), "the music is on its way here, as this computer knows best");

        let ago = |secs| Some(Duration::from_secs(secs));
        assert!(!look_is_old(true, false, ago(170)), "Spotify would have said");
        // A song that couldn't be started waits here, and the phone it was meant for played on.
        // "Resume" then played it here.
        assert!(look_is_old(true, true, ago(2)));
        assert!(!look_is_old(true, true, ago(0)), "just looked");
    }

    /// A phone still getting ready when "play it on this computer" came got the song after it.
    #[test]
    fn a_device_another_app_names_takes_the_place_of_one_picked_before() {
        let mut state = with_devices(&[("pc", "Spotlight PC"), ("phone", "iPhone"), ("tv", "TV")]);
        let named = |id: &str| RemoteDevice { id: id.into(), name: id.into(), this_computer: id == "pc" };
        let at = Instant::now();
        state.being_picked = Some(BeingPicked { device_id: "tv".into(), is_this_pc: false, at });
        state.music_asked_from_afar(None, None, at);
        assert_eq!(state.picked_now().unwrap().device_id, "tv", "none was named");
        state.music_asked_from_afar(Some(&named("pc")), None, at);
        assert!(state.picked_now().is_none());
        state.music_asked_from_afar(Some(&named("phone")), None, at);
        assert_eq!(state.picked_now().unwrap().device_id, "phone");
        assert_eq!(state.start_on_once, Some((AskedOn::Device("phone".into()), None)));
    }

    /// "Move it to the iPhone" pressed whichever row had the phone's place in a newer list, or
    /// none at all while the library was still loading.
    #[test]
    fn a_device_another_app_names_is_found_in_the_list_on_screen() {
        let mut state = with_devices(&[("phone", "iPhone"), ("tv", "TV")]);
        state.available_device_ids.reverse();
        state.available_device_names.reverse();
        let named = |id: &str, name: &str| RemoteDevice { id: id.into(), name: name.into(), this_computer: false };
        assert_eq!(state.shown_row_of(named("phone", "iPhone")), 0);
        assert_eq!(state.shown_row_of(named("tv", "TV")), 1);
        state.shown_devices.clear();
        let row = state.shown_row_of(named("phone", "iPhone"));
        assert_eq!(state.shown_devices[row], ("phone".to_string(), "iPhone".to_string()));
        assert_eq!(state.shown_row_of(named("phone", "iPhone")), row, "asked again");
    }

    /// The music leaves this PC before Spotify has been asked how things stood, so it's noted
    /// from what this PC knows.
    #[test]
    fn what_played_here_is_noted_before_it_leaves() {
        let song = |id: &str| FullTrack { uri: format!("spotify:track:{id}"), ..FullTrack::default() };
        let mut state = with_devices(&[("phone", "iPhone")]);
        assert!(MovingSong::here(&Arc::new(StateMutex::new(with_devices(&[])))).is_none(), "nothing plays");
        state.current_track_uri = Some("spotify:track:now".into());
        state.spotify_queue_current_uri = Some("spotify:track:now".into());
        state.spotify_queue_tracks = Some(vec![song("next"), song("after")]);
        state.rows_from_own_player = true;
        state.left_off_modes = (true, "off".into());
        let state = Arc::new(StateMutex::new(state));
        let now = MovingSong::here(&state).unwrap();
        assert!(now.shuffled);
        let list = moving_list(&state, &now, None, true).unwrap();
        assert_eq!(list.uris, ["spotify:track:now", "spotify:track:next", "spotify:track:after"]);
    }

    /// This PC picked and a song played on it, then the music taken to the phone there: the next
    /// song came back here for the pick.
    #[test]
    fn a_pick_of_this_pc_is_over_once_the_music_is_here() {
        let mut state = with_devices(&[("phone", "iPhone")]);
        let picked = |device_id: &str, is_this_pc| Some(BeingPicked { device_id: device_id.into(), is_this_pc, at: Instant::now() });
        state.being_picked = picked("pc", true);
        state.music_is_on_this_pc("pc".into());
        assert!(state.picked_now().is_none());
        // One still on its way to another device is not.
        state.being_picked = picked("phone", false);
        state.music_is_on_this_pc("pc".into());
        assert!(state.picked_now().is_some());
    }

    #[test]
    fn a_pick_left_over_is_soon_forgotten() {
        let mut state = with_devices(&[("phone", "iPhone")]);
        let Some(long_ago) = Instant::now().checked_sub(PICK_STANDS_FOR) else { return };
        state.being_picked = Some(BeingPicked { device_id: "phone".into(), is_this_pc: false, at: long_ago });
        assert!(state.picked_now().is_none());
        state.being_picked.as_mut().unwrap().at = Instant::now();
        assert!(state.picked_now().is_some());
    }

    /// A slow phone took the music and only its answer was late. Asked again, its song began
    /// a second time.
    #[tokio::test]
    async fn what_was_done_late_isn_t_asked_again() {
        let late = || within(Duration::ZERO, std::future::pending());
        assert!(or_done_late(late().await, async { true }).await.is_ok());
        let still_not = or_done_late(late().await, async { false }).await.unwrap_err();
        assert!(device_is_gone(&still_not), "it's asked again");
        assert!(or_done_late(gone(), async { panic!("it wasn't there to do it") }).await.is_err());
        assert!(or_done_late(Ok(()), async { panic!("it answered") }).await.is_ok());

        let start = Start::Songs { uris: vec!["spotify:track:x".into()], position_ms: 0, modes: None };
        let list = Start::List { uri: "spotify:playlist:p".into(), first: None, modes: None };
        let ago = Duration::from_secs(5);
        assert!(begun_since(&start, &playing("spotify:track:x", 90_000, true), ago));
        assert!(begun_since(&list, &playing("spotify:track:y", 3_000, true), ago));
        assert!(!begun_since(&list, &playing("spotify:track:y", 90_000, true), ago), "what it had on before");
        assert!(!begun_since(&start, &playing("spotify:track:x", 0, false), ago), "paused");
    }

    fn playing(song: &str, progress_ms: i32, is_playing: bool) -> PlaybackState {
        PlaybackState {
            is_playing,
            progress_ms: Some(progress_ms),
            item: Some(FullTrack { uri: song.into(), ..FullTrack::default() }),
            shuffle_state: false,
            repeat_state: "off".into(),
            context: None,
            device: None,
        }
    }

    /// The device can take seconds to get ready, and the music plays on here in that time.
    #[test]
    fn the_bar_s_song_moves_and_spotify_says_what_kind_of_list_it_is() {
        let music = |song: &str, follows: &[&str], from_a_playlist, position_ms| Moving {
            song: MovingSong { uri: song.into(), shuffled: false, from_a_playlist },
            list: Some(MovingList { uris: std::iter::once(&song).chain(follows).map(|uri| uri.to_string()).collect(), from_a_playlist }),
            position_ms,
            playing: true,
        };
        let uris = |music: &Moving| music.list.as_ref().unwrap().uris.clone();
        // The next song has begun since Spotify was asked.
        let both = Moving::by_both(Some(music("b", &["c"], true, 2_000)), Some(music("a", &["b", "c"], false, 200_000))).unwrap();
        assert_eq!((both.song.uri.as_str(), both.position_ms), ("b", 2_000));
        assert_eq!(uris(&both), ["b", "c"]);
        assert!(!both.list.unwrap().from_a_playlist);
        // The bar doesn't know what follows.
        let both = Moving::by_both(Some(music("a", &[], true, 9_000)), Some(music("a", &["b"], false, 1_000))).unwrap();
        assert_eq!((uris(&both), both.position_ms), (vec!["a".to_string(), "b".to_string()], 9_000));
        // Only one of them says anything.
        assert_eq!(Moving::by_both(None, Some(music("a", &["b"], false, 1_000))).unwrap().position_ms, 1_000);
        assert!(Moving::by_both(None, None).is_none());
    }

    #[test]
    fn a_move_gives_way_to_music_started_since() {
        let state = Arc::new(StateMutex::new(with_devices(&[("phone", "iPhone")])));
        let this_move = DeviceMove::starting(&state);
        assert!(!this_move.other_music_started(&state));
        // Pausing the music doesn't: it goes to the device paused.
        state.lock().unwrap().pressed_generation += 1;
        assert!(!this_move.other_music_started(&state) && this_move.is_the_last_pick(&state));
        state.lock().unwrap().other_music_started();
        assert!(this_move.other_music_started(&state) && this_move.is_the_last_pick(&state));
        state.lock().unwrap().device_switch_generation += 1;
        assert!(!this_move.is_the_last_pick(&state));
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
