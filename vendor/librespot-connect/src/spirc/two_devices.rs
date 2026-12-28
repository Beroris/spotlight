//! Two of these players and a stand-in for Spotify between them. The tests hand the messages over
//! one by one, in the order the logs of 27 December 2026 have them: a playlist was started on the
//! PC, and the iPhone picked 0.3 s later. It took the music and had stopped 0.07 s later, both
//! times it was tried, and nothing played anywhere.
//!
//! Nothing here reaches the network: what the players do ask for goes to a proxy that isn't there.

use super::*;
use crate::state::StandIn;
use futures_util::stream;
use librespot_core::{
    SessionConfig,
    dealer::protocol::{LoggingParams, TransferCommand, TransferOptions},
};
use librespot_playback::{
    audio_backend::{Sink, SinkResult},
    config::PlayerConfig,
    convert::Converter,
    decoder::AudioPacket,
    mixer::NoOpVolume,
};
use librespot_protocol::connect::PutStateRequest;
use protobuf::Message as _;
use std::{collections::VecDeque, sync::Mutex};

struct NoSound;

impl Sink for NoSound {
    fn write(&mut self, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
        Ok(())
    }
}

struct NoMixer;

impl Mixer for NoMixer {
    fn open(_: librespot_playback::mixer::MixerConfig) -> Result<Self, Error> {
        Ok(Self)
    }

    fn volume(&self) -> u16 {
        0
    }

    fn set_volume(&self, _: u16) {}
}

/// What Spotify knows, as far as it matters here: which device has the music. The one that began
/// last does, and word from one that began before it changes nothing.
#[derive(Default)]
struct Spotify {
    time: i64,
    active: String,
    since: u64,
    /// The network is down, for all of them.
    is_out_of_reach: bool,
    /// Each report, as the device and whether it said that the music is there.
    reports: Vec<(String, bool)>,
    /// What the devices are to be told, the oldest first.
    on_its_way: VecDeque<ClusterUpdate>,
}

impl Spotify {
    fn hears(&mut self, device: &str, report: Option<&PutStateRequest>) -> Option<Vec<u8>> {
        if self.is_out_of_reach {
            return None;
        }
        self.time += 10;
        let has_the_music = report.filter(|report| report.is_active);
        self.reports.push((device.into(), has_the_music.is_some()));
        match has_the_music {
            Some(report) if self.active.is_empty() || report.started_playing_at > self.since => {
                self.active = device.into();
                self.since = report.started_playing_at;
            }
            None if self.active == device => self.active.clear(),
            _ => {}
        }
        let cluster = Cluster {
            active_device_id: self.active.clone(),
            server_timestamp_ms: self.time,
            ..Default::default()
        };
        let answer = cluster.write_to_bytes().expect("a cluster");
        self.on_its_way.push_back(ClusterUpdate {
            cluster: MessageField::some(cluster),
            devices_that_changed: vec![device.into()],
            ..Default::default()
        });
        // An answer is written a moment after what it answers.
        self.time += 1;
        Some(answer)
    }
}

type Shared = Arc<Mutex<Spotify>>;

/// Which device has the music, as Spotify knows it.
fn active(spotify: &Shared) -> String {
    spotify.lock().unwrap().active.clone()
}

/// What Spotify has to tell the devices by now. They haven't heard of it yet.
fn word(spotify: &Shared) -> Vec<ClusterUpdate> {
    spotify.lock().unwrap().on_its_way.drain(..).collect()
}

fn device(name: &str, spotify: &Shared) -> SpircTask {
    device_through(([127, 0, 0, 1], 9).into(), name, spotify)
}

/// The same, with what it asks for going to `proxy`.
fn device_through(proxy: std::net::SocketAddr, name: &str, spotify: &Shared) -> SpircTask {
    let spotify = spotify.clone();
    let stand_in = StandIn(Arc::new(move |device, report| {
        spotify.lock().unwrap().hears(device, report)
    }));
    device_as(ConnectConfig::default(), proxy, name, stand_in)
}

