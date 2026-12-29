//! Spotlight: what this player has on, in the words the app needs.
//!
//! The app used to ask Spotify's web service what plays and what comes up, also while its own
//! player had the music. The answer was this player's own news, late, and each ask counted
//! towards the number of requests Spotify allows. When that ran out Next up went empty.

use crate::state::{ConnectState, provider::IsProvider, tracks::is_marker};

/// The song this player has on and what follows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OnHere {
    /// The address of the song playing or paused.
    pub song: String,
    /// The address of the list it plays from. Music started as plain songs has a made-up one.
    pub list: String,
    /// The addresses of the songs coming up, in the order they will play. Where the list
    /// begins again it is given once more, and no further round after that.
    pub coming_up: Vec<String>,
    /// Whether the list is shuffled.
    pub shuffle: bool,
    /// Whether the list begins again when it has played.
    pub repeat_list: bool,
    /// Whether the song playing begins again when it has played.
    pub repeat_song: bool,
}

impl ConnectState {
    /// What this player has on, or `None` while it isn't the device with the music.
    pub fn on_here(&self) -> Option<OnHere> {
        if !self.is_active() {
            return None;
        }
        let song = self.player().track.as_ref().map(|track| track.uri.clone())?;
        if song.is_empty() {
            return None;
        }
        let mut markers = 0;
        let coming_up = self
            .next_tracks()
            .iter()
            .take_while(|track| {
                markers += usize::from(is_marker(track));
                // The marker is also where the similar songs begin, and those are shown.
                markers < 2 || !self.repeat_context()
            })
            .filter(|track| !is_marker(track) && !track.is_unavailable())
            .map(|track| track.uri.clone())
            .collect();
        Some(OnHere {
            song,
            list: self.context_uri().clone(),
            coming_up,
            shuffle: self.shuffling_context(),
            repeat_list: self.repeat_context(),
            repeat_song: self.repeat_track(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::state::{
        provider::{IsProvider, Provider},
        similar::tests::{playing, song},
        tracks::IDENTIFIER_DELIMITER,
    };

    #[test]
    fn says_nothing_while_the_music_is_elsewhere() {
        let mut state = playing(&["a", "b"]);
        state.set_active(false);
        assert_eq!(state.on_here(), None);
        state.set_active(true);
        assert_eq!(state.on_here().unwrap().song, song("a"));
    }

    #[test]
    fn gives_what_comes_up_without_the_hidden_rows() {
        let mut state = playing(&["a", "b", "c"]);
        state.set_active(true);
        let on = state.on_here().unwrap();
        assert_eq!(on.coming_up, [song("b"), song("c")]);
        assert!(!on.shuffle && !on.repeat_list && !on.repeat_song);

        // Repeated, the list is shown to its end and once round, not eighty songs of it.
        state.handle_set_repeat_context(true).unwrap();
        assert!(state.next_tracks().iter().any(|track| track.uid.starts_with(IDENTIFIER_DELIMITER)));
        let on = state.on_here().unwrap();
        assert!(on.repeat_list);
        assert_eq!(on.coming_up, ["b", "c", "a", "b", "c"].map(song));
    }

    #[test]
    fn a_queued_song_doesnt_keep_the_list_from_being_repeated() {
        let mut state = playing(&["a", "b"]);
        state.set_active(true);
        let queued = "x".to_string();
        state.set_upcoming(&[song("b")], &[song(&queued), song("b")]);
        state.next_track().unwrap();
        assert_eq!(state.on_here().unwrap().song, song("x"));
        // It isn't in the list, so what follows it is added to rather than worked out anew.
        state.handle_set_repeat_context(true).unwrap();
        let on = state.on_here().unwrap();
        assert!(on.repeat_list);
        assert_eq!(on.coming_up, ["b", "a", "b"].map(song));
        state.handle_set_repeat_context(false).unwrap();
        let on = state.on_here().unwrap();
        assert!(!on.repeat_list);
        assert_eq!(on.coming_up, [song("b")]);
        assert_eq!(state.next_tracks().len(), 1);
    }

    #[test]
    fn turning_shuffle_off_during_a_queued_song_puts_the_list_back_in_order() {
        let mut state = playing(&["a", "b", "c", "d", "e"]);
        state.set_active(true);
        state.set_upcoming(&[], &[song("x"), song("y")]);
        state.next_track().unwrap();
        for _ in 0..2 {
            state.handle_shuffle(true).unwrap();
            let on = state.on_here().unwrap();
            assert!(on.shuffle);
            assert_eq!(on.song, song("x"));
            state.handle_shuffle(false).unwrap();
            let on = state.on_here().unwrap();
            assert!(!on.shuffle);
            assert_eq!(on.song, song("x"));
            assert_eq!(on.coming_up, ["y", "b", "c", "d", "e"].map(song));
        }
    }

    #[test]
    fn a_queued_song_of_the_same_list_doesnt_move_the_place_in_it() {
        let queue_d = || {
            let mut state = playing(&["a", "b", "c", "d", "e"]);
            state.set_active(true);
            let mut queued = state.next_tracks()[2].clone();
            queued.uid = "q0".to_string();
            queued.set_provider(Provider::Queue);
            state.player_mut().next_tracks.insert(0, queued);
            state.next_track().unwrap();
            assert_eq!(state.on_here().unwrap().song, song("d"));
            state
        };
        let mut state = queue_d();
        state.handle_set_repeat_context(true).unwrap();
        assert_eq!(state.on_here().unwrap().coming_up[..4], ["b", "c", "d", "e"].map(song));
        let mut state = queue_d();
        state.handle_shuffle(true).unwrap();
        state.handle_shuffle(false).unwrap();
        assert_eq!(state.on_here().unwrap().coming_up, ["b", "c", "d", "e"].map(song));
    }

    #[test]
    fn repeat_asked_for_twice_leaves_what_was_moved_by_hand() {
        let mut state = playing(&["a", "b", "c"]);
        state.set_active(true);
        state.set_upcoming(&[song("b"), song("c")], &[song("c"), song("b")]);
        state.handle_set_repeat_context(false).unwrap();
        assert_eq!(state.on_here().unwrap().coming_up, ["c", "b"].map(song));
    }

    #[test]
    fn a_song_is_skipped_to_by_which_of_them_it_is() {
        let mut state = playing(&["a", "b", "c", "b", "d"]);
        assert!(!state.next_track_to(&song("b"), 2).unwrap());
        assert_eq!(state.player().track.uri, song("a"));
        assert!(state.next_track_to(&song("b"), 1).unwrap());
        assert_eq!(state.player().track.uri, song("b"));
        let coming_up: Vec<&str> = state.next_tracks().iter().map(|track| track.uri.as_str()).collect();
        assert_eq!(coming_up, [song("d")]);
        // The songs passed over are the ones the previous button goes back through.
        assert_eq!(state.prev_tracks().last().unwrap().uri, song("c"));
    }
}
