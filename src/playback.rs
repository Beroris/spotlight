use anyhow::Result;
use librespot::discovery::Discovery;
use librespot_connect::{ConnectConfig, Heart, Spirc};
use librespot_core::{authentication::Credentials, config::DeviceType, Session, SessionConfig};
use librespot_playback::{
    config::{Bitrate, NormalisationMethod, PlayerConfig, VolumeCtrl},
    mixer::{mappings::MappedCtrl, Mixer, MixerConfig},
    player::{Player, PlayerEventChannel},
};
use std::sync::{atomic::{AtomicU16, Ordering}, Arc};
use tokio::{sync::mpsc::UnboundedReceiver, task::JoinHandle};

/// Librespot's own soft mixer sets the volume of audio as it is decoded, so a
/// change only comes out after the buffer. This one sets it at the output, on the
/// same volume curve, and leaves the decoded audio alone.
struct OutputMixer {
    curve: VolumeCtrl,
    volume: AtomicU16,
}

impl Mixer for OutputMixer {
    fn open(config: MixerConfig) -> Result<Self, librespot_core::Error> {
        Ok(Self { curve: config.volume_ctrl, volume: AtomicU16::new(u16::MAX) })
    }

    fn volume(&self) -> u16 {
        self.volume.load(Ordering::Relaxed)
    }

    fn set_volume(&self, volume: u16) {
        self.volume.store(volume, Ordering::Relaxed);
        crate::audio_output::set_player_gain(self.curve.to_mapped(volume) as f32);
    }
}

/// Applies a volume the user just chose to whatever is about to play.
pub fn set_volume_now(volume_percent: u16) {
    let volume = percent_to_spotify_volume(volume_percent);
    let gain = if volume == 0 { 0.0 } else { MixerConfig::default().volume_ctrl.to_mapped(volume) };
    crate::audio_output::set_user_gain(gain as f32);
}

pub struct PlaybackEngine {
    session: Session,
    /// `None` while no music plays on this computer: it tells the network around that it does.
    _discovery: Option<Discovery>,
    takes_music: bool,
    _spirc: Spirc,
    _spirc_task: JoinHandle<()>,
    player_events: Option<PlayerEventChannel>,
    finished: Option<tokio::sync::oneshot::Receiver<()>>,
    hearts: Option<UnboundedReceiver<Heart>>,
}

