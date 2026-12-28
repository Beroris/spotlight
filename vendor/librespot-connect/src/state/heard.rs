//! Spotlight: what Spotify says of all the account's devices, in the words the app needs.
//!
//! Spotify sends this to every player that is connected, over the player's own connection: which
//! device has the music, what it plays and where in the song it is, and which other devices there
//! are. This player only used the part that concerns itself, and the app asked Spotify's web
//! service for the rest. That allows only so many requests in a day, and once they had run out
//! the app went on showing the song it last knew of.

use crate::{
    protocol::{
        connect::{Cluster, DeviceInfo},
        devices::DeviceType,
        player::PlayerState,
    },
    state::{metadata::Metadata, provider::IsProvider, tracks::is_marker},
};
use std::time::Instant;

/// What Spotify last said of the account's devices.
#[derive(Clone, Debug, PartialEq)]
pub struct Heard {
    /// When it was said.
    pub at: Instant,
    /// The device that has the music, playing or paused, if one does.
    pub active: Option<String>,
    /// What that device has on. `None` also while that is this device, which says it itself
    /// ([`Spirc::on_here`](crate::Spirc::on_here)).
    pub playing: Option<PlayingThere>,
    /// The devices music can be played on, this one among them, and always the one that has it.
    pub devices: Vec<DeviceThere>,
}

/// A song another device has on, and what follows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayingThere {
    /// The address of the song.
    pub song: String,
    /// The address of the list it plays from. Music started as plain songs has a made-up one.
    pub list: String,
    /// The addresses of the songs coming up, as far as the device says.
    pub coming_up: Vec<String>,
    /// Whether it plays, rather than being paused.
    pub is_playing: bool,
    /// Where in the song it was when this was heard, in ms. Past its end if Spotify goes on saying
    /// that a device plays which has gone.
    pub position_ms: u32,
    /// How long the song is, in ms, or 0 if the device didn't say.
    pub length_ms: u32,
    /// Whether the list is shuffled.
    pub shuffle: bool,
    /// Whether the list begins again when it has played.
    pub repeat_list: bool,
    /// Whether the song playing begins again when it has played.
    pub repeat_song: bool,
}

/// A device music can be played on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceThere {
    /// What Spotify knows it by.
    pub id: String,
    /// What it's called.
    pub name: String,
    /// What kind it is, in the words of Spotify's web service: "Smartphone", "Computer"...
    pub kind: &'static str,
    /// Whether it is a laptop by its own word. Only Spotlight's apps say so: to Spotify it is a
    /// computer like any other.
    pub is_laptop: bool,
    /// Its volume, unless it has none others can see.
    pub volume_percent: Option<u32>,
}

impl Heard {
    /// Reads `cluster`, heard at `at`. `now_ms` is Spotify's time as this device reckons it, for
    /// when Spotify doesn't say how late it was itself.
    pub(crate) fn from_cluster(cluster: &Cluster, this_device: &str, at: Instant, now_ms: i64) -> Self {
        let active = Some(&cluster.active_device_id).filter(|id| !id.is_empty()).cloned();
        let said_at = if cluster.server_timestamp_ms > 0 { cluster.server_timestamp_ms } else { now_ms };
        let playing = cluster
            .player_state
            .as_ref()
            .filter(|_| active.as_deref().is_some_and(|id| id != this_device))
            .and_then(|player| PlayingThere::from_player(player, said_at));
        let mut devices = cluster
            .device
            .iter()
            .filter(|(id, device)| can_be_picked(device) || active.as_ref() == Some(*id))
            .map(|(id, device)| DeviceThere::of(id, device))
            .collect::<Vec<_>>();
        // They come in no order.
        devices.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        Self { at, active, playing, devices }
    }

    /// Takes the newer word of `newer`. While `is_old`, what it says of where the music is comes
    /// from before the music began here, and only its devices count. `is_listed` is whether this
    /// device is one of them ([`ConnectConfig::takes_music`](crate::ConnectConfig::takes_music)).
    pub(crate) fn take(&mut self, newer: Self, is_old: bool, is_listed: bool) {
        // Word that names no device at all says nothing of which there are: this one is there.
        if !newer.devices.is_empty() || !is_listed {
            self.devices = newer.devices;
        }
        if !is_old {
            self.at = newer.at;
            self.active = newer.active;
            self.playing = newer.playing;
        }
    }

    /// What this player knows before Spotify says so: whether the music `is_here`. Returns whether
    /// that is news.
    pub(crate) fn goes_by_this_player(&mut self, this_device: &str, is_here: bool, now: Instant) -> bool {
        let was_here = self.active.as_deref() == Some(this_device);
        if was_here != is_here {
            self.at = now;
            self.active = is_here.then(|| this_device.to_string());
            self.playing = None;
        }
        was_here != is_here
    }
}

