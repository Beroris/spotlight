//! A mix: several playlists, artists or albums shuffled together into one list.
//!
//! Spotify's own "mixes" are lists it makes. This is simpler: the songs of every list in the
//! mix, each once, in a random order, played as one plain list of songs. The order of the
//! lists counts: the higher a list is, the more of its songs come up.

use std::collections::HashSet;

use rand::{seq::SliceRandom, Rng};

use crate::models::FullTrack;

/// What the list playing is called while a mix plays. Its songs are kept in the song cache
/// under this name, like any other list's.
pub const MIX_URI: &str = "spotlight:mix";

/// The most songs a mix hands the player. More than two days of music, and a list much longer
/// than that is slow to send to another device.
pub const MAX_MIX_SONGS: usize = 1_000;

/// One list in the mix.
#[derive(Clone, Debug, PartialEq)]
pub struct MixSource {
    /// Tells lists apart: a playlist's or card's link, or a page's kind and title.
    pub key: String,
    pub title: String,
    pub songs: Vec<FullTrack>,
}

impl MixSource {
    pub fn has_song(&self, uri: &str) -> bool {
        self.songs.iter().any(|song| song.uri == uri)
    }
}

/// How much of the mix the list at `place` gets, of `count` lists: each has one part more than
/// the list below it. Two lists share the mix 67% to 33%, three 50%, 33% and 17%, four 40%,
/// 30%, 20% and 10%.
pub fn share(place: usize, count: usize) -> f64 {
    if place >= count {
        return 0.0;
    }
    (count - place) as f64 / (count * (count + 1) / 2) as f64
}

/// The songs of every list, each once, shuffled so that a list higher up comes round more
/// often: any stretch of the mix holds each list's `share` of songs, give or take a couple,
/// for as long as the list has songs left. Once one runs out, the others carry on in step with
/// each other. A song in several lists counts as the highest one's. `first`, the song playing,
/// stays at the top, so the mix carries on from it.
pub fn deal(sources: &[MixSource], first: Option<&FullTrack>) -> Vec<FullTrack> {
    let mut rng = rand::thread_rng();
    let mut seen = HashSet::new();
    if let Some(first) = first {
        seen.insert(first.uri.clone());
    }
    // A list with half the mix has a turn in every two places, one with a sixth a turn in
    // every six. Each of its songs, in a shuffled order, falls somewhere within its own turn:
    // at random, so the lists don't come round in a pattern.
    let mut songs: Vec<(f64, &FullTrack)> = Vec::new();
    for (place, source) in sources.iter().enumerate() {
        let mut own: Vec<&FullTrack> = source
            .songs
            .iter()
            // Local files and songs Spotify has taken down can't be played from a list of songs.
            .filter(|song| song.uri.starts_with("spotify:track:"))
            .filter(|song| seen.insert(song.uri.clone()))
            .collect();
        own.shuffle(&mut rng);
        let share = share(place, sources.len());
        songs.extend(own.into_iter().enumerate().map(|(turn, song)| ((turn as f64 + rng.gen::<f64>()) / share, song)));
    }
    songs.sort_by(|a, b| a.0.total_cmp(&b.0));
    // Cut after the order is made, so a mix too long to play whole keeps its shares too.
    let room = MAX_MIX_SONGS - usize::from(first.is_some());
    first.into_iter().chain(songs.into_iter().take(room).map(|(_, song)| song)).cloned().collect()
}

/// Moves the list at `from` to `to`, which changes how much of the mix each list gets.
/// Returns whether anything moved.
pub fn reorder(mix: &mut Vec<MixSource>, from: usize, to: usize) -> bool {
    if from == to || from >= mix.len() || to >= mix.len() {
        return false;
    }
    let source = mix.remove(from);
    mix.insert(to, source);
    true
}