fn device_as(config: ConnectConfig, proxy: std::net::SocketAddr, name: &str, spotify: StandIn) -> SpircTask {
    let session = Session::new(
        SessionConfig {
            device_id: name.into(),
            proxy: format!("http://{proxy}").parse().ok(),
            ..Default::default()
        },
        None,
    );
    let player = Player::new(
        PlayerConfig::default(),
        session.clone(),
        Box::new(NoOpVolume),
        || Box::new(NoSound),
    );
    let takes_music = config.takes_music;
    let mut connect_state = ConnectState::new(config, &session);
    connect_state.stand_in = Some(spotify);
    SpircTask {
        player,
        mixer: Arc::new(NoMixer),
        connect_state,
        connect_established: true,
        play_request_id: None,
        length_is_known: true,
        play_status: SpircPlayStatus::Stopped,
        gave_up: false,
        music_here: MusicHere::default(),
        let_go: watch::channel(0).1,
        let_go_done: 0,
        connection_id_update: Box::pin(stream::pending()),
        connect_state_update: Box::pin(stream::pending()),
        connect_state_volume_update: Box::pin(stream::pending()),
        connect_state_logout_request: Box::pin(stream::pending()),
        playlist_update: Box::pin(stream::pending()),
        session_update: Box::pin(stream::pending()),
        connect_state_command: Box::pin(stream::pending()),
        user_attributes_update: Box::pin(stream::pending()),
        user_attributes_mutation: Box::pin(stream::pending()),
        commands: None,
        player_events: None,
        context_resolver: ContextResolver::new(session.clone()),
        shutdown: false,
        session,
        transfer_state: None,
        playing_elsewhere: None,
        handed_over: None,
        update_volume: false,
        volume_asked_through_spotify: None,
        volumes_refused: (0, None, 0),
        only_marked_volume: false,
        volume_marks: VolumeMarks::default(),
        takes_music,
        similar_songs: false,
        playing_a_similar_song: Arc::default(),
        on_here: watch::channel(None).0,
        heard: watch::channel(None).0,
        was_here: false,
        update_state: false,
        spirc_id: 0,
    }
}

const SONG: &str = "spotify:track:11dFghVXANMlKmJXsNCbNl";
const NEXT: &str = "spotify:track:4iV5W9uYEdYUVa79Axb7Rh";

impl SpircTask {
    /// Play is pressed in the app on this device.
    async fn play_is_pressed(&mut self) {
        let songs = vec![SONG.to_string(), NEXT.to_string()];
        let options = LoadRequestOptions {
            start_playing: true,
            ..Default::default()
        };
        self.handle_command(SpircCommand::Load(LoadRequest::from_tracks(songs, options)))
            .await
            .expect("it plays");
    }

    /// Another device asks this one to play, through Spotify.
    async fn is_asked_to_play(&mut self) {
        let songs = serde_json::json!({ "pages": [{ "tracks": [{ "uri": SONG }, { "uri": NEXT }] }] });
        assert!(self.is_asked_for(songs).await);
        assert!(self.has_music());
    }

    /// The same, for what `context` names. Whether it could.
    async fn is_asked_for(&mut self, context: serde_json::Value) -> bool {
        let play = serde_json::from_value(serde_json::json!({
            "endpoint": "play",
            "context": context,
            "play_origin": {},
            "options": {},
            "logging_params": {}
        }))
        .expect("a play command");
        self.is_told_to(play).await
    }

    /// The music of another device is moved here, 1 s into its song by a clock that is `ahead`
    /// ms ahead. Whether it could be: far enough ahead, the song has yet to begin.
    async fn is_handed(&mut self, ahead: i64) -> bool {
        let track = |uri: &str| ContextTrack {
            uri: Some(uri.into()),
            ..Default::default()
        };
        let mut music = TransferState::new();
        let playback = music.playback.mut_or_insert_default();
        playback.current_track = MessageField::some(track(SONG));
        playback.timestamp = Some(self.now_ms() + ahead);
        playback.position_as_of_timestamp = Some(1_000);
        let session = music.current_session.mut_or_insert_default();
        let context = session.context.mut_or_insert_default();
        context.uri = Some(WEB_API_URI.into());
        context.pages = vec![ContextPage {
            tracks: vec![track(SONG), track(NEXT)],
            ..Default::default()
        }];
        self.is_told_to(Command::Transfer(TransferCommand {
            data: Some(music),
            options: TransferOptions::default(),
            from_device_identifier: "pc".into(),
            logging_params: LoggingParams {
                interaction_ids: None,
                device_identifier: None,
                command_initiated_time: None,
                page_instance_ids: None,
                command_id: None,
            },
        }))
        .await
    }