impl PlaybackEngine {
    pub async fn start(
        access_token: String,
        client_id: String,
        device_name: String,
        audio_quality: String,
        normalize_volume: bool,
        initial_volume_percent: u16,
        volume_from: &str,
        similar_songs: bool,
        song_cache: Option<(std::path::PathBuf, u64)>,
        // Whether music plays on this computer. If not, the player only hears what the account's
        // other devices play, and no list of devices has it.
        takes_music: bool,
    ) -> Result<Self> {
        let credentials = Credentials::with_access_token(access_token);
        let mut session_config = SessionConfig::default();
        session_config.client_id = client_id;
        let discovery = takes_music
            .then(|| {
                Discovery::builder(session_config.device_id.clone(), session_config.client_id.clone())
                    .name(device_name.clone())
                    .device_type(DeviceType::Computer)
                    .launch()
            })
            .transpose()?;
        // Songs played before are kept on disk, still as Spotify's encrypted files, so a replay
        // starts at once and uses no data. Past the limit, the ones played longest ago go.
        let cache = song_cache.and_then(|(folder, limit_bytes)| {
            match librespot_core::cache::Cache::new(None, None, Some(folder.as_path()), Some(limit_bytes)) {
                Ok(cache) => Some(cache),
                Err(error) => {
                    log::warn!("Couldn't use the saved songs folder {folder:?}, so songs aren't kept this time: {error}");
                    None
                }
            }
        });
        let session = Session::new(session_config, cache);

        let mixer = OutputMixer::open(MixerConfig::default())?;
        mixer.set_volume(percent_to_spotify_volume(initial_volume_percent));
        let mixer: Arc<dyn Mixer> = Arc::new(mixer);
        let player_config = PlayerConfig {
            bitrate: match audio_quality.as_str() {
                "High" => Bitrate::Bitrate320,
                "Low" => Bitrate::Bitrate96,
                _ => Bitrate::Bitrate160,
            },
            normalisation: normalize_volume,
            // Only ever adjusts gain. The default "dynamic" method runs a
            // limiter over the audio, which colors loud masters.
            normalisation_method: NormalisationMethod::Basic,
            ..PlayerConfig::default()
        };
        let player = Player::new(
            player_config,
            session.clone(),
            mixer.get_soft_volume(),
            crate::audio_output::new_sink,
        );
        let player_events = player.get_player_event_channel();

        let (disable_volume, only_marked_volume) = volume_rules(volume_from);
        let connect_config = ConnectConfig {
            name: device_name.clone(),
            device_type: DeviceType::Computer,
            initial_volume: percent_to_spotify_volume(initial_volume_percent),
            disable_volume,
            only_marked_volume,
            similar_songs,
            takes_music,
            is_laptop: crate::machine::is_laptop(),
            ..Default::default()
        };

        // Without them a heart pressed elsewhere shows later, which is no reason to have no player.
        let hearts = librespot_connect::hearts(&session).ok();

        // Register as a Connect device but do NOT call `spirc.activate()`:
        // activating makes this the active device and steals playback from
        // whatever Spotify app is currently playing. Playback is moved here
        // only when the user explicitly starts something on this device.
        let (spirc, spirc_task) = Spirc::new(
            connect_config,
            session.clone(),
            credentials,
            player,
            mixer,
        ).await.map_err(crate::premium::why_no_player)?;

        // The Connect loop ends for good when the connection to Spotify drops, as after
        // sleep or a network blip, and the device vanishes from Spotify's list with it.
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let _ = spirc_task.await;
            let _ = finished_tx.send(());
        });

        Ok(Self {
            session,
            _discovery: discovery,
            takes_music,
            _spirc: spirc,
            _spirc_task: handle,
            player_events: Some(player_events),
            finished: Some(finished_rx),
            hearts,
        })
    }

    /// The connection to Spotify, for reading what the public API doesn't offer.
    pub fn session(&self) -> Session {
        self.session.clone()
    }

    /// Whether the account has Premium, `None` until Spotify has said. Without it the player stops.
    pub fn premium(&self) -> tokio::sync::watch::Receiver<Option<bool>> {
        self.session.premium()
    }

    pub fn take_player_events(&mut self) -> Option<PlayerEventChannel> {
        self.player_events.take()
    }

    /// Resolves once the player has stopped, for whatever reason.
    pub fn take_finished_signal(&mut self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        self.finished.take()
    }

    /// The hearts pressed on any of the account's devices while this player is connected.
    pub fn take_hearts(&mut self) -> Option<UnboundedReceiver<Heart>> {
        self.hearts.take()
    }

    /// Resumes if paused. Does nothing if already playing.
    pub fn play(&self) -> Result<()> {
        self._spirc.play()?;
        Ok(())
    }

    /// Pauses if playing. Does nothing if already paused.
    pub fn pause(&self) -> Result<()> {
        self._spirc.pause()?;
        Ok(())
    }

    /// Stops the music here and leaves it to another device, which can be asked to play once
    /// what this gives is ready: Spotify has then been told all of what was on here. Told later,
    /// it says that the music is here, and the other device stops what it just began.
    pub fn let_go(&self) -> Result<tokio::sync::oneshot::Receiver<()>> {
        Ok(self._spirc.let_go()?)
    }

    pub fn is_finished(&self) -> bool {
        self._spirc_task.is_finished()
    }

    /// Whether it plays music, rather than only hear what the other devices play.
    pub fn takes_music(&self) -> bool {
        self.takes_music
    }

    /// `skip` is what `audio_output::begin_skip` gave for this press.
    pub fn next(&self, skip: u64) -> Result<()> {
        self._spirc.next_after_skip(skip)?;
        Ok(())
    }

    pub fn previous(&self) -> Result<()> {
        self._spirc.prev()?;
        Ok(())
    }

    pub fn set_volume(&self, volume_percent: u16) -> Result<()> {
        self._spirc.set_volume(percent_to_spotify_volume(volume_percent))?;
        Ok(())
    }

    /// Changes who else may set this player's volume while it runs, music and all.
    pub fn set_volume_from(&self, volume_from: &str) -> Result<()> {
        let (disable_volume, only_marked_volume) = volume_rules(volume_from);
        self._spirc.set_volume_from(disable_volume, only_marked_volume)?;
        Ok(())
    }

    /// Turns Autoplay on or off while the player runs: whether songs like it carry on when
    /// the music runs out. Turned off, the similar songs coming up are taken out, and one that
    /// is playing is the last.
    pub fn set_similar_songs(&self, on: bool) -> Result<()> {
        self._spirc.set_similar_songs(on)?;
        Ok(())
    }

    /// Whether the song playing here is a similar one that followed the list, not one of the
    /// list. Shuffle and repeat are for the list, and Spotify takes neither meanwhile.
    pub fn playing_a_similar_song(&self) -> bool {
        self._spirc.playing_a_similar_song()
    }

    /// What this player has on, kept up to date: the song, what comes up, shuffle and repeat.
    /// `None` while another device has the music.
    pub fn on_here(&self) -> tokio::sync::watch::Receiver<Option<librespot_connect::OnHere>> {
        self._spirc.on_here()
    }

    /// What Spotify tells this player of all the account's devices, kept up to date: which one
    /// has the music, what it plays, and which devices there are. `None` until it has said so.
    pub fn heard(&self) -> tokio::sync::watch::Receiver<Option<librespot_connect::Heard>> {
        self._spirc.heard()
    }

    /// Plays a song that is coming up, passing over the ones before it. The list, its shuffle
    /// and its repeat stay as they are. `nth` says which, when it's coming up more than once.
    pub fn skip_to(&self, uri: String, nth: usize) -> Result<()> {
        self._spirc.skip_to(uri, nth)?;
        Ok(())
    }

    pub fn set_shuffle(&self, on: bool) -> Result<()> {
        self._spirc.shuffle(on)?;
        Ok(())
    }

    /// Repeats the list ("context"), the song ("track") or neither. Both are sent whatever the
    /// player last said it has, which is a moment behind when the button is pressed quickly.
    pub fn set_repeat(&self, mode: &str) -> Result<()> {
        self._spirc.repeat_track(mode == "track")?;
        // With the song on repeat the list may be too, for after Next ends that.
        if mode != "track" {
            self._spirc.repeat(mode == "context")?;
        }
        Ok(())
    }

    /// Stops the Connect session so the device disappears from Spotify.
    pub fn shutdown(&self) {
        let _ = self._spirc.shutdown();
    }

    /// Puts the songs coming up in a new order, leaving the one playing alone.
    pub fn set_upcoming(&self, rows_before: Vec<String>, rows_after: Vec<String>) -> Result<()> {
        self._spirc.set_upcoming(rows_before, rows_after)?;
        Ok(())
    }

    pub fn seek(&self, position_ms: u32) -> Result<()> {
        self._spirc.set_position_ms(position_ms)?;
        Ok(())
    }

    /// The id Spotify knows this player by, also in its list of devices.
    pub fn device_id(&self) -> String {
        self.session.device_id().to_string()
    }

    /// The player takes commands without an answer, and refuses these itself: whoever asks would
    /// wait for music that never comes.
    fn may_play(&self) -> Result<()> {
        anyhow::ensure!(self.takes_music, crate::NOT_PLAYED_HERE);
        Ok(())
    }

    /// Plays these songs here, from `position_ms` into the first, or loads them paused there.
    /// This PC becomes the device playing. Nothing goes through Spotify's servers first, so
    /// the song begins loading at once, and it works before Spotify lists this PC.
    ///
    /// In shuffle the first song plays and the player deals the rest.
    pub fn start_songs(&self, uris: Vec<String>, position_ms: u32, playing: bool, shuffle: bool, repeat: &str) -> Result<()> {
        use librespot_connect::{LoadRequest, LoadRequestOptions, PlayingTrack};
        self.may_play()?;
        let options = LoadRequestOptions {
            start_playing: playing,
            seek_to: position_ms,
            context_options: Some(modes(shuffle, repeat)),
            playing_track: Some(PlayingTrack::Index(0)),
        };
        self._spirc.load(LoadRequest::from_tracks(uris, options))?;
        Ok(())
    }

    /// Plays a playlist or album Spotify has here: from its start, or shuffled, from a song
    /// the player picks.
    pub fn start_list(&self, uri: String, shuffled: bool, repeat: &str) -> Result<()> {
        use librespot_connect::{LoadRequest, LoadRequestOptions};
        self.may_play()?;
        let options = LoadRequestOptions {
            start_playing: true,
            seek_to: 0,
            context_options: Some(modes(shuffled, repeat)),
            playing_track: None,
        };
        self._spirc.load(LoadRequest::from_context_uri(uri, options))?;
        Ok(())
    }

    /// Plays a list here, from a point in its first song, as it was left: the songs after it
    /// in the order given, also in shuffle, and repeat as it was. Loaded paused unless
    /// `playing`. This PC becomes the device playing, so it's only for when nothing else is.
    /// `shown` are the songs Next up showed, or `None` if it was emptied by hand: the music then
    /// ends after this song.
    pub fn resume_list(&self, uris: Vec<String>, position_ms: u32, playing: bool, shuffle: bool, repeat: &str, shown: Option<Vec<String>>) -> Result<()> {
        use librespot_connect::{LoadRequest, LoadRequestOptions, PlayingTrack};
        self.may_play()?;
        self._spirc.activate()?;
        let options = LoadRequestOptions {
            start_playing: playing,
            seek_to: position_ms,
            context_options: Some(modes(false, repeat)),
            playing_track: Some(PlayingTrack::Index(0)),
        };
        self._spirc.load(LoadRequest::from_tracks(uris, options))?;
        if shuffle {
            // Shuffling deals a new order, so the songs Next up showed are put back in theirs.
            self._spirc.shuffle(true)?;
        }
        match shown {
            Some(shown) if shuffle && !shown.is_empty() => self._spirc.set_upcoming(shown.clone(), shown)?,
            // With nothing shown there is no order to put back, and similar songs may follow.
            Some(_) => (),
            // To the player, an empty list of what comes up says they were taken off by hand.
            None => self._spirc.set_upcoming(Vec::new(), Vec::new())?,
        }
        Ok(())
    }
}

