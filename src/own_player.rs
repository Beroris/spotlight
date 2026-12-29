//! Follows what this computer's own player has on: the song, what comes up, shuffle and repeat.
//!
//! Spotlight used to ask Spotify's web service for these every few seconds, also while its own
//! player had the music. The answer was that player's own news, late, and each ask counted
//! towards the number of requests Spotify allows in a day. The player now says it itself, so
//! nothing is asked while it has the music, and Next up is right while Spotify has us wait.

use super::*;
use librespot_connect::OnHere;

/// What the player has on, until the window shows it.
pub struct News {
    on: OnHere,
    /// The song playing, with its details.
    song: Option<FullTrack>,
    /// The songs coming up, with theirs.
    coming_up: Vec<FullTrack>,
    since: Instant,
}

/// How soon news that couldn't be shown yet is tried again.
const TRY_AGAIN: Duration = Duration::from_millis(300);
/// How long the player bar may show another song than the player has on. For a moment the bar is
/// ahead, as when Next was pressed. Longer, and the player didn't do what was pressed.
const BAR_MAY_BE_AHEAD: Duration = Duration::from_secs(4);
/// Songs that couldn't be looked up, as without a network, are looked up again after this.
const LOOK_UP_AGAIN: Duration = Duration::from_secs(10);
/// Even so Spotify is asked this often what plays, in case word of another device taking over
/// went missing.
const ASK_ANYWAY: Duration = Duration::from_secs(10 * 60);

/// Whether this computer's player has the music and says itself what it has on, so that Spotify
/// needn't be asked.
pub fn speaks_for_itself(guard: &AppState) -> bool {
    guard.local_is_active()
        && guard.playback_engine.as_ref().is_some_and(|engine| engine.on_here().borrow().is_some())
        && (guard.local_playing || guard.playback_reported_at.is_some_and(|at| at.elapsed() < ASK_ANYWAY))
}

/// Shows what the player has on whenever that changes, until it is replaced by another.
pub async fn follow(
    mut on_here: tokio::sync::watch::Receiver<Option<OnHere>>,
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    engine_generation: u64,
) {
    loop {
        let on = on_here.borrow_and_update().clone();
        let since = Instant::now();
        let mut again_in = None;
        match on {
            Some(on) => {
                let (song, coming_up, all_known) = tokio::select! {
                    details = with_details(&state, &on.song, &on.coming_up) => details,
                    // Something else is on by now, so this isn't news any more.
                    changed = on_here.changed() => match changed {
                        Ok(()) => continue,
                        Err(_) => return,
                    },
                };
                if !all_known {
                    again_in = Some(LOOK_UP_AGAIN);
                }
                let covers = coming_up.clone();
                {
                    let mut guard = state.lock().unwrap();
                    if guard.playback_engine_generation != engine_generation {
                        return;
                    }
                    guard.own_player_news = Some(News { on, song, coming_up, since });
                }
                show_on_event_loop(&ui_weak, &state);
                tokio::spawn(fetch_covers(covers, ui_weak.clone(), Arc::clone(&state)));
            }
            None => state.lock().unwrap().own_player_news = None,
        }
        // Until the player has something new on, or the news could be shown.
        let looked_up = Instant::now();
        loop {
            let waiting = {
                let guard = state.lock().unwrap();
                if guard.playback_engine_generation != engine_generation {
                    return;
                }
                guard.own_player_news.is_some()
            };
            let wait = match again_in {
                Some(again) if looked_up.elapsed() >= again => break,
                _ if waiting => TRY_AGAIN,
                Some(again) => again.saturating_sub(looked_up.elapsed()),
                None => Duration::from_secs(3_600),
            };
            match tokio::time::timeout(wait, on_here.changed()).await {
                Ok(Ok(())) => break,
                // The player is gone.
                Ok(Err(_)) => return,
                Err(_) if waiting => show_on_event_loop(&ui_weak, &state),
                Err(_) => {}
            }
        }
    }
}

fn show_on_event_loop(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>) {
    let (ui_weak, state) = (ui_weak.clone(), Arc::clone(state));
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            show(&ui, &state);
        }
    });
}