impl PlayingThere {
    fn from_player(player: &PlayerState, said_at: i64) -> Option<Self> {
        let song = player.track.as_ref().map(|track| track.uri.clone()).filter(|uri| !uri.is_empty())?;
        // Devices call a paused song playing as well.
        let is_playing = player.is_playing && !player.is_paused;
        let options = player.options.as_ref();
        let repeat_list = options.is_some_and(|options| options.repeating_context);
        let mut markers = 0;
        let coming_up = player
            .next_tracks
            .iter()
            .take_while(|track| {
                markers += usize::from(is_marker(track));
                markers < 2 || !repeat_list
            })
            .filter(|track| !is_marker(track) && !track.is_unavailable() && !track.is_hidden() && !track.uri.is_empty())
            .map(|track| track.uri.clone())
            .collect();
        let since = if is_playing && !player.is_buffering && player.timestamp > 0 {
            let speed = if player.playback_speed > 0. { player.playback_speed } else { 1. };
            ((said_at - player.timestamp).max(0) as f64 * speed) as i64
        } else {
            0
        };
        let length_ms = u32::try_from(player.duration).unwrap_or(0);
        let position = u32::try_from(player.position_as_of_timestamp.max(0).saturating_add(since)).unwrap_or(u32::MAX);
        Some(Self {
            song,
            list: player.context_uri.clone(),
            coming_up,
            is_playing,
            position_ms: position,
            length_ms,
            shuffle: options.is_some_and(|options| options.shuffling_context),
            repeat_list,
            repeat_song: options.is_some_and(|options| options.repeating_track),
        })
    }
}

impl DeviceThere {
    fn of(id: &str, device: &DeviceInfo) -> Self {
        let sets_no_volume = device.capabilities.as_ref().is_some_and(|can| can.disable_volume);
        let volume = device.volume.min(u16::MAX.into());
        Self {
            id: id.to_string(),
            name: device.name.clone(),
            kind: kind_of(device.device_type.enum_value_or_default()),
            is_laptop: device.metadata_map.get(FORM).is_some_and(|form| form == LAPTOP),
            volume_percent: (!sets_no_volume).then(|| (volume * 100 + u32::from(u16::MAX) / 2) / u32::from(u16::MAX)),
        }
    }
}

/// Under this name a device says what it is where Spotify has no word of its own for it. Spotify
/// passes it on to the account's other devices as it is.
pub(super) const FORM: &str = "spotlight_form";
pub(super) const LAPTOP: &str = "laptop";

/// Whether music can be sent to `device`. Spotify also names web pages that only watch, and
/// devices that are switched off.
fn can_be_picked(device: &DeviceInfo) -> bool {
    let kind = device.device_type.enum_value_or_default();
    device.can_play
        && !device.is_offline
        && kind != DeviceType::OBSERVER
        && !device.name.is_empty()
        && device.capabilities.as_ref().is_none_or(|can| can.can_be_player && !can.hidden)
}