    /// Another device tells this one to do something. Whether it could.
    async fn is_told_to(&mut self, command: Command) -> bool {
        let request = Request {
            message_id: 1,
            sent_by_device_id: "pc".into(),
            command,
        };
        let (reply, mut replied) = mpsc::unbounded_channel();
        self.handle_connect_state_request((request, reply))
            .await
            .expect("an answer");
        matches!(replied.recv().await, Some(Reply::Success))
    }

    async fn hears(&mut self, word: &[ClusterUpdate]) {
        for update in word {
            self.handle_cluster_update(update.clone())
                .await
                .expect("it's taken");
        }
    }

    /// The report that follows a moment after something changed, if one is due.
    async fn reports_if_due(&mut self) {
        if std::mem::take(&mut self.update_state) {
            self.notify().await.expect("it's told");
        }
    }

    fn has_music(&self) -> bool {
        self.connect_state.is_active() && !matches!(self.play_status, SpircPlayStatus::Stopped)
    }
}

/// The PC has played for a while, the iPhone hasn't.
async fn pc_and_phone() -> (Shared, SpircTask, SpircTask) {
    let spotify = Shared::default();
    let (mut pc, phone) = (device("pc", &spotify), device("phone", &spotify));
    pc.play_is_pressed().await;
    word(&spotify);
    assert_eq!(active(&spotify), "pc");
    // The two don't begin in the same millisecond.
    sleep(Duration::from_millis(5)).await;
    (spotify, pc, phone)
}

/// The first of the two, in 1.4 s.
#[tokio::test]
async fn music_that_just_came_stays_when_older_word_arrives() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    // 0 s: Play on the PC, and the iPhone is picked. The PC pauses what it was given.
    pc.play_is_pressed().await;
    pc.handle_command(SpircCommand::Pause).await.unwrap();
    let from_before = word(&spotify);
    // 0.4 s: The iPhone is asked to play, and does.
    phone.is_asked_to_play().await;
    // 0.5 s: It hears that the PC has the music, as it did.
    phone.hears(&from_before).await;
    assert!(phone.has_music(), "it stopped here");
    // Its own report is made after 0.2 s, and the PC hears of it.
    phone.reports_if_due().await;
    let news = word(&spotify);
    pc.hears(&news).await;
    phone.hears(&news).await;
    phone.hears(&word(&spotify)).await;
    assert!(phone.has_music());
    assert!(!pc.has_music());
    assert_eq!(active(&spotify), "phone", "Spotify said: nothing playing");
}

/// The second of the two. The word came after the iPhone's own report had gone out, this time.
#[tokio::test]
async fn older_word_is_told_from_new_after_the_first_report_too() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    pc.play_is_pressed().await;
    pc.handle_command(SpircCommand::Pause).await.unwrap();
    let from_before = word(&spotify);
    // 0 s: It's asked to play, and reports so 0.2 s later.
    phone.is_asked_to_play().await;
    phone.reports_if_due().await;
    let news = word(&spotify);
    // 0.3 s: The older word was still waiting.
    phone.hears(&from_before).await;
    assert!(phone.has_music(), "it stopped here");
    phone.hears(&news).await;
    pc.hears(&news).await;
    phone.hears(&word(&spotify)).await;
    assert!(phone.has_music());
    assert!(!pc.has_music());
    assert_eq!(active(&spotify), "phone", "Spotify said: nothing playing");
}

#[tokio::test]
async fn a_device_that_takes_the_music_later_is_believed() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    phone.is_asked_to_play().await;
    phone.reports_if_due().await;
    pc.hears(&word(&spotify)).await;
    phone.hears(&word(&spotify)).await;
    assert!(phone.has_music() && !pc.has_music());
    // Back on the PC, twice, so that both have had the music before.
    sleep(Duration::from_millis(5)).await;
    pc.play_is_pressed().await;
    phone.hears(&word(&spotify)).await;
    assert!(!phone.has_music(), "two aren't heard at once");
    assert!(pc.has_music());
    pc.hears(&word(&spotify)).await;
    assert!(pc.has_music(), "the iPhone's goodbye is no news");
    assert_eq!(active(&spotify), "pc");
}

