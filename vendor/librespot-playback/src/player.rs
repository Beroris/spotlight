use std::{
    cell::RefCell,
    collections::HashMap,
    fmt, fs,
    fs::File,
    future::Future,
    io::{self, Read, Seek, SeekFrom},
    mem,
    pin::Pin,
    process::exit,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};

#[cfg(feature = "passthrough-decoder")]
use crate::decoder::PassthroughDecoder;
use crate::{
    audio::{AudioDecrypt, AudioFetchParams, AudioFile, StreamLoaderController},
    audio_backend::Sink,
    config::{Bitrate, NormalisationMethod, NormalisationType, PlayerConfig},
    convert::Converter,
    core::{Error, FileId, Session, SpotifyId, SpotifyUri, util::SeqGenerator},
    decoder::{AudioDecoder, AudioPacket, AudioPacketPosition, SymphoniaDecoder},
    local_file::{LocalFileLookup, create_local_file_lookup},
    metadata::audio::{AudioFileFormat, AudioFiles, AudioItem},
    mixer::VolumeGetter,
};
use futures_util::{
    FutureExt, StreamExt, future, future::FusedFuture, stream::futures_unordered::FuturesUnordered,
};
use librespot_metadata::{audio::UniqueFields, track::Tracks};

use symphonia::core::io::MediaSource;
use symphonia::core::probe::Hint;
use tokio::sync::{mpsc, oneshot};

use crate::SAMPLES_PER_SECOND;
// Spotlight: songs fading into each other. See SPOTLIGHT-CHANGES.md.
pub use crate::crossfade::set_crossfade;
use crate::crossfade::{self, FadingSong, Tail};
// Spotlight: songs Spotify won't hand over. See SPOTLIGHT-CHANGES.md.
pub use crate::refused::NotNow;
use crate::refused::{self, Refusals, WhyNot};

const PRELOAD_NEXT_TRACK_BEFORE_END_DURATION_MS: u32 = 30000;
pub const DB_VOLTAGE_RATIO: f64 = 20.0;
pub const PCM_AT_0DBFS: f64 = 1.0;

// Spotify inserts a custom Ogg packet at the start with custom metadata values, that you would
// otherwise expect in Vorbis comments. This packet isn't well-formed and players may balk at it.
const SPOTIFY_OGG_HEADER_END: u64 = 0xa7;

const LOAD_HANDLES_POISON_MSG: &str = "load handles mutex should not be poisoned";

pub type PlayerResult = Result<(), Error>;

pub struct Player {
    commands: Option<mpsc::UnboundedSender<PlayerCommand>>,
    /// Spotlight: how many commands were sent that the player hasn't taken yet.
    waiting: Arc<AtomicUsize>,
    thread_handle: Option<thread::JoinHandle<()>>,
}

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub enum SinkStatus {
    Running,
    Closed,
    TemporarilyClosed,
}

pub type SinkEventCallback = Box<dyn Fn(SinkStatus) + Send>;

struct PlayerInternal {
    session: Session,
    config: PlayerConfig,
    commands: mpsc::UnboundedReceiver<PlayerCommand>,
    /// Spotlight: see [`Player::waiting`].
    waiting: Arc<AtomicUsize>,
    load_handles: Arc<Mutex<HashMap<thread::ThreadId, thread::JoinHandle<()>>>>,

    state: PlayerState,
    preload: PlayerPreload,
    sink: Box<dyn Sink>,
    sink_status: SinkStatus,
    sink_event_callback: Option<SinkEventCallback>,
    volume_getter: Box<dyn VolumeGetter + Send>,
    event_senders: Vec<mpsc::UnboundedSender<PlayerEvent>>,
    converter: Converter,

    normalisation_integrators: [f64; 2],
    normalisation_peaks: [f64; 2],
    normalisation_channel: usize,
    normalisation_knee_factor: f64,

    auto_normalise_as_album: bool,

    player_id: usize,
    play_request_id_generator: SeqGenerator<u64>,
    last_progress_update: Instant,

    local_file_lookup: Arc<LocalFileLookup>,

    /// Spotlight: the song before, ended early and still sounding while the next one fades in.
    fading: Option<FadingSong>,
    /// Spotlight: the end of the song playing, read ahead to find where its sound stops.
    tail: Option<Tail>,

    /// Spotlight: the songs Spotify wouldn't hand over lately. The loaders write to it as well.
    refusals: Arc<Mutex<Refusals>>,
    /// Spotlight: stands in for Spotify in the tests.
    #[cfg(test)]
    stand_in: Option<tests::StandIn>,
}

static PLAYER_COUNTER: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Spotlight: on a player's own thread, its [`Player::waiting`].
    static WAITING_HERE: RefCell<Option<Arc<AtomicUsize>>> = const { RefCell::new(None) };
}

/// Spotlight: whether the player this is asked by, from its sink, has been sent a command it
/// hasn't taken yet. It takes none while the sink keeps it. A sink that is paused and waits for
/// the player to hear of that would wait for itself.
pub fn a_command_waits() -> bool {
    WAITING_HERE.with_borrow(|waiting| {
        waiting
            .as_ref()
            .is_some_and(|waiting| waiting.load(Ordering::SeqCst) > 0)
    })
}

/// Spotlight: goes up each time the player moves to a new place in the music, a seek or a
/// load, just before it says so. Everything handed to the sink after that comes from the new
/// place, so the sink can tell what to drop without waiting for the event to be read.
pub static POSITION_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Spotlight: the last of the app's skips that turned out to move nothing, by the number the
/// app gave it, or 0. The sink drops what comes after a skip until the player moves. For this
/// one no move comes, the song playing goes on, and the sink is to hear it from here on. A
/// skip made since has another number and isn't ended by this.
pub static SKIP_THAT_MOVED_NOTHING: AtomicU64 = AtomicU64::new(0);

/// The numbers only go up, and two presses can be answered out of order: the answer to the
/// earlier one doesn't take the place of the later one's.
pub fn a_skip_moved_nothing(skip: u64) {
    SKIP_THAT_MOVED_NOTHING.fetch_max(skip, Ordering::SeqCst);
}

enum PlayerCommand {
    Load {
        track_id: SpotifyUri,
        play: bool,
        position_ms: u32,
    },
    Preload {
        track_id: SpotifyUri,
    },
    Play,
    Pause,
    Stop,
    Seek(u32),
    SetSession(Session),
    AddEventSender(mpsc::UnboundedSender<PlayerEvent>),
    SetSinkEventCallback(Option<SinkEventCallback>),
    EmitVolumeChangedEvent(u16),
    SetAutoNormaliseAsAlbum(bool),
    EmitSessionDisconnectedEvent {
        connection_id: String,
        user_name: String,
    },
    EmitSessionConnectedEvent {
        connection_id: String,
        user_name: String,
    },
    EmitSessionClientChangedEvent {
        client_id: String,
        client_name: String,
        client_brand_name: String,
        client_model_name: String,
    },
    EmitFilterExplicitContentChangedEvent(bool),
    EmitShuffleChangedEvent(bool),
    EmitRepeatChangedEvent {
        context: bool,
        track: bool,
    },
    EmitAutoPlayChangedEvent(bool),
    /// Spotlight: see `PlayerInternal::stand_in`.
    #[cfg(test)]
    SetStandIn(tests::StandIn, Refusals),
}

