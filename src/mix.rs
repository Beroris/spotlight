//! A mix: several playlists, artists or albums shuffled together into one list.
//!
//! Spotify's own "mixes" are lists it makes. This is simpler: the songs of every list in the
//! mix, each once, in a random order, played as one plain list of songs.

use std::collections::HashSet;

use rand::seq::SliceRandom;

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

/// The songs of every list, each once, shuffled. `first`, the song playing, stays at the top,
/// so the mix carries on from it.
pub fn deal(sources: &[MixSource], first: Option<&FullTrack>) -> Vec<FullTrack> {
    let mut seen = HashSet::new();
    if let Some(first) = first {
        seen.insert(first.uri.clone());
    }
    let mut songs: Vec<FullTrack> = sources
        .iter()
        .flat_map(|source| source.songs.iter())
        // Local files and songs Spotify has taken down can't be played from a list of songs.
        .filter(|song| song.uri.starts_with("spotify:track:"))
        .filter(|song| seen.insert(song.uri.clone()))
        .cloned()
        .collect();
    songs.shuffle(&mut rand::thread_rng());
    let room = MAX_MIX_SONGS - usize::from(first.is_some());
    songs.truncate(room);
    if let Some(first) = first {
        songs.insert(0, first.clone());
    }
    songs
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