/// The song and the ones coming up with their names, artists and covers, and whether all could
/// be found. Songs come up in the player's order: when one can't be found for now the rows end
/// before it, so that every row stays the player's row.
pub async fn with_details(state: &Arc<StateMutex<AppState>>, song: &String, coming_up: &[String]) -> (Option<FullTrack>, Vec<FullTrack>, bool) {
    let coming_up = &coming_up[..coming_up.len().min(MAX_LOCAL_QUEUE_TRACKS)];
    let (mut known, session) = {
        let guard = state.lock().unwrap();
        let wanted = coming_up.iter().chain([song]).map(String::as_str).collect::<HashSet<_>>();
        (known_songs(&guard, &wanted), guard.playback_engine.as_ref().map(|engine| engine.session()))
    };
    let mut asked = HashSet::new();
    let missing = coming_up
        .iter()
        .chain([song])
        .filter(|uri| uri.starts_with("spotify:track:") && !known.contains_key(*uri) && asked.insert(uri.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    let mut answered = true;
    if let Some(session) = session.filter(|_| !missing.is_empty()) {
        let (found, all_answered) = home::look_up_songs(&session, &missing).await;
        answered = all_answered;
        known.extend(found.into_iter().map(|track| (track.uri.clone(), track)));
    }
    let details = |uri: &String| known.get(uri).cloned().or_else(|| (answered || !uri.starts_with("spotify:track:")).then(|| stand_in(uri)));
    let rows = coming_up.iter().map_while(details).collect::<Vec<_>>();
    let all_known = rows.len() == coming_up.len();
    (known.get(song).cloned(), rows, all_known)
}

/// The songs among `wanted` that a list or Next up already has in full. One that came with
/// Spotify's id for its album is preferred, as its album's page opens by that.
fn known_songs(guard: &AppState, wanted: &HashSet<&str>) -> HashMap<String, FullTrack> {
    let mut found: HashMap<String, FullTrack> = HashMap::new();
    let songs = guard
        .now_playing
        .iter()
        .chain(guard.spotify_queue_tracks.iter().flatten())
        .chain(&guard.queue_override_tracks)
        .chain(guard.played_whole.iter().flat_map(|(_, songs)| songs))
        .chain(guard.playlist_track_cache.values().flatten());
    for track in songs {
        if !wanted.contains(track.uri.as_str()) || track.duration_ms <= 0 || track.album.name.is_empty() || track.album.images.is_empty() {
            continue;
        }
        let better = found.get(&track.uri).is_none_or(|had| had.album.id.is_none() && track.album.id.is_some());
        if better {
            found.insert(track.uri.clone(), track.clone());
        }
    }
    found
}

/// A row for something that comes up but is no song Spotify has details of: a podcast, a file
/// of the listener's own, or a song that was taken down.
pub fn stand_in(uri: &str) -> FullTrack {
    let (name, artist) = match uri.split(':').collect::<Vec<_>>()[..] {
        ["spotify", "episode", ..] => ("Podcast episode".to_string(), String::new()),
        // spotify:local:artist:album:title:seconds
        ["spotify", "local", artist, _, title, ..] => {
            let words = |part: &str| urlencoding::decode(&part.replace('+', " ")).map(|words| words.into_owned()).unwrap_or_else(|_| part.to_string());
            (words(title), words(artist))
        }
        _ => ("Unavailable song".to_string(), String::new()),
    };
    FullTrack {
        name,
        uri: uri.to_string(),
        artists: if artist.is_empty() { Vec::new() } else { vec![models::Artist { id: None, name: artist }] },
        ..Default::default()
    }
}

/// Brings in the covers of the first rows, then paints them.
pub async fn fetch_covers(tracks: Vec<FullTrack>, ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>) {
    if warm_album_art(tracks.iter().take(QUEUE_ARTWORK_WARM_LIMIT)).await {
        repaint_queue_on_event_loop(ui_weak, state);
    }
}

/// What to do with the news as the window stands.
#[derive(Debug, PartialEq)]
enum Now {
    Show,
    /// The window is ahead of the player for a moment, or it is being changed by hand.
    Wait,
    /// The bar shows a song the player never went on to: it goes back to the player's.
    CorrectTheBar,
    /// The song in the bar isn't the player's any more, and waits for play.
    Drop,
}

/// How the window stands against news of `song`, `age` old.
struct Window<'a> {
    parked: bool,
    active: bool,
    bar_song: Option<&'a str>,
    asked_for: Option<&'a str>,
    just_edited: bool,
    modes_differ: bool,
    /// The player says it can't play its song yet, so it is on it, and the bar isn't ahead.
    held_up: bool,
}

fn what_to_do(window: &Window, song: &str, age: Duration) -> Now {
    if window.parked {
        return Now::Drop;
    }
    // The player says it became the active device by another way, a moment later.
    if !window.active || window.just_edited || window.modes_differ {
        return Now::Wait;
    }
    let bar_is_ahead = window.asked_for.is_some_and(|asked| asked != song) || window.bar_song != Some(song);
    match (bar_is_ahead, window.held_up || age >= BAR_MAY_BE_AHEAD) {
        (false, _) => Now::Show,
        (true, false) => Now::Wait,
        (true, true) => Now::CorrectTheBar,
    }
}

/// Shows the news there is, if the window is ready for it. On the UI thread.
pub fn show(ui: &AppWindow, state: &Arc<StateMutex<AppState>>) {
    let (news, correct_the_bar) = {
        let mut guard = state.lock().unwrap();
        let Some(news) = guard.own_player_news.as_ref() else { return };
        let window = Window {
            parked: guard.parked.is_some(),
            active: guard.local_is_active(),
            bar_song: guard.current_track_uri.as_deref(),
            asked_for: guard.optimistic_track_uri.as_deref(),
            // The change is on its way to the player, whose next news has it.
            just_edited: guard.queue_edited_at.is_some_and(|at| at.elapsed() < Duration::from_millis(if at > news.since { 1_000 } else { 300 })),
            modes_differ: guard.optimistic_shuffle_enabled.is_some_and(|wanted| wanted != news.on.shuffle)
                && guard.optimistic_shuffle_until.is_some_and(|until| Instant::now() < until)
                || guard.optimistic_repeat_mode.as_deref().is_some_and(|wanted| wanted != repeat_mode(&news.on))
                    && guard.optimistic_repeat_until.is_some_and(|until| Instant::now() < until),
            held_up: guard.held_up.as_ref().is_some_and(|held| held.song == news.on.song),
        };
        match what_to_do(&window, &news.on.song, news.since.elapsed()) {
            Now::Wait => return,
            Now::Drop => {
                guard.own_player_news = None;
                return;
            }
            Now::Show => (guard.own_player_news.take(), false),
            Now::CorrectTheBar => (guard.own_player_news.take(), true),
        }
    };
    let Some(News { on, song, coming_up, .. }) = news else { return };
    if let Some(song) = song.as_ref().filter(|_| correct_the_bar) {
        file_log(&format!("The player has \"{}\" on, so the player bar goes back to it", song.name));
        let (playing, on_its_way) = {
            let guard = state.lock().unwrap();
            let on_its_way = guard.held_up.as_ref().is_some_and(|held| held.tries_again);
            (guard.local_playing || on_its_way, on_its_way)
        };
        set_now_playing_from_track(ui, state, song, NowPlayingUpdate::Authoritative);
        ui.set_is_playing(playing);
        let mut guard = state.lock().unwrap();
        // The player went on with its song meanwhile.
        let at = guard.own_player_clock.as_ref().filter(|(uri, _)| *uri == on.song).map_or(0, |(_, clock)| clock.displayed_progress_ms());
        let at = at.min(song.duration_ms);
        guard.playback_clock.sync(at, song.duration_ms, playing);
        if on_its_way {
            guard.stand_still(true);
        }
        drop(guard);
        show_progress(ui, at);
    }
    let session = {
        let mut guard = state.lock().unwrap();
        // Another list than the one shown started in the player, from a phone say.
        if on.list.starts_with("spotify:playlist:") && guard.active_queue_playlist_uri != on.list {
            guard.active_queue_playlist_uri = on.list.clone();
            guard.played_whole = None;
        }
        // The player's own details of a song come without its album's id.
        let better = song.filter(|song| {
            song.album.id.is_some() && guard.now_playing.as_ref().is_some_and(|now| now.uri == song.uri && now.album.id.is_none())
        });
        if let Some(song) = better {
            ui.set_track_release_date(song.album.release_date.clone().unwrap_or_default().into());
            guard.now_playing = Some(song);
        }
        guard.queue_override_active = false;
        guard.queue_override_tracks.clear();
        guard.queue_edit = guard.queue_edit.take().and_then(|edit| edit.followed_to(&track_uris(&coming_up)));
        guard.rows_from_own_player = true;
        guard.spotify_queue_current_uri = Some(on.song.clone());
        guard.spotify_queue_tracks = Some(coming_up);
        guard.last_spotify_queue_refresh = Some(Instant::now());
        guard.optimistic_shuffle_enabled = None;
        guard.optimistic_shuffle_until = None;
        guard.optimistic_repeat_mode = None;
        guard.optimistic_repeat_until = None;
        guard.session
    };
    remember_last_track_uri(state, session, &on.song);
    if on.list.starts_with("spotify:playlist:") {
        remember_last_playlist_uri(state, session, &on.list);
    }
    ui.set_shuffle_enabled(on.shuffle);
    ui.set_repeat_mode(repeat_mode(&on).into());
    show_playing_from(ui, &state.lock().unwrap());
    repaint_queue(ui, state);
    now_playing_changed(ui, state);
}

fn repeat_mode(on: &OnHere) -> &'static str {
    elsewhere::repeat_in_words(on.repeat_song, on.repeat_list)
}