#[derive(Debug, Clone)]
pub enum PlayerEvent {
    // Play request id changed
    PlayRequestIdChanged {
        play_request_id: u64,
    },
    // Fired when the player is stopped (e.g. by issuing a "stop" command to the player).
    Stopped {
        play_request_id: u64,
        track_id: SpotifyUri,
    },
    // The player is delayed by loading a track.
    Loading {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    // The player is preloading a track.
    Preloading {
        track_id: SpotifyUri,
    },
    // The player is playing a track.
    // This event is issued at the start of playback of whenever the position must be communicated
    // because it is out of sync. This includes:
    // start of a track
    // un-pausing
    // after a seek
    // after a buffer-underrun
    Playing {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    // The player entered a paused state.
    Paused {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    // The player thinks it's a good idea to issue a preload command for the next track now.
    // This event is intended for use within spirc.
    TimeToPreloadNextTrack {
        play_request_id: u64,
        track_id: SpotifyUri,
    },
    // The player reached the end of a track.
    // This event is intended for use within spirc. Spirc will respond by issuing another command.
    EndOfTrack {
        play_request_id: u64,
        track_id: SpotifyUri,
    },
    // The player was unable to load the requested track.
    // Spotlight: only for a song that itself can't play, and never while paused.
    Unavailable {
        play_request_id: u64,
        track_id: SpotifyUri,
    },
    /// Spotlight: the song isn't playing, for a reason that says nothing about the song. The
    /// player stays on it.
    Refused {
        play_request_id: u64,
        track_id: SpotifyUri,
        why: NotNow,
        /// When the player tries again by itself. `None`: not until something is pressed.
        retry_in: Option<Duration>,
        /// The song was to load paused, or was paused while it waited. It's tried again on play,
        /// so there's nothing to tell anyone, and `why` means nothing.
        paused: bool,
    },
    // The mixer volume was set to a new level.
    VolumeChanged {
        volume: u16,
    },
    PositionCorrection {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    /// Requires `PlayerConfig::position_update_interval` to be set to Some.
    /// Once set this event will be sent periodically while playing the track to inform about the
    /// current playback position
    PositionChanged {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    Seeked {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    TrackChanged {
        audio_item: Box<AudioItem>,
    },
    SessionConnected {
        connection_id: String,
        user_name: String,
    },
    SessionDisconnected {
        connection_id: String,
        user_name: String,
    },
    SessionClientChanged {
        client_id: String,
        client_name: String,
        client_brand_name: String,
        client_model_name: String,
    },
    ShuffleChanged {
        shuffle: bool,
    },
    RepeatChanged {
        context: bool,
        track: bool,
    },
    AutoPlayChanged {
        auto_play: bool,
    },
    FilterExplicitContentChanged {
        filter: bool,
    },
}

impl PlayerEvent {
    pub fn get_play_request_id(&self) -> Option<u64> {
        use PlayerEvent::*;
        match self {
            Loading {
                play_request_id, ..
            }
            | Unavailable {
                play_request_id, ..
            }
            | Refused {
                play_request_id, ..
            }
            | Playing {
                play_request_id, ..
            }
            | TimeToPreloadNextTrack {
                play_request_id, ..
            }
            | EndOfTrack {
                play_request_id, ..
            }
            | Paused {
                play_request_id, ..
            }
            | Stopped {
                play_request_id, ..
            }
            | PositionCorrection {
                play_request_id, ..
            }
            | Seeked {
                play_request_id, ..
            } => Some(*play_request_id),
            _ => None,
        }
    }
}

pub type PlayerEventChannel = mpsc::UnboundedReceiver<PlayerEvent>;

#[inline]
pub fn db_to_ratio(db: f64) -> f64 {
    f64::powf(10.0, db / DB_VOLTAGE_RATIO)
}

#[inline]
pub fn ratio_to_db(ratio: f64) -> f64 {
    ratio.log10() * DB_VOLTAGE_RATIO
}

pub fn duration_to_coefficient(duration: Duration) -> f64 {
    f64::exp(-1.0 / (duration.as_secs_f64() * SAMPLES_PER_SECOND as f64))
}

pub fn coefficient_to_duration(coefficient: f64) -> Duration {
    Duration::from_secs_f64(-1.0 / f64::ln(coefficient) / SAMPLES_PER_SECOND as f64)
}

#[derive(Clone, Copy, Debug)]
pub struct NormalisationData {
    // Spotify provides these as `f32`, but audio metadata can contain up to `f64`.
    // Also, this negates the need for casting during sample processing.
    pub track_gain_db: f64,
    pub track_peak: f64,
    pub album_gain_db: f64,
    pub album_peak: f64,
}

impl Default for NormalisationData {
    fn default() -> Self {
        Self {
            track_gain_db: 0.0,
            track_peak: 1.0,
            album_gain_db: 0.0,
            album_peak: 1.0,
        }
    }
}

impl NormalisationData {
    fn parse_from_ogg<T: Read + Seek>(mut file: T) -> io::Result<NormalisationData> {
        const SPOTIFY_NORMALIZATION_HEADER_START_OFFSET: u64 = 144;
        const NORMALISATION_DATA_SIZE: usize = 16;

        let newpos = file.seek(SeekFrom::Start(SPOTIFY_NORMALIZATION_HEADER_START_OFFSET))?;
        if newpos != SPOTIFY_NORMALIZATION_HEADER_START_OFFSET {
            error!(
                "NormalisationData::parse_from_file seeking to {SPOTIFY_NORMALIZATION_HEADER_START_OFFSET} but position is now {newpos}"
            );

            error!("Falling back to default (non-track and non-album) normalisation data.");

            return Ok(NormalisationData::default());
        }

        let mut buf = [0u8; NORMALISATION_DATA_SIZE];

        file.read_exact(&mut buf)?;

        let track_gain_db = f32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as f64;
        let track_peak = f32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as f64;
        let album_gain_db = f32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) as f64;
        let album_peak = f32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]) as f64;

        Ok(Self {
            track_gain_db,
            track_peak,
            album_gain_db,
            album_peak,
        })
    }

    fn get_factor(config: &PlayerConfig, data: NormalisationData) -> f64 {
        if !config.normalisation {
            return 1.0;
        }

        let (gain_db, gain_peak) = if config.normalisation_type == NormalisationType::Album {
            (data.album_gain_db, data.album_peak)
        } else {
            (data.track_gain_db, data.track_peak)
        };

        // As per the ReplayGain 1.0 & 2.0 (proposed) spec:
        // https://wiki.hydrogenaud.io/index.php?title=ReplayGain_1.0_specification#Clipping_prevention
        // https://wiki.hydrogenaud.io/index.php?title=ReplayGain_2.0_specification#Clipping_prevention
        let normalisation_factor = if config.normalisation_method == NormalisationMethod::Basic {
            // For Basic Normalisation, factor = min(ratio of (ReplayGain + PreGain), 1.0 / peak level).
            // https://wiki.hydrogenaud.io/index.php?title=ReplayGain_1.0_specification#Peak_amplitude
            // https://wiki.hydrogenaud.io/index.php?title=ReplayGain_2.0_specification#Peak_amplitude
            // We then limit that to 1.0 as not to exceed dBFS (0.0 dB).
            let factor = f64::min(
                db_to_ratio(gain_db + config.normalisation_pregain_db),
                PCM_AT_0DBFS / gain_peak,
            );

            if factor > PCM_AT_0DBFS {
                info!(
                    "Lowering gain by {:.2} dB for the duration of this track to avoid potentially exceeding dBFS.",
                    ratio_to_db(factor)
                );

                PCM_AT_0DBFS
            } else {
                factor
            }
        } else {
            // For Dynamic Normalisation it's up to the player to decide,
            // factor = ratio of (ReplayGain + PreGain).
            // We then let the dynamic limiter handle gain reduction.
            let factor = db_to_ratio(gain_db + config.normalisation_pregain_db);
            let threshold_ratio = db_to_ratio(config.normalisation_threshold_dbfs);

            if factor > PCM_AT_0DBFS {
                let factor_db = gain_db + config.normalisation_pregain_db;
                let limiting_db = factor_db + config.normalisation_threshold_dbfs.abs();

                warn!(
                    "This track may exceed dBFS by {factor_db:.2} dB and be subject to {limiting_db:.2} dB of dynamic limiting at its peak."
                );
            } else if factor > threshold_ratio {
                let limiting_db = gain_db
                    + config.normalisation_pregain_db
                    + config.normalisation_threshold_dbfs.abs();

                info!(
                    "This track may be subject to {limiting_db:.2} dB of dynamic limiting at its peak."
                );
            }

            factor
        };

        debug!("Normalisation Data: {data:?}");
        debug!(
            "Calculated Normalisation Factor for {:?}: {:.2}%",
            config.normalisation_type,
            normalisation_factor * 100.0
        );

        normalisation_factor
    }
}

impl Player {
    pub fn new<F>(
        config: PlayerConfig,
        session: Session,
        volume_getter: Box<dyn VolumeGetter + Send>,
        sink_builder: F,
    ) -> Arc<Self>
    where
        F: FnOnce() -> Box<dyn Sink> + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let waiting_there = waiting.clone();

        if config.normalisation {
            debug!("Normalisation Type: {:?}", config.normalisation_type);
            debug!(
                "Normalisation Pregain: {:.1} dB",
                config.normalisation_pregain_db
            );
            debug!(
                "Normalisation Threshold: {:.1} dBFS",
                config.normalisation_threshold_dbfs
            );
            debug!("Normalisation Method: {:?}", config.normalisation_method);

            if config.normalisation_method == NormalisationMethod::Dynamic {
                // as_millis() has rounding errors (truncates)
                debug!(
                    "Normalisation Attack: {:.0} ms",
                    coefficient_to_duration(config.normalisation_attack_cf).as_secs_f64() * 1000.
                );
                debug!(
                    "Normalisation Release: {:.0} ms",
                    coefficient_to_duration(config.normalisation_release_cf).as_secs_f64() * 1000.
                );
                debug!("Normalisation Knee: {} dB", config.normalisation_knee_db);
            }
        }

        let handle = thread::spawn(move || {
            let player_id = PLAYER_COUNTER.fetch_add(1, Ordering::AcqRel);
            debug!("new Player [{player_id}]");
            WAITING_HERE.set(Some(waiting_there.clone()));

            let converter = Converter::new(config.ditherer);
            let normalisation_knee_factor = 1.0 / (8.0 * config.normalisation_knee_db);

            // TODO: it would be neat if we could watch for added or modified files in the
            // specified directories, and dynamically update the lookup. Currently, a new player
            // must be created for any new local files to be playable.
            let local_file_lookup =
                create_local_file_lookup(config.local_file_directories.as_slice());

            let internal = PlayerInternal {
                session,
                config,
                commands: cmd_rx,
                waiting: waiting_there,
                load_handles: Arc::new(Mutex::new(HashMap::new())),

                state: PlayerState::Stopped,
                preload: PlayerPreload::None,
                sink: sink_builder(),
                sink_status: SinkStatus::Closed,
                sink_event_callback: None,
                volume_getter,
                event_senders: vec![],
                converter,

                normalisation_peaks: [0.0; 2],
                normalisation_integrators: [0.0; 2],
                normalisation_channel: 0,
                normalisation_knee_factor,

                auto_normalise_as_album: false,

                player_id,
                play_request_id_generator: SeqGenerator::new(0),
                last_progress_update: Instant::now(),

                local_file_lookup: Arc::new(local_file_lookup),

                fading: None,
                tail: None,

                refusals: Arc::default(),
                #[cfg(test)]
                stand_in: None,
            };

            // While PlayerInternal is written as a future, it still contains blocking code.
            // It must be run by using block_on() in a dedicated thread.
            let runtime = tokio::runtime::Runtime::new().expect("Failed to create Tokio runtime");
            runtime.block_on(internal);

            debug!("PlayerInternal thread finished.");
        });

        Arc::new(Self {
            commands: Some(cmd_tx),
            waiting,
            thread_handle: Some(handle),
        })
    }

    pub fn is_invalid(&self) -> bool {
        if let Some(handle) = self.thread_handle.as_ref() {
            return handle.is_finished();
        }
        true
    }

    fn command(&self, cmd: PlayerCommand) {
        if let Some(commands) = self.commands.as_ref() {
            // Spotlight: counted first, so that one taken at once isn't counted after that.
            self.waiting.fetch_add(1, Ordering::SeqCst);
            if let Err(e) = commands.send(cmd) {
                error!("Player Commands Error: {e}");
            }
        }
    }

    pub fn load(&self, track_id: SpotifyUri, start_playing: bool, position_ms: u32) {
        self.command(PlayerCommand::Load {
            track_id,
            play: start_playing,
            position_ms,
        });
    }

    pub fn preload(&self, track_id: SpotifyUri) {
        self.command(PlayerCommand::Preload { track_id });
    }

    pub fn play(&self) {
        self.command(PlayerCommand::Play)
    }

    pub fn pause(&self) {
        self.command(PlayerCommand::Pause)
    }

    pub fn stop(&self) {
        self.command(PlayerCommand::Stop)
    }

    pub fn seek(&self, position_ms: u32) {
        self.command(PlayerCommand::Seek(position_ms));
    }

    pub fn set_session(&self, session: Session) {
        self.command(PlayerCommand::SetSession(session));
    }

    pub fn get_player_event_channel(&self) -> PlayerEventChannel {
        let (event_sender, event_receiver) = mpsc::unbounded_channel();
        self.command(PlayerCommand::AddEventSender(event_sender));
        event_receiver
    }

    pub async fn await_end_of_track(&self) {
        let mut channel = self.get_player_event_channel();
        while let Some(event) = channel.recv().await {
            if matches!(
                event,
                PlayerEvent::EndOfTrack { .. } | PlayerEvent::Stopped { .. }
            ) {
                return;
            }
        }
    }

    pub fn set_sink_event_callback(&self, callback: Option<SinkEventCallback>) {
        self.command(PlayerCommand::SetSinkEventCallback(callback));
    }

    pub fn emit_volume_changed_event(&self, volume: u16) {
        self.command(PlayerCommand::EmitVolumeChangedEvent(volume));
    }

    pub fn set_auto_normalise_as_album(&self, setting: bool) {
        self.command(PlayerCommand::SetAutoNormaliseAsAlbum(setting));
    }

    pub fn emit_filter_explicit_content_changed_event(&self, filter: bool) {
        self.command(PlayerCommand::EmitFilterExplicitContentChangedEvent(filter));
    }

    pub fn emit_session_connected_event(&self, connection_id: String, user_name: String) {
        self.command(PlayerCommand::EmitSessionConnectedEvent {
            connection_id,
            user_name,
        });
    }

    pub fn emit_session_disconnected_event(&self, connection_id: String, user_name: String) {
        self.command(PlayerCommand::EmitSessionDisconnectedEvent {
            connection_id,
            user_name,
        });
    }

    pub fn emit_session_client_changed_event(
        &self,
        client_id: String,
        client_name: String,
        client_brand_name: String,
        client_model_name: String,
    ) {
        self.command(PlayerCommand::EmitSessionClientChangedEvent {
            client_id,
            client_name,
            client_brand_name,
            client_model_name,
        });
    }

    pub fn emit_shuffle_changed_event(&self, shuffle: bool) {
        self.command(PlayerCommand::EmitShuffleChangedEvent(shuffle));
    }

    pub fn emit_repeat_changed_event(&self, context: bool, track: bool) {
        self.command(PlayerCommand::EmitRepeatChangedEvent { context, track });
    }

    pub fn emit_auto_play_changed_event(&self, auto_play: bool) {
        self.command(PlayerCommand::EmitAutoPlayChangedEvent(auto_play));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        debug!("Shutting down player thread ...");
        self.commands = None;
        if let Some(handle) = self.thread_handle.take() {
            if let Err(e) = handle.join() {
                error!("Player thread Error: {e:?}");
            }
        }
    }
}

struct PlayerLoadedTrackData {
    decoder: Decoder,
    normalisation_data: NormalisationData,
    stream_loader_controller: StreamLoaderController,
    audio_item: AudioItem,
    bytes_per_second: usize,
    duration_ms: u32,
    stream_position_ms: u32,
    is_explicit: bool,
}

/// Spotlight: says why a song didn't load, and is over at once for one that isn't asked for yet.
type Loader = Pin<Box<dyn FusedFuture<Output = Result<PlayerLoadedTrackData, WhyNot>> + Send>>;

fn nothing_asked_yet() -> Loader {
    Box::pin(future::Fuse::<future::Pending<_>>::terminated())
}

enum PlayerPreload {
    None,
    Loading {
        track_id: SpotifyUri,
        loader: Loader,
    },
    Ready {
        track_id: SpotifyUri,
        loaded_track: Box<PlayerLoadedTrackData>,
    },
}

type Decoder = Box<dyn AudioDecoder + Send>;

enum PlayerState {
    Stopped,
    Loading {
        track_id: SpotifyUri,
        play_request_id: u64,
        start_playback: bool,
        loader: Loader,
        /// Spotlight: where in the song to start, for when it's asked for again.
        position_ms: u32,
        /// Spotlight: when to ask again. Pausing, or anything else being picked, drops it.
        next_try: Option<Pin<Box<tokio::time::Sleep>>>,
    },
    Paused {
        track_id: SpotifyUri,
        play_request_id: u64,
        decoder: Decoder,
        audio_item: AudioItem,
        normalisation_data: NormalisationData,
        normalisation_factor: f64,
        stream_loader_controller: StreamLoaderController,
        bytes_per_second: usize,
        duration_ms: u32,
        stream_position_ms: u32,
        suggested_to_preload_next_track: bool,
        is_explicit: bool,
    },
    Playing {
        track_id: SpotifyUri,
        play_request_id: u64,
        decoder: Decoder,
        normalisation_data: NormalisationData,
        audio_item: AudioItem,
        normalisation_factor: f64,
        stream_loader_controller: StreamLoaderController,
        bytes_per_second: usize,
        duration_ms: u32,
        stream_position_ms: u32,
        reported_nominal_start_time: Option<Instant>,
        suggested_to_preload_next_track: bool,
        is_explicit: bool,
    },
    EndOfTrack {
        track_id: SpotifyUri,
        play_request_id: u64,
        loaded_track: PlayerLoadedTrackData,
    },
    Invalid,
}

impl PlayerState {
    fn is_playing(&self) -> bool {
        use self::PlayerState::*;
        match *self {
            Stopped | EndOfTrack { .. } | Paused { .. } | Loading { .. } => false,
            Playing { .. } => true,
            Invalid => {
                error!("PlayerState::is_playing in invalid state");
                exit(1);
            }
        }
    }

    #[allow(dead_code)]
    fn is_stopped(&self) -> bool {
        use self::PlayerState::*;
        matches!(self, Stopped)
    }

    #[allow(dead_code)]
    fn is_loading(&self) -> bool {
        use self::PlayerState::*;
        matches!(self, Loading { .. })
    }

    fn decoder(&mut self) -> Option<&mut Decoder> {
        use self::PlayerState::*;
        match *self {
            Stopped | EndOfTrack { .. } | Loading { .. } => None,
            Paused {
                ref mut decoder, ..
            }
            | Playing {
                ref mut decoder, ..
            } => Some(decoder),
            Invalid => {
                error!("PlayerState::decoder in invalid state");
                exit(1);
            }
        }
    }

    fn playing_to_end_of_track(&mut self) {
        use self::PlayerState::*;
        let new_state = mem::replace(self, Invalid);
        match new_state {
            Playing {
                track_id,
                play_request_id,
                decoder,
                duration_ms,
                bytes_per_second,
                normalisation_data,
                stream_loader_controller,
                stream_position_ms,
                is_explicit,
                audio_item,
                ..
            } => {
                *self = EndOfTrack {
                    track_id,
                    play_request_id,
                    loaded_track: PlayerLoadedTrackData {
                        decoder,
                        normalisation_data,
                        stream_loader_controller,
                        audio_item,
                        bytes_per_second,
                        duration_ms,
                        stream_position_ms,
                        is_explicit,
                    },
                };
            }
            _ => {
                error!("Called playing_to_end_of_track in non-playing state: {new_state:?}");
                exit(1);
            }
        }
    }

    fn paused_to_playing(&mut self) {
        use self::PlayerState::*;
        let new_state = mem::replace(self, Invalid);
        match new_state {
            Paused {
                track_id,
                play_request_id,
                decoder,
                audio_item,
                normalisation_data,
                normalisation_factor,
                stream_loader_controller,
                duration_ms,
                bytes_per_second,
                stream_position_ms,
                suggested_to_preload_next_track,
                is_explicit,
            } => {
                *self = Playing {
                    track_id,
                    play_request_id,
                    decoder,
                    audio_item,
                    normalisation_data,
                    normalisation_factor,
                    stream_loader_controller,
                    duration_ms,
                    bytes_per_second,
                    stream_position_ms,
                    reported_nominal_start_time: Instant::now()
                        .checked_sub(Duration::from_millis(stream_position_ms as u64)),
                    suggested_to_preload_next_track,
                    is_explicit,
                };
            }
            _ => {
                error!("PlayerState::paused_to_playing in invalid state: {new_state:?}");
                exit(1);
            }
        }
    }

    fn playing_to_paused(&mut self) {
        use self::PlayerState::*;
        let new_state = mem::replace(self, Invalid);
        match new_state {
            Playing {
                track_id,
                play_request_id,
                decoder,
                audio_item,
                normalisation_data,
                normalisation_factor,
                stream_loader_controller,
                duration_ms,
                bytes_per_second,
                stream_position_ms,
                suggested_to_preload_next_track,
                is_explicit,
                ..
            } => {
                *self = Paused {
                    track_id,
                    play_request_id,
                    decoder,
                    audio_item,
                    normalisation_data,
                    normalisation_factor,
                    stream_loader_controller,
                    duration_ms,
                    bytes_per_second,
                    stream_position_ms,
                    suggested_to_preload_next_track,
                    is_explicit,
                };
            }
            _ => {
                error!("PlayerState::playing_to_paused in invalid state: {new_state:?}");
                exit(1);
            }
        }
    }
}

/// Spotlight: gives a song the address it was asked for by.
fn name_as_asked_for(audio_item: &mut AudioItem, asked_for: &SpotifyUri) {
    if audio_item.track_id != *asked_for {
        if let Ok(uri) = asked_for.to_uri() {
            audio_item.uri = uri;
            audio_item.track_id = asked_for.clone();
        }
    }
}

/// Spotlight: a loader that panicked while it held this leaves nothing half done.
fn lock(refusals: &Mutex<Refusals>) -> MutexGuard<'_, Refusals> {
    refusals.lock().unwrap_or_else(|held| held.into_inner())
}

struct PlayerTrackLoader {
    session: Session,
    config: PlayerConfig,
    local_file_lookup: Arc<LocalFileLookup>,
    /// Spotlight: shared with the player.
    refusals: Arc<Mutex<Refusals>>,
}

impl PlayerTrackLoader {
    async fn find_available_alternative(
        &self,
        audio_item: AudioItem,
    ) -> Result<AudioItem, WhyNot> {
        if let Err(e) = audio_item.availability {
            error!("Track is unavailable: {e}");
            Err(WhyNot::Song)
        } else if !audio_item.files.is_empty() {
            Ok(audio_item)
        } else if let Some(alternatives) = audio_item.alternatives {
            let Tracks(alternatives_vec) = alternatives; // required to make `into_iter` able to move

            let mut alternatives: FuturesUnordered<_> = alternatives_vec
                .into_iter()
                .map(|alt_id| AudioItem::get_file(&self.session, alt_id))
                .collect();

            // Spotlight: one that couldn't be looked up may be the one that plays.
            let mut why = WhyNot::Song;
            while let Some(alternative) = alternatives.next().await {
                match alternative {
                    Ok(item) if item.availability.is_ok() => return Ok(item),
                    Ok(_) => (),
                    Err(e) => match WhyNot::from(&e) {
                        WhyNot::Song | WhyNot::Missing => (),
                        other => why = other,
                    },
                }
            }
            Err(why)
        } else {
            error!("Track should be available, but no alternatives found.");
            Err(WhyNot::Song)
        }
    }