/// Shuffle and repeat as the player takes them with new music.
fn modes(shuffle: bool, repeat: &str) -> librespot_connect::LoadContextOptions {
    librespot_connect::LoadContextOptions::Options(librespot_connect::Options {
        shuffle,
        repeat: repeat == "context",
        repeat_track: repeat == "track",
    })
}

/// What the "Volume from other devices" setting means to the player: whether its volume is
/// closed to others, and whether it takes only volumes that come with Spotlight's mark.
/// - "None" tells Spotify this device's volume isn't for others to set, so its apps show no
///   slider for it, and the player refuses one that comes anyway.
/// - "Spotlight" leaves the volume open to Spotify, as Spotlight on another device asks
///   through it too, and the player takes only what comes with the mark.
/// - Anything else is "Any": every volume is taken.
fn volume_rules(volume_from: &str) -> (bool, bool) {
    (volume_from == "None", volume_from == "Spotlight")
}

pub fn spotify_volume_to_percent(volume: u16) -> i32 {
    ((volume as u32 * 100 + u16::MAX as u32 / 2) / u16::MAX as u32) as i32
}

fn percent_to_spotify_volume(volume_percent: u16) -> u16 {
    let clamped = volume_percent.min(100);
    ((clamped as u32 * u16::MAX as u32) / 100) as u16
}