/// What the PC does now before it asks. It is enough by itself, for a device that believes
/// whatever it hears: another app, or a Spotlight from before this.
#[tokio::test]
async fn a_player_that_let_go_has_no_more_to_say() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    pc.play_is_pressed().await;
    pc.handle_command(SpircCommand::Pause).await.unwrap();
    // A report is due as it lets go.
    pc.play_request_id = Some(7);
    let loading = || PlayerEvent::Loading {
        play_request_id: 7,
        track_id: SpotifyUri::from_uri(SONG).unwrap(),
        position_ms: 0,
    };
    pc.handle_player_event(loading()).unwrap();
    assert!(pc.update_state);

    let (done, is_done) = oneshot::channel();
    pc.handle_command(SpircCommand::LetGo(done)).await.unwrap();
    is_done.await.expect("it says when it's done");
    assert!(!pc.has_music());
    assert_eq!(active(&spotify), "");
    phone.hears(&word(&spotify)).await;

    phone.is_asked_to_play().await;
    // It believes whatever it hears.
    phone.music_here = MusicHere {
        told: true,
        ..Default::default()
    };
    // The PC's player had one more thing to say.
    pc.handle_player_event(loading()).unwrap();
    pc.reports_if_due().await;
    phone.hears(&word(&spotify)).await;
    assert!(phone.has_music(), "nothing came to stop it");
    phone.reports_if_due().await;
    assert_eq!(active(&spotify), "phone");
}

/// The iPhone had the music, and hasn't heard yet that the PC took it when it's asked again.
#[tokio::test]
async fn a_device_that_had_the_music_all_along_keeps_what_it_is_asked_for() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    phone.is_asked_to_play().await;
    phone.reports_if_due().await;
    let news = word(&spotify);
    pc.hears(&news).await;
    phone.hears(&news).await;
    word(&spotify);
    sleep(Duration::from_millis(5)).await;

    pc.play_is_pressed().await;
    let not_heard_yet = word(&spotify);
    sleep(Duration::from_millis(5)).await;
    phone.is_asked_to_play().await;
    phone.hears(&not_heard_yet).await;
    assert!(phone.has_music(), "that was from before it was asked");
    phone.reports_if_due().await;
    let news = word(&spotify);
    phone.hears(&news).await;
    pc.hears(&news).await;
    assert!(phone.has_music() && !pc.has_music());
    assert_eq!(active(&spotify), "phone");
}

/// Passed over at first, the word of the PC was right.
#[tokio::test]
async fn music_that_spotify_has_elsewhere_after_all_stops_here() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    phone.is_asked_to_play().await;
    sleep(Duration::from_millis(5)).await;
    pc.play_is_pressed().await;
    phone.hears(&word(&spotify)).await;
    assert!(phone.has_music());
    sleep(Duration::from_millis(5)).await;
    pc.handle_command(SpircCommand::Disconnect { pause: true }).await.unwrap();
    pc.play_is_pressed().await;
    // No more word of it comes. Spotify's answer to the report has it.
    phone.reports_if_due().await;
    assert!(!phone.has_music(), "two aren't heard at once");
    pc.hears(&word(&spotify)).await;
    assert!(pc.has_music());
    assert_eq!(active(&spotify), "pc");
}

/// It has nothing to report then, which would have settled where the music is.
#[tokio::test]
async fn a_device_that_cant_play_what_it_is_asked_for_doesnt_hold_on() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    let list = serde_json::json!({ "uri": "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M" });
    assert!(!phone.is_asked_for(list).await, "it can't be reached from here");
    assert!(!phone.connect_state.is_active());
    pc.play_is_pressed().await;
    phone.hears(&word(&spotify)).await;
    assert_eq!(active(&spotify), "pc");
}

/// The same with music started on the device itself, which stays the active one to try again.
#[tokio::test]
async fn music_that_didnt_begin_here_gives_way_without_a_word() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    let list = LoadRequest::from_context_uri(
        "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M".into(),
        LoadRequestOptions::default(),
    );
    phone.handle_command(SpircCommand::Load(list)).await.unwrap_err();
    assert!(phone.connect_state.is_active());
    pc.play_is_pressed().await;
    phone.hears(&word(&spotify)).await;
    assert!(!phone.connect_state.is_active());
    pc.hears(&word(&spotify)).await;
    assert!(pc.has_music(), "a goodbye would have taken it from here");
    assert_eq!(active(&spotify), "pc");
}