    fn stream_data_rate(&self, format: AudioFileFormat) -> Option<usize> {
        let kbps = match format {
            AudioFileFormat::OGG_VORBIS_96 => 12.,
            AudioFileFormat::OGG_VORBIS_160 => 20.,
            AudioFileFormat::OGG_VORBIS_320 => 40.,
            AudioFileFormat::MP3_256 => 32.,
            AudioFileFormat::MP3_320 => 40.,
            AudioFileFormat::MP3_160 => 20.,
            AudioFileFormat::MP3_96 => 12.,
            AudioFileFormat::MP3_160_ENC => 20.,
            AudioFileFormat::AAC_24 => 3.,
            AudioFileFormat::AAC_48 => 6.,
            AudioFileFormat::AAC_160 => 20.,
            AudioFileFormat::AAC_320 => 40.,
            AudioFileFormat::MP4_128 => 16.,
            AudioFileFormat::OTHER5 => 40.,
            AudioFileFormat::FLAC_FLAC => 112., // assume 900 kbit/s on average
            AudioFileFormat::XHE_AAC_12 => 1.5,
            AudioFileFormat::XHE_AAC_16 => 2.,
            AudioFileFormat::XHE_AAC_24 => 3.,
            AudioFileFormat::FLAC_FLAC_24BIT => 3.,
        };
        let data_rate: f32 = kbps * 1024.;
        Some(data_rate.ceil() as usize)
    }

    async fn load_track(
        &self,
        track_uri: SpotifyUri,
        position_ms: u32,
        still_wanted: &dyn Fn() -> bool,
    ) -> Result<PlayerLoadedTrackData, WhyNot> {
        match track_uri {
            SpotifyUri::Track { .. } | SpotifyUri::Episode { .. } => {
                self.load_remote_track(track_uri, position_ms, still_wanted)
                    .await
            }
            SpotifyUri::Local { .. } => self
                .load_local_track(track_uri, position_ms)
                .await
                .ok_or(WhyNot::Song),
            _ => {
                error!("Cannot handle load of track with URI: <{track_uri}>",);
                Err(WhyNot::Song)
            }
        }
    }

    fn refusals(&self) -> MutexGuard<'_, Refusals> {
        lock(&self.refusals)
    }

    /// Spotlight: whether Spotify gives a key it gave before, so that a song refused again can be
    /// told from everything being refused.
    async fn is_only_this_song(&self, key: (SpotifyId, FileId)) -> bool {
        self.session.audio_key().request(key.0, key.1).await.is_ok()
    }

    async fn load_remote_track(
        &self,
        track_uri: SpotifyUri,
        position_ms: u32,
        still_wanted: &dyn Fn() -> bool,
    ) -> Result<PlayerLoadedTrackData, WhyNot> {
        let track_id: SpotifyId = match (&track_uri).try_into() {
            Ok(id) => id,
            Err(_) => {
                warn!("<{track_uri}> could not be converted to a base62 ID");
                return Err(WhyNot::Song);
            }
        };

        let audio_item = match AudioItem::get_file(&self.session, track_uri).await {
            Ok(audio) => match self.find_available_alternative(audio).await {
                Ok(audio) => audio,
                Err(why) => {
                    warn!(
                        "spotify:track:<{}> is not available",
                        track_id.to_base62().unwrap_or_default()
                    );
                    return Err(why);
                }
            },
            Err(e) => {
                error!("Unable to load audio item: {e:?}");
                return Err(WhyNot::from(&e));
            }
        };

        info!(
            "Loading <{}> with Spotify URI <{}>",
            audio_item.name, audio_item.uri
        );

        // (Most) podcasts seem to support only 96 kbps Ogg Vorbis, so fall back to it
        let formats = match self.config.bitrate {
            Bitrate::Bitrate96 => [
                AudioFileFormat::OGG_VORBIS_96,
                AudioFileFormat::MP3_96,
                AudioFileFormat::OGG_VORBIS_160,
                AudioFileFormat::MP3_160,
                AudioFileFormat::MP3_256,
                AudioFileFormat::OGG_VORBIS_320,
                AudioFileFormat::MP3_320,
            ],
            Bitrate::Bitrate160 => [
                AudioFileFormat::OGG_VORBIS_160,
                AudioFileFormat::MP3_160,
                AudioFileFormat::OGG_VORBIS_96,
                AudioFileFormat::MP3_96,
                AudioFileFormat::MP3_256,
                AudioFileFormat::OGG_VORBIS_320,
                AudioFileFormat::MP3_320,
            ],
            Bitrate::Bitrate320 => [
                AudioFileFormat::OGG_VORBIS_320,
                AudioFileFormat::MP3_320,
                AudioFileFormat::MP3_256,
                AudioFileFormat::OGG_VORBIS_160,
                AudioFileFormat::MP3_160,
                AudioFileFormat::OGG_VORBIS_96,
                AudioFileFormat::MP3_96,
            ],
        };

        let (format, file_id) =
            match formats
                .iter()
                .find_map(|format| match audio_item.files.get(format) {
                    Some(&file_id) => Some((*format, file_id)),
                    _ => None,
                }) {
                Some(t) => t,
                None => {
                    warn!(
                        "<{}> is not available in any supported format",
                        audio_item.name
                    );
                    return Err(WhyNot::Song);
                }
            };

        let bytes_per_second = self.stream_data_rate(format).ok_or(WhyNot::Song)?;

        // This is only a loop to be able to reload the file if an error occurred
        // while opening a cached file.
        loop {
            // Spotlight: a song skipped away from needs no file and no key.
            if !still_wanted() {
                return Err(WhyNot::NotWanted);
            }

            let encrypted_file = AudioFile::open(&self.session, file_id, bytes_per_second);

            let mut encrypted_file = match encrypted_file.await {
                Ok(encrypted_file) => encrypted_file,
                Err(e) => {
                    error!("Unable to load encrypted file: {e:?}");
                    return Err(WhyNot::from(&e));
                }
            };

            let is_cached = encrypted_file.is_cached();

            let stream_loader_controller = encrypted_file
                .get_stream_loader_controller()
                .map_err(|e| WhyNot::from(&e))?;

            if !still_wanted() {
                return Err(WhyNot::NotWanted);
            }

            // Not all audio files are encrypted. If we can't get a key, try loading the track
            // without decryption. If the file was encrypted after all, the decoder will fail
            // parsing and bail out, so we should be safe from outputting ear-piercing noise.
            let key = match self.session.audio_key().request(track_id, file_id).await {
                Ok(key) => {
                    self.refusals().got_key(track_id, file_id);
                    Some(key)
                }
                Err(e) => {
                    // Spotlight: whether the file needs one is told by how it starts. The decoder
                    // found out by reading the noise for seconds, a saved file was thrown away
                    // for it and the key asked for a second time, and in the end it looked like
                    // a broken song rather than a refused one.
                    let mut start = [0; 4];
                    let read = encrypted_file
                        .read_exact(&mut start)
                        .and_then(|_| encrypted_file.rewind());
                    if let Err(e) = read {
                        warn!("Unable to load key, or to read the file: {e}");
                        return Err(WhyNot::NoAnswer);
                    }
                    if !refused::plays_without_key(&start) {
                        warn!("Unable to load key: {e}");
                        return Err(refused::no_key(&e));
                    }
                    warn!("Unable to load key, continuing without decryption: {e}");
                    None
                }
            };

            let mut decrypted_file = AudioDecrypt::new(key, encrypted_file);

            let is_ogg_vorbis = AudioFiles::is_ogg_vorbis(format);
            let (offset, mut normalisation_data) = if is_ogg_vorbis {
                // Spotify stores normalisation data in a custom Ogg packet instead of Vorbis comments.
                let normalisation_data =
                    NormalisationData::parse_from_ogg(&mut decrypted_file).ok();
                (SPOTIFY_OGG_HEADER_END, normalisation_data)
            } else {
                (0, None)
            };

            let audio_file = match Subfile::new(
                decrypted_file,
                offset,
                stream_loader_controller.len() as u64,
            ) {
                Ok(audio_file) => audio_file,
                Err(e) => {
                    error!("PlayerTrackLoader::load_track error opening subfile: {e}");
                    return Err(refused::decoder_gave_up(&e.to_string()));
                }
            };

            let mut symphonia_decoder = |audio_file, format| {
                SymphoniaDecoder::new(audio_file, format).map(|mut decoder| {
                    // For formats other that Vorbis, we'll try getting normalisation data from
                    // ReplayGain metadata fields, if present.
                    if normalisation_data.is_none() {
                        normalisation_data = decoder.normalisation_data();
                    }
                    Box::new(decoder) as Decoder
                })
            };

            let mut hint = Hint::new();
            if let Some(mime_type) = AudioFiles::mime_type(format) {
                hint.mime_type(mime_type);
            }

            #[cfg(feature = "passthrough-decoder")]
            let decoder_type = if self.config.passthrough {
                PassthroughDecoder::new(audio_file, format).map(|x| Box::new(x) as Decoder)
            } else {
                symphonia_decoder(audio_file, hint)
            };

            #[cfg(not(feature = "passthrough-decoder"))]
            let decoder_type = { symphonia_decoder(audio_file, hint) };

            let normalisation_data = normalisation_data.unwrap_or_else(|| {
                warn!("Unable to get normalisation data, continuing with defaults.");
                NormalisationData::default()
            });

            let mut decoder = match decoder_type {
                Ok(decoder) => decoder,
                Err(e) if is_cached => {
                    warn!("Unable to read cached audio file: {e}. Trying to download it.");

                    match self.session.cache() {
                        Some(cache) => {
                            if cache.remove_file(file_id).is_err() {
                                error!("Error removing file from cache");
                                return Err(WhyNot::Song);
                            }
                        }
                        None => {
                            error!("If the audio file is cached, a cache should exist");
                            return Err(WhyNot::Song);
                        }
                    }

                    // Just try it again
                    continue;
                }
                Err(e) => {
                    error!("Unable to read audio file: {e}");
                    return Err(refused::decoder_gave_up(&e.to_string()));
                }
            };

            let duration_ms = audio_item.duration_ms;
            // Don't try to seek past the track's duration.
            // If the position is invalid just start from
            // the beginning of the track.
            let position_ms = if position_ms > duration_ms {
                warn!(
                    "Invalid start position of {position_ms} ms exceeds track's duration of {duration_ms} ms, starting track from the beginning"
                );
                0
            } else {
                position_ms
            };

            // Ensure the starting position. Even when we want to play from the beginning,
            // the cursor may have been moved by parsing normalisation data. This may not
            // matter for playback (but won't hurt either), but may be useful for the
            // passthrough decoder.
            let stream_position_ms = match decoder.seek(position_ms) {
                Ok(new_position_ms) => new_position_ms,
                Err(e) => {
                    error!(
                        "PlayerTrackLoader::load_track error seeking to starting position {position_ms}: {e}"
                    );
                    return Err(refused::decoder_gave_up(&e.to_string()));
                }
            };

            // Ensure streaming mode now that we are ready to play from the requested position.
            stream_loader_controller.set_stream_mode();

            let is_explicit = audio_item.is_explicit;

            info!("<{}> ({} ms) loaded", audio_item.name, duration_ms);

            return Ok(PlayerLoadedTrackData {
                decoder,
                normalisation_data,
                stream_loader_controller,
                audio_item,
                bytes_per_second,
                duration_ms,
                stream_position_ms,
                is_explicit,
            });
        }
    }

