//! Hearts, which are songs in Liked Songs: the ones pressed here that Spotify hasn't answered
//! yet, and those pressed on the account's other devices.

use super::*;
use librespot_connect::Heart;
use std::collections::{hash_map::Entry, VecDeque};
use tokio::sync::oneshot;

/// The hearts pressed here that Spotify hasn't answered yet, by song.
///
/// Those for one song are asked of Spotify one after the other, so that it ends up as the last of
/// them says. Spotify tells every device of a press, the one it was made on too. While one waits,
/// that can be word of the press before it, which would turn the heart back for a moment.
#[derive(Default)]
pub struct Presses(HashMap<String, Press>);

struct Press {
    /// What each of them asks for. The first is with Spotify, the others wait their turn.
    asked: VecDeque<bool>,
    /// Whether Spotify has told all devices of the one it is at.
    echoed: bool,
    /// What Spotify has, as far as it has said since the first of them.
    has: Option<bool>,
    /// What the heart was before them.
    before: bool,
    /// Ends with the last one's turn.
    last: oneshot::Receiver<()>,
}

/// A press's turn to be asked of Spotify, which lasts until this is dropped.
pub struct Turn {
    before: Option<oneshot::Receiver<()>>,
    _over: oneshot::Sender<()>,
}

impl Turn {
    /// Waits until the press before it, for the same song, has its answer.
    pub async fn comes(&mut self) {
        if let Some(before) = self.before.take() {
            // It says nothing: it is over when the other side is gone.
            let _ = before.await;
        }
    }
}

/// What came of a press.
#[derive(Debug, PartialEq, Eq)]
pub struct Answered {
    pub worked: bool,
    /// What the heart is, when no other press waits.
    pub now: Option<bool>,
    /// Whether that is Spotify's word, or only what it was before.
    known: bool,
}

impl Presses {
    pub fn pressed(&mut self, song: &str, liked: bool) -> Turn {
        let (over, last) = oneshot::channel();
        let before = match self.0.entry(song.to_string()) {
            Entry::Occupied(mut press) => {
                let press = press.get_mut();
                press.asked.push_back(liked);
                Some(std::mem::replace(&mut press.last, last))
            }
            Entry::Vacant(none) => {
                none.insert(Press { asked: [liked].into(), echoed: false, has: None, before: !liked, last });
                None
            }
        };
        Turn { before, _over: over }
    }

    /// What the heart was last pressed to, while that waits.
    pub fn waiting(&self, song: &str) -> Option<bool> {
        self.0.get(song)?.asked.back().copied()
    }

    /// What Spotify tells all devices. Returns whether to go by it now.
    fn told(&mut self, song: &str, liked: bool) -> bool {
        let Some(press) = self.0.get_mut(song) else { return true };
        press.has = Some(liked);
        press.echoed |= press.asked.front() == Some(&liked);
        false
    }

    /// The press Spotify was at has its answer, or none came. It worked all the same if Spotify
    /// told all devices of it. What it told after that was pressed on another device since.
    pub fn answered(&mut self, song: &str, worked: bool) -> Answered {
        let Some(press) = self.0.get_mut(song) else { return Answered { worked, now: None, known: false } };
        let liked = press.asked.pop_front();
        let echoed = std::mem::take(&mut press.echoed);
        if worked && !echoed {
            press.has = liked;
        }
        let (now, known) = (press.has.unwrap_or(press.before), press.has.is_some());
        let last = press.asked.is_empty();
        if last {
            self.0.remove(song);
        }
        Answered { worked: worked || echoed, now: last.then_some(now), known: last && known }
    }
}

/// Goes by what Spotify has once no press waits: another device can have been the last to press.
/// Comes after what the press itself changed. Returns the heart to show if nothing else is known.
pub fn settle(guard: &mut AppState, song: &str, answered: &Answered) -> Option<bool> {
    if let Some(liked) = answered.now.filter(|_| answered.known) {
        take(guard, song, liked);
    }
    answered.now
}

/// Keeps the hearts right while they are pressed on other devices, for as long as this player is
/// the one there is.
pub async fn follow(
    mut hearts: mpsc::UnboundedReceiver<Heart>,
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    engine_generation: u64,
) {
    while let Some(Heart { song, liked }) = hearts.recv().await {
        let state = Arc::clone(&state);
        // All of it where clicks are handled, so none goes by a row that has just moved.
        let _ = ui_weak.upgrade_in_event_loop(move |ui| {
            let list_changed = {
                let mut guard = state.lock().unwrap();
                // Another player tells of them now, or signed out and the player hasn't gone yet.
                if guard.playback_engine_generation != engine_generation || guard.token.is_none() {
                    return;
                }
                if !guard.heart_presses.told(&song, liked) {
                    return;
                }
                take(&mut guard, &song, liked)
            };
            show_heart(&ui, &state, &song, None);
            if list_changed {
                refresh_liked_songs(&ui, &state);
            }
        });
    }
}

