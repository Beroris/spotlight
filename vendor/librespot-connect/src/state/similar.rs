//! Spotlight: the songs that follow when the music runs out.
//!
//! Spotify's Autoplay: once a list has played to its end, songs like it carry on. librespot
//! has the makings of it, and three things kept it from ever working in Spotlight:
//!
//! - It asked Spotify for songs like the list by the list's name. A plain list of songs,
//!   which is how Spotlight starts most music, plays under the made-up name
//!   "spotify:web-api", and Spotify answers that with "400 Bad Request". Such a list is now
//!   followed by songs like its last song ([`ConnectState::song_to_be_like`]).
//! - Spotify sends fifty songs and a link to more of them. The link was dropped, and songs
//!   that did come later were added to the list instead of the similar songs, where nothing
//!   played them. More now join the similar songs ([`ConnectState::add_similar_songs`]),
//!   from the link while it lasts ([`page_of_more`]) and from a new ask after that.
//! - Whether any of it happened went by the Spotify account's Autoplay setting, which no
//!   Spotlight app can show or change. It is the app's own setting now
//!   (`ConnectConfig::similar_songs`).

use crate::{
    core::Error,
    protocol::{
        context::Context, context_page::ContextPage, context_track::ContextTrack,
        player::ProvidedTrack,
    },
    state::{
        ConnectState, StateError,
        context::ContextType,
        provider::{IsProvider, Provider},
        tracks::IDENTIFIER_DELIMITER,
    },
};
use std::collections::HashSet;

/// How many of the songs that played are remembered, so they don't come back as similar
/// ones: a day of music or so.
const HEARD_KEPT: usize = 500;

/// What a link to more similar songs begins with. Anything else asked for is a song, a
/// playlist or another thing to be like.
pub(crate) const LINK_TO_MORE: &str = "hm://";

/// A page of more similar songs, read from what Spotify sends for the link the page before
/// came with: `{"tracks": [{"uri": …, "uid": …, "metadata": {…}}], "next_page_url": …}`.
pub(crate) fn page_of_more(answer: &[u8]) -> Result<Context, Error> {
    let answer: serde_json::Value = serde_json::from_slice(answer)?;
    let text = |value: &serde_json::Value| value.as_str().filter(|text| !text.is_empty()).map(str::to_string);
    let tracks: Vec<ContextTrack> = answer["tracks"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|song| {
            let metadata = song["metadata"].as_object().into_iter().flatten();
            Some(ContextTrack {
                uri: Some(text(&song["uri"])?),
                uid: text(&song["uid"]),
                metadata: metadata
                    .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
                    .collect(),
                ..Default::default()
            })
        })
        .collect();
    if tracks.is_empty() {
        Err(StateError::ContextHasNoTracks)?;
    }
    let page = ContextPage {
        tracks,
        next_page_url: text(&answer["next_page_url"]),
        ..Default::default()
    };
    Ok(Context {
        pages: vec![page],
        ..Default::default()
    })
}

impl ConnectState {
    /// The song the similar songs should be like, when the list playing has no name Spotify
    /// knows: the last song there is, which is the one they follow. A local file is passed
    /// over, as Spotify knows nothing of it.
    pub fn song_to_be_like(&self) -> Option<String> {
        let a_song = |track: &&ProvidedTrack| track.uri.starts_with("spotify:track:");
        let coming_up = self.next_tracks().iter().rev().find(a_song);
        let playing = self.player().track.as_ref().filter(a_song);
        let played = self.prev_tracks().iter().rev().find(a_song);
        coming_up.or(playing).or(played).map(|track| track.uri.clone())
    }

    /// Whether similar songs have come: the first of them are asked for anew, more are added.
    pub fn has_similar_songs(&self) -> bool {
        self.autoplay_context
            .as_ref()
            .is_some_and(|similar| !similar.tracks.is_empty())
    }

    /// How many similar songs have come since this music started.
    pub fn similar_songs(&self) -> usize {
        self.autoplay_context
            .as_ref()
            .map_or(0, |similar| similar.tracks.len())
    }

    /// Whether the song playing is a similar one, not one of the list.
    pub fn playing_a_similar_song(&self) -> bool {
        self.player().track.is_autoplay()
    }

    /// Spotify's link to more of the similar songs that came last, if it gave one.
    pub fn more_similar_songs_at(&self) -> Option<&str> {
        self.more_similar_songs_at.as_deref()
    }

    /// The link gave nothing, so it isn't tried again.
    pub fn forget_where_more_similar_songs_are(&mut self) {
        self.more_similar_songs_at = None;
    }

    /// Notes the link the first similar songs came with.
    pub(super) fn keep_where_more_similar_songs_are(&mut self, first_page: &ContextPage) {
        self.more_similar_songs_at = first_page
            .next_page_url
            .clone()
            .filter(|link| !link.is_empty());
    }

    /// Whether the songs coming up were all taken off by hand, and none put back since. That
    /// ends the music after the song playing, and similar songs would undo it.
    pub fn ended_by_hand(&self) -> bool {
        self.ended_by_hand
    }

    /// Songs go into what comes up, by hand. If every song had been taken off before, that
    /// is music again, and similar songs follow it: new ones, as those from before were
    /// like the list that was ended. Called before the songs go in, so none of them is
    /// taken for an old similar one.
    pub(super) fn songs_are_put_back(&mut self) {
        if self.ended_by_hand {
            self.ended_by_hand = false;
            self.end_similar_songs();
        }
    }

    /// Queues a song someone added on another device, which is also how a song played from
    /// search there arrives, followed by a skip to it. The queued songs a handover brings
    /// are no one's doing just now, and go in by `add_to_queue` alone.
    pub fn queue_by_hand(&mut self, track: ProvidedTrack) {
        self.songs_are_put_back();
        self.add_to_queue(track, true);
    }

    /// Whether the list was ended by hand at some time since this music started. Songs put
    /// back after that are followed by songs like the last of them, not like the list.
    pub fn list_ended_by_hand(&self) -> bool {
        self.list_ended_by_hand
    }

    /// Whether the music that has stopped is left as it is: on its last song, with nothing coming
    /// up. A list that ran out goes back to its first song with the rest behind it, ready to play
    /// again, which put back every song taken off by hand.
    pub fn stays_ended(&self) -> bool {
        self.list_ended_by_hand && self.player().track.is_some()
    }

    /// There was nothing to move on to from `playing`, which was let go in the looking. In a list
    /// ended by hand it is the current song again.
    pub fn stay_on(&mut self, playing: Option<ProvidedTrack>) {
        let Some(playing) = playing.filter(|_| self.list_ended_by_hand) else {
            return;
        };
        let is_it = |track: Option<&ProvidedTrack>| {
            track.is_some_and(|track| track.uri == playing.uri && track.uid == playing.uid)
        };
        // Looking on put it behind, looking back in front.
        if is_it(self.prev_tracks().last()) {
            self.player_mut().prev_tracks.pop();
        } else if is_it(self.next_tracks().first()) {
            self.player_mut().next_tracks.remove(0);
        }
        self.set_track(playing);
    }

    /// Notes a song once it sounds. One passed over on the way to a row picked further down
    /// never does, nor one loaded paused and left for another. The similar songs let go
    /// when Next up is emptied took with them which of them had played, and the ones that
    /// came for the next song put on could bring one heard minutes before.
    pub fn is_heard(&mut self, uri: &str) {
        if uri.is_empty() {
            return;
        }
        self.heard.retain(|heard| heard != uri);
        self.heard.push_back(uri.to_string());
        if self.heard.len() > HEARD_KEPT {
            self.heard.pop_front();
        }
    }