    async fn load_local_track(
        &self,
        track_uri: SpotifyUri,
        position_ms: u32,
    ) -> Option<PlayerLoadedTrackData> {
        info!("Loading local file with Spotify URI <{}>", track_uri);

        let SpotifyUri::Local { duration, .. } = track_uri else {
            error!("Unable to determine track duration for local file: not a local file URI");
            return None;
        };

        let entry = self.local_file_lookup.get(&track_uri);

        let Some(path) = entry else {
            error!("Unable to find file path for local file <{track_uri}>");
            return None;
        };

        let src = match File::open(path) {
            Ok(src) => src,
            Err(e) => {
                error!("Failed to open local file: {e}");
                return None;
            }
        };

        let mut hint = Hint::new();
        if let Some(file_extension) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(file_extension);
        }

        let decoder = match SymphoniaDecoder::new(src, hint) {
            Ok(decoder) => decoder,
            Err(e) => {
                error!("Error decoding local file: {e}");
                return None;
            }
        };

        let mut decoder = Box::new(decoder);
        let normalisation_data = decoder.normalisation_data().unwrap_or_else(|| {
            warn!("Unable to get normalisation data, continuing with defaults.");
            NormalisationData::default()
        });

        let local_file_metadata = decoder.local_file_metadata().unwrap_or_default();

        let stream_position_ms = match decoder.seek(position_ms) {
            Ok(new_position_ms) => new_position_ms,
            Err(e) => {
                error!(
                    "PlayerTrackLoader::load_local_track error seeking to starting position {position_ms}: {e}"
                );
                return None;
            }
        };

        let file_size = fs::metadata(path).ok()?.len();
        let bytes_per_second = (file_size / duration.as_secs()) as usize;

        let stream_loader_controller = StreamLoaderController::from_local_file(file_size);

        let name = local_file_metadata.name.unwrap_or_default();

        info!("Loaded <{name}> from path <{}>", path.display());

        Some(PlayerLoadedTrackData {
            decoder,
            normalisation_data,
            stream_loader_controller,
            bytes_per_second,
            duration_ms: duration.as_millis() as u32,
            stream_position_ms,
            is_explicit: false,
            audio_item: AudioItem {
                duration_ms: duration.as_millis() as u32,
                uri: track_uri.to_uri().unwrap_or_default(),
                track_id: track_uri,
                files: Default::default(),
                name,
                // We can't get a CoverImage.URL for the track image, applications will have to parse the file metadata themselves using unique_fields.path
                covers: vec![],
                language: local_file_metadata
                    .language
                    .map(|val| vec![val])
                    .unwrap_or_default(),
                is_explicit: false,
                availability: Ok(()),
                alternatives: None,
                unique_fields: UniqueFields::Local {
                    artists: local_file_metadata.artists,
                    album: local_file_metadata.album,
                    album_artists: local_file_metadata.album_artists,
                    number: local_file_metadata.number,
                    disc_number: local_file_metadata.disc_number,
                    path: path.to_path_buf(),
                },
            },
        })
    }
}

impl Future for PlayerInternal {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // While this is written as a future, it still contains blocking code.
        // It must be run on its own thread.
        let passthrough = self.config.passthrough;

        loop {
            let mut all_futures_completed_or_not_ready = true;

            // process commands that were sent to us
            let cmd = match self.commands.poll_recv(cx) {
                Poll::Ready(None) => return Poll::Ready(()), // client has disconnected - shut down.
                Poll::Ready(Some(cmd)) => {
                    self.waiting.fetch_sub(1, Ordering::SeqCst);
                    all_futures_completed_or_not_ready = false;
                    Some(cmd)
                }
                _ => None,
            };

            if let Some(cmd) = cmd {
                if let Err(e) = self.handle_command(cmd) {
                    error!("Error handling command: {e}");
                }
            }

            // Spotlight: a song Spotify wouldn't hand over is asked for again.
            if let PlayerState::Loading {
                next_try: Some(ref mut wait),
                ..
            } = self.state
            {
                if wait.as_mut().poll(cx).is_ready() {
                    self.ask_again();
                }
            }

            // Handle loading of a new track to play
            if let PlayerState::Loading {
                ref mut loader,
                ref track_id,
                start_playback,
                play_request_id,
                ..
            } = self.state
            {
                // The loader may be terminated if we are trying to load the same track
                // as before, and that track failed to open before.
                let track_id = track_id.clone();

                if !loader.as_mut().is_terminated() {
                    match loader.as_mut().poll(cx) {
                        Poll::Ready(Ok(loaded_track)) => {
                            self.start_playback(
                                track_id,
                                play_request_id,
                                loaded_track,
                                start_playback,
                            );
                            if let PlayerState::Loading { .. } = self.state {
                                error!("The state wasn't changed by start_playback()");
                                exit(1);
                            }
                        }
                        Poll::Ready(Err(why)) => {
                            self.handle_not_loaded(why);
                            // The wait for the next try is looked at before this returns.
                            all_futures_completed_or_not_ready = false;
                        }
                        Poll::Pending => (),
                    }
                }
            }

            // handle pending preload requests.
            if let PlayerPreload::Loading {
                ref mut loader,
                ref track_id,
            } = self.preload
            {
                let track_id = track_id.clone();
                match loader.as_mut().poll(cx) {
                    Poll::Ready(Ok(loaded_track)) => {
                        self.send_event(PlayerEvent::Preloading {
                            track_id: track_id.clone(),
                        });
                        self.preload = PlayerPreload::Ready {
                            track_id,
                            loaded_track: Box::new(loaded_track),
                        };
                    }
                    Poll::Ready(Err(why)) => {
                        debug!("Unable to preload {track_id:?}: {why:?}");
                        self.preload = PlayerPreload::None;
                        // Let Spirc know that the track was unavailable.
                        // Spotlight: only if it's the song's own fault. Any other was marked as
                        // one that can't play and the next one asked for, all the way down the
                        // songs coming up. And not while paused: it's found out when its turn
                        // comes.
                        if let (
                            None,
                            PlayerState::Playing {
                                play_request_id, ..
                            },
                        ) = (why.not_now(), &self.state)
                        {
                            let play_request_id = *play_request_id;
                            self.send_event(PlayerEvent::Unavailable {
                                track_id,
                                play_request_id,
                            });
                        }
                    }
                    Poll::Pending => (),
                }
            }

            if self.state.is_playing() {
                self.ensure_sink_running();
                // Spotlight: out of `self` while the decoder is borrowed, and put back after.
                let mut tail = self.tail.take();

                if let PlayerState::Playing {
                    ref track_id,
                    play_request_id,
                    ref mut decoder,
                    normalisation_factor,
                    ref mut stream_position_ms,
                    ref mut reported_nominal_start_time,
                    ..
                } = self.state
                {
                    let track_id = track_id.clone();
                    // Spotlight: near the end of a song, it is read ahead to find where its
                    // sound stops, and plays from what was read.
                    let next = match tail.as_mut() {
                        Some(tail) if tail.play_request_id == play_request_id => {
                            tail.read_ahead(decoder.as_mut(), crossfade::READ_AHEAD_BUDGET);
                            tail.next_packet(decoder.as_mut())
                        }
                        _ => decoder.next_packet(),
                    };
                    match next {
                        Ok(result) => {
                            if let Some((ref packet_position, ref packet)) = result {
                                let new_stream_position_ms = packet_position.position_ms;
                                let expected_position_ms = std::mem::replace(
                                    &mut *stream_position_ms,
                                    new_stream_position_ms,
                                );

                                if !passthrough {
                                    match packet.samples() {
                                        Ok(_) => {
                                            let new_stream_position = Duration::from_millis(
                                                new_stream_position_ms as u64,
                                            );

                                            let now = Instant::now();

                                            // Only notify if we're skipped some packets *or* we are behind.
                                            // If we're ahead it's probably due to a buffer of the backend
                                            // and we're actually in time.
                                            let notify_about_position =
                                                match *reported_nominal_start_time {
                                                    None => true,
                                                    Some(reported_nominal_start_time) => {
                                                        let mut notify = false;

                                                        if packet_position.skipped {
                                                            if let Some(ahead) = new_stream_position
                                                                .checked_sub(Duration::from_millis(
                                                                    expected_position_ms as u64,
                                                                ))
                                                            {
                                                                notify |=
                                                                    ahead >= Duration::from_secs(1)
                                                            }
                                                        }

                                                        if let Some(lag) = now
                                                            .checked_duration_since(
                                                                reported_nominal_start_time,
                                                            )
                                                        {
                                                            if let Some(lag) =
                                                                lag.checked_sub(new_stream_position)
                                                            {
                                                                notify |=
                                                                    lag >= Duration::from_secs(1)
                                                            }
                                                        }

                                                        notify
                                                    }
                                                };

                                            if notify_about_position {
                                                *reported_nominal_start_time =
                                                    now.checked_sub(new_stream_position);
                                                self.send_event(PlayerEvent::PositionCorrection {
                                                    play_request_id,
                                                    track_id: track_id.clone(),
                                                    position_ms: new_stream_position_ms,
                                                });
                                            }

                                            if let Some(interval) =
                                                self.config.position_update_interval
                                            {
                                                let last_progress_update_since_ms =
                                                    now.duration_since(self.last_progress_update);

                                                if last_progress_update_since_ms > interval {
                                                    self.last_progress_update = now;
                                                    self.send_event(PlayerEvent::PositionChanged {
                                                        play_request_id,
                                                        track_id,
                                                        position_ms: new_stream_position_ms,
                                                    });
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            error!(
                                                "Skipping to next track, unable to decode samples for track <{track_id:?}>: {e:?}"
                                            );
                                            self.send_event(PlayerEvent::EndOfTrack {
                                                track_id,
                                                play_request_id,
                                            })
                                        }
                                    }
                                }
                            }

                            self.handle_packet(result, normalisation_factor);
                        }
                        Err(e) => {
                            error!(
                                "Skipping to next track, unable to get next packet for track <{track_id:?}>: {e:?}"
                            );
                            self.send_event(PlayerEvent::EndOfTrack {
                                track_id,
                                play_request_id,
                            })
                        }
                    }
                } else {
                    error!("PlayerInternal poll: Invalid PlayerState");
                    exit(1);
                };
                self.tail = tail;
            }

            if let PlayerState::Playing {
                ref track_id,
                play_request_id,
                duration_ms,
                stream_position_ms,
                ref mut stream_loader_controller,
                ref mut suggested_to_preload_next_track,
                ..
            }
            | PlayerState::Paused {
                ref track_id,
                play_request_id,
                duration_ms,
                stream_position_ms,
                ref mut stream_loader_controller,
                ref mut suggested_to_preload_next_track,
                ..
            } = self.state
            {
                let track_id = track_id.clone();

                if (!*suggested_to_preload_next_track)
                    && ((duration_ms as i64 - stream_position_ms as i64)
                        < PRELOAD_NEXT_TRACK_BEFORE_END_DURATION_MS as i64)
                    && stream_loader_controller.range_to_end_available()
                {
                    *suggested_to_preload_next_track = true;
                    self.send_event(PlayerEvent::TimeToPreloadNextTrack {
                        track_id,
                        play_request_id,
                    });
                }
            }

            // Spotlight: crossfade. See SPOTLIGHT-CHANGES.md.
            self.start_crossfade_if_due();
            let fading_plays_alone = self.fading_plays_alone();
            if fading_plays_alone {
                self.ensure_sink_running();
                self.play_fading_alone();
            }

            if (!self.state.is_playing())
                && !fading_plays_alone
                && all_futures_completed_or_not_ready
            {
                return Poll::Pending;
            }
        }
    }
}

impl PlayerInternal {
    /// Spotlight: a few seconds before a song's sound stops, with the next song ready, ends it
    /// early and keeps it sounding, so the next can start under it. Spirc moves on as at any
    /// end. Where the sound stops is found by reading the end of the song ahead, as many songs
    /// end in seconds of silence, and a fade over that only fades the next song in after a gap.
    fn start_crossfade_if_due(&mut self) {
        let crossfade_ms = crossfade::crossfade_ms();
        // Passthrough audio is still encoded, so it can't be mixed.
        if crossfade_ms == 0 || self.fading.is_some() || self.config.passthrough {
            return;
        }
        let PlayerState::Playing {
            duration_ms,
            stream_position_ms,
            play_request_id,
            ref audio_item,
            ..
        } = self.state
        else {
            return;
        };
        let PlayerPreload::Ready {
            ref loaded_track, ..
        } = self.preload
        else {
            return;
        };
        if !crossfade::can_fade(
            crossfade_ms,
            audio_item,
            duration_ms,
            &loaded_track.audio_item,
            loaded_track.duration_ms,
        ) {
            return;
        }
        let remaining_ms = duration_ms.saturating_sub(stream_position_ms);
        let tail = self
            .tail
            .as_ref()
            .filter(|tail| tail.play_request_id == play_request_id);
        let sound_left_ms = match tail.and_then(Tail::sound_ends_ms) {
            Some(sound_ends_ms) => sound_ends_ms.saturating_sub(stream_position_ms),
            None if tail.is_none()
                && remaining_ms <= crossfade::read_ahead_from_end_ms(crossfade_ms) =>
            {
                self.tail = Some(Tail::new(play_request_id, stream_position_ms, remaining_ms));
                return;
            }
            // Still reading, or the song ran on past its listed length: its listed end will do.
            None => remaining_ms,
        };
        if sound_left_ms > crossfade_ms {
            return;
        }
        let PlayerState::Playing {
            track_id,
            play_request_id,
            decoder,
            normalisation_factor,
            ..
        } = mem::replace(&mut self.state, PlayerState::Stopped)
        else {
            unreachable!("checked above");
        };
        let rest: Decoder = match self.tail.take() {
            Some(tail) if tail.play_request_id == play_request_id => {
                Box::new(tail.into_rest(decoder))
            }
            _ => decoder,
        };
        // A song that was already closer to its end than the crossfade, from a seek or a late
        // preload, fades over what it has left.
        self.fading = Some(FadingSong::new(
            rest,
            normalisation_factor,
            track_id.clone(),
            play_request_id,
            crossfade_ms.min(sound_left_ms),
        ));
        self.send_event(PlayerEvent::EndOfTrack {
            track_id,
            play_request_id,
        });
    }