/// Which of the rows with the same song the one at `index` is, counted from 0.
pub fn which_of_them(rows: &[FullTrack], index: usize) -> usize {
    rows[..index].iter().filter(|row| row.uri == rows[index].uri).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOMENT: Duration = Duration::from_millis(100);

    fn window(bar_song: &str) -> Window<'_> {
        Window { parked: false, active: true, bar_song: Some(bar_song), asked_for: None, just_edited: false, modes_differ: false, held_up: false }
    }

    #[test]
    fn news_waits_for_the_window_to_be_ready() {
        assert_eq!(what_to_do(&window("a"), "a", MOMENT), Now::Show);
        assert_eq!(what_to_do(&Window { active: false, ..window("a") }, "a", MOMENT), Now::Wait);
        assert_eq!(what_to_do(&Window { just_edited: true, ..window("a") }, "a", MOMENT), Now::Wait);
        // Shuffle was pressed, and the player says what it had before.
        assert_eq!(what_to_do(&Window { modes_differ: true, ..window("a") }, "a", MOMENT), Now::Wait);
        // Next was pressed: the bar shows the next song before the player is on it.
        assert_eq!(what_to_do(&Window { asked_for: Some("b"), ..window("b") }, "a", MOMENT), Now::Wait);
    }

    #[test]
    fn a_bar_the_player_never_followed_goes_back() {
        assert_eq!(what_to_do(&window("b"), "a", BAR_MAY_BE_AHEAD), Now::CorrectTheBar);
        // Not while the bar holds a song that was left, or the player isn't the one with the music.
        assert_eq!(what_to_do(&Window { parked: true, ..window("b") }, "a", BAR_MAY_BE_AHEAD), Now::Drop);
        assert_eq!(what_to_do(&Window { active: false, ..window("b") }, "a", BAR_MAY_BE_AHEAD), Now::Wait);
        // The player went on to a song Spotify won't hand over, so no word of it playing comes.
        assert_eq!(what_to_do(&Window { held_up: true, ..window("b") }, "a", MOMENT), Now::CorrectTheBar);
    }

    #[test]
    fn a_row_is_told_apart_from_others_with_its_song() {
        let rows = ["a", "b", "a", "a"].map(|uri| FullTrack { uri: uri.into(), ..Default::default() });
        assert_eq!([0, 1, 2, 3].map(|index| which_of_them(&rows, index)), [0, 0, 1, 2]);
    }

    #[test]
    fn what_is_no_song_still_gets_a_row() {
        let file = stand_in("spotify:local:Some+Band:An+Album:A%20Song:201");
        assert_eq!((file.name.as_str(), file.artists[0].name.as_str()), ("A Song", "Some Band"));
        assert_eq!(stand_in("spotify:episode:1234").name, "Podcast episode");
    }

    #[test]
    fn the_song_on_repeat_comes_before_the_list() {
        let on = |repeat_song, repeat_list| OnHere { repeat_song, repeat_list, ..Default::default() };
        assert_eq!([on(true, true), on(false, true), on(false, false)].map(|on| repeat_mode(&on)), ["track", "context", "off"]);
    }
}