/// Goes by what Spotify tells of a song. Returns whether Liked Songs changed with it: a song goes
/// from the list at once, and comes to it when it's the one playing, as its details are at hand.
/// Any other comes when the list is next fetched.
fn take(guard: &mut AppState, song: &str, liked: bool) -> bool {
    let listed = guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI).is_some_and(|songs| songs.iter().any(|known| known.uri == song))
        || guard.config.library_snapshot.liked_songs.iter().any(|known| known.uri == song);
    let details = guard.now_playing.clone().filter(|playing| liked && playing.uri == song);
    // Also what Spotify says of a press made here, which the list has by then.
    if listed == liked || (liked && details.is_none()) {
        note_liked(guard, song, liked);
        return false;
    }
    remember_liked(guard, song, details.as_ref());
    true
}

/// Liked Songs was just put in afresh, asked for at `asked_at`. A heart known to be off from before
/// that gives way to it, as word of a song liked elsewhere can be missed while asleep. One that went
/// off since is newer than the list.
pub fn list_came(guard: &mut AppState, asked_at: Instant) {
    let Some(songs) = guard.playlist_track_cache.get(LIKED_SONGS_PLAYLIST_URI) else { return };
    let off = songs.iter().map(|song| &song.uri).filter(|uri| guard.liked_answers.get(*uri).is_some_and(|(liked, _)| !liked)).cloned().collect::<Vec<_>>();
    for song in off {
        if guard.liked_answers[&song].1 < asked_at {
            guard.liked_answers.remove(&song);
        } else {
            take(guard, &song, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answer when it is the last one, and Spotify has it as `now`.
    fn settled(worked: bool, now: bool) -> Answered {
        Answered { worked, now: Some(now), known: true }
    }

    fn others_wait(worked: bool) -> Answered {
        Answered { worked, now: None, known: false }
    }

    #[test]
    fn word_of_the_press_before_doesnt_turn_the_heart_back() {
        let mut presses = Presses::default();
        assert!(presses.told("a", true), "nothing was pressed here");
        presses.pressed("a", true);
        presses.pressed("a", false);
        assert!(!presses.told("a", true));
        assert_eq!(presses.waiting("a"), Some(false));
        assert_eq!(presses.answered("a", true), others_wait(true));
        assert!(!presses.told("a", false) && presses.told("b", false));
        assert_eq!(presses.answered("a", true), settled(true, false));
        assert_eq!(presses.waiting("a"), None);
        assert!(presses.told("a", true), "pressed on another device since");
        // The word of the first comes only while Spotify is at the second.
        presses.pressed("a", true);
        presses.pressed("a", false);
        presses.answered("a", true);
        presses.told("a", true);
        assert_eq!(presses.answered("a", true), settled(true, false));
    }

    #[test]
    fn a_press_that_failed_goes_back_to_what_spotify_has() {
        let mut presses = Presses::default();
        let as_before = Answered { worked: false, now: Some(false), known: false };
        presses.pressed("a", true);
        assert_eq!(presses.answered("a", false), as_before);
        // On and off again with no network: the heart is off, as it was, not on.
        presses.pressed("a", true);
        presses.pressed("a", false);
        assert_eq!(presses.answered("a", false), others_wait(false));
        assert_eq!(presses.answered("a", false), as_before);
        // The first of the two went through.
        presses.pressed("a", true);
        presses.pressed("a", false);
        assert_eq!(presses.answered("a", true), others_wait(true));
        assert_eq!(presses.answered("a", false), settled(false, true));
        // Only its answer got lost, alone and with another after it that failed.
        presses.pressed("a", true);
        presses.told("a", true);
        assert_eq!(presses.answered("a", false), settled(true, true));
        presses.pressed("a", true);
        presses.told("a", true);
        presses.pressed("a", false);
        assert_eq!(presses.answered("a", false), others_wait(true));
        assert_eq!(presses.answered("a", false), settled(false, true));
        // The answer to a press from before a sign-out.
        assert_eq!(presses.answered("a", true), others_wait(true));
    }

    #[test]
    fn a_press_on_another_device_after_ours_counts() {
        let mut presses = Presses::default();
        presses.pressed("a", true);
        presses.told("a", true);
        presses.told("a", false);
        assert_eq!(presses.answered("a", true), settled(true, false));
    }

    #[tokio::test]
    async fn presses_for_one_song_take_turns() {
        let mut presses = Presses::default();
        let has_come = |turn: &mut Turn| turn.before.as_mut().is_none_or(|before| before.try_recv() != Err(oneshot::error::TryRecvError::Empty));
        let (mut first, mut second) = (presses.pressed("a", true), presses.pressed("a", false));
        let mut other = presses.pressed("b", true);
        assert!(has_come(&mut first) && has_come(&mut other) && !has_come(&mut second));
        presses.answered("a", true);
        drop(first);
        second.comes().await;
        let mut third = presses.pressed("a", true);
        assert!(!has_come(&mut third));
        // Signed out: what waits gives up, and holds nothing up after it.
        presses = Presses::default();
        assert!(has_come(&mut presses.pressed("a", true)));
        drop(second);
        third.comes().await;
    }

    #[test]
    fn a_heart_pressed_elsewhere_changes_liked_songs_too() {
        let song = |name: &str| FullTrack { uri: format!("spotify:track:{name}"), ..Default::default() };
        let mut state = AppState::new(AppConfig::default(), Vec::new());
        let listed = |state: &AppState| state.playlist_track_cache[LIKED_SONGS_PLAYLIST_URI].iter().map(|song| song.uri.clone()).collect::<Vec<_>>();
        state.playlist_track_cache.insert(LIKED_SONGS_PLAYLIST_URI.into(), vec![song("a"), song("b")]);
        state.config.library_snapshot.liked_songs_total = 2;
        assert!(take(&mut state, "spotify:track:a", false));
        assert_eq!((listed(&state), known_liked(&state, "spotify:track:a")), (vec!["spotify:track:b".to_string()], Some(false)));
        assert_eq!(state.config.library_snapshot.liked_songs_total, 1);
        // Told of again, as after a press made here.
        assert!(!take(&mut state, "spotify:track:a", false));
        assert_eq!(state.config.library_snapshot.liked_songs_total, 1);
        // Its details aren't known, so only its heart is.
        assert!(!take(&mut state, "spotify:track:a", true));
        assert_eq!((listed(&state).len(), known_liked(&state, "spotify:track:a")), (1, Some(true)));
        state.now_playing = Some(song("a"));
        assert!(take(&mut state, "spotify:track:a", true));
        assert_eq!(listed(&state), ["spotify:track:a", "spotify:track:b"]);
        assert!(!take(&mut state, "spotify:track:a", true));
        assert_eq!(state.config.library_snapshot.liked_songs_total, 2);
    }

    #[test]
    fn a_fresh_list_and_the_hearts_known_agree() {
        let song = |name: &str| FullTrack { uri: format!("spotify:track:{name}"), ..Default::default() };
        let mut state = AppState::new(AppConfig::default(), Vec::new());
        for name in ["liked while asleep", "not listed"] {
            note_liked(&mut state, &song(name).uri, false);
        }
        let asked_at = Instant::now();
        note_liked(&mut state, &song("taken out since").uri, false);
        note_liked(&mut state, &song("further down").uri, true);
        state.playlist_track_cache.insert(LIKED_SONGS_PLAYLIST_URI.into(), ["liked while asleep", "taken out since", "other"].map(song).into());
        state.config.library_snapshot.liked_songs_total = 9;
        list_came(&mut state, asked_at);
        let known = |name: &str| known_liked(&state, &song(name).uri);
        assert_eq!(["liked while asleep", "taken out since", "not listed", "further down"].map(known), [Some(true), Some(false), Some(false), Some(true)]);
        assert_eq!((state.playlist_track_cache[LIKED_SONGS_PLAYLIST_URI].len(), state.config.library_snapshot.liked_songs_total), (2, 8));
    }

    #[test]
    fn liked_songs_ends_up_as_spotify_has_it() {
        let song = |name: &str| FullTrack { uri: format!("spotify:track:{name}"), ..Default::default() };
        let mut state = AppState::new(AppConfig::default(), Vec::new());
        state.playlist_track_cache.insert(LIKED_SONGS_PLAYLIST_URI.into(), vec![song("b")]);
        state.config.library_snapshot.liked_songs_total = 1;
        // Liked here and taken out on a phone before Spotify's answer came.
        state.heart_presses.pressed("spotify:track:a", true);
        assert_eq!(known_liked(&state, "spotify:track:a"), Some(true));
        state.heart_presses.told("spotify:track:a", true);
        state.heart_presses.told("spotify:track:a", false);
        let answered = state.heart_presses.answered("spotify:track:a", true);
        remember_liked(&mut state, "spotify:track:a", Some(&song("a")));
        assert_eq!(settle(&mut state, "spotify:track:a", &answered), Some(false));
        assert_eq!(known_liked(&state, "spotify:track:a"), Some(false));
        assert_eq!((state.playlist_track_cache[LIKED_SONGS_PLAYLIST_URI].len(), state.config.library_snapshot.liked_songs_total), (1, 1));
        // One that failed says nothing of what Spotify has.
        state.heart_presses.pressed("spotify:track:c", true);
        let answered = state.heart_presses.answered("spotify:track:c", false);
        assert_eq!((settle(&mut state, "spotify:track:c", &answered), known_liked(&state, "spotify:track:c")), (Some(false), None));
    }
}