    /// Spotlight: lets go of what was read ahead of the song playing. If the song stays loaded
    /// and isn't about to be moved, its decoder goes back to the first packet not yet played.
    fn drop_tail(&mut self, rewind: bool) {
        let Some(tail) = self.tail.take() else {
            return;
        };
        if !rewind {
            return;
        }
        let Some(first_unplayed_ms) = tail.first_unplayed_ms() else {
            return;
        };
        if let PlayerState::Playing {
            play_request_id,
            ref mut decoder,
            ..
        }
        | PlayerState::Paused {
            play_request_id,
            ref mut decoder,
            ..
        } = self.state
        {
            if play_request_id == tail.play_request_id {
                if let Err(e) = decoder.seek(first_unplayed_ms) {
                    error!("Couldn't go back to where the song was: {e}");
                }
            }
        }
    }

    /// Spotlight: whether the song that ended early is waiting, still playing, for the next.
    fn fading_plays_alone(&self) -> bool {
        match (&self.fading, &self.state) {
            (Some(fading), PlayerState::Stopped) => !fading.paused,
            (Some(_), PlayerState::Loading { start_playback, .. }) => *start_playback,
            _ => false,
        }
    }

    /// Spotlight: plays on the song that ended early until the next one starts.
    fn play_fading_alone(&mut self) {
        let Some(mut fading) = self.fading.take() else {
            return;
        };
        let mut data = fading.next_alone();
        if data.is_empty() {
            // It ended before the next song came, so there is nothing to fade.
            return;
        }
        self.normalise(&mut data, fading.normalisation_factor);
        self.fading = Some(fading);
        if let Err(e) = self
            .sink
            .write(AudioPacket::Samples(data), &mut self.converter)
        {
            error!("{e}");
            self.fading = None;
        }
    }

    fn ensure_sink_running(&mut self) {
        if self.sink_status != SinkStatus::Running {
            trace!("== Starting sink ==");
            if let Some(callback) = &mut self.sink_event_callback {
                callback(SinkStatus::Running);
            }
            match self.sink.start() {
                Ok(()) => self.sink_status = SinkStatus::Running,
                Err(e) => {
                    error!("{e}");
                    self.handle_pause();
                }
            }
        }
    }

    fn ensure_sink_stopped(&mut self, temporarily: bool) {
        match self.sink_status {
            SinkStatus::Running => {
                trace!("== Stopping sink ==");
                match self.sink.stop() {
                    Ok(()) => {
                        self.sink_status = if temporarily {
                            SinkStatus::TemporarilyClosed
                        } else {
                            SinkStatus::Closed
                        };
                        if let Some(callback) = &mut self.sink_event_callback {
                            callback(self.sink_status);
                        }
                    }
                    Err(e) => {
                        error!("{e}");
                        exit(1);
                    }
                }
            }
            SinkStatus::TemporarilyClosed => {
                if !temporarily {
                    self.sink_status = SinkStatus::Closed;
                    if let Some(callback) = &mut self.sink_event_callback {
                        callback(SinkStatus::Closed);
                    }
                }
            }
            SinkStatus::Closed => (),
        }
    }

    fn handle_player_stop(&mut self) {
        // Spotlight: stopping silences a song still fading out too. Stopped between the two
        // songs, it is the only one playing, so Spirc hears it stop as it would any other.
        if let Some(fading) = self.fading.take() {
            if matches!(self.state, PlayerState::Stopped) {
                self.ensure_sink_stopped(false);
                self.send_event(PlayerEvent::Stopped {
                    track_id: fading.track_id,
                    play_request_id: fading.play_request_id,
                });
            }
        }
        // Spotlight: a stopped song isn't played on, so what was read ahead of it goes.
        self.drop_tail(false);
        match self.state {
            PlayerState::Playing {
                ref track_id,
                play_request_id,
                ..
            }
            | PlayerState::Paused {
                ref track_id,
                play_request_id,
                ..
            }
            | PlayerState::EndOfTrack {
                ref track_id,
                play_request_id,
                ..
            }
            | PlayerState::Loading {
                ref track_id,
                play_request_id,
                ..
            } => {
                let track_id = track_id.clone();

                self.ensure_sink_stopped(false);
                self.send_event(PlayerEvent::Stopped {
                    track_id,
                    play_request_id,
                });
                self.state = PlayerState::Stopped;
            }
            PlayerState::Stopped => (),
            PlayerState::Invalid => {
                error!("PlayerInternal::handle_player_stop in invalid state");
                exit(1);
            }
        }
    }

    fn handle_play(&mut self) {
        match self.state {
            PlayerState::Paused {
                ref track_id,
                play_request_id,
                stream_position_ms,
                ..
            } => {
                let track_id = track_id.clone();

                self.state.paused_to_playing();
                self.send_event(PlayerEvent::Playing {
                    track_id,
                    play_request_id,
                    position_ms: stream_position_ms,
                });
                self.ensure_sink_running();
            }
            PlayerState::Loading {
                ref mut start_playback,
                ref loader,
                ..
            } => {
                *start_playback = true;
                // Spotlight: refused before, so it's asked for again.
                if loader.is_terminated() {
                    self.ask_when_allowed();
                }
            }
            // Spotlight: the song that ended early, waiting for the next one.
            PlayerState::Stopped if self.fading.is_some() => {
                if let Some(fading) = self.fading.as_mut() {
                    fading.paused = false;
                }
                self.ensure_sink_running();
            }
            // Spotlight: pressed twice. The Connect side passes every press on.
            PlayerState::Playing { .. } => (),
            _ => error!("Player::play called from invalid state: {:?}", self.state),
        }
    }

    fn handle_pause(&mut self) {
        match self.state {
            PlayerState::Paused { .. } => self.ensure_sink_stopped(false),
            PlayerState::Playing {
                ref track_id,
                play_request_id,
                stream_position_ms,
                ..
            } => {
                let track_id = track_id.clone();

                self.state.playing_to_paused();

                self.ensure_sink_stopped(false);
                self.send_event(PlayerEvent::Paused {
                    track_id,
                    play_request_id,
                    position_ms: stream_position_ms,
                });
            }
            PlayerState::Loading {
                ref track_id,
                play_request_id,
                ref mut start_playback,
                ref loader,
                ref mut next_try,
                ..
            } => {
                *start_playback = false;
                // Spotlight: nothing is asked for while paused.
                if loader.is_terminated() {
                    *next_try = None;
                    let track_id = track_id.clone();
                    self.send_event(PlayerEvent::Refused {
                        play_request_id,
                        track_id,
                        why: NotNow::Refused,
                        retry_in: None,
                        paused: true,
                    });
                }
            }
            // Spotlight: the song that ended early, waiting for the next one.
            PlayerState::Stopped if self.fading.is_some() => {
                if let Some(fading) = self.fading.as_mut() {
                    fading.paused = true;
                }
                self.ensure_sink_stopped(false);
            }
            _ => error!("Player::pause called from invalid state: {:?}", self.state),
        }
    }

    fn handle_packet(
        &mut self,
        packet: Option<(AudioPacketPosition, AudioPacket)>,
        normalisation_factor: f64,
    ) {
        match packet {
            Some((_, mut packet)) => {
                if !packet.is_empty() {
                    if let AudioPacket::Samples(ref mut data) = packet {
                        self.normalise(data, normalisation_factor);
                        // Spotlight: the song before fades out under the start of this one,
                        // each normalised as it would be alone.
                        if let Some(mut fading) = self.fading.take() {
                            if fading.claimed {
                                let mut old = fading.take(data.len());
                                self.normalise(&mut old, fading.normalisation_factor);
                                if !fading.mix(data, &old) {
                                    self.fading = Some(fading);
                                }
                            } else {
                                self.fading = Some(fading);
                            }
                        }
                    }

                    if let Err(e) = self.sink.write(packet, &mut self.converter) {
                        error!("{e}");
                        self.handle_pause();
                    }
                }
            }

            None => {
                self.state.playing_to_end_of_track();
                if let PlayerState::EndOfTrack {
                    ref track_id,
                    play_request_id,
                    ..
                } = self.state
                {
                    self.send_event(PlayerEvent::EndOfTrack {
                        track_id: track_id.clone(),
                        play_request_id,
                    })
                } else {
                    error!("PlayerInternal handle_packet: Invalid PlayerState");
                    exit(1);
                }
            }
        }
    }

    /// Normalises samples, then applies the volume. Spotlight: moved out of handle_packet, to
    /// be used on both songs while one fades into the other.
    fn normalise(&mut self, data: &mut [f64], normalisation_factor: f64) {
        // Get the volume for the packet. In the case of hardware volume control
        // this will always be 1.0 (no change).
        let volume = self.volume_getter.attenuation_factor();

        // For the basic normalisation method, a normalisation factor of 1.0
        // indicates that there is nothing to normalise (all samples should pass
        // unaltered). For the dynamic method, there may still be peaks that we
        // want to shave off.
        //
        // No matter the case we apply volume attenuation last if there is any.
        match (self.config.normalisation, self.config.normalisation_method) {
            (false, _) => {
                if volume < 1.0 {
                    for sample in data.iter_mut() {
                        *sample *= volume;
                    }
                }
            }
            (true, NormalisationMethod::Dynamic) => {
                // zero-cost shorthands
                let threshold_db = self.config.normalisation_threshold_dbfs;
                let knee_db = self.config.normalisation_knee_db;
                let attack_cf = self.config.normalisation_attack_cf;
                let release_cf = self.config.normalisation_release_cf;

                for sample in data.iter_mut() {
                    // Feedforward limiter in the log domain
                    // After: Giannoulis, D., Massberg, M., & Reiss, J.D. (2012).
                    // Digital Dynamic Range Compressor Design—A Tutorial and
                    // Analysis. Journal of The Audio Engineering Society, 60,
                    // 399-408.

                    // This implementation assumes audio is stereo.

                    // step 0: apply gain stage
                    *sample *= normalisation_factor;

                    // step 1-4: half-wave rectification and conversion into dB, and
                    // gain computer with soft knee and subtractor
                    let limiter_db = {
                        // Add slight DC offset. Some samples are silence, which is
                        // -inf dB and gets the limiter stuck. Adding a small
                        // positive offset prevents this.
                        *sample += f64::MIN_POSITIVE;

                        let bias_db = ratio_to_db(sample.abs()) - threshold_db;
                        let knee_boundary_db = bias_db * 2.0;
                        if knee_boundary_db < -knee_db {
                            0.0
                        } else if knee_boundary_db.abs() <= knee_db {
                            let term = knee_boundary_db + knee_db;
                            term * term * self.normalisation_knee_factor
                        } else {
                            bias_db
                        }
                    };

                    // track left/right channel
                    let channel = self.normalisation_channel;
                    self.normalisation_channel ^= 1;

                    // step 5: smooth, decoupled peak detector for each channel
                    // Use direct references to reduce repeated array indexing
                    let integrator = &mut self.normalisation_integrators[channel];
                    let peak = &mut self.normalisation_peaks[channel];

                    *integrator = f64::max(
                        limiter_db,
                        release_cf * *integrator + (1.0 - release_cf) * limiter_db,
                    );
                    *peak = attack_cf * *peak + (1.0 - attack_cf) * *integrator;

                    // steps 6-8: conversion into level and multiplication into gain
                    // stage. Find maximum peak across both channels to couple the
                    // gain and maintain stereo imaging.
                    let max_peak =
                        f64::max(self.normalisation_peaks[0], self.normalisation_peaks[1]);
                    *sample *= db_to_ratio(-max_peak) * volume;
                }
            }
            (true, NormalisationMethod::Basic) => {
                if normalisation_factor < 1.0 || volume < 1.0 {
                    for sample in data.iter_mut() {
                        *sample *= normalisation_factor * volume;
                    }
                }
            }
        }
    }

    fn start_playback(
        &mut self,
        track_id: SpotifyUri,
        play_request_id: u64,
        mut loaded_track: PlayerLoadedTrackData,
        start_playback: bool,
    ) {
        // Spotlight: a song Spotify has replaced plays from its other version, which came with
        // an address of its own. Every other event, and the list being played, names the one
        // asked for, so the app took it for another song: the time went back to 0:00.
        name_as_asked_for(&mut loaded_track.audio_item, &track_id);
        let audio_item = Box::new(loaded_track.audio_item.clone());

        self.send_event(PlayerEvent::TrackChanged { audio_item });

        let position_ms = loaded_track.stream_position_ms;

        let mut config = self.config.clone();
        if config.normalisation_type == NormalisationType::Auto {
            if self.auto_normalise_as_album {
                config.normalisation_type = NormalisationType::Album;
            } else {
                config.normalisation_type = NormalisationType::Track;
            }
        };
        let normalisation_factor =
            NormalisationData::get_factor(&config, loaded_track.normalisation_data);

        if start_playback {
            self.ensure_sink_running();
            self.send_event(PlayerEvent::Playing {
                track_id: track_id.clone(),
                play_request_id,
                position_ms,
            });

            self.state = PlayerState::Playing {
                track_id,
                play_request_id,
                decoder: loaded_track.decoder,
                audio_item: loaded_track.audio_item,
                normalisation_data: loaded_track.normalisation_data,
                normalisation_factor,
                stream_loader_controller: loaded_track.stream_loader_controller,
                duration_ms: loaded_track.duration_ms,
                bytes_per_second: loaded_track.bytes_per_second,
                stream_position_ms: loaded_track.stream_position_ms,
                reported_nominal_start_time: Instant::now()
                    .checked_sub(Duration::from_millis(position_ms as u64)),
                suggested_to_preload_next_track: false,
                is_explicit: loaded_track.is_explicit,
            };
        } else {
            self.ensure_sink_stopped(false);

            self.state = PlayerState::Paused {
                track_id: track_id.clone(),
                play_request_id,
                decoder: loaded_track.decoder,
                audio_item: loaded_track.audio_item,
                normalisation_data: loaded_track.normalisation_data,
                normalisation_factor,
                stream_loader_controller: loaded_track.stream_loader_controller,
                duration_ms: loaded_track.duration_ms,
                bytes_per_second: loaded_track.bytes_per_second,
                stream_position_ms: loaded_track.stream_position_ms,
                suggested_to_preload_next_track: false,
                is_explicit: loaded_track.is_explicit,
            };

            self.send_event(PlayerEvent::Paused {
                track_id,
                play_request_id,
                position_ms,
            });
        }
    }