/// The PC still asks Spotify for the playlist when the iPhone is picked. It isn't waited for, and
/// nothing of it is reported after the iPhone was asked.
#[tokio::test]
async fn a_list_that_is_still_being_asked_for_isnt_waited_for() {
    // Takes the question and never answers. One that isn't there says so at once on Linux, and
    // after two seconds on Windows.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let spotify = Shared::default();
    let mut pc = device_through(listener.local_addr().unwrap(), "pc", &spotify);
    // Closed before the player is, which would wait for its own question to be answered.
    let _silent = listener;
    pc.play_is_pressed().await;
    let asked = watch::Sender::new(0);
    pc.let_go = asked.subscribe();
    let list = LoadRequest::from_context_uri(
        "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M".into(),
        LoadRequestOptions::default(),
    );
    let reports = spotify.lock().unwrap().reports.len();
    let loading = async {
        tokio::join!(pc.handle_command(SpircCommand::Load(list)), async {
            sleep(Duration::from_millis(20)).await;
            asked.send_modify(|asked| *asked += 1);
        })
    };
    let (loaded, ()) = tokio::time::timeout(Duration::from_millis(500), loading)
        .await
        .expect("it isn't waited for");
    loaded.unwrap();
    let (done, is_done) = oneshot::channel();
    pc.handle_command(SpircCommand::LetGo(done)).await.unwrap();
    is_done.await.unwrap();
    assert!(!pc.has_music());
    let told = spotify.lock().unwrap().reports[reports..].to_vec();
    assert_eq!(told, [("pc".to_string(), false)], "only that it's gone");
    // Music started here after that plays.
    pc.play_is_pressed().await;
    assert!(pc.has_music());
    assert_eq!(active(&spotify), "pc");
}

/// It plays here whether or not that can be told, and is told with the next report.
#[tokio::test]
async fn music_moved_here_stays_when_spotify_cant_be_told() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    spotify.lock().unwrap().is_out_of_reach = true;
    assert!(!phone.is_handed(0).await, "the other device hears that something went wrong");
    assert!(phone.has_music());
    spotify.lock().unwrap().is_out_of_reach = false;
    phone.update_state = true;
    phone.reports_if_due().await;
    pc.hears(&word(&spotify)).await;
    assert!(phone.has_music() && !pc.has_music());
    assert_eq!(active(&spotify), "phone");
}

/// The music plays on where it was.
#[tokio::test]
async fn music_that_cant_be_moved_here_isnt_taken() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    assert!(!phone.is_handed(60_000).await);
    assert!(!phone.connect_state.is_active());
    phone.reports_if_due().await;
    pc.hears(&word(&spotify)).await;
    assert!(pc.has_music());
    assert_eq!(active(&spotify), "pc");
    // Nor by the device that has some already, which goes on with it.
    assert!(!pc.is_handed(60_000).await);
    assert!(pc.connect_state.is_active());
    // One that can be is.
    sleep(Duration::from_millis(5)).await;
    assert!(phone.is_handed(0).await);
    pc.hears(&word(&spotify)).await;
    assert!(phone.has_music() && !pc.has_music());
}

/// Its own report is still to come, so word from before is still old.
#[tokio::test]
async fn a_command_it_doesnt_know_changes_nothing_for_the_music() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    pc.play_is_pressed().await;
    let from_before = word(&spotify);
    phone.is_asked_to_play().await;
    let odd = Command::Unknown(serde_json::json!({ "endpoint": "make_coffee" }));
    assert!(!phone.is_told_to(odd).await);
    phone.hears(&from_before).await;
    assert!(phone.has_music());
    phone.reports_if_due().await;
    assert_eq!(active(&spotify), "phone");
    // Neither does a play command that names nothing to play.
    assert!(!pc.is_asked_for(serde_json::json!({})).await);
    pc.hears(&word(&spotify)).await;
    assert!(!pc.connect_state.is_active());
    assert_eq!(active(&spotify), "phone");
}