    /// `songs` without those of the list, the similar songs already here and the songs
    /// that have played, so nothing comes round again. If that leaves nothing that can
    /// play, the ones that played are let back in, as a repeat beats silence, and if that
    /// still leaves nothing they are all kept.
    pub(super) fn not_here_yet(&self, songs: Vec<ProvidedTrack>) -> Vec<ProvidedTrack> {
        let here: HashSet<&str> = [self.context.as_ref(), self.autoplay_context.as_ref()]
            .into_iter()
            .flatten()
            .flat_map(|list| list.tracks.iter().map(|track| track.uri.as_str()))
            // The song playing, which may be a queued one, in no list. It isn't let back
            // in with the ones that played either: it would follow itself.
            .chain(self.player().track.as_ref().map(|track| track.uri.as_str()))
            .collect();
        let played: HashSet<&str> = self.heard.iter().map(String::as_str).collect();
        let without = |those_that_played: bool| -> Vec<ProvidedTrack> {
            let mut seen = HashSet::new();
            songs
                .iter()
                .filter(|track| {
                    let uri = track.uri.as_str();
                    // One that couldn't be played before is passed over when its turn
                    // comes. Alone it would count as something new and keep the rest out.
                    !track.is_unavailable()
                        && !here.contains(uri)
                        && !(those_that_played && played.contains(uri))
                        && seen.insert(uri)
                })
                .cloned()
                .collect()
        };
        let new = without(true);
        if !new.is_empty() {
            return new;
        }
        let new = without(false);
        if new.is_empty() { songs } else { new }
    }

    /// Adds more similar songs behind those already here, and keeps the link to the ones
    /// after them. Returns how many joined.
    pub fn add_similar_songs(&mut self, mut context: Context) -> Result<usize, Error> {
        if self.autoplay_context.is_none() {
            Err(StateError::NoContext(ContextType::Autoplay))?;
        }
        let pages = std::mem::take(&mut context.pages);
        let link = pages
            .iter()
            .find(|page| !page.tracks.is_empty())
            .and_then(|page| page.next_page_url.clone())
            .filter(|link| !link.is_empty());
        let more: Vec<ProvidedTrack> = pages
            .iter()
            .flat_map(|page| page.tracks.iter().map(move |track| (page, track)))
            .filter_map(|(page, track)| {
                self.context_to_provided_track(
                    track,
                    // A page of more has no name of its own. The first went by the list's too.
                    context.uri.as_deref().or(Some(self.context_uri())),
                    None,
                    Some(&page.metadata),
                    Some(Provider::Autoplay),
                )
                .ok()
            })
            .collect();
        if more.is_empty() {
            Err(StateError::ContextHasNoTracks)?;
        }
        let more = self.not_here_yet(more);
        let joined = more.len();
        if let Some(similar) = self.autoplay_context.as_mut() {
            similar.tracks.extend(more);
        }
        self.more_similar_songs_at = link;
        Ok(joined)
    }

    /// Takes the similar songs out of what comes up, as when they are turned off. One that
    /// is playing plays on, and the music ends with it. Returns how many were taken out.
    pub fn end_similar_songs(&mut self) -> usize {
        let before = self.next_tracks().len();
        self.player_mut()
            .next_tracks
            .retain(|track| !track.is_autoplay());
        let taken = before - self.next_tracks().len();
        // The marker that led into them leads nowhere now.
        let ends_with_the_marker = |tracks: &[ProvidedTrack]| {
            tracks
                .last()
                .is_some_and(|track| track.uid.starts_with(IDENTIFIER_DELIMITER))
        };
        while taken > 0 && ends_with_the_marker(self.next_tracks()) {
            self.player_mut().next_tracks.pop();
        }

        self.more_similar_songs_at = None;
        // During a similar song its list is kept, as the song playing is looked up in it,
        // with nothing after. One gone back to from similar songs let go earlier isn't in
        // the list there is now, which then goes whole: kept empty, the next similar songs
        // to come were taken for music just started.
        let playing = self.player().track.uid.clone();
        let kept = self.playing_a_similar_song()
            && self.autoplay_context.as_mut().is_some_and(|similar| {
                similar.tracks.retain(|track| track.uid == playing);
                similar.index.track = similar.tracks.len() as u32;
                !similar.tracks.is_empty()
            });
        if !kept {
            self.autoplay_context = None;
            // The list itself was filled from to its end before the similar songs began.
            self.fill_up_context = ContextType::Default;
            // A queued song that follows a similar one leaves the similar songs as the list
            // played from. They are gone, so it is the list itself again. Left as it was,
            // the next similar songs to come were taken for music just started: what had
            // played was forgotten, and they began at their second.
            if matches!(self.active_context, ContextType::Autoplay) {
                self.set_active_context(ContextType::Default);
                self.update_restrictions();
            }
        }

        if taken > 0 {
            self.update_queue_revision();
        }
        taken
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        protocol::{
            connect::Device,
            player::{ContextIndex, PlayerState},
        },
        state::{context::StateContext, handle::SentQueue, metadata::Metadata},
    };
    use protobuf::MessageField;

    /// Playing the first of these songs from a list of them, as Spotlight starts music.
    pub(in crate::state) fn playing(list: &[&str]) -> ConnectState {
        let mut state = ConnectState::default();
        state.request.device = MessageField::some(Device {
            player_state: MessageField::some(PlayerState::default()),
            ..Default::default()
        });
        start(&mut state, list);
        state
    }