    fn handle_command_load(
        &mut self,
        track_id: SpotifyUri,
        play_request_id_option: Option<u64>,
        play: bool,
        position_ms: u32,
    ) -> PlayerResult {
        let play_request_id =
            play_request_id_option.unwrap_or(self.play_request_id_generator.get());

        // Spotlight: the song asked for after an early end fades in. Any other takes over at once.
        match self.fading.as_mut() {
            Some(fading) if !fading.claimed => fading.claimed = true,
            _ => self.fading = None,
        }
        // Spotlight: what was read ahead of the song playing goes. Loading that same song again
        // can carry on from where it is, so its decoder goes back to where playing had got to.
        let same_song = matches!(
            &self.state,
            PlayerState::Playing { track_id: current, .. }
            | PlayerState::Paused { track_id: current, .. } if *current == track_id
        );
        self.drop_tail(same_song);

        POSITION_GENERATION.fetch_add(1, Ordering::SeqCst);
        self.send_event(PlayerEvent::PlayRequestIdChanged { play_request_id });

        if !self.config.gapless {
            self.ensure_sink_stopped(play);
        }

        if matches!(self.state, PlayerState::Invalid) {
            return Err(Error::internal(format!(
                "Player::handle_command_load called from invalid state: {:?}",
                self.state
            )));
        }

        // Now we check at different positions whether we already have a pre-loaded version
        // of this track somewhere. If so, use it and return.

        // Check if there's a matching loaded track in the EndOfTrack player state.
        // This is the case if we're repeating the same track again.
        if let PlayerState::EndOfTrack {
            track_id: previous_track_id,
            ..
        } = &self.state
        {
            if *previous_track_id == track_id {
                let mut loaded_track = match mem::replace(&mut self.state, PlayerState::Invalid) {
                    PlayerState::EndOfTrack { loaded_track, .. } => loaded_track,
                    _ => {
                        return Err(Error::internal(format!(
                            "PlayerInternal::handle_command_load repeating the same track: invalid state: {:?}",
                            self.state
                        )));
                    }
                };

                if position_ms != loaded_track.stream_position_ms {
                    // This may be blocking.
                    loaded_track.stream_position_ms = loaded_track.decoder.seek(position_ms)?;
                }
                self.preload = PlayerPreload::None;
                self.start_playback(track_id, play_request_id, loaded_track, play);
                if let PlayerState::Invalid = self.state {
                    return Err(Error::internal(format!(
                        "PlayerInternal::handle_command_load repeating the same track: start_playback() did not transition to valid player state: {:?}",
                        self.state
                    )));
                }
                return Ok(());
            }
        }

        // Check if we are already playing the track. If so, just do a seek and update our info.
        if let PlayerState::Playing {
            track_id: ref current_track_id,
            ref mut stream_position_ms,
            ref mut decoder,
            ..
        }
        | PlayerState::Paused {
            track_id: ref current_track_id,
            ref mut stream_position_ms,
            ref mut decoder,
            ..
        } = self.state
        {
            if *current_track_id == track_id {
                // we can use the current decoder. Ensure it's at the correct position.
                if position_ms != *stream_position_ms {
                    // This may be blocking.
                    *stream_position_ms = decoder.seek(position_ms)?;
                }

                // Move the info from the current state into a PlayerLoadedTrackData so we can use
                // the usual code path to start playback.
                let old_state = mem::replace(&mut self.state, PlayerState::Invalid);

                if let PlayerState::Playing {
                    stream_position_ms,
                    decoder,
                    audio_item,
                    stream_loader_controller,
                    bytes_per_second,
                    duration_ms,
                    normalisation_data,
                    is_explicit,
                    ..
                }
                | PlayerState::Paused {
                    stream_position_ms,
                    decoder,
                    audio_item,
                    stream_loader_controller,
                    bytes_per_second,
                    duration_ms,
                    normalisation_data,
                    is_explicit,
                    ..
                } = old_state
                {
                    let loaded_track = PlayerLoadedTrackData {
                        decoder,
                        normalisation_data,
                        stream_loader_controller,
                        audio_item,
                        bytes_per_second,
                        duration_ms,
                        stream_position_ms,
                        is_explicit,
                    };

                    self.preload = PlayerPreload::None;
                    self.start_playback(track_id, play_request_id, loaded_track, play);

                    if let PlayerState::Invalid = self.state {
                        return Err(Error::internal(format!(
                            "PlayerInternal::handle_command_load already playing this track: start_playback() did not transition to valid player state: {:?}",
                            self.state
                        )));
                    }

                    return Ok(());
                } else {
                    return Err(Error::internal(format!(
                        "PlayerInternal::handle_command_load already playing this track: invalid state: {:?}",
                        self.state
                    )));
                }
            }
        }

        // Check if the requested track has been preloaded already. If so use the preloaded data.
        if let PlayerPreload::Ready {
            track_id: loaded_track_id,
            ..
        } = &self.preload
        {
            if track_id == *loaded_track_id {
                let preload = std::mem::replace(&mut self.preload, PlayerPreload::None);
                if let PlayerPreload::Ready {
                    track_id,
                    mut loaded_track,
                } = preload
                {
                    if position_ms != loaded_track.stream_position_ms {
                        // This may be blocking
                        loaded_track.stream_position_ms = loaded_track.decoder.seek(position_ms)?;
                    }
                    self.start_playback(track_id, play_request_id, *loaded_track, play);
                    return Ok(());
                } else {
                    return Err(Error::internal(format!(
                        "PlayerInternal::handle_command_loading preloaded track: invalid state: {:?}",
                        self.state
                    )));
                }
            }
        }

        self.send_event(PlayerEvent::Loading {
            track_id: track_id.clone(),
            play_request_id,
            position_ms,
        });

        // Try to extract a pending loader from the preloading mechanism
        let loader = if let PlayerPreload::Loading {
            track_id: loaded_track_id,
            ..
        } = &self.preload
        {
            if (track_id == *loaded_track_id) && (position_ms == 0) {
                let mut preload = PlayerPreload::None;
                std::mem::swap(&mut preload, &mut self.preload);
                if let PlayerPreload::Loading { loader, .. } = preload {
                    Some(loader)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        self.preload = PlayerPreload::None;

        // Set ourselves to a loading state.
        // Spotlight: if we don't have a loader yet, it's made just below, unless Spotify has just
        // said no.
        let is_loading = loader.is_some();
        self.state = PlayerState::Loading {
            track_id,
            play_request_id,
            start_playback: play,
            loader: loader.unwrap_or_else(nothing_asked_yet),
            position_ms,
            next_try: None,
        };
        if !is_loading {
            self.ask_when_allowed();
        }

        Ok(())
    }

    /// Spotlight: asks for the song being loaded, now if Spotify hasn't just refused one, or as
    /// soon as it may be asked again. One that is to stay paused is asked for on play instead.
    fn ask_when_allowed(&mut self) {
        let PlayerState::Loading {
            ref track_id,
            play_request_id,
            start_playback,
            ref mut next_try,
            ..
        } = self.state
        else {
            return;
        };
        let hold = lock(&self.refusals)
            .hold(Instant::now())
            .filter(|_| (self.config.needs_spotify)(track_id));
        let Some(hold) = hold else {
            self.ask_again();
            return;
        };
        let track_id = track_id.clone();
        let retry_in = start_playback.then_some(hold);
        *next_try = retry_in.map(|wait| Box::pin(tokio::time::sleep(wait)));
        self.send_event(PlayerEvent::Refused {
            play_request_id,
            track_id,
            why: NotNow::Refused,
            retry_in,
            paused: !start_playback,
        });
    }

    /// Spotlight: asks for the song being loaded.
    fn ask_again(&mut self) {
        let PlayerState::Loading {
            ref track_id,
            position_ms,
            ..
        } = self.state
        else {
            return;
        };
        let asked = self.load_track(track_id.clone(), position_ms);
        if let PlayerState::Loading {
            ref mut loader,
            ref mut next_try,
            ..
        } = self.state
        {
            *loader = Box::pin(asked);
            *next_try = None;
        }
    }

    /// Spotlight: the song asked for didn't load. One that can't play is passed over. For any
    /// other reason the player stays on it, and tries again after a while if it's to be heard.
    fn handle_not_loaded(&mut self, why: WhyNot) {
        let PlayerState::Loading {
            ref track_id,
            play_request_id,
            ref mut start_playback,
            ref mut next_try,
            ..
        } = self.state
        else {
            return;
        };
        let track_id = track_id.clone();
        let paused = !*start_playback;
        let event = match why.not_now() {
            None if !paused => {
                error!("Skipping to next track, unable to load track <{track_id:?}>: {why:?}");
                PlayerEvent::Unavailable {
                    track_id,
                    play_request_id,
                }
            }
            not_now => {
                let retry_in = if paused {
                    None
                } else {
                    lock(&self.refusals).next_wait()
                };
                warn!("Staying on <{track_id:?}>: {why:?}, paused: {paused}, next try in {retry_in:?}");
                *next_try = retry_in.map(|wait| Box::pin(tokio::time::sleep(wait)));
                *start_playback = retry_in.is_some();
                PlayerEvent::Refused {
                    play_request_id,
                    track_id,
                    why: not_now.unwrap_or(NotNow::Refused),
                    retry_in,
                    paused,
                }
            }
        };
        self.send_event(event);
    }

    /// Spotlight: whether the song to play is itself waiting for Spotify to hand it over.
    fn is_waiting_for_spotify(&self) -> bool {
        matches!(&self.state, PlayerState::Loading { loader, .. } if loader.is_terminated())
    }

    fn handle_command_preload(&mut self, track_id: SpotifyUri) {
        debug!("Preloading track");
        let mut preload_track = true;
        // check whether the track is already loaded somewhere or being loaded.
        if let PlayerPreload::Loading {
            track_id: currently_loading,
            ..
        }
        | PlayerPreload::Ready {
            track_id: currently_loading,
            ..
        } = &self.preload
        {
            if *currently_loading == track_id {
                // we're already preloading the requested track.
                preload_track = false;
            } else {
                // we're preloading something else - cancel it.
                self.preload = PlayerPreload::None;
            }
        }

        if let PlayerState::Playing {
            track_id: current_track_id,
            ..
        }
        | PlayerState::Paused {
            track_id: current_track_id,
            ..
        }
        | PlayerState::EndOfTrack {
            track_id: current_track_id,
            ..
        } = &self.state
        {
            if *current_track_id == track_id {
                // we already have the requested track loaded.
                preload_track = false;
            }
        }

        // Spotlight: Spotify isn't asked for the next song while it refuses this one. It loads
        // when its turn comes.
        if refused::needs_spotify(&track_id)
            && (self.is_waiting_for_spotify()
                || lock(&self.refusals).hold(Instant::now()).is_some())
        {
            preload_track = false;
        }

        // schedule the preload of the current track if desired.
        if preload_track {
            let loader = self.load_track(track_id.clone(), 0);
            self.preload = PlayerPreload::Loading {
                track_id,
                loader: Box::pin(loader),
            }
        }
    }

    fn handle_command_seek(&mut self, position_ms: u32) -> PlayerResult {
        // Spotlight: moving in the song ends any fade into it, and what was read ahead of the
        // old place. The decoder moves anyway.
        self.fading = None;
        self.drop_tail(false);

        // When we are still loading, the user may immediately ask to
        // seek to another position yet the decoder won't be ready for
        // that. In this case just restart the loading process but
        // with the requested position.
        // Spotlight: one that waits for its next try waits on, and starts from the new place.
        if let PlayerState::Loading {
            ref track_id,
            play_request_id,
            ref loader,
            position_ms: ref mut start_from_ms,
            ..
        } = self.state
        {
            if loader.is_terminated() {
                *start_from_ms = position_ms;
                let track_id = track_id.clone();
                POSITION_GENERATION.fetch_add(1, Ordering::SeqCst);
                self.send_event(PlayerEvent::Seeked {
                    play_request_id,
                    track_id,
                    position_ms,
                });
                return Ok(());
            }
        }
        if let PlayerState::Loading {
            ref track_id,
            play_request_id,
            start_playback,
            ..
        } = self.state
        {
            return self.handle_command_load(
                track_id.clone(),
                Some(play_request_id),
                start_playback,
                position_ms,
            );
        }

        if let Some(decoder) = self.state.decoder() {
            match decoder.seek(position_ms) {
                Ok(new_position_ms) => {
                    if let PlayerState::Playing {
                        ref mut stream_position_ms,
                        ref track_id,
                        play_request_id,
                        ..
                    }
                    | PlayerState::Paused {
                        ref mut stream_position_ms,
                        ref track_id,
                        play_request_id,
                        ..
                    } = self.state
                    {
                        *stream_position_ms = new_position_ms;

                        POSITION_GENERATION.fetch_add(1, Ordering::SeqCst);
                        self.send_event(PlayerEvent::Seeked {
                            play_request_id,
                            track_id: track_id.clone(),
                            position_ms: new_position_ms,
                        });
                    }
                }
                Err(e) => error!("PlayerInternal::handle_command_seek error: {e}"),
            }
        } else {
            error!("Player::seek called from invalid state: {:?}", self.state);
        }

        // ensure we have a bit of a buffer of downloaded data
        self.preload_data_before_playback()?;

        if let PlayerState::Playing {
            ref mut reported_nominal_start_time,
            ..
        } = self.state
        {
            *reported_nominal_start_time =
                Instant::now().checked_sub(Duration::from_millis(position_ms as u64));
        }

        Ok(())
    }

    fn handle_command(&mut self, cmd: PlayerCommand) -> PlayerResult {
        debug!("command={cmd:?}");
        match cmd {
            PlayerCommand::Load {
                track_id,
                play,
                position_ms,
            } => self.handle_command_load(track_id, None, play, position_ms)?,

            PlayerCommand::Preload { track_id } => self.handle_command_preload(track_id),

            PlayerCommand::Seek(position_ms) => self.handle_command_seek(position_ms)?,

            PlayerCommand::Play => self.handle_play(),

            PlayerCommand::Pause => self.handle_pause(),

            PlayerCommand::Stop => self.handle_player_stop(),

            PlayerCommand::SetSession(session) => self.session = session,

            PlayerCommand::AddEventSender(sender) => self.event_senders.push(sender),

            PlayerCommand::SetSinkEventCallback(callback) => self.sink_event_callback = callback,

            PlayerCommand::EmitVolumeChangedEvent(volume) => {
                self.send_event(PlayerEvent::VolumeChanged { volume })
            }

            PlayerCommand::EmitRepeatChangedEvent { context, track } => {
                self.send_event(PlayerEvent::RepeatChanged { context, track })
            }

            PlayerCommand::EmitShuffleChangedEvent(shuffle) => {
                self.send_event(PlayerEvent::ShuffleChanged { shuffle })
            }

            PlayerCommand::EmitAutoPlayChangedEvent(auto_play) => {
                self.send_event(PlayerEvent::AutoPlayChanged { auto_play })
            }

            PlayerCommand::EmitSessionClientChangedEvent {
                client_id,
                client_name,
                client_brand_name,
                client_model_name,
            } => self.send_event(PlayerEvent::SessionClientChanged {
                client_id,
                client_name,
                client_brand_name,
                client_model_name,
            }),

            PlayerCommand::EmitSessionConnectedEvent {
                connection_id,
                user_name,
            } => self.send_event(PlayerEvent::SessionConnected {
                connection_id,
                user_name,
            }),

            PlayerCommand::EmitSessionDisconnectedEvent {
                connection_id,
                user_name,
            } => self.send_event(PlayerEvent::SessionDisconnected {
                connection_id,
                user_name,
            }),

            PlayerCommand::SetAutoNormaliseAsAlbum(setting) => {
                self.auto_normalise_as_album = setting
            }

            #[cfg(test)]
            PlayerCommand::SetStandIn(stand_in, refusals) => {
                self.stand_in = Some(stand_in);
                *lock(&self.refusals) = refusals;
            }

            PlayerCommand::EmitFilterExplicitContentChangedEvent(filter) => {
                self.send_event(PlayerEvent::FilterExplicitContentChanged { filter });

                if filter {
                    if let PlayerState::Playing {
                        ref track_id,
                        play_request_id,
                        is_explicit,
                        ..
                    }
                    | PlayerState::Paused {
                        ref track_id,
                        play_request_id,
                        is_explicit,
                        ..
                    } = self.state
                    {
                        let track_id = track_id.clone();

                        if is_explicit {
                            warn!(
                                "Currently loaded track is explicit, which client setting forbids -- skipping to next track."
                            );
                            self.send_event(PlayerEvent::EndOfTrack {
                                track_id,
                                play_request_id,
                            })
                        }
                    }
                }
            }
        };

        Ok(())
    }

    fn send_event(&mut self, event: PlayerEvent) {
        self.event_senders
            .retain(|sender| sender.send(event.clone()).is_ok());
    }

    fn load_track(
        &mut self,
        spotify_uri: SpotifyUri,
        position_ms: u32,
    ) -> impl FusedFuture<Output = Result<PlayerLoadedTrackData, WhyNot>> + Send + 'static {
        // This method creates a future that returns the loaded stream and associated info.
        // Ideally all work should be done using asynchronous code. However, seek() on the
        // audio stream is implemented in a blocking fashion. Thus, we can't turn it into future
        // easily. Instead we spawn a thread to do the work and return a one-shot channel as the
        // future to work with.

        let loader = PlayerTrackLoader {
            session: self.session.clone(),
            config: self.config.clone(),
            local_file_lookup: self.local_file_lookup.clone(),
            refusals: self.refusals.clone(),
        };
        #[cfg(test)]
        let stand_in = self.stand_in.clone();

        let (result_tx, result_rx) = oneshot::channel();

        let load_handles_clone = self.load_handles.clone();
        let handle = tokio::runtime::Handle::current();

        let load_handle = thread::spawn(move || {
            // Spotlight: written down here rather than by the player, which never hears of a song
            // skipped away from. Each of ten quick skips would have asked, however often refused.
            let from_spotify = refused::needs_spotify(&spotify_uri);
            let key = lock(&loader.refusals).key_to_compare(&spotify_uri);
            let result = handle.block_on(async {
                #[cfg(test)]
                if let Some(stand_in) = stand_in {
                    return stand_in(&spotify_uri, position_ms, key.is_some());
                }
                let still_wanted = || !result_tx.is_closed();
                let result = loader
                    .load_track(spotify_uri.clone(), position_ms, &still_wanted)
                    .await;
                match (result, key) {
                    (Err(WhyNot::Denied), Some(key)) if loader.is_only_this_song(key).await => {
                        Err(WhyNot::OnlyThisSong)
                    }
                    (result, _) => result,
                }
            })
            .map_err(|why| lock(&loader.refusals).believed(&spotify_uri, why));
            if from_spotify {
                let mut refusals = lock(&loader.refusals);
                match &result {
                    Ok(_) => refusals.loaded(),
                    Err(why) => refusals.did_not_load(&spotify_uri, *why, Instant::now()),
                }
            }
            let _ = result_tx.send(result);

            let mut load_handles = load_handles_clone.lock().expect(LOAD_HANDLES_POISON_MSG);
            load_handles.remove(&thread::current().id());
        });

        let mut load_handles = self.load_handles.lock().expect(LOAD_HANDLES_POISON_MSG);
        load_handles.insert(load_handle.thread().id(), load_handle);

        // Spotlight: no answer at all is a loader that panicked, on a song it couldn't read.
        result_rx
            .map(|result| result.unwrap_or(Err(WhyNot::Song)))
            .fuse()
    }

    fn preload_data_before_playback(&mut self) -> PlayerResult {
        if let PlayerState::Playing {
            bytes_per_second,
            ref mut stream_loader_controller,
            ..
        } = self.state
        {
            let read_ahead_during_playback = AudioFetchParams::get().read_ahead_during_playback;
            // Request our read ahead range
            let request_data_length =
                (read_ahead_during_playback.as_secs_f32() * bytes_per_second as f32) as usize;

            // Request the part we want to wait for blocking. This effectively means we wait for the previous request to partially complete.
            let wait_for_data_length =
                (read_ahead_during_playback.as_secs_f32() * bytes_per_second as f32) as usize;

            stream_loader_controller.fetch_next_and_wait(request_data_length, wait_for_data_length)
        } else {
            Ok(())
        }
    }
}

impl Drop for PlayerInternal {
    fn drop(&mut self) {
        debug!("drop PlayerInternal[{}]", self.player_id);

        let handles: Vec<thread::JoinHandle<()>> = {
            // waiting for the thread while holding the mutex would result in a deadlock
            let mut load_handles = self.load_handles.lock().expect(LOAD_HANDLES_POISON_MSG);

            load_handles
                .drain()
                .map(|(_thread_id, handle)| handle)
                .collect()
        };

        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl fmt::Debug for PlayerCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlayerCommand::Load {
                track_id,
                play,
                position_ms,
                ..
            } => f
                .debug_tuple("Load")
                .field(&track_id)
                .field(&play)
                .field(&position_ms)
                .finish(),
            PlayerCommand::Preload { track_id } => {
                f.debug_tuple("Preload").field(&track_id).finish()
            }
            PlayerCommand::Play => f.debug_tuple("Play").finish(),
            PlayerCommand::Pause => f.debug_tuple("Pause").finish(),
            PlayerCommand::Stop => f.debug_tuple("Stop").finish(),
            PlayerCommand::Seek(position) => f.debug_tuple("Seek").field(&position).finish(),
            PlayerCommand::SetSession(_) => f.debug_tuple("SetSession").finish(),
            PlayerCommand::AddEventSender(_) => f.debug_tuple("AddEventSender").finish(),
            #[cfg(test)]
            PlayerCommand::SetStandIn(..) => f.debug_tuple("SetStandIn").finish(),
            PlayerCommand::SetSinkEventCallback(_) => {
                f.debug_tuple("SetSinkEventCallback").finish()
            }
            PlayerCommand::EmitVolumeChangedEvent(volume) => f
                .debug_tuple("EmitVolumeChangedEvent")
                .field(&volume)
                .finish(),
            PlayerCommand::SetAutoNormaliseAsAlbum(setting) => f
                .debug_tuple("SetAutoNormaliseAsAlbum")
                .field(&setting)
                .finish(),
            PlayerCommand::EmitFilterExplicitContentChangedEvent(filter) => f
                .debug_tuple("EmitFilterExplicitContentChangedEvent")
                .field(&filter)
                .finish(),
            PlayerCommand::EmitSessionConnectedEvent {
                connection_id,
                user_name,
            } => f
                .debug_tuple("EmitSessionConnectedEvent")
                .field(&connection_id)
                .field(&user_name)
                .finish(),
            PlayerCommand::EmitSessionDisconnectedEvent {
                connection_id,
                user_name,
            } => f
                .debug_tuple("EmitSessionDisconnectedEvent")
                .field(&connection_id)
                .field(&user_name)
                .finish(),
            PlayerCommand::EmitSessionClientChangedEvent {
                client_id,
                client_name,
                client_brand_name,
                client_model_name,
            } => f
                .debug_tuple("EmitSessionClientChangedEvent")
                .field(&client_id)
                .field(&client_name)
                .field(&client_brand_name)
                .field(&client_model_name)
                .finish(),
            PlayerCommand::EmitShuffleChangedEvent(shuffle) => f
                .debug_tuple("EmitShuffleChangedEvent")
                .field(&shuffle)
                .finish(),
            PlayerCommand::EmitRepeatChangedEvent { context, track } => f
                .debug_tuple("EmitRepeatChangedEvent")
                .field(&context)
                .field(&track)
                .finish(),
            PlayerCommand::EmitAutoPlayChangedEvent(auto_play) => f
                .debug_tuple("EmitAutoPlayChangedEvent")
                .field(&auto_play)
                .finish(),
        }
    }
}

impl fmt::Debug for PlayerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use PlayerState::*;
        match self {
            Stopped => f.debug_struct("Stopped").finish(),
            Loading {
                track_id,
                play_request_id,
                ..
            } => f
                .debug_struct("Loading")
                .field("track_id", &track_id)
                .field("play_request_id", &play_request_id)
                .finish(),
            Paused {
                track_id,
                play_request_id,
                ..
            } => f
                .debug_struct("Paused")
                .field("track_id", &track_id)
                .field("play_request_id", &play_request_id)
                .finish(),
            Playing {
                track_id,
                play_request_id,
                ..
            } => f
                .debug_struct("Playing")
                .field("track_id", &track_id)
                .field("play_request_id", &play_request_id)
                .finish(),
            EndOfTrack {
                track_id,
                play_request_id,
                ..
            } => f
                .debug_struct("EndOfTrack")
                .field("track_id", &track_id)
                .field("play_request_id", &play_request_id)
                .finish(),
            Invalid => f.debug_struct("Invalid").finish(),
        }
    }
}