#[tokio::test]
async fn letting_go_of_nothing_is_done_at_once() {
    let spotify = Shared::default();
    let mut pc = device("pc", &spotify);
    let (done, is_done) = oneshot::channel();
    pc.handle_command(SpircCommand::LetGo(done)).await.unwrap();
    is_done.await.expect("it says so");
    assert!(spotify.lock().unwrap().reports.is_empty(), "there was nothing to tell");
}

#[test]
fn word_is_old_until_spotify_was_told_and_by_its_time_after_that() {
    let answer = |device: &str, time| {
        Cluster {
            active_device_id: device.into(),
            server_timestamp_ms: time,
            ..Default::default()
        }
        .write_to_bytes()
        .unwrap()
    };
    let mut here = MusicHere::begins();
    assert!(here.is_older(0) && here.is_older(500), "Spotify can't know yet");
    assert!(here.is_told(Some(&answer("this", 100)), "this"));
    assert!(here.is_older(99));
    assert!(!here.is_older(100) && !here.is_older(101));
    assert!(!here.is_older(0), "without a time it's taken for new");
    assert!(here.is_told(Some(&answer("other", 200)), "this"));
    assert!(!here.is_older(150), "only the first report counts");

    // Without an answer to go by, everything from then on is believed.
    let not_the_music = answer("other", 100);
    for no_help in [None, Some(&b"\xff\xff"[..]), Some(&not_the_music[..])] {
        let mut here = MusicHere::begins();
        assert!(here.is_told(no_help, "this"), "nothing said otherwise before");
        assert!(!here.is_older(1), "{no_help:?}");
    }
    // Named again in the answer, a device passed over has the music after all.
    let again = |answer: Option<&[u8]>| {
        let mut here = MusicHere::begins();
        here.passed_over = true;
        here.is_told(answer, "this")
    };
    assert!(!again(Some(&answer("other", 100))));
    assert!(again(Some(&answer("this", 100))) && again(Some(&answer("", 100))) && again(None));
}

/// The app on the PC reads where the music is from what its player heard, also in the moment
/// before Spotify has caught up.
#[tokio::test]
async fn the_app_hears_where_the_music_went() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    let heard = pc.heard.subscribe();
    let active_there = || heard.borrow().as_ref().and_then(|heard| heard.active.clone());
    assert_eq!(*heard.borrow(), None, "Spotify hasn't said anything yet");
    phone.is_asked_to_play().await;
    phone.reports_if_due().await;
    let to_the_phone = word(&spotify);
    pc.hears(&to_the_phone).await;
    pc.say_what_is_on_here();
    assert_eq!(active_there().as_deref(), Some("phone"));
    // Play is pressed on the PC. Word of the phone from before that is still on its way.
    sleep(Duration::from_millis(5)).await;
    pc.play_is_pressed().await;
    pc.hears(&to_the_phone).await;
    pc.say_what_is_on_here();
    assert_eq!(active_there().as_deref(), Some("pc"));
    drop(pc);
    assert_eq!(*heard.borrow(), None, "a player that is gone hears nothing");
}

/// A device that no music is played on, unless it `takes_music`. Spotify answers its reports with
/// music that was left off, and no device that has it.
fn beside_music_left_off(takes_music: bool) -> SpircTask {
    let track = |uri: &str| ContextTrack {
        uri: Some(uri.into()),
        ..Default::default()
    };
    let mut music = TransferState::new();
    music.playback.mut_or_insert_default().current_track = MessageField::some(track(SONG));
    let context = music.current_session.mut_or_insert_default().context.mut_or_insert_default();
    context.uri = Some(WEB_API_URI.into());
    context.pages = vec![ContextPage {
        tracks: vec![track(SONG), track(NEXT)],
        ..Default::default()
    }];
    let answer = Cluster {
        transfer_data: music.write_to_bytes().expect("the music"),
        server_timestamp_ms: 1,
        ..Default::default()
    };
    let answer = answer.write_to_bytes().expect("a cluster");
    let config = ConnectConfig {
        takes_music,
        ..Default::default()
    };
    device_as(config, ([127, 0, 0, 1], 9).into(), "laptop", StandIn(Arc::new(move |_, _| Some(answer.clone()))))
}