    /// Other music starts: the first of these songs plays from a list of them. In a player
    /// that played before, it is as when a song is played from search while nothing plays.
    fn start(state: &mut ConnectState, list: &[&str]) {
        state.reset_context(crate::state::context::ResetContext::Completely);
        state.set_next_tracks(Vec::new());
        state.clear_prev_track();
        state.active_context = ContextType::Default;
        state.fill_up_context = ContextType::Default;
        let tracks: Vec<ProvidedTrack> = list
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let mut track = ProvidedTrack {
                    uri: song(name),
                    uid: format!("c{index}"),
                    provider: Provider::Context.to_string(),
                    ..Default::default()
                };
                track.set_context_index(index);
                track
            })
            .collect();
        let first = tracks[0].clone();
        state.context = Some(StateContext {
            tracks: tracks.into(),
            metadata: Default::default(),
            restrictions: None,
            index: ContextIndex { track: 1, ..Default::default() },
        });
        state.player_mut().context_uri = "spotify:web-api".to_string();
        state.set_track(first);
        sounds(state);
        state.fill_up_next_tracks().unwrap();
    }

    /// A queue another device sends whole, naming the revision of the rows it was made from.
    fn queue_sent(songs: &[&str], made_from: &str) -> crate::core::dealer::protocol::SetQueueCommand {
        use crate::core::dealer::protocol::{LoggingParams, SetQueueCommand};
        SetQueueCommand {
            next_tracks: songs
                .iter()
                .enumerate()
                .map(|(at, name)| ProvidedTrack { uri: song(name), uid: format!("s{at}"), ..Default::default() })
                .collect(),
            prev_tracks: Vec::new(),
            queue_revision: made_from.to_string(),
            logging_params: LoggingParams {
                interaction_ids: None,
                device_identifier: None,
                command_initiated_time: None,
                page_instance_ids: None,
                command_id: None,
            },
        }
    }

    /// The song playing sounds, as the player says when it does.
    fn sounds(state: &mut ConnectState) {
        let uri = state.current_track(|track| track.uri.clone());
        state.is_heard(&uri);
    }

    /// A song as another device sends it once queued there.
    fn queued(name: &str) -> ProvidedTrack {
        let mut track = ProvidedTrack {
            uri: song(name),
            provider: Provider::Queue.to_string(),
            ..Default::default()
        };
        track.set_from_queue(true);
        track
    }

    /// A queue another device sends whole: these songs queued, then these of the list.
    fn queue_with(
        added: &[&str],
        list: &[&str],
        made_from: &str,
    ) -> crate::core::dealer::protocol::SetQueueCommand {
        let mut sent = queue_sent(list, made_from);
        sent.next_tracks.splice(0..0, added.iter().map(|name| queued(name)));
        sent
    }

    /// Next, as the player goes on to a song and it sounds.
    fn goes_on(state: &mut ConnectState) -> String {
        state.next_track().unwrap();
        sounds(state);
        state.current_track(|track| name(&track.uri))
    }

    /// A song's address from a short name. Spotify's ids are 22 characters long.
    pub(in crate::state) fn song(name: &str) -> String {
        if name.contains(':') { name.to_string() } else { format!("spotify:track:{name:0>22}") }
    }

    /// What Spotify sends when asked for songs like something.
    fn answer(songs: &[&str], link: Option<&str>) -> Context {
        Context {
            uri: Some("spotify:station:track:seed".to_string()),
            pages: vec![ContextPage {
                tracks: songs
                    .iter()
                    .map(|name| ContextTrack { uri: Some(song(name)), ..Default::default() })
                    .collect(),
                next_page_url: link.map(str::to_string),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// The first similar songs arrive, as the resolver applies them.
    fn similar_songs_come(state: &mut ConnectState, songs: &[&str], link: Option<&str>) {
        state.update_context(answer(songs, link), ContextType::Autoplay).unwrap();
        state.fill_up_next_tracks().unwrap();
    }

    fn name(uri: &str) -> String {
        uri.trim_start_matches("spotify:track:").trim_start_matches('0').to_string()
    }

    fn coming_up(state: &ConnectState) -> Vec<String> {
        state
            .next_tracks()
            .iter()
            .filter(|track| !track.uid.starts_with(IDENTIFIER_DELIMITER))
            .map(|track| name(&track.uri))
            .collect()
    }

    fn songs_played(state: &mut ConnectState, count: usize) -> Vec<String> {
        (0..count)
            .map(|_| {
                state.next_track().unwrap();
                state.current_track(|track| name(&track.uri))
            })
            .collect()
    }

    fn play_to_the_end(state: &mut ConnectState) -> Vec<String> {
        let mut played = Vec::new();
        while state.next_track().unwrap().is_some() {
            played.push(state.current_track(|track| name(&track.uri)));
        }
        played
    }

    #[test]
    fn similar_songs_follow_the_list() {
        let mut state = playing(&["a", "b"]);
        similar_songs_come(&mut state, &["x", "y", "z"], None);
        assert_eq!(coming_up(&state), ["b", "x", "y", "z"]);
        assert!(!state.playing_a_similar_song());

        state.next_track().unwrap();
        assert!(!state.playing_a_similar_song(), "b is the list's");
        state.next_track().unwrap();
        assert!(state.playing_a_similar_song());
        assert_eq!(play_to_the_end(&mut state), ["y", "z"]);
    }

    #[test]
    fn one_song_alone_is_followed_too() {
        let mut state = playing(&["a"]);
        assert!(coming_up(&state).is_empty());
        similar_songs_come(&mut state, &["x", "y"], None);
        assert_eq!(play_to_the_end(&mut state), ["x", "y"]);
    }

    #[test]
    fn a_song_of_the_list_doesnt_come_again_as_a_similar_one() {
        let mut state = playing(&["a", "b", "c"]);
        similar_songs_come(&mut state, &["x", "b", "y", "a", "x"], None);
        assert_eq!(play_to_the_end(&mut state), ["b", "c", "x", "y"]);
    }

    #[test]
    fn more_similar_songs_join_the_end_and_none_comes_twice() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y"], Some("hm://more/2"));
        assert_eq!(state.more_similar_songs_at(), Some("hm://more/2"));
        state.next_track().unwrap();

        let joined = state.add_similar_songs(answer(&["y", "v", "a", "w"], Some("hm://more/3"))).unwrap();
        assert_eq!(joined, 2);
        assert_eq!(state.more_similar_songs_at(), Some("hm://more/3"));
        state.fill_up_next_tracks().unwrap();
        assert_eq!(coming_up(&state), ["y", "v", "w"]);
        assert!(state.next_tracks().iter().all(|track| track.is_autoplay()));
        assert_eq!(play_to_the_end(&mut state), ["y", "v", "w"]);
    }

    #[test]
    fn songs_heard_before_come_again_rather_than_nothing() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y"], Some("hm://more/2"));
        assert_eq!(state.add_similar_songs(answer(&["y", "x"], None)).unwrap(), 2);
        assert_eq!(state.more_similar_songs_at(), None, "the last page has no link");
        state.fill_up_next_tracks().unwrap();
        assert_eq!(play_to_the_end(&mut state), ["x", "y", "y", "x"]);
    }

    #[test]
    fn more_cant_be_added_before_the_first_came() {
        let mut state = playing(&["a"]);
        assert!(state.add_similar_songs(answer(&["x"], None)).is_err());
        assert!(!state.has_similar_songs());
    }

    #[test]
    fn they_are_like_the_last_song_there_is() {
        let state = playing(&["a", "b", "c"]);
        assert_eq!(state.song_to_be_like(), Some(song("c")));
        let state = playing(&["a"]);
        assert_eq!(state.song_to_be_like(), Some(song("a")));

        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        assert_eq!(state.song_to_be_like(), Some(song("y")), "more are like the last similar one");
    }

    #[test]
    fn a_local_file_isnt_what_they_are_like() {
        let state = playing(&["a", "b", "spotify:local:artist:album:title:120"]);
        assert_eq!(state.song_to_be_like(), Some(song("b")));
        let state = playing(&["spotify:local:artist:album:title:120"]);
        assert_eq!(state.song_to_be_like(), None);
    }

    #[test]
    fn turned_off_they_leave_what_comes_up() {
        let mut state = playing(&["a", "b"]);
        similar_songs_come(&mut state, &["x", "y"], Some("hm://more/2"));
        assert_eq!(state.end_similar_songs(), 2);
        assert_eq!(coming_up(&state), ["b"]);
        assert_eq!(state.next_tracks().len(), 1, "the marker went with them");
        assert!(!state.has_similar_songs());
        assert_eq!(state.more_similar_songs_at(), None);
        assert_eq!(play_to_the_end(&mut state), ["b"]);
    }

    #[test]
    fn turned_off_during_one_it_plays_on_and_is_the_last() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y", "z"], None);
        state.next_track().unwrap();
        assert_eq!(state.end_similar_songs(), 2);
        assert!(state.playing_a_similar_song());
        assert!(state.get_context(state.active_context).is_ok(), "the song playing still has its list");
        assert!(play_to_the_end(&mut state).is_empty());
    }

    #[test]
    fn turned_on_again_during_one_more_follow_it() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        state.next_track().unwrap();
        state.end_similar_songs();
        assert!(state.has_similar_songs(), "the one playing");

        state.add_similar_songs(answer(&["x", "y", "w"], None)).unwrap();
        state.fill_up_next_tracks().unwrap();
        assert_eq!(play_to_the_end(&mut state), ["y", "w"]);
    }

    #[test]
    fn turning_them_off_when_none_came_changes_nothing() {
        let mut state = playing(&["a", "b", "c"]);
        assert_eq!(state.end_similar_songs(), 0);
        assert_eq!(play_to_the_end(&mut state), ["b", "c"]);
    }

    #[test]
    fn rows_emptied_by_hand_are_remembered_until_other_music() {
        let mut state = playing(&["a", "b"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        assert!(!state.ended_by_hand());
        let rows: Vec<String> = state.next_tracks().iter().map(|track| track.uri.clone()).collect();
        state.set_upcoming(&rows, &[]);
        assert!(state.ended_by_hand());
        assert!(play_to_the_end(&mut state).is_empty());

        state.reset_context(crate::state::context::ResetContext::DefaultIndex);
        assert!(state.ended_by_hand(), "shuffle and repeat are no new music");
        state.reset_context(crate::state::context::ResetContext::Completely);
        assert!(!state.ended_by_hand());
    }

    /// The song playing ends with nothing after it, as `handle_next` and `handle_stop` in
    /// `spirc.rs` have it.
    fn the_music_runs_out(state: &mut ConnectState) {
        let playing = state.current_track(|track| track.clone().into_option());
        assert!(state.next_track().unwrap().is_none(), "nothing is left to move on to");
        state.stay_on(playing);
        state.clear_next_tracks();
        if !state.stays_ended() {
            state.reset_playback_to_position(None).unwrap();
        }
    }

    #[test]
    fn a_list_emptied_by_hand_stays_empty_when_its_song_ends() {
        let mut state = playing(&["a", "b", "c", "d"]);
        state.next_track().unwrap();
        similar_songs_come(&mut state, &["x"], None);
        let rows: Vec<String> = state.next_tracks().iter().map(|track| track.uri.clone()).collect();
        state.set_upcoming(&rows, &[]);
        let song_now = |state: &ConnectState| state.current_track(|track| name(&track.uri));

        the_music_runs_out(&mut state);
        assert_eq!(song_now(&state), "b", "the song that ended, not the list's first");
        assert!(coming_up(&state).is_empty(), "the songs taken off came back");
        assert_eq!(state.prev_tracks().len(), 1, "it isn't also the song before itself");
        // Played once more, it ends the same way.
        the_music_runs_out(&mut state);
        assert_eq!(song_now(&state), "b");
        assert!(coming_up(&state).is_empty());

        // A song put on after that ends without the list too, though nothing is ended by it.
        state.set_upcoming(&[], &[song("q")]);
        state.next_track().unwrap();
        the_music_runs_out(&mut state);
        assert_eq!(song_now(&state), "q");
        assert!(coming_up(&state).is_empty());
    }

    #[test]
    fn a_list_that_runs_out_by_itself_begins_again() {
        let mut state = playing(&["a", "b", "c"]);
        assert_eq!(songs_played(&mut state, 2), ["b", "c"]);
        the_music_runs_out(&mut state);
        assert_eq!(state.current_track(|track| name(&track.uri)), "a");
        assert_eq!(coming_up(&state), ["b", "c"]);
    }

    #[test]
    fn a_repeating_list_emptied_by_hand_stays_empty_once_a_song_is_added() {
        let mut state = playing(&["a", "b", "c"]);
        state.handle_set_repeat_context(true).unwrap();
        let rows: Vec<String> = state.next_tracks().iter().map(|track| track.uri.clone()).collect();
        state.set_upcoming(&rows, &[]);
        state.set_upcoming(&[], &[song("q")]);
        assert_eq!(songs_played(&mut state, 1), ["q"]);
        assert!(coming_up(&state).is_empty(), "the list came back: {:?}", coming_up(&state));
    }

    #[test]
    fn shuffle_and_repeat_bring_back_a_list_that_then_ends_as_any_other() {
        for repeat in [true, false] {
            let mut state = playing(&["a", "b", "c"]);
            state.set_upcoming(&[song("b"), song("c")], &[]);
            assert!(state.list_ended_by_hand());
            if repeat {
                state.handle_set_repeat_context(true).unwrap();
            } else {
                state.handle_shuffle(true).unwrap();
            }
            assert!(!coming_up(&state).is_empty());
            assert!(!state.list_ended_by_hand());
        }
    }

    #[test]
    fn going_back_from_the_only_song_of_an_emptied_list_brings_nothing_back() {
        let mut state = playing(&["a", "b", "c"]);
        state.set_upcoming(&[song("b"), song("c")], &[]);
        let playing = state.current_track(|track| track.clone().into_option());
        assert!(state.prev_track().unwrap().is_none());
        state.stay_on(playing);
        assert!(state.stays_ended());
        assert_eq!(state.current_track(|track| name(&track.uri)), "a");
        assert!(coming_up(&state).is_empty(), "nor is the song itself coming up");
    }

    #[test]
    fn a_song_put_back_by_hand_is_followed_again() {
        let mut state = playing(&["a", "b"]);
        similar_songs_come(&mut state, &["x", "y"], Some("hm://more/2"));
        let rows: Vec<String> = state.next_tracks().iter().map(|track| track.uri.clone()).collect();
        state.set_upcoming(&rows, &[]);
        assert!(state.ended_by_hand());

        // As a song played from search goes in: to the front of the rows, then Next.
        state.set_upcoming(&[], &[song("q")]);
        assert!(!state.ended_by_hand(), "music again");
        assert!(state.list_ended_by_hand(), "but not the list's");
        assert!(!state.has_similar_songs(), "the ones like the list went with it");
        assert_eq!(state.more_similar_songs_at(), None);
        assert_eq!(coming_up(&state), ["q"]);
        assert_eq!(state.song_to_be_like(), Some(song("q")));

        state.next_track().unwrap();
        assert_eq!(state.current_track(|track| name(&track.uri)), "q");
        assert!(coming_up(&state).is_empty(), "nothing of the list comes back");
        assert_eq!(state.song_to_be_like(), Some(song("q")));
        similar_songs_come(&mut state, &["m", "n"], None);
        assert_eq!(play_to_the_end(&mut state), ["m", "n"]);

        state.reset_context(crate::state::context::ResetContext::Completely);
        assert!(!state.list_ended_by_hand(), "other music has its own list to be like");
    }

    #[test]
    fn a_song_queued_from_another_device_is_followed_again_too() {
        let mut state = playing(&["a", "b"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        let rows: Vec<String> = state.next_tracks().iter().map(|track| track.uri.clone()).collect();
        state.set_upcoming(&rows, &[]);

        state.queue_by_hand(ProvidedTrack { uri: song("q"), ..Default::default() });
        assert!(!state.ended_by_hand());
        assert!(!state.has_similar_songs());
        assert_eq!(coming_up(&state), ["q"]);

        // The queued songs a handover brings go in without anyone adding them just now.
        state.set_upcoming(&[song("q")], &[]);
        state.add_to_queue(ProvidedTrack { uri: song("r"), ..Default::default() }, false);
        assert!(state.ended_by_hand());
    }

    #[test]
    fn a_queue_sent_whole_lifts_the_emptying_only_if_made_after_it() {
        let sent = queue_sent;
        let mut state = playing(&["a", "b", "c"]);
        state.update_queue_revision();
        state.rows_are_sent();
        let before_the_emptying = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b"), song("c")], &[]);
        let emptied = state.player().queue_revision.clone();
        assert_ne!(before_the_emptying, emptied);

        // A reorder made on the phone a moment before, arriving now: the rows stay empty.
        let late = state.handle_set_queue(sent(&["c", "b"], &before_the_emptying));
        assert_eq!(late, SentQueue::TooLate);
        assert!(coming_up(&state).is_empty(), "what was emptied isn't put back");
        assert!(state.ended_by_hand());

        // One that names rows never here is taken: an app may not name them as given.
        assert_eq!(state.handle_set_queue(sent(&["c"], "0")), SentQueue::TakenFromOtherRows);
        assert_eq!(coming_up(&state), ["c"]);
        assert!(state.ended_by_hand(), "it lifts nothing");

        // A song added on the phone to the rows as they are now, straight after emptying.
        state.set_upcoming(&[song("c")], &[]);
        let emptied_again = state.player().queue_revision.clone();
        assert_ne!(emptied_again, emptied, "each emptying gives the empty rows a new revision");
        assert_eq!(state.handle_set_queue(sent(&["q"], &emptied_again)), SentQueue::Taken);
        assert!(!state.ended_by_hand());
        assert_eq!(coming_up(&state), ["q"]);
    }

    #[test]
    fn a_queue_made_before_the_emptying_is_left_out_only_while_it_can_be_on_its_way() {
        let mut state = playing(&["a", "b", "c"]);
        state.rows_are_sent();
        let before_the_emptying = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b"), song("c")], &[]);
        let emptied_at = state.emptied.as_ref().unwrap().at;
        let after = |seconds: f32| emptied_at + std::time::Duration::from_secs_f32(seconds);

        let late = state.set_queue_at(queue_sent(&["c", "b"], &before_the_emptying), after(4.9));
        assert_eq!(late, SentQueue::TooLate);
        assert!(coming_up(&state).is_empty());
        // The same queue once none can still be on its way: an app that names the
        // revision some other way isn't shut out for good.
        let later = state.set_queue_at(queue_sent(&["c", "b"], &before_the_emptying), after(5.0));
        assert_eq!(later, SentQueue::TakenFromOtherRows);
        assert_eq!(coming_up(&state), ["c", "b"]);
        assert!(state.ended_by_hand(), "it knew nothing of the emptying");
    }

    #[test]
    fn a_queue_made_from_the_rows_last_sent_is_left_out_though_they_changed_unsent() {
        // The phone has b, c, d. The song ends and c, d are what comes up, which isn't
        // sent yet when Next up is emptied here. The phone's reorder names b, c, d.
        let mut state = playing(&["a", "b", "c", "d"]);
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        assert_eq!(goes_on(&mut state), "b");
        assert_ne!(state.player().queue_revision, the_phone_has);
        state.set_upcoming(&[song("c"), song("d")], &[]);
        state.rows_are_sent();

        let late = state.handle_set_queue(queue_sent(&["d", "c", "b"], &the_phone_has));
        assert_eq!(late, SentQueue::TooLate);
        assert!(coming_up(&state).is_empty());
    }

    #[test]
    fn a_queue_made_before_the_emptying_is_left_out_after_songs_were_put_back_too() {
        let mut state = playing(&["a", "b", "c"]);
        state.rows_are_sent();
        let before_the_emptying = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b"), song("c")], &[]);
        state.set_upcoming(&[], &[song("q")]);
        state.rows_are_sent();
        let with_q = state.player().queue_revision.clone();

        let late = state.handle_set_queue(queue_sent(&["c", "b"], &before_the_emptying));
        assert_eq!(late, SentQueue::TooLate);
        assert_eq!(coming_up(&state), ["q"]);

        // The phone adds r to the rows with q in them, as the player goes on to q. It
        // names rows that are no longer the ones here, but not ones from before.
        assert_eq!(goes_on(&mut state), "q");
        assert_ne!(state.player().queue_revision, with_q);
        let added = state.handle_set_queue(queue_sent(&["r"], &with_q));
        assert_eq!(added, SentQueue::TakenFromOtherRows);
        assert_eq!(coming_up(&state), ["r"]);
    }

    #[test]
    fn the_same_rows_made_again_after_the_emptying_arent_ones_from_before_it() {
        // b and c wait, Next up is emptied, and the same songs are put back in that order.
        let mut state = playing(&["a"]);
        state.set_upcoming(&[], &[song("b"), song("c")]);
        state.rows_are_sent();
        let before_the_emptying = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b"), song("c")], &[]);
        state.set_upcoming(&[], &[song("b"), song("c")]);
        let made_again = state.player().queue_revision.clone();
        assert_ne!(made_again, before_the_emptying, "though the rows read the same");

        // A reorder from before the emptying, before the new rows are sent and after.
        let late = state.handle_set_queue(queue_sent(&["c", "b"], &before_the_emptying));
        assert_eq!(late, SentQueue::TooLate);
        state.rows_are_sent();
        let late = state.handle_set_queue(queue_sent(&["c", "b"], &before_the_emptying));
        assert_eq!(late, SentQueue::TooLate);
        assert_eq!(coming_up(&state), ["b", "c"]);

        // The phone adds d to the new rows as the player goes on to b.
        assert_eq!(goes_on(&mut state), "b");
        let added = state.handle_set_queue(queue_sent(&["c", "d"], &made_again));
        assert_eq!(added, SentQueue::TakenFromOtherRows);
        assert_eq!(coming_up(&state), ["c", "d"]);
    }

    #[test]
    fn a_song_added_to_the_rows_from_before_the_emptying_is_queued_alone() {
        // z was queued here, and b, c, d of the list follow. The phone has those rows.
        let mut state = playing(&["a", "b", "c", "d"]);
        state.set_upcoming(&[song("b"), song("c"), song("d")], &[song("z"), song("b"), song("c"), song("d")]);
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        // z begins, unsent, and Next up is emptied here.
        assert_eq!(goes_on(&mut state), "z");
        state.set_upcoming(&[song("b"), song("c"), song("d")], &[]);
        assert!(state.ended_by_hand());

        // The phone adds q to the rows it has, and r twice.
        let mut sent = queue_sent(&["b", "c", "d"], &the_phone_has);
        sent.next_tracks.splice(0..0, [queued("z"), queued("q"), queued("r"), queued("r")]);
        assert_eq!(state.handle_set_queue(sent), SentQueue::TooLateButFor(3));
        assert_eq!(coming_up(&state), ["q", "r", "r"], "not z, a row then, nor the rows taken off");
        assert!(state.next_tracks().iter().all(|track| track.is_queue()));
        assert!(!state.ended_by_hand(), "a song added is music again");

        // The same queue again, once q has played and is nowhere here: nothing twice.
        assert_eq!(goes_on(&mut state), "q");
        assert_eq!(goes_on(&mut state), "r");
        let again = queue_with(&["z", "q", "r", "r"], &["b", "c", "d"], &the_phone_has);
        assert_eq!(state.handle_set_queue(again), SentQueue::TooLate);
        assert_eq!(coming_up(&state), ["r"]);

        // A reorder alone, of rows the phone has from before z was taken off them here:
        // z was sent as a row then, and isn't one added.
        let mut state = playing(&["a", "b", "c"]);
        state.set_upcoming(&[song("b"), song("c")], &[song("z"), song("b"), song("c")]);
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        state.set_upcoming(&[song("z"), song("b"), song("c")], &[song("b"), song("c")]);
        state.rows_are_sent();
        state.set_upcoming(&[song("b"), song("c")], &[]);
        let mut sent = queue_sent(&["c", "b"], &the_phone_has);
        sent.next_tracks.push(queued("z"));
        assert_eq!(state.handle_set_queue(sent), SentQueue::TooLate);
        assert!(coming_up(&state).is_empty());
        assert!(state.ended_by_hand());

        // A song of the list that waits is added on the phone as well: it is in the
        // queue twice, and the queued one is the one added. Marked as the phone marks it.
        let mut state = playing(&["a", "b", "c"]);
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b"), song("c")], &[]);
        let mut added_b = ProvidedTrack { uri: song("b"), ..Default::default() };
        added_b.set_from_queue(true);
        let mut sent = queue_sent(&["b", "c"], &the_phone_has);
        sent.next_tracks.insert(0, added_b);
        assert_eq!(state.handle_set_queue(sent), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state), ["b"]);
        assert!(state.next_tracks()[0].is_queue());
    }

    #[test]
    fn the_next_queue_from_before_the_emptying_holds_the_songs_of_the_last() {
        let mut state = playing(&["a", "b", "c"]);
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b"), song("c")], &[]);

        // r is added on the phone, then r once more and s, each to the rows it had with
        // what it added before. s is marked as queued by where it is from alone.
        let first = queue_with(&["r"], &["b", "c"], &the_phone_has);
        assert_eq!(state.handle_set_queue(first), SentQueue::TooLateButFor(1));
        state.rows_are_sent();
        let mut second = queue_with(&["r", "r"], &["b", "c"], &the_phone_has);
        let s = ProvidedTrack {
            uri: song("s"),
            provider: Provider::Queue.to_string(),
            ..Default::default()
        };
        second.next_tracks.insert(2, s);
        assert_eq!(state.handle_set_queue(second), SentQueue::TooLateButFor(2));
        assert_eq!(coming_up(&state), ["r", "r", "s"]);
    }

    #[test]
    fn a_song_queued_late_and_emptied_again_isnt_queued_by_the_next_late_queue() {
        let mut state = playing(&["a", "b", "c"]);
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b"), song("c")], &[]);
        let first = queue_with(&["u"], &["b", "c"], &the_phone_has);
        assert_eq!(state.handle_set_queue(first), SentQueue::TooLateButFor(1));
        state.rows_are_sent();
        let with_u = state.player().queue_revision.clone();

        // Next up is emptied again, u with it. The phone had added v as well, to the rows
        // from before the first emptying: u in that queue is the u taken off just now.
        state.set_upcoming(&[song("u")], &[]);
        let second = queue_with(&["u", "v"], &["b", "c"], &the_phone_has);
        assert_eq!(state.handle_set_queue(second), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state), ["v"]);

        // u added once more on the phone, to the rows that had u in them, is a new one.
        let third = queue_with(&["u", "u"], &[], &with_u);
        assert_eq!(state.handle_set_queue(third), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state), ["v", "u"]);
    }

    #[test]
    fn the_same_song_added_late_on_two_devices_is_two_songs_added() {
        let from = |state: &mut ConnectState, device: &str| {
            state.request.last_command_sent_by_device_id = device.to_string();
        };
        let mut state = playing(&["a", "b", "c"]);
        state.rows_are_sent();
        let both_have = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b"), song("c")], &[]);

        // The phone adds x, which is queued and then taken off here with the rest.
        from(&mut state, "phone");
        let phones = queue_with(&["x"], &["b", "c"], &both_have);
        assert_eq!(state.handle_set_queue(phones), SentQueue::TooLateButFor(1));
        state.rows_are_sent();
        state.set_upcoming(&[song("x")], &[]);

        // The tablet had added x too, to the same rows: not the phone's x over again.
        from(&mut state, "tablet");
        let tablets = queue_with(&["x"], &["b", "c"], &both_have);
        assert_eq!(state.handle_set_queue(tablets.clone()), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state), ["x"]);
        // The phone's queue over again is, and so is the tablet's.
        assert_eq!(state.handle_set_queue(tablets), SentQueue::TooLate);
        from(&mut state, "phone");
        let phones = queue_with(&["x"], &["b", "c"], &both_have);
        assert_eq!(state.handle_set_queue(phones), SentQueue::TooLate);
        assert_eq!(coming_up(&state), ["x"]);
    }

    #[test]
    fn a_song_of_the_list_and_the_same_song_queued_arent_the_same_rows() {
        // b, c, d of the list go out. Then b is moved into the queue on a device, which
        // leaves the songs in the order they were.
        let mut state = playing(&["a", "b", "c", "d"]);
        state.rows_are_sent();
        let with_b_of_the_list = state.player().queue_revision.clone();
        let moved = queue_with(&["b"], &["c", "d"], &with_b_of_the_list);
        assert_eq!(state.handle_set_queue(moved), SentQueue::Taken);
        assert_eq!(coming_up(&state), ["b", "c", "d"]);
        assert_ne!(state.player().queue_revision, with_b_of_the_list);
        state.rows_are_sent();
        state.set_upcoming(&[song("b"), song("c"), song("d")], &[]);

        // Another device had added b to the rows as they first went out: its b of the
        // list is told off against the one sent then, and the queued b is one added.
        let late = queue_with(&["b"], &["b", "c", "d"], &with_b_of_the_list);
        assert_eq!(state.handle_set_queue(late), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state), ["b"]);
    }

    #[test]
    fn a_song_twice_in_the_list_is_the_row_the_device_names() {
        // a is in the list twice: the rows are a, b, a, d, e.
        let mut state = playing(&["x", "a", "b", "a", "d", "e"]);
        let second_a = state.next_tracks()[2].uid.clone();
        assert_ne!(state.next_tracks()[0].uid, second_a);
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        state.set_upcoming(&["a", "b", "a", "d", "e"].map(song), &[]);

        // The phone moved the first a and b into the queue, and sends back the list as
        // far as the second a. That a is the third row, so the two before it were moved.
        let mut moved = queue_with(&["a", "b"], &["a"], &the_phone_has);
        moved.next_tracks[2].uid = second_a;
        assert_eq!(state.handle_set_queue(moved), SentQueue::TooLate);
        assert!(coming_up(&state).is_empty());
    }

    #[test]
    fn two_rows_with_the_same_song_changing_places_are_other_rows() {
        // a is in the list twice, and the rows are a, a, d. A shuffle has the two change
        // places, which leaves the songs in the order they were.
        let mut state = playing(&["x", "a", "a", "d"]);
        let second_a = state.next_tracks()[1].uid.clone();
        state.rows_are_sent();
        let as_they_were = state.player().queue_revision.clone();
        let mut rows = state.next_tracks().to_vec();
        rows.swap(0, 1);
        state.set_next_tracks(rows);
        state.update_queue_revision();
        assert_ne!(state.player().queue_revision, as_they_were);
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        state.set_upcoming(&["a", "a", "d"].map(song), &[]);

        // The phone had added a, and sends back the list as far as its first row, which
        // was the second a before. No row is missing before that one: its a was added.
        let mut late = queue_with(&["a"], &["a"], &the_phone_has);
        late.next_tracks[1].uid = second_a;
        assert_eq!(state.handle_set_queue(late), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state), ["a"]);
    }

    #[test]
    fn the_same_queue_taken_twice_is_the_same_rows() {
        // Next up is emptied, and a device sends q queued, twice over.
        let mut state = playing(&["a", "b"]);
        state.set_upcoming(&[song("b")], &[]);
        let sent = queue_with(&["q"], &[], "");
        assert_eq!(state.handle_set_queue(sent.clone()), SentQueue::TakenFromOtherRows);
        let the_phone_has = state.player().queue_revision.clone();
        let known_by = state.next_tracks()[0].uid.clone();
        assert_eq!(state.handle_set_queue(sent), SentQueue::TakenFromOtherRows);
        assert_ne!(state.next_tracks()[0].uid, known_by, "it is named anew");
        assert_eq!(state.player().queue_revision, the_phone_has);

        // So r, added on the phone to the rows it has, is a song added just now.
        assert!(state.ended_by_hand());
        let added = queue_with(&["q", "r"], &[], &the_phone_has);
        assert_eq!(state.handle_set_queue(added), SentQueue::Taken);
        assert!(!state.ended_by_hand());
    }

    #[test]
    fn a_song_added_late_that_finds_the_rows_full_isnt_one_queued() {
        let mut state = playing(&["a", "b"]);
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b")], &[]);
        // As many songs as the rows hold, less one, are queued here.
        let many: Vec<String> = (0..79).map(|at| song(&format!("m{at}"))).collect();
        state.set_upcoming(&[], &many);
        assert_eq!(state.next_tracks().len(), 79);

        // The phone had added x and y. There is room for x.
        let late = queue_with(&["x", "y"], &["b"], &the_phone_has);
        assert_eq!(state.handle_set_queue(late.clone()), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state).len(), 80);
        assert_eq!(coming_up(&state)[79], "x");
        // Once there is room again, y is still one to add, and x isn't.
        assert_eq!(goes_on(&mut state), "m0");
        assert_eq!(state.handle_set_queue(late), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state)[78..], ["x", "y"]);
    }

    #[test]
    fn a_song_added_is_told_from_one_moved_by_the_rows_sent_back() {
        let emptied = || {
            let mut state = playing(&["a", "b", "c", "d", "e", "f"]);
            state.rows_are_sent();
            let the_phone_has = state.player().queue_revision.clone();
            let list = ["b", "c", "d", "e", "f"].map(song);
            state.set_upcoming(&list, &[]);
            (state, the_phone_has)
        };

        // The phone sends back fewer rows than it was sent, with e added: the e further
        // down the list, which it left out, isn't the one queued.
        let (mut state, the_phone_has) = emptied();
        let fewer = queue_with(&["e"], &["b", "c"], &the_phone_has);
        assert_eq!(state.handle_set_queue(fewer), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state), ["e"]);

        // d was moved into the queue there: the list is sent back without it.
        let (mut state, the_phone_has) = emptied();
        let moved = queue_with(&["d"], &["b", "c", "e", "f"], &the_phone_has);
        assert_eq!(state.handle_set_queue(moved), SentQueue::TooLate);
        assert!(coming_up(&state).is_empty());

        // So were the last two of the list, and q was added.
        let (mut state, the_phone_has) = emptied();
        let moved = queue_with(&["f", "q", "e"], &["b", "c", "d"], &the_phone_has);
        assert_eq!(state.handle_set_queue(moved), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state), ["q"]);

        // The list in another order is the same list, and q was added to it.
        let (mut state, the_phone_has) = emptied();
        let reordered = queue_with(&["q"], &["f", "c", "b", "e", "d"], &the_phone_has);
        assert_eq!(state.handle_set_queue(reordered), SentQueue::TooLateButFor(1));
        assert_eq!(coming_up(&state), ["q"]);
    }

    #[test]
    fn the_row_where_the_list_begins_again_isnt_one_sent_back_or_not() {
        // With repeat on, a hidden row marks where the list begins again.
        let mut state = playing(&["a", "b", "c"]);
        state.handle_set_repeat_context(true).unwrap();
        let rows: Vec<ProvidedTrack> = state.next_tracks().to_vec();
        assert!(rows.iter().any(|track| track.uid.starts_with(IDENTIFIER_DELIMITER)));
        state.rows_are_sent();
        let the_phone_has = state.player().queue_revision.clone();
        let list: Vec<String> = rows.iter().map(|track| track.uri.clone()).collect();
        state.set_upcoming(&list, &[]);

        // The phone moves the last row into the queue, and sends the rest without the
        // hidden row: that doesn't make it a phone that sent back fewer rows.
        // A hidden row it marks as queued is no song added either.
        let (last, rest) = rows.split_last().unwrap();
        let mut moved = queue_with(&[last.uri.as_str(), "spotify:delimiter"], &[], &the_phone_has);
        let songs = rest.iter().filter(|track| !track.uid.starts_with(IDENTIFIER_DELIMITER));
        moved.next_tracks.extend(songs.map(|track| ProvidedTrack {
            uri: track.uri.clone(),
            ..Default::default()
        }));
        assert_eq!(state.handle_set_queue(moved), SentQueue::TooLate);
        assert!(coming_up(&state).is_empty());
    }

    #[test]
    fn a_queue_that_names_no_revision_isnt_one_from_before_the_emptying() {
        // The state goes out before any music, when the rows have no revision yet.
        let mut state = ConnectState::default();
        state.request.device = MessageField::some(Device {
            player_state: MessageField::some(PlayerState::default()),
            ..Default::default()
        });
        state.rows_are_sent();
        assert!(state.rows_sent.is_empty());

        start(&mut state, &["a", "b"]);
        state.rows_are_sent();
        state.set_upcoming(&[song("b")], &[]);
        assert_eq!(state.handle_set_queue(queue_sent(&["x"], "")), SentQueue::TakenFromOtherRows);
        assert_eq!(coming_up(&state), ["x"]);
    }

    #[test]
    fn a_row_picked_elsewhere_that_isnt_coming_up_changes_nothing() {
        let mut state = playing(&["a", "b", "c", "d"]);
        assert!(!state.next_track_to(&song("z"), 0).unwrap());
        assert_eq!(state.current_track(|track| name(&track.uri)), "a");
        assert_eq!(coming_up(&state), ["b", "c", "d"]);

        // With repeat on the rows never run out, and it was looked for without end.
        state.handle_set_repeat_context(true).unwrap();
        assert!(!state.next_track_to(&song("z"), 0).unwrap());
        assert_eq!(state.current_track(|track| name(&track.uri)), "a");

        // The marker where the list begins again is a row, but no song to go to.
        let marker = state
            .next_tracks()
            .iter()
            .find(|track| track.uid.starts_with(IDENTIFIER_DELIMITER))
            .map(|track| track.uri.clone())
            .expect("repeat is on");
        assert!(!state.next_track_to(&marker, 0).unwrap());
        assert_eq!(state.current_track(|track| name(&track.uri)), "a");

        assert!(state.next_track_to(&song("c"), 0).unwrap());
        assert_eq!(state.current_track(|track| name(&track.uri)), "c");
        assert_eq!(coming_up(&state)[..1], ["d"]);
    }

    #[test]
    fn emptying_rows_already_empty_doesnt_make_them_rows_from_before() {
        let mut state = playing(&["a", "b"]);
        state.rows_are_sent();
        let before_the_emptying = state.player().queue_revision.clone();
        state.set_upcoming(&[song("b")], &[]);
        state.rows_are_sent();
        let emptied = state.player().queue_revision.clone();
        state.set_upcoming(&[], &[]);

        // A song is put on here, and one added on the phone to the empty rows it had.
        state.set_upcoming(&[], &[song("q")]);
        let added = state.handle_set_queue(queue_sent(&["r"], &emptied));
        assert_eq!(added, SentQueue::TakenFromOtherRows);
        // The reorder from before the first emptying is still left out.
        let late = state.handle_set_queue(queue_sent(&["b"], &before_the_emptying));
        assert_eq!(late, SentQueue::TooLate);
        assert_eq!(coming_up(&state), ["r"]);
    }

    #[test]
    fn a_song_passed_over_on_the_way_to_a_row_isnt_one_that_played() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y", "z"], None);
        // The row with z is picked, and z is what sounds: the player is given z alone to
        // load (`handle_next` in `spirc.rs`), and names only that as playing.
        assert!(state.next_track_to(&song("z"), 0).unwrap());
        sounds(&mut state);
        assert!(state.prev_tracks().iter().any(|track| track.uri == song("x")), "passed over");
        state.end_similar_songs();
        // Had x and y counted as played, n alone were new and they were left out.
        state.add_similar_songs(answer(&["x", "z", "y", "n"], None)).unwrap();
        state.fill_up_next_tracks().unwrap();
        assert_eq!(play_to_the_end(&mut state), ["x", "y", "n"]);
    }

    #[test]
    fn the_song_playing_doesnt_come_as_one_like_itself_before_it_sounds() {
        let mut state = playing(&["a"]);
        state.set_upcoming(&[], &[song("q")]);
        state.next_track().unwrap();
        similar_songs_come(&mut state, &["q", "m"], None);
        assert_eq!(play_to_the_end(&mut state), ["m"]);

        // Nor when all else that came has played: that alone is let back in.
        let mut state = playing(&["a"]);
        state.is_heard(&song("x"));
        state.set_upcoming(&[], &[song("q")]);
        state.next_track().unwrap();
        similar_songs_come(&mut state, &["q", "x"], None);
        assert_eq!(play_to_the_end(&mut state), ["x"]);
    }

    #[test]
    fn a_similar_song_that_played_doesnt_come_again_for_the_next_song_put_on() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y", "z"], None);
        assert_eq!(goes_on(&mut state), "x");
        assert_eq!(goes_on(&mut state), "y");

        // Next up is emptied and a song from search played, which lets x, y and z go.
        state.set_upcoming(&[song("z")], &[]);
        state.set_upcoming(&[], &[song("q")]);
        assert_eq!(goes_on(&mut state), "q");
        // Songs like q: itself, two that played, one that never did, and new ones.
        similar_songs_come(&mut state, &["q", "x", "m", "y", "z", "a", "n"], None);
        assert_eq!(play_to_the_end(&mut state), ["m", "z", "n"]);
    }

    #[test]
    fn a_song_that_played_doesnt_come_again_after_other_music_started() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        assert_eq!(goes_on(&mut state), "x");

        // Other music in the same player, as a song played from search when nothing plays.
        start(&mut state, &["b"]);
        assert!(state.prev_tracks().is_empty(), "only what is remembered tells of x");
        similar_songs_come(&mut state, &["x", "a", "y"], None);
        assert_eq!(play_to_the_end(&mut state), ["y"]);
    }

    #[test]
    fn songs_that_played_come_again_rather_than_nothing() {
        let mut state = playing(&["b"]);
        state.is_heard(&song("x"));
        similar_songs_come(&mut state, &["x"], None);
        assert_eq!(play_to_the_end(&mut state), ["x"]);

        // A new one that can't be played is nothing, too.
        let mut state = playing(&["b"]);
        state.is_heard(&song("x"));
        state.unavailable_uri.push(song("u"));
        similar_songs_come(&mut state, &["u", "x"], None);
        assert_eq!(play_to_the_end(&mut state), ["x"]);
    }

    #[test]
    fn more_that_all_played_or_are_here_bring_back_the_played_ones_once() {
        let mut state = playing(&["a"]);
        state.is_heard(&song("h"));
        similar_songs_come(&mut state, &["x", "y", "z"], None);
        assert_eq!(goes_on(&mut state), "x");

        // Nothing new: y and z wait here already, x plays, and h played earlier today.
        let joined = state.add_similar_songs(answer(&["y", "h", "x", "z", "h"], None)).unwrap();
        assert_eq!(joined, 1, "h alone, and once");
        state.fill_up_next_tracks().unwrap();
        assert_eq!(play_to_the_end(&mut state), ["y", "z", "h"]);
    }

    #[test]
    fn more_leave_out_the_songs_that_played() {
        let mut state = playing(&["a"]);
        state.is_heard(&song("h"));
        similar_songs_come(&mut state, &["x", "y"], None);
        assert_eq!(goes_on(&mut state), "x");
        assert_eq!(state.add_similar_songs(answer(&["h", "v", "x", "w"], None)).unwrap(), 2);
        state.fill_up_next_tracks().unwrap();
        assert_eq!(play_to_the_end(&mut state), ["y", "v", "w"]);
    }

    #[test]
    fn only_the_latest_songs_that_played_are_remembered() {
        let mut state = playing(&["a"]);
        for number in 0..HEARD_KEPT + 20 {
            state.is_heard(&song(&format!("n{number}")));
        }
        state.is_heard(&song("n30"));
        assert_eq!(state.heard.len(), HEARD_KEPT);
        assert!(!state.heard.contains(&song("n19")), "the oldest are let go");
        assert_eq!(state.heard.back(), Some(&song("n30")), "one heard again is the latest");
        assert_eq!(state.heard.iter().filter(|heard| **heard == song("n30")).count(), 1);
    }

    #[test]
    fn a_similar_song_gone_back_to_after_they_were_let_go_is_no_list_to_play_from() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        state.next_track().unwrap();
        state.set_upcoming(&[song("y")], &[song("p"), song("y")]);
        state.next_track().unwrap();
        assert_eq!(state.current_track(|track| name(&track.uri)), "p");
        state.end_similar_songs();

        // Previous to the similar song and on to the list's, then Next into it again.
        state.prev_track().unwrap();
        assert_eq!(state.current_track(|track| name(&track.uri)), "x");
        state.prev_track().unwrap();
        assert_eq!(state.current_track(|track| name(&track.uri)), "a");
        state.next_track().unwrap();
        assert_eq!(state.current_track(|track| name(&track.uri)), "x");
        assert_eq!(state.active_context, ContextType::Default);
        assert!(state.get_context(state.active_context).is_ok(), "a list that is there");
    }

    #[test]
    fn a_song_put_back_during_a_similar_one_is_followed_too() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y", "z"], Some("hm://more/2"));
        state.next_track().unwrap();
        assert!(state.playing_a_similar_song());
        let rows: Vec<String> = state.next_tracks().iter().map(|track| track.uri.clone()).collect();
        state.set_upcoming(&rows, &[]);
        state.set_upcoming(&[], &[song("q")]);

        assert!(state.has_similar_songs(), "the one playing");
        assert_eq!(state.more_similar_songs_at(), None, "more are like q, not from the old link");
        assert_eq!(state.song_to_be_like(), Some(song("q")));
        state.add_similar_songs(answer(&["m", "y", "n"], None)).unwrap();
        state.fill_up_next_tracks().unwrap();
        assert_eq!(play_to_the_end(&mut state), ["q", "m", "y", "n"]);
    }

    #[test]
    fn a_song_put_back_after_a_queued_one_doesnt_leave_the_old_similar_songs_as_the_list() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y", "z"], None);
        state.next_track().unwrap();
        // A song from search plays ahead of the similar ones, then Next up is emptied
        // during it, and another song from search is played.
        state.set_upcoming(&[song("y"), song("z")], &[song("p"), song("y"), song("z")]);
        state.next_track().unwrap();
        assert_eq!(state.active_context, ContextType::Autoplay, "a queued song changes no list");
        state.set_upcoming(&[song("y"), song("z")], &[]);
        state.set_upcoming(&[], &[song("q")]);

        assert!(!state.has_similar_songs());
        assert_eq!(state.active_context, ContextType::Default);
        assert!(state.get_context(state.active_context).is_ok(), "a list that is there");
        state.next_track().unwrap();
        similar_songs_come(&mut state, &["m", "n"], None);
        assert_eq!(play_to_the_end(&mut state), ["m", "n"]);
    }

    #[test]
    fn turned_off_during_a_queued_song_the_list_is_the_list_again() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        state.next_track().unwrap();
        state.set_upcoming(&[song("y")], &[song("p"), song("y")]);
        state.next_track().unwrap();
        assert_eq!(state.end_similar_songs(), 1);
        assert_eq!(state.active_context, ContextType::Default);
    }

    #[test]
    fn an_old_similar_song_gone_back_to_keeps_no_empty_list_of_the_newer_ones() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        state.next_track().unwrap();
        state.set_upcoming(&[song("y")], &[song("p"), song("y")]);
        state.next_track().unwrap();
        // Next up emptied during p and q played from search: x's list goes.
        state.set_upcoming(&[song("y")], &[]);
        state.set_upcoming(&[], &[song("q")]);
        state.next_track().unwrap();
        similar_songs_come(&mut state, &["m", "n"], None);
        state.next_track().unwrap();
        assert_eq!(state.current_track(|track| name(&track.uri)), "m");
        assert_eq!(state.active_context, ContextType::Autoplay);

        // Previous back to x, which the newer list doesn't have, and they are let go again.
        for _ in 0..4 {
            if state.current_track(|track| name(&track.uri)) != "x" {
                state.prev_track().unwrap();
            }
        }
        assert_eq!(state.current_track(|track| name(&track.uri)), "x");
        assert!(state.playing_a_similar_song());
        state.end_similar_songs();
        assert!(state.autoplay_context.is_none(), "not kept with nothing in it");
        assert_eq!(state.active_context, ContextType::Default);
    }

    #[test]
    fn a_similar_song_moved_up_leaves_the_list_as_the_list() {
        let mut state = playing(&["a", "b", "c"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        state.set_upcoming(
            &[song("b"), song("c"), song("x"), song("y")],
            &[song("x"), song("b"), song("c"), song("y")],
        );
        state.next_track().unwrap();
        assert!(state.playing_a_similar_song());
        state.next_track().unwrap();
        assert_eq!(state.current_track(|track| name(&track.uri)), "b");
        assert_eq!(state.active_context, ContextType::Default, "back in the list");
        assert_eq!(play_to_the_end(&mut state), ["c", "y"]);
    }

    #[test]
    fn the_song_loaded_ahead_is_the_one_past_the_marker() {
        let mut state = playing(&["a"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        assert!(state.next_tracks()[0].uid.starts_with(IDENTIFIER_DELIMITER));
        let ahead = state.preview_next_track().and_then(|uri| uri.to_uri().ok());
        assert_eq!(ahead, Some(song("x")));
    }

    #[test]
    fn repeat_brings_the_list_back_and_off_again_the_similar_songs() {
        let mut state = playing(&["a", "b"]);
        similar_songs_come(&mut state, &["x", "y"], None);
        state.handle_set_repeat_context(true).unwrap();
        assert!(coming_up(&state).iter().all(|name| name == "a" || name == "b"));
        state.handle_set_repeat_context(false).unwrap();
        assert_eq!(coming_up(&state), ["b", "x", "y"]);
    }

    #[test]
    fn a_page_of_more_reads_as_spotify_sends_it() {
        let sent = br#"{"correlation_id":"abc","next_page_url":"hm://radio-apollo/v3/tracks/spotify:station:track:s?pageNum=3","tracks":[
            {"uri":"spotify:track:x","uid":"u1","metadata":{"decision_id":"d1"}},
            {"uid":"no-uri"},
            {"uri":"spotify:track:y"}]}"#;
        let context = page_of_more(sent).unwrap();
        let page = &context.pages[0];
        assert_eq!(page.next_page_url.as_deref(), Some("hm://radio-apollo/v3/tracks/spotify:station:track:s?pageNum=3"));
        let uris: Vec<_> = page.tracks.iter().map(|track| track.uri.clone().unwrap()).collect();
        assert_eq!(uris, ["spotify:track:x", "spotify:track:y"]);
        assert_eq!(page.tracks[0].uid.as_deref(), Some("u1"));
        assert_eq!(page.tracks[0].metadata.get("decision_id").map(String::as_str), Some("d1"));

        assert!(page_of_more(br#"{"tracks":[]}"#).is_err(), "nothing in it");
        assert!(page_of_more(b"not found").is_err());
        let last = page_of_more(br#"{"tracks":[{"uri":"spotify:track:x"}]}"#).unwrap();
        assert_eq!(last.pages[0].next_page_url, None);
    }
}