struct Subfile<T: Read + Seek> {
    stream: T,
    offset: u64,
    length: u64,
}

impl<T: Read + Seek> Subfile<T> {
    pub fn new(mut stream: T, offset: u64, length: u64) -> Result<Subfile<T>, io::Error> {
        let target = SeekFrom::Start(offset);
        stream.seek(target)?;

        Ok(Subfile {
            stream,
            offset,
            length,
        })
    }
}

impl<T: Read + Seek> Read for Subfile<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl<T: Read + Seek> Seek for Subfile<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let pos = match pos {
            SeekFrom::Start(offset) => SeekFrom::Start(offset + self.offset),
            SeekFrom::End(offset) => {
                if (self.length as i64 - offset) < self.offset as i64 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "newpos would be < self.offset",
                    ));
                }
                pos
            }
            _ => pos,
        };

        let newpos = self.stream.seek(pos)?;
        Ok(newpos - self.offset)
    }
}

impl<R> MediaSource for Subfile<R>
where
    R: Read + Seek + Send + Sync,
{
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

/// Spotlight: the real player, with a stand-in for Spotify.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{audio_backend::SinkResult, decoder::DecoderResult, mixer::NoOpVolume};
    use librespot_core::SessionConfig;

    /// Given the song asked for, where to start in it and whether it was refused before.
    pub(super) type StandIn =
        Arc<dyn Fn(&SpotifyUri, u32, bool) -> Result<PlayerLoadedTrackData, WhyNot> + Send + Sync>;

    struct Silence;

    impl Sink for Silence {
        fn write(&mut self, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            thread::sleep(Duration::from_millis(2));
            Ok(())
        }
    }

    /// Paused by the app, it takes no more, and waits for the player to hear of the pause.
    struct Paused;

    impl Sink for Paused {
        fn write(&mut self, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            let since = Instant::now();
            while !a_command_waits() && since.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    }

    struct Quiet {
        position_ms: u32,
    }

    impl AudioDecoder for Quiet {
        fn seek(&mut self, position_ms: u32) -> DecoderResult<u32> {
            self.position_ms = position_ms;
            Ok(position_ms)
        }

        fn next_packet(&mut self) -> DecoderResult<Option<(AudioPacketPosition, AudioPacket)>> {
            self.position_ms += 1;
            let position = AudioPacketPosition {
                position_ms: self.position_ms,
                skipped: false,
            };
            Ok(Some((position, AudioPacket::Samples(vec![0.0; 88]))))
        }
    }

    fn whole_song(track_id: &SpotifyUri, position_ms: u32) -> PlayerLoadedTrackData {
        PlayerLoadedTrackData {
            decoder: Box::new(Quiet { position_ms }),
            normalisation_data: NormalisationData::default(),
            stream_loader_controller: StreamLoaderController::from_local_file(1),
            audio_item: AudioItem {
                track_id: track_id.clone(),
                uri: track_id.to_uri().unwrap_or_default(),
                files: Default::default(),
                name: "A song".into(),
                covers: vec![],
                language: vec![],
                duration_ms: 180_000,
                is_explicit: false,
                availability: Ok(()),
                alternatives: None,
                unique_fields: UniqueFields::Local {
                    artists: None,
                    album: None,
                    album_artists: None,
                    number: None,
                    disc_number: None,
                    path: Default::default(),
                },
            },
            bytes_per_second: 1,
            duration_ms: 180_000,
            stream_position_ms: position_ms,
            is_explicit: false,
        }
    }

    fn song(n: u128) -> SpotifyUri {
        SpotifyUri::Track {
            id: SpotifyId { id: n },
        }
    }

    struct Stage {
        player: Option<Arc<Player>>,
        events: PlayerEventChannel,
        /// The number the player last gave a song to load.
        request: u64,
        asked: Arc<Mutex<Vec<(SpotifyUri, u32)>>>,
        answers: Arc<Mutex<Box<dyn Fn(&SpotifyUri) -> Option<WhyNot> + Send>>>,
        runtime: tokio::runtime::Runtime,
    }

    impl Stage {
        /// Waits of 80, 160 and 240 ms, and 60 ms between two presses that ask.
        fn new(answer: impl Fn(&SpotifyUri) -> Option<WhyNot> + Send + 'static) -> Self {
            Self::with_sink(Silence, answer)
        }

        fn with_sink(
            sink: impl Sink + Send + 'static,
            answer: impl Fn(&SpotifyUri) -> Option<WhyNot> + Send + 'static,
        ) -> Self {
            let runtime = tokio::runtime::Runtime::new().expect("a runtime");
            let entered = runtime.enter();
            let session = Session::new(SessionConfig::default(), None);
            let config = PlayerConfig::default();
            let player = Player::new(config, session, Box::new(NoOpVolume), move || {
                Box::new(sink)
            });
            drop(entered);
            let events = player.get_player_event_channel();
            let asked: Arc<Mutex<Vec<_>>> = Arc::default();
            let answers: Arc<Mutex<Box<dyn Fn(&SpotifyUri) -> Option<WhyNot> + Send>>> =
                Arc::new(Mutex::new(Box::new(answer)));
            let (asked_too, answers_too) = (asked.clone(), answers.clone());
            let stand_in: StandIn = Arc::new(move |song, position_ms, _| {
                asked_too.lock().unwrap().push((song.clone(), position_ms));
                match answers_too.lock().unwrap()(song) {
                    None => Ok(whole_song(song, position_ms)),
                    Some(why) => Err(why),
                }
            });
            player.command(PlayerCommand::SetStandIn(
                stand_in,
                Refusals::quicker([80, 160, 240], 60),
            ));
            Self {
                player: Some(player),
                events,
                request: 0,
                asked,
                answers,
                runtime,
            }
        }

        fn player(&self) -> &Player {
            self.player.as_ref().expect("a player")
        }

        fn from_now_on(&self, answer: impl Fn(&SpotifyUri) -> Option<WhyNot> + Send + 'static) {
            *self.answers.lock().unwrap() = Box::new(answer);
        }

        fn asked(&self) -> Vec<(SpotifyUri, u32)> {
            self.asked.lock().unwrap().clone()
        }

        /// What the player says in this time, leaving out where a playing song has got to.
        fn says(&mut self, for_ms: u64) -> Vec<String> {
            let until = tokio::time::Instant::now() + Duration::from_millis(for_ms);
            let mut said = vec![];
            self.runtime.block_on(async {
                while let Ok(Some(event)) =
                    tokio::time::timeout_at(until, self.events.recv()).await
                {
                    use PlayerEvent::*;
                    if let Refused { play_request_id, .. } = event {
                        assert_eq!(play_request_id, self.request, "or it's taken for late word");
                    }
                    said.push(match event {
                        PlayRequestIdChanged { play_request_id } => {
                            self.request = play_request_id;
                            continue;
                        }
                        PositionCorrection { .. } => continue,
                        Loading { .. } => "loading".into(),
                        TrackChanged { .. } => "song".into(),
                        Playing { position_ms, .. } => format!("playing from {position_ms}"),
                        Paused { position_ms, .. } => format!("paused at {position_ms}"),
                        Seeked { position_ms, .. } => format!("moved to {position_ms}"),
                        Unavailable { track_id, .. } if track_id == song(1) => "can't play".into(),
                        Unavailable { .. } => "the next can't play".into(),
                        Refused { paused: true, retry_in: None, .. } => "waits for play".into(),
                        Refused { retry_in: Some(_), why, .. } => format!("{why:?}, tries again"),
                        Refused { why, .. } => format!("{why:?}, gave up"),
                        other => format!("{other:?}"),
                    });
                }
            });
            said
        }
    }

    impl Drop for Stage {
        fn drop(&mut self) {
            self.player = None;
        }
    }

    #[test]
    fn a_refused_song_is_stayed_on_and_asked_for_ever_less_often() {
        let mut stage = Stage::new(|_| Some(WhyNot::Denied));
        stage.player().load(song(1), true, 0);
        assert_eq!(
            stage.says(900),
            [
                "loading",
                "Refused, tries again",
                "Refused, tries again",
                "Refused, tries again",
                "Refused, gave up"
            ]
        );
        assert_eq!(stage.asked(), vec![(song(1), 0); 4]);
    }

    /// The app pauses its sink at once. What passes the pause on was still asking Spotify for a
    /// playlist (27 December 2026). The sink held the player, which heard of nothing.
    #[test]
    fn a_sink_that_is_paused_lets_a_command_through() {
        let mut stage = Stage::with_sink(Paused, |_| None);
        stage.player().load(song(1), true, 0);
        assert_eq!(stage.says(100), ["loading", "song", "playing from 0"]);
        stage.player().load(song(2), true, 0);
        stage.player().pause();
        stage.player().stop();
        let said = stage.says(400);
        assert!(
            said.last().is_some_and(|last| last.starts_with("Stopped")),
            "{said:?}"
        );
    }

    #[test]
    fn it_plays_from_the_same_place_once_spotify_gives_it() {
        let mut stage = Stage::new(|_| Some(WhyNot::Denied));
        stage.player().load(song(1), true, 61_000);
        assert_eq!(stage.says(40), ["loading", "Refused, tries again"]);
        stage.from_now_on(|_| None);
        assert_eq!(stage.says(200), ["song", "playing from 61000"]);
    }

    #[test]
    fn nothing_is_asked_for_while_paused() {
        let mut stage = Stage::new(|_| Some(WhyNot::Denied));
        stage.player().load(song(1), true, 0);
        assert_eq!(stage.says(40), ["loading", "Refused, tries again"]);
        stage.player().pause();
        assert_eq!(stage.says(400), ["waits for play"]);
        assert_eq!(stage.asked().len(), 1);

        stage.from_now_on(|_| None);
        stage.player().play();
        assert_eq!(stage.says(60), ["song", "playing from 0"]);
    }

    /// The song was asked for, and paused before the answer came.
    #[test]
    fn a_refusal_that_comes_after_the_pause_is_left_at_that() {
        let mut stage = Stage::new(|_| {
            thread::sleep(Duration::from_millis(60));
            Some(WhyNot::Denied)
        });
        stage.player().load(song(1), true, 0);
        stage.player().pause();
        assert_eq!(stage.says(400), ["loading", "waits for play"]);
        assert_eq!(stage.asked().len(), 1);
    }

    /// The same for a song that can't play at all: the phone went on to the next one, paused,
    /// and to the next after that.
    #[test]
    fn a_song_that_cannot_play_is_stayed_on_once_paused() {
        let mut stage = Stage::new(|_| {
            thread::sleep(Duration::from_millis(60));
            Some(WhyNot::Song)
        });
        stage.player().load(song(1), true, 0);
        stage.player().pause();
        assert_eq!(stage.says(400), ["loading", "waits for play"]);
        assert_eq!(stage.asked().len(), 1);
        stage.player().play();
        assert_eq!(stage.says(200), ["can't play"]);
    }

    #[test]
    fn a_song_loaded_paused_is_never_passed_over() {
        let mut stage = Stage::new(|_| Some(WhyNot::Song));
        stage.player().load(song(1), false, 5_000);
        assert_eq!(stage.says(200), ["loading", "waits for play"]);
        stage.player().play();
        assert_eq!(stage.says(200), ["can't play"]);
        assert_eq!(stage.asked().len(), 2);
    }

    #[test]
    fn only_a_song_that_cannot_play_is_passed_over() {
        for why in [WhyNot::Song, WhyNot::OnlyThisSong] {
            let mut stage = Stage::new(move |_| Some(why));
            stage.player().load(song(1), true, 0);
            assert_eq!(stage.says(100), ["loading", "can't play"]);
        }
        for why in [WhyNot::Denied, WhyNot::TooMany] {
            let mut stage = Stage::new(move |_| Some(why));
            stage.player().load(song(1), true, 0);
            assert_eq!(stage.says(40), ["loading", "Refused, tries again"]);
        }
        let mut stage = Stage::new(|_| Some(WhyNot::NoAnswer));
        stage.player().load(song(1), true, 0);
        assert_eq!(stage.says(40), ["loading", "NoAnswer, tries again"]);
    }

    /// Spotify saying there's nothing there, of every song asked for, ran through the list.
    #[test]
    fn missing_songs_are_passed_over_but_never_the_whole_list() {
        let mut stage = Stage::new(|_| Some(WhyNot::Missing));
        for n in 1..=5 {
            stage.player().load(song(n), true, 0);
            let said = stage.says(60);
            assert!(said.len() == 2 && said[1].ends_with("can't play"), "song {n}: {said:?}");
        }
        stage.player().load(song(6), true, 0);
        assert_eq!(stage.says(40), ["loading", "Refused, tries again"]);
    }

    #[test]
    fn quick_presses_after_a_refusal_ask_once() {
        let mut stage = Stage::new(|_| Some(WhyNot::Denied));
        stage.player().load(song(1), true, 0);
        stage.says(20);
        stage.from_now_on(|_| None);
        for n in 2..10 {
            stage.player().load(song(n), true, 0);
        }
        let said = stage.says(200);
        assert_eq!(said[said.len() - 2..], ["song", "playing from 0"]);
        assert_eq!(stage.asked(), [(song(1), 0), (song(9), 0)]);
    }

    /// Each press is another try, but the waits don't start over with it.
    #[test]
    fn play_after_it_gave_up_is_one_more_try() {
        let mut stage = Stage::new(|_| Some(WhyNot::Denied));
        stage.player().load(song(1), true, 0);
        stage.says(900);
        stage.player().play();
        assert_eq!(stage.says(400), ["Refused, gave up"]);
        assert_eq!(stage.asked().len(), 5);
    }

    #[test]
    fn a_refused_next_song_is_no_news() {
        let mut stage = Stage::new(|asked| (*asked != song(1)).then_some(WhyNot::Denied));
        stage.player().load(song(1), true, 0);
        assert_eq!(stage.says(40), ["loading", "song", "playing from 0"]);
        stage.player().preload(song(2));
        stage.says(20);
        stage.player().preload(song(3));
        assert_eq!(stage.says(200), [""; 0]);
        assert_eq!(stage.asked(), [(song(1), 0), (song(2), 0)]);
    }

    #[test]
    fn a_next_song_that_cannot_play_is_told_unless_paused() {
        let mut stage = Stage::new(|asked| (*asked != song(1)).then_some(WhyNot::Song));
        stage.player().load(song(1), true, 0);
        stage.says(40);
        stage.player().preload(song(2));
        assert_eq!(stage.says(60), ["the next can't play"]);
        stage.player().pause();
        stage.says(40);
        stage.player().preload(song(3));
        assert_eq!(stage.says(60), [""; 0]);
    }

    #[test]
    fn the_next_song_waits_until_this_one_is_handed_over() {
        let mut stage = Stage::new(|_| Some(WhyNot::NoAnswer));
        stage.player().load(song(1), true, 0);
        stage.says(20);
        stage.player().preload(song(2));
        stage.says(20);
        assert_eq!(stage.asked(), [(song(1), 0)]);
    }

    #[test]
    fn moving_in_a_song_that_waits_asks_no_sooner() {
        let mut stage = Stage::new(|_| Some(WhyNot::Denied));
        stage.player().load(song(1), true, 0);
        stage.says(20);
        stage.from_now_on(|_| None);
        stage.player().seek(30_000);
        stage.player().seek(31_000);
        assert_eq!(stage.says(20), ["moved to 30000", "moved to 31000"]);
        assert_eq!(stage.says(200), ["song", "playing from 31000"]);
        assert_eq!(stage.asked(), [(song(1), 0), (song(1), 31_000)]);
    }

    #[test]
    fn a_file_on_this_device_plays_while_spotify_refuses() {
        let local = SpotifyUri::from_uri("spotify:local:a:b:c:180").expect("a local file");
        let file = local.clone();
        let mut stage = Stage::new(move |asked| (*asked != file).then_some(WhyNot::Denied));
        stage.player().load(song(1), true, 0);
        stage.says(20);
        stage.player().load(local, true, 0);
        assert_eq!(stage.says(30), ["loading", "song", "playing from 0"]);
    }

    #[test]
    fn stopping_ends_the_wait() {
        let mut stage = Stage::new(|_| Some(WhyNot::Denied));
        stage.player().load(song(1), true, 0);
        stage.says(20);
        stage.player().stop();
        stage.says(300);
        assert_eq!(stage.asked().len(), 1);
    }
}