/// The mix after `source` is added to it or, if it's already in, taken out.
/// While no mix plays, a new one starts from `playing`, the list the music came from, when
/// the song playing is one of its songs. Returns whether `source` is in the mix now.
pub fn toggle(mix: &mut Vec<MixSource>, mixing: bool, playing: Option<&MixSource>, song_playing: Option<&str>, source: MixSource) -> bool {
    if !mixing {
        mix.clear();
        let seed = playing
            .filter(|playing| playing.key != source.key)
            .filter(|playing| song_playing.is_some_and(|uri| playing.has_song(uri)));
        if let Some(seed) = seed {
            mix.push(seed.clone());
        }
    } else if let Some(at) = mix.iter().position(|kept| kept.key == source.key) {
        mix.remove(at);
        return false;
    }
    mix.push(source);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> FullTrack {
        FullTrack { uri: format!("spotify:track:{id}"), name: id.to_string(), ..Default::default() }
    }

    fn source(key: &str, ids: &[&str]) -> MixSource {
        MixSource { key: key.to_string(), title: key.to_string(), songs: ids.iter().map(|id| song(id)).collect() }
    }

    #[test]
    fn deal_takes_each_song_once_from_every_list() {
        let dealt = deal(&[source("a", &["1", "2", "3"]), source("b", &["3", "4"])], None);
        let mut uris: Vec<_> = dealt.iter().map(|song| song.uri.as_str()).collect();
        uris.sort();
        assert_eq!(uris, ["spotify:track:1", "spotify:track:2", "spotify:track:3", "spotify:track:4"]);
    }

    #[test]
    fn deal_keeps_the_song_playing_first_and_only_once() {
        let playing = song("2");
        let dealt = deal(&[source("a", &["1", "2", "3"]), source("b", &["4"])], Some(&playing));
        assert_eq!(dealt[0].uri, "spotify:track:2");
        assert_eq!(dealt.len(), 4);
        assert_eq!(dealt.iter().filter(|song| song.uri == "spotify:track:2").count(), 1);
    }

    #[test]
    fn deal_leaves_out_what_a_list_of_songs_cant_play() {
        let mut local = song("x");
        local.uri = "spotify:local:a:b:c:1".into();
        let mut list = source("a", &["1"]);
        list.songs.push(local);
        assert_eq!(deal(&[list], None).len(), 1);
    }

    #[test]
    fn deal_stops_at_the_limit() {
        let ids: Vec<String> = (0..MAX_MIX_SONGS + 50).map(|n| n.to_string()).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let playing = song("playing");
        assert_eq!(deal(&[source("a", &ids)], Some(&playing)).len(), MAX_MIX_SONGS);
        assert_eq!(deal(&[source("a", &ids)], None).len(), MAX_MIX_SONGS);
    }

    /// A list of `count` songs, named after the list so each can be told by its name.
    fn list_of(key: &str, count: usize) -> MixSource {
        let ids: Vec<String> = (0..count).map(|n| format!("{key}{n}")).collect();
        source(key, &ids.iter().map(String::as_str).collect::<Vec<_>>())
    }

    /// How many of `songs` are from the list `key`.
    fn from_list(songs: &[FullTrack], key: &str) -> usize {
        songs.iter().filter(|song| song.name.starts_with(key)).count()
    }

    #[test]
    fn the_shares_fall_by_one_part_a_place() {
        assert_eq!(share(0, 1), 1.0);
        assert_eq!([share(0, 2), share(1, 2)], [2.0 / 3.0, 1.0 / 3.0]);
        assert_eq!([share(0, 3), share(1, 3), share(2, 3)], [0.5, 1.0 / 3.0, 1.0 / 6.0]);
        assert_eq!([share(0, 4), share(3, 4), share(4, 4)], [0.4, 0.1, 0.0]);
    }

    #[test]
    fn a_list_higher_up_gets_more_of_every_stretch() {
        let lists = [list_of("a", 120), list_of("b", 120), list_of("c", 120)];
        for _ in 0..50 {
            let dealt = deal(&lists, None);
            assert_eq!(dealt.len(), 360);
            // The top list has half the songs until its last one, the 240th or so.
            for upto in 1..=230 {
                for (place, key) in ["a", "b", "c"].into_iter().enumerate() {
                    let share = share(place, 3);
                    let off = from_list(&dealt[..upto], key) as f64 - upto as f64 * share;
                    assert!(off.abs() < 1.0 + 3.0 * share, "{key} is {off} songs off its share of the first {upto}");
                }
            }
        }
    }

    #[test]
    fn two_lists_share_two_to_one() {
        let dealt = deal(&[list_of("a", 90), list_of("b", 90)], None);
        let top = from_list(&dealt[..60], "a");
        assert!((38..=42).contains(&top), "{top} of the first 60");
    }

    #[test]
    fn a_short_list_on_top_plays_out_early_and_the_rest_follows() {
        let lists = [list_of("a", 4), list_of("b", 40)];
        for _ in 0..50 {
            let dealt = deal(&lists, None);
            assert_eq!(dealt.len(), 44);
            // Two songs in three are the top list's while it lasts: its four are in the first six.
            assert_eq!(from_list(&dealt[..6], "a"), 4);
        }
    }

    #[test]
    fn a_song_in_two_lists_counts_as_the_higher_ones() {
        let mut lower = list_of("b", 30);
        lower.songs.extend(list_of("a", 30).songs);
        let dealt = deal(&[list_of("a", 30), lower], None);
        assert_eq!(dealt.len(), 60);
        // Shared two to one, as if the lower list had only its own thirty.
        let top = from_list(&dealt[..30], "a");
        assert!((18..=22).contains(&top), "{top} of the first 30");
    }

    #[test]
    fn a_mix_cut_at_the_limit_keeps_its_shares() {
        let dealt = deal(&[list_of("a", 900), list_of("b", 900), list_of("c", 900)], None);
        assert_eq!(dealt.len(), MAX_MIX_SONGS);
        let counts = ["a", "b", "c"].map(|key| from_list(&dealt, key));
        assert!(counts[0].abs_diff(500) <= 3 && counts[1].abs_diff(333) <= 3 && counts[2].abs_diff(167) <= 3, "{counts:?}");
    }

    #[test]
    fn a_list_moves_to_where_it_is_put() {
        let mut mix = vec![source("a", &["1"]), source("b", &["2"]), source("c", &["3"])];
        assert!(reorder(&mut mix, 2, 0));
        assert_eq!(mix.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["c", "a", "b"]);
        assert!(reorder(&mut mix, 0, 1));
        assert_eq!(mix.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["a", "c", "b"]);
    }

    #[test]
    fn a_move_to_nowhere_changes_nothing() {
        let mut mix = vec![source("a", &["1"]), source("b", &["2"])];
        assert!(!reorder(&mut mix, 1, 1));
        assert!(!reorder(&mut mix, 0, 2));
        assert!(!reorder(&mut mix, 5, 0));
        assert_eq!(mix.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    }

    #[test]
    fn a_new_mix_starts_from_the_list_playing() {
        let mut mix = Vec::new();
        let playing = source("a", &["1"]);
        assert!(toggle(&mut mix, false, Some(&playing), Some("spotify:track:1"), source("b", &["2"])));
        assert_eq!(mix.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    }

    #[test]
    fn a_new_mix_leaves_out_a_list_the_song_playing_isnt_from() {
        let mut mix = Vec::new();
        let playing = source("a", &["1"]);
        toggle(&mut mix, false, Some(&playing), Some("spotify:track:9"), source("b", &["2"]));
        assert_eq!(mix.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn adding_the_list_playing_makes_a_mix_of_one() {
        let mut mix = Vec::new();
        let playing = source("a", &["1"]);
        toggle(&mut mix, false, Some(&playing), Some("spotify:track:1"), source("a", &["1"]));
        assert_eq!(mix.len(), 1);
    }

    #[test]
    fn a_list_already_in_the_mix_comes_out() {
        let mut mix = vec![source("a", &["1"]), source("b", &["2"])];
        assert!(!toggle(&mut mix, true, None, None, source("a", &["1"])));
        assert_eq!(mix.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn a_mix_no_longer_playing_starts_again() {
        let mut mix = vec![source("a", &["1"]), source("b", &["2"])];
        toggle(&mut mix, false, None, None, source("a", &["1"]));
        assert_eq!(mix.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["a"]);
    }
}