#[tokio::test]
async fn a_device_no_music_is_played_on_takes_none_up_as_it_connects() {
    let mut any = beside_music_left_off(true);
    any.handle_connection_id_update("1".into()).await.unwrap();
    assert!(any.connect_state.is_active(), "one that plays music takes it up");
    let mut listens = beside_music_left_off(false);
    listens.handle_connection_id_update("1".into()).await.unwrap();
    assert!(!listens.connect_state.is_active());
    assert!(listens.connect_established);
}

#[tokio::test]
async fn a_device_no_music_is_played_on_refuses_it() {
    let mut listens = beside_music_left_off(false);
    let songs = serde_json::json!({ "pages": [{ "tracks": [{ "uri": SONG }] }] });
    assert!(!listens.is_asked_for(songs).await);
    assert!(!listens.is_handed(0).await);
    let load = LoadRequest::from_tracks(vec![SONG.to_string()], LoadRequestOptions::default());
    for own in [SpircCommand::Load(load), SpircCommand::Activate, SpircCommand::Transfer(None)] {
        assert!(listens.handle_command(own).await.is_err());
    }
    assert!(!listens.connect_state.is_active() && !listens.update_state);
}

/// It goes on hearing what the others play, and is in no list: neither in theirs nor in its own.
#[tokio::test]
async fn a_device_no_music_is_played_on_hears_the_others_and_isnt_listed() {
    let spotify = Shared::default();
    let (phone, mut listens) = (device("phone", &spotify), beside_music_left_off(false));
    let info = |task: &SpircTask| (task.session.device_id().to_string(), task.connect_state.device_info().clone());
    let word = ClusterUpdate {
        cluster: MessageField::some(Cluster {
            active_device_id: "phone".into(),
            device: [info(&phone), info(&listens)].into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let listed = |task: &SpircTask| {
        let heard = task.heard.borrow().clone().expect("it was told");
        assert_eq!(heard.active.as_deref(), Some("phone"));
        heard.devices.into_iter().map(|device| device.id).collect::<Vec<_>>()
    };
    let mut phone = phone;
    phone.connect_state.set_active(true);
    for task in [&mut phone, &mut listens] {
        task.hears(std::slice::from_ref(&word)).await;
        assert_eq!(listed(task), ["phone"]);
    }
    // The last one goes.
    listens.hears(&[ClusterUpdate { cluster: MessageField::some(Cluster::default()), ..Default::default() }]).await;
    assert!(listens.heard.borrow().as_ref().unwrap().devices.is_empty());
}

/// 28 December 2026: the PC went on to its next song, and the iPhone's connection said nothing.
#[tokio::test]
async fn word_that_got_lost_is_asked_for() {
    let (spotify, mut pc, mut phone) = pc_and_phone().await;
    let heard = phone.heard.subscribe();
    let active_there = || heard.borrow().as_ref().and_then(|heard| heard.active.clone());
    phone.is_asked_to_play().await;
    phone.reports_if_due().await;
    let to_the_phone = word(&spotify);
    pc.hears(&to_the_phone).await;
    phone.hears(&to_the_phone).await;
    assert_eq!(active_there().as_deref(), Some("phone"));
    // With the music here there is nothing to ask.
    let reports = spotify.lock().unwrap().reports.len();
    phone.handle_command(SpircCommand::LookAgain).await.unwrap();
    assert_eq!(spotify.lock().unwrap().reports.len(), reports);
    // It leaves for the PC, and word of what happens there never comes.
    sleep(Duration::from_millis(5)).await;
    pc.play_is_pressed().await;
    phone.hears(&word(&spotify)).await;
    assert_eq!(active_there().as_deref(), Some("pc"));
    pc.handle_command(SpircCommand::Disconnect { pause: true }).await.unwrap();
    word(&spotify);
    assert_eq!(active_there().as_deref(), Some("pc"), "that is what it last heard");
    phone.handle_command(SpircCommand::LookAgain).await.unwrap();
    assert_eq!(active_there(), None);
    assert!(!phone.has_music(), "asking takes no music");
    // With no network it fails, and what was heard stays.
    spotify.lock().unwrap().is_out_of_reach = true;
    assert!(phone.handle_command(SpircCommand::LookAgain).await.is_err());
}