fn kind_of(kind: DeviceType) -> &'static str {
    match kind {
        DeviceType::COMPUTER | DeviceType::CHROMEBOOK => "Computer",
        DeviceType::TABLET => "Tablet",
        DeviceType::SMARTPHONE => "Smartphone",
        DeviceType::SPEAKER | DeviceType::HOME_THING => "Speaker",
        DeviceType::TV => "TV",
        DeviceType::AVR => "AVR",
        DeviceType::STB => "STB",
        DeviceType::AUDIO_DONGLE => "AudioDongle",
        DeviceType::GAME_CONSOLE => "GameConsole",
        DeviceType::CAST_VIDEO => "CastVideo",
        DeviceType::CAST_AUDIO => "CastAudio",
        DeviceType::AUTOMOBILE | DeviceType::CAR_THING => "Automobile",
        DeviceType::SMARTWATCH => "Smartwatch",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        protocol::{
            connect::Capabilities,
            player::{ContextPlayerOptions, ProvidedTrack},
        },
        state::provider::Provider,
    };
    use protobuf::{EnumOrUnknown, MessageField};

    fn device(name: &str, kind: DeviceType, volume: u32) -> DeviceInfo {
        DeviceInfo {
            can_play: true,
            name: name.into(),
            volume,
            device_type: EnumOrUnknown::new(kind),
            capabilities: MessageField::some(Capabilities { can_be_player: true, ..Default::default() }),
            ..Default::default()
        }
    }

    fn track(id: &str) -> ProvidedTrack {
        ProvidedTrack { uri: format!("spotify:track:{id}"), provider: Provider::Context.to_string(), ..Default::default() }
    }

    /// The iPhone plays "a", 10 s in as it said so, and Spotify passes that on 2 s later.
    fn phone_plays() -> Cluster {
        Cluster {
            active_device_id: "phone".into(),
            server_timestamp_ms: 1_002_000,
            player_state: MessageField::some(PlayerState {
                timestamp: 1_000_000,
                position_as_of_timestamp: 10_000,
                duration: 200_000,
                playback_speed: 1.,
                is_playing: true,
                context_uri: "spotify:playlist:x".into(),
                track: MessageField::some(track("a")),
                next_tracks: vec![track("b"), track("c")],
                ..Default::default()
            }),
            device: [
                ("phone".to_string(), device("Spotlight iPhone", DeviceType::SMARTPHONE, 65_535)),
                ("pc".to_string(), device("Spotlight PC", DeviceType::COMPUTER, 32_768)),
            ]
            .into(),
            ..Default::default()
        }
    }

    fn heard(cluster: &Cluster) -> Heard {
        Heard::from_cluster(cluster, "pc", Instant::now(), 5_000_000)
    }

    fn changed(change: impl FnOnce(&mut PlayerState)) -> PlayingThere {
        let mut cluster = phone_plays();
        change(cluster.player_state.as_mut().unwrap());
        heard(&cluster).playing.unwrap()
    }

    #[test]
    fn says_what_another_device_plays() {
        let heard = heard(&phone_plays());
        assert_eq!(heard.active.as_deref(), Some("phone"));
        let playing = heard.playing.unwrap();
        assert_eq!((playing.song.as_str(), playing.list.as_str()), ("spotify:track:a", "spotify:playlist:x"));
        assert_eq!(playing.coming_up, ["spotify:track:b", "spotify:track:c"]);
        assert!(playing.is_playing);
        assert_eq!((playing.position_ms, playing.length_ms), (12_000, 200_000));
    }

    #[test]
    fn a_paused_song_stands_still() {
        // A device says playing, paused and buffering all at once then.
        let paused = changed(|player| {
            (player.is_paused, player.is_buffering, player.playback_speed) = (true, true, 0.);
        });
        assert_eq!((paused.is_playing, paused.position_ms), (false, 10_000));
        // One still loading its song hasn't got any further either.
        let loading = changed(|player| player.is_buffering = true);
        assert_eq!((loading.is_playing, loading.position_ms), (true, 10_000));
    }

    #[test]
    fn the_position_goes_by_the_devices_word_and_the_time_since() {
        // It never said that the song ended, as when it was switched off.
        assert_eq!(changed(|player| player.position_as_of_timestamp = 199_500).position_ms, 201_500);
        // A device whose clock is ahead says it of a moment still to come.
        assert_eq!(changed(|player| player.timestamp = 1_009_000).position_ms, 10_000);
        assert_eq!(changed(|player| player.position_as_of_timestamp = -5).position_ms, 2_000);
        // No time given, and no length.
        assert_eq!(changed(|player| (player.timestamp, player.duration) = (0, 0)).position_ms, 10_000);
    }

    #[test]
    fn without_spotifys_time_this_devices_own_is_gone_by() {
        let mut cluster = phone_plays();
        cluster.server_timestamp_ms = 0;
        let playing = Heard::from_cluster(&cluster, "pc", Instant::now(), 1_005_000).playing.unwrap();
        assert_eq!(playing.position_ms, 15_000);
    }

    #[test]
    fn a_list_on_repeat_comes_up_once() {
        let marker = || ProvidedTrack { uri: "spotify:delimiter".into(), uid: "delimiter1".into(), ..Default::default() };
        let rows = || vec![track("b"), marker(), track("a"), track("b"), marker(), track("a")];
        let modes = |repeating_context, repeating_track, shuffling_context| {
            MessageField::some(ContextPlayerOptions { repeating_context, repeating_track, shuffling_context, ..Default::default() })
        };
        let on_repeat = changed(|player| (player.next_tracks, player.options) = (rows(), modes(true, false, true)));
        assert_eq!(on_repeat.coming_up, ["b", "a", "b"].map(|id| format!("spotify:track:{id}")));
        assert_eq!((on_repeat.shuffle, on_repeat.repeat_list, on_repeat.repeat_song), (true, true, false));
    }

    #[test]
    fn rows_that_wont_play_are_left_out() {
        let mut gone = track("b");
        gone.provider = Provider::Unavailable.to_string();
        let mut hidden = track("c");
        hidden.metadata.insert("hidden".into(), "true".into());
        let there = changed(|player| player.next_tracks = vec![gone, hidden, ProvidedTrack::default(), track("d")]);
        assert_eq!(there.coming_up, ["spotify:track:d"]);
    }

    #[test]
    fn only_devices_that_can_play_are_listed() {
        let mut cluster = phone_plays();
        let mut web_page = device("Web Player", DeviceType::COMPUTER, 0);
        web_page.capabilities.as_mut().unwrap().hidden = true;
        let mut off = device("Kitchen", DeviceType::SPEAKER, 0);
        off.is_offline = true;
        let mut fixed = device("Amplifier", DeviceType::AVR, 65_535);
        fixed.capabilities.as_mut().unwrap().disable_volume = true;
        cluster.device.extend([
            ("web".into(), web_page),
            ("off".into(), off),
            ("watch".into(), device("Someone", DeviceType::OBSERVER, 0)),
            ("amp".into(), fixed),
        ]);
        let devices = heard(&cluster).devices.into_iter().map(|device| (device.name, device.kind, device.volume_percent)).collect::<Vec<_>>();
        assert_eq!(
            devices,
            [
                ("Amplifier".to_string(), "AVR", None),
                ("Spotlight PC".to_string(), "Computer", Some(50)),
                ("Spotlight iPhone".to_string(), "Smartphone", Some(100)),
            ]
        );
    }

    #[test]
    fn a_device_with_the_music_is_listed_whatever_it_is() {
        let mut cluster = phone_plays();
        cluster.device.get_mut("phone").unwrap().capabilities.as_mut().unwrap().hidden = true;
        assert_eq!(heard(&cluster).devices.len(), 2);
        cluster.active_device_id = "pc".into();
        assert_eq!(heard(&cluster).devices.len(), 1);
    }

    #[test]
    fn nothing_is_on_without_a_device_that_has_it() {
        let mut cluster = phone_plays();
        // Spotify goes on naming the last song.
        cluster.active_device_id.clear();
        let heard = heard(&cluster);
        assert_eq!((heard.active, heard.playing), (None, None));
        assert_eq!(heard.devices.len(), 2);
    }

    #[test]
    fn this_players_own_music_is_not_said_twice() {
        let mut cluster = phone_plays();
        cluster.active_device_id = "pc".into();
        let heard = heard(&cluster);
        assert_eq!((heard.active.as_deref(), heard.playing), (Some("pc"), None));
    }

    #[test]
    fn word_from_before_the_music_began_here_says_only_which_devices_there_are() {
        let mut known = heard(&phone_plays());
        assert!(known.goes_by_this_player("pc", true, Instant::now()));
        assert_eq!((known.active.as_deref(), &known.playing), (Some("pc"), &None));
        assert!(!known.goes_by_this_player("pc", true, Instant::now()));

        let mut late = phone_plays();
        late.device.remove("pc");
        known.take(heard(&late), true, true);
        assert_eq!((known.active.as_deref(), &known.playing, known.devices.len()), (Some("pc"), &None, 1));
        // Newer word of the phone is believed.
        known.take(heard(&phone_plays()), false, true);
        assert_eq!((known.active.as_deref(), known.playing.is_some(), known.devices.len()), (Some("phone"), true, 2));
    }

    #[test]
    fn music_that_left_this_player_is_nowhere_until_spotify_says_where() {
        let mut known = heard(&phone_plays());
        known.goes_by_this_player("pc", true, Instant::now());
        assert!(known.goes_by_this_player("pc", false, Instant::now()));
        assert_eq!((known.active.clone(), known.playing.clone()), (None, None));
        // Another device having it is not for this player to deny.
        known.take(heard(&phone_plays()), false, true);
        assert!(!known.goes_by_this_player("pc", false, Instant::now()));
        assert!(known.playing.is_some());
    }

    #[test]
    fn devices_stay_when_word_names_none() {
        let mut known = heard(&phone_plays());
        known.take(heard(&Cluster { active_device_id: "phone".into(), ..Default::default() }), false, true);
        assert_eq!((known.devices.len(), known.playing), (2, None));
    }

    #[test]
    fn the_last_device_can_go_when_this_one_isnt_listed() {
        let mut known = heard(&phone_plays());
        known.take(heard(&Cluster::default()), false, false);
        assert_eq!((known.devices.len(), known.active), (0, None));
    }

    #[test]
    fn a_laptop_says_so_itself() {
        let mut cluster = phone_plays();
        let pc = cluster.device.get_mut("pc").unwrap();
        pc.metadata_map.insert(FORM.into(), LAPTOP.into());
        let is_laptop = |cluster: &Cluster| heard(cluster).devices.iter().map(|device| (device.name.clone(), device.kind, device.is_laptop)).collect::<Vec<_>>();
        assert_eq!(is_laptop(&cluster), [("Spotlight PC".to_string(), "Computer", true), ("Spotlight iPhone".to_string(), "Smartphone", false)]);
        cluster.device.get_mut("pc").unwrap().metadata_map.insert(FORM.into(), "toaster".into());
        assert!(is_laptop(&cluster).iter().all(|(_, _, laptop)| !laptop));
    }
}
