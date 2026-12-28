//! Spotlight: keeping the songs coming up when the music moves here from another device.
//!
//! A playlist or album has an address Spotify can be asked for, and librespot does that. Songs
//! started as a plain list have none: they play under "spotify:web-api" (or "-" from Spotify's
//! own apps), which can't be looked up. That is how Spotlight starts most of its music, and
//! librespot then kept only the song playing, so the rest of the list was gone after every
//! switch of device. The songs are still handed over, in two places, and this reads both.

use crate::{
    core::{Error, SpotifyId, SpotifyUri},
    protocol::{
        context_track::ContextTrack,
        player::{PlayerState, ProvidedTrack},
        transfer_state::TransferState,
    },
    state::{
        ConnectState, SPOTIFY_MAX_NEXT_TRACKS_SIZE, SPOTIFY_MAX_PREV_TRACKS_SIZE, StateError,
        context::ContextType,
        metadata::{CUSTOM_INITIAL_TRACK, CUSTOM_SHUFFLE_SEED, Metadata},
        options::ShuffleState,
        provider::{IsProvider, Provider},
        tracks::{IDENTIFIER_DELIMITER, is_marker},
    },
};
use std::collections::{HashMap, HashSet};

/// The list another device was playing, as far as Spotify passes it on.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct HandedOver {
    /// The list's songs, in the order they play.
    pub tracks: Vec<ContextTrack>,
    /// Where the song playing is in `tracks`. `None` while a queued song plays.
    pub current: Option<usize>,
    /// Where in `tracks` the list carries on once the song playing ends.
    pub resume_at: usize,
    /// The queued songs coming up, soonest first.
    pub queued: Vec<Queued>,
    /// How the other device dealt the list, when it plays shuffled there and says so. Only a
    /// player like this one does.
    pub dealt: Option<ShuffleState>,
    /// Whether every song still to come is here. A device passes on the next
    /// `SPOTIFY_MAX_NEXT_TRACKS_SIZE`, so with fewer than that there are no more, unless some
    /// were just taken off by hand.
    pub whole: bool,
    /// Where it was read, for the log.
    pub read_from: &'static str,
}

/// A queued song coming up. It can have been moved down among the list's songs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Queued {
    /// How many of the list's songs play before it.
    pub after: usize,
    pub track: ContextTrack,
}

const THE_REPORT: &str = "what the other device reported";
const THE_HANDOVER: &str = "the handover";
const BOTH: &str = "the handover, with the songs played from what the other device reported";

impl HandedOver {
    /// The list to carry on with: what Spotify last reported of the device that had the music
    /// (`elsewhere`), or what the handover itself brings. The report also has the songs
    /// already played, so the previous button works, and more of the songs coming up. It is
    /// used when it is of the same song (`current_uri`) and the handover, the newer of the
    /// two, has the same songs coming up as far as it goes. When they differ the queue was
    /// changed just before the switch: the songs coming up are then the handover's, and only
    /// the songs played are the report's.
    pub fn of(
        transfer: &TransferState,
        elsewhere: Option<&PlayerState>,
        current_uri: &str,
    ) -> Option<Self> {
        let seen = Self::reported(elsewhere, current_uri);
        let told = Self::from_transfer(transfer);
        match (seen, told) {
            (Some(seen), Some(told)) => {
                // A handover with only the song in it says nothing about the rest.
                let agree = told.coming_up().is_empty() || seen.comes_up_as(&told);
                let dealt = seen.dealt.clone().or_else(|| told.dealt.clone());
                let list = if agree { seen } else { told.after_the_played_of(seen) };
                Some(Self { dealt, ..list })
            }
            (seen, told) => seen.or(told),
        }
    }

    /// What Spotify last reported of the device that had the music, if that's of the same song.
    pub fn reported(elsewhere: Option<&PlayerState>, current_uri: &str) -> Option<Self> {
        elsewhere
            .filter(|player| !current_uri.is_empty() && player.track.uri == current_uri)
            .and_then(Self::from_player)
    }

    /// Whether this says in what order the list goes on. A device still waiting for a playlist's
    /// songs reports the song playing and at most how they will be dealt.
    pub fn says_the_order(&self) -> bool {
        self.whole || !self.coming_up().is_empty()
    }

    /// The list a playlist's own songs are put in order by, once they are here.
    ///
    /// `waited_for` is the one kept from the same music being handed here a moment ago, still
    /// waiting for its songs: what this player reports by now is the song `playing` alone. The
    /// other device's report comes next, as the handover can hold a shuffled playlist as it's
    /// written, and the handover (`list`, see `of`) last.
    pub fn to_put_in_order_by(
        waited_for: Option<Self>,
        elsewhere: Option<&PlayerState>,
        list: Option<Self>,
        playing: &ProvidedTrack,
        shuffled: bool,
    ) -> Option<Self> {
        waited_for
            // While a queued song plays the list has none playing.
            .filter(|list| list.is_playing(&playing.uri) || list.current.is_none() && playing.is_queue())
            .or_else(|| Self::reported(elsewhere, &playing.uri).filter(|list| shuffled && list.says_the_order()))
            .or(list)
    }

    /// How the device that had the music dealt `playlist`, by its own report. That stays true
    /// from song to song, so also when the report is of another one.
    pub fn dealt_there(elsewhere: Option<&PlayerState>, playlist: &str) -> Option<ShuffleState> {
        elsewhere
            .filter(|player| player.context_uri == playlist && player.options.shuffling_context)
            .and_then(|player| dealt_as(&player.context_metadata))
    }

    /// Whether `uri` is the song playing.
    pub fn is_playing(&self, uri: &str) -> bool {
        self.current
            .and_then(|at| self.tracks.get(at))
            .is_some_and(|track| track.uri.as_deref() == Some(uri))
    }

    /// Whether `uri` is a playlist, album or other list Spotify can be asked for.
    pub fn can_be_asked_for(uri: &str) -> bool {
        const MADE_UP: [&str; 4] = ["", "-", "spotify:web-api", "spotify:unknown"];
        // Spotify's own API names a plain list of songs "spotify:webapi", or that with an id
        // after it ("spotify:webapi:3W3w..."). Asking for either is answered with "400 Bad
        // Request", seen in the app's log at every start of such a list.
        let from_the_api = uri == "spotify:webapi" || uri.starts_with("spotify:webapi:");
        !MADE_UP.contains(&uri) && !from_the_api && !uri.starts_with("spotify:search")
    }

    /// The songs coming up in the order they play: the list's, with the queued ones where
    /// they are among them.
    fn coming_up(&self) -> Vec<&ContextTrack> {
        let listed = self.tracks.get(self.resume_at..).unwrap_or_default();
        let mut queued = self.queued.iter().peekable();
        let mut coming = Vec::with_capacity(listed.len() + self.queued.len());
        for (before, track) in listed.iter().enumerate() {
            while let Some(next) = queued.next_if(|queued| queued.after <= before) {
                coming.push(&next.track);
            }
            coming.push(track);
        }
        coming.extend(queued.map(|queued| &queued.track));
        coming
    }

    /// Whether the songs coming up are those of `newer`, as far as it goes.
    fn comes_up_as(&self, newer: &Self) -> bool {
        let (mine, theirs) = (self.coming_up(), newer.coming_up());
        mine.len() >= theirs.len() && mine.iter().zip(&theirs).all(|(mine, theirs)| same_entry(mine, theirs))
    }

    /// This list, a handover's, with the songs `report` has before the song playing put in
    /// front of it, as a handover begins at the song playing. A song played that the handover
    /// has coming up is left out of the songs played: the two sources can show one entry at
    /// two moments, and nothing tells that from a song that is in the list twice.
    fn after_the_played_of(mut self, report: Self) -> Self {
        let (Some(at), Some(reported_at)) = (self.current, report.current) else {
            return self;
        };
        let mut tracks = report.tracks;
        tracks.truncate(reported_at);
        let mine = self.tracks.split_off(at.min(self.tracks.len()));
        let known = Known::of(&mine);
        tracks.retain(|track| !known.has(track));
        let played = tracks.len();
        tracks.extend(mine);
        Self {
            tracks,
            current: Some(played),
            resume_at: played + 1,
            queued: self.queued,
            dealt: self.dealt,
            whole: false,
            read_from: BOTH,
        }
    }

    /// With repeat on a list follows itself, which shows how it starts: the songs from before
    /// the few a device keeps as played. `again` is the list as it comes round, and what
    /// isn't known of it yet goes in front.
    fn begin_with(&mut self, mut again: Vec<ContextTrack>) {
        // The songs known so far are the list from some song on, so they are where `again`
        // carries on with the same songs in the same order. A song can be in a list twice,
        // and it is its place in that run that tells the two apart.
        let known_from = (0..again.len()).find(|&from| {
            again[from..]
                .iter()
                .zip(&self.tracks)
                .all(|(again, known)| same_entry(again, known))
        });
        let start = match known_from {
            Some(from) => {
                again.truncate(from);
                again
            }
            // The order was changed since. What is left to go by is which songs are known.
            None => {
                let known = Known::of(&self.tracks);
                again.into_iter().filter(|track| !known.has(track)).collect()
            }
        };
        self.current = self.current.map(|at| at + start.len());
        self.resume_at += start.len();
        self.tracks.splice(0..0, start);
    }

    /// From a device's own report of what it plays. Its songs coming up run on past the end
    /// of the list when repeat is on, with a hidden marker where the list begins again.
    pub fn from_player(player: &PlayerState) -> Option<Self> {
        // The songs played since the list last began.
        let played = player
            .prev_tracks
            .rsplit(is_marker)
            .next()
            .unwrap_or_default();
        let mut tracks: Vec<ContextTrack> = played.iter().filter_map(listed).collect();

        let playing = player.track.as_ref().and_then(listed);
        let current = playing.is_some().then_some(tracks.len());
        tracks.extend(playing);
        let resume_at = tracks.len();

        let mut queued = Vec::new();
        // The songs coming up that aren't queued, counted on past where the list begins
        // again: a queued song can have been moved down that far.
        let mut before = 0;
        let mut begun_again = false;
        for track in &player.next_tracks {
            if is_marker(track) {
                begun_again = true;
                continue;
            }
            let Some(song) = song(track) else { continue };
            if track.is_queue() {
                queued.push(Queued { after: before, track: song });
                continue;
            }
            before += 1;
            if !begun_again {
                tracks.push(song);
            }
        }
        let again = player.next_tracks.split(is_marker).nth(1).unwrap_or_default();

        // A list is needed to carry on from. Queued songs alone come over with the handover.
        if tracks.is_empty() {
            return None;
        }
        let dealt = dealt_as(&player.context_metadata);
        // With no song of the list before or after the one playing, the device may be waiting
        // for them still. It says how they will be dealt, so nothing is lost by that.
        let is_waiting = !begun_again && tracks.len() < 2;
        let none_left_out = begun_again || player.next_tracks.len() < SPOTIFY_MAX_NEXT_TRACKS_SIZE;
        let mut list = Self {
            tracks,
            current,
            resume_at,
            queued,
            whole: dealt.is_some() && none_left_out && !is_waiting,
            dealt,
            read_from: THE_REPORT,
        };
        // Similar songs added after a list that has ended come after a marker too, and
        // aren't part of it.
        let similar_songs = player.track.is_autoplay();
        if !similar_songs && again.iter().all(|track| track.is_context() || track.is_queue()) {
            list.begin_with(again.iter().filter_map(listed).collect());
        }
        Some(list)
    }

    /// From the handover: Spotify puts the song playing and those after it into the pages of
    /// the list it names, and queued songs into the queue.
    pub fn from_transfer(transfer: &TransferState) -> Option<Self> {
        let session = transfer.current_session.as_ref()?;
        let playing = transfer.playback.current_track.as_ref().and_then(plain);
        let playing_queued = transfer.queue.is_playing_queue.unwrap_or_default();

        let mut tracks = Vec::new();
        // For now each says how many of the pages' songs are before it.
        let mut queued_in_pages = Vec::new();
        // The list as it comes round again with repeat on, and whether what follows the
        // marker is similar songs instead.
        let mut again = Vec::new();
        let mut similar_songs = false;
        let mut round = 0;
        // The pages' songs so far that aren't queued, counted on past where the list begins
        // again.
        let mut before = 0;
        for track in session.context.pages.iter().flat_map(|page| &page.tracks) {
            if is_page_marker(track) {
                round += 1;
                if round > 1 {
                    break;
                }
                continue;
            }
            let Some(plain) = plain(track) else { continue };
            let provider = track.metadata.get("provider").map(String::as_str);
            if provider == Some("queue") {
                queued_in_pages.push(Queued { after: before, track: plain });
                continue;
            }
            before += 1;
            match provider {
                _ if round == 0 => tracks.push(plain),
                Some("autoplay") => similar_songs = true,
                _ => again.push(plain),
            }
        }

        let current_uid = session.current_uid.as_deref().filter(|uid| !uid.is_empty());
        let marked = current_uid
            .and_then(|uid| tracks.iter().position(|track| track.uid.as_deref() == Some(uid)));
        // How many of the pages' songs are over with: all up to the song playing.
        let mut over = 0;
        let (current, resume_at) = if playing_queued {
            // While a queued song plays, the mark is on the song the list carries on with.
            over = marked.unwrap_or(0);
            (None, over)
        } else {
            // By its mark, or failing that by which song it is.
            let at = marked.or_else(|| {
                let playing = playing.as_ref()?;
                tracks.iter().position(|track| track.uri == playing.uri)
            });
            match (at, playing.clone()) {
                (Some(at), _) => {
                    over = at + 1;
                    (Some(at), over)
                }
                // The pages start after the song playing.
                (None, Some(playing)) => {
                    tracks.insert(0, playing);
                    (Some(0), 1)
                }
                (None, None) => (None, 0),
            }
        };
        // What counts for a queued song is how many of the songs coming up are before it. One
        // from before the place the list carries on from has played.
        queued_in_pages.retain(|queued| queued.after >= over);
        for queued in &mut queued_in_pages {
            queued.after -= over;
        }
        let coming_up_in_pages = before.saturating_sub(over);

        let mut queued: Vec<Queued> = if transfer.queue.tracks.is_empty() {
            let playing_uid = playing.as_ref().and_then(|playing| playing.uid.as_deref());
            queued_in_pages
                .into_iter()
                .filter(|queued| !playing_queued || queued.track.uid.as_deref() != playing_uid)
                .collect()
        } else {
            // The queue says which songs are queued, and the pages where each is among the
            // others. With no queued songs in the pages they are all next. With some, one
            // that isn't there comes after the songs the pages go up to: no later, or it
            // would fall off the end of a long list.
            let unplaced = if queued_in_pages.is_empty() { 0 } else { coming_up_in_pages };
            // The first is the song playing, when a queued song plays.
            let skip = usize::from(playing_queued);
            transfer
                .queue
                .tracks
                .iter()
                .skip(skip)
                .filter_map(plain)
                .map(|track| Queued {
                    after: queued_in_pages
                        .iter()
                        .find(|placed| same_entry(&placed.track, &track))
                        .map_or(unplaced, |placed| placed.after),
                    track,
                })
                .collect()
        };
        // Soonest first, as the pages have them.
        queued.sort_by_key(|queued| queued.after);

        if tracks.is_empty() {
            return None;
        }
        let mut list = Self {
            tracks,
            current,
            resume_at,
            queued,
            dealt: dealt_as(&session.context.metadata),
            whole: false,
            read_from: THE_HANDOVER,
        };
        if !similar_songs {
            list.begin_with(again);
        }
        Some(list)
    }
}

/// How a list was dealt, from what is said with it.
fn dealt_as(metadata: &HashMap<String, String>) -> Option<ShuffleState> {
    Some(ShuffleState {
        seed: metadata.get(CUSTOM_SHUFFLE_SEED)?.parse().ok()?,
        initial_track: metadata.get(CUSTOM_INITIAL_TRACK)?.clone(),
    })
}

/// Which entry of `order` each of `songs` is, each entry once: by its mark, as a song can be in
/// a list twice, or else by which song it is.
fn places_in(order: &[ProvidedTrack], songs: &[&ContextTrack]) -> Vec<Option<usize>> {
    let mut places = vec![None; songs.len()];
    let mut taken = vec![false; order.len()];
    let by_mark = |entry: &ProvidedTrack, song: &ContextTrack| !entry.uid.is_empty() && song.uid.as_deref() == Some(entry.uid.as_str());
    let by_song = |entry: &ProvidedTrack, song: &ContextTrack| song.uri.as_deref() == Some(entry.uri.as_str());
    for the_same in [&by_mark as &dyn Fn(&ProvidedTrack, &ContextTrack) -> bool, &by_song] {
        for (&song, place) in songs.iter().zip(&mut places) {
            if place.is_none() {
                *place = (0..order.len()).find(|&at| !taken[at] && the_same(&order[at], song));
                if let Some(at) = *place {
                    taken[at] = true;
                }
            }
        }
    }
    places
}

/// The songs already in a list, each known by its mark and by which song it is. A device may
/// mark a song anew each time its list comes round, and the song is then still the same.
struct Known<'a>(HashSet<&'a [u8]>);

impl<'a> Known<'a> {
    fn of(tracks: &'a [ContextTrack]) -> Self {
        Self(tracks.iter().flat_map(names).collect())
    }

    fn has(&self, track: &ContextTrack) -> bool {
        names(track).any(|name| self.0.contains(name))
    }
}

/// What a song in a list can be known by: its mark and its address.
fn names(track: &ContextTrack) -> impl Iterator<Item = &[u8]> {
    fn text(field: &Option<String>) -> Option<&[u8]> {
        field.as_deref().map(str::as_bytes)
    }
    [text(&track.uid), text(&track.uri)]
        .into_iter()
        .flatten()
        .filter(|name| !name.is_empty())
}

/// Whether two entries are the same song by any of those.
fn same_entry(a: &ContextTrack, b: &ContextTrack) -> bool {
    names(a).any(|name| names(b).any(|other| other == name))
}

fn is_page_marker(track: &ContextTrack) -> bool {
    track.uid.as_deref().is_some_and(|uid| uid.starts_with(IDENTIFIER_DELIMITER))
        || track.uri.as_deref().is_some_and(|uri| uri.ends_with(IDENTIFIER_DELIMITER))
}

/// A song as it goes into a list: only what says which song it is. What else a device kept
/// with it (where it came from, whether it was queued) is that device's business.
fn song(track: &ProvidedTrack) -> Option<ContextTrack> {
    let playable = !track.is_unavailable()
        && !is_marker(track)
        && !track.uri.contains('?')
        && SpotifyUri::from_uri(&track.uri).is_ok();
    playable.then(|| ContextTrack {
        uri: Some(track.uri.clone()),
        uid: Some(track.uid.clone()),
        ..Default::default()
    })
}

/// A song that belongs to the list, which a queued one doesn't.
fn listed(track: &ProvidedTrack) -> Option<ContextTrack> {
    song(track).filter(|_| !track.is_queue())
}

/// The same for a song from a handover. It can come with only Spotify's own id for it, and
/// gets its address from that, so that every song in a list is known the same way.
pub(super) fn plain(track: &ContextTrack) -> Option<ContextTrack> {
    let uri = track.uri.as_deref().filter(|uri| !uri.is_empty());
    let gid = track.gid.as_deref().filter(|gid| !gid.is_empty());
    let uri = match (uri, gid) {
        (Some(uri), _) if !uri.contains('?') && SpotifyUri::from_uri(uri).is_ok() => uri.to_string(),
        (None, Some(gid)) => {
            let id = SpotifyId::from_raw(gid).ok()?;
            SpotifyUri::Track { id }.to_uri().ok()?
        }
        _ => return None,
    };
    Some(ContextTrack {
        uri: Some(uri),
        uid: track.uid.clone(),
        ..Default::default()
    })
}

impl ConnectState {
    /// Puts the playlist Spotify gave for a handover in the order it had on the other device,
    /// and carries on from there. Spotify gives it as it's written, so a shuffled one was dealt
    /// anew with every change of device, and songs moved by hand were back in their places.
    /// Returns whether there was anything to change.
    ///
    /// The other device passes on only so many songs. The playlist's others go behind those
    /// coming up, unless they're known to be over with.
    pub fn carry_on_in_order_of(&mut self, list: &HandedOver) -> Result<bool, Error> {
        let shuffled = self.shuffling_context();
        // In shuffle, dealt as the other device did if that's known, and otherwise anew.
        let order = &self.get_context(ContextType::Default)?.tracks;
        let resume_at = list.resume_at.min(list.tracks.len());
        // The songs from the one playing on come first: one that played and comes up again has
        // to be among those coming up.
        let (played, from_here) = list.tracks.split_at(list.current.unwrap_or(resume_at).min(resume_at));
        let mut places = places_in(order, &from_here.iter().chain(played).collect::<Vec<_>>());
        places.rotate_left(from_here.len());
        let (over, coming) = places.split_at(resume_at);
        let resume_at_there = resume_at;
        let playing = match list.current {
            Some(at) => match places.get(at).copied().flatten() {
                None => Err(StateError::CanNotFindTrackInContext(None, order.len()))?,
                playing => playing,
            },
            None => over.iter().rev().copied().flatten().next(),
        };
        let coming: Vec<usize> = coming.iter().copied().flatten().collect();
        // Songs that come up just as they're written weren't dealt: they're the playlist itself,
        // and say nothing about the order it had.
        let written_at = |at: &usize| order[*at].get_context_index();
        let as_written: Vec<_> = playing.iter().chain(&coming).map(written_at).collect();
        if shuffled && as_written.len() > 3 && as_written.windows(2).all(|two| two[0].is_some_and(|at| Some(at + 1) == two[1])) {
            return Ok(false);
        }

        let known: HashSet<usize> = places.iter().copied().flatten().collect();
        let rest = (0..order.len()).filter(|at| !known.contains(at));
        // The same deal shows in the songs played and coming up: they go on through the order, but
        // for the odd one moved or taken off by hand. A playlist changed since is dealt in
        // another order by the same seed.
        let same_deal = |playing: usize| {
            let run: Vec<usize> = over.iter().copied().flatten().chain(coming.iter().copied()).collect();
            let onwards = run.windows(2).filter(|two| two[0] < two[1]).count();
            let follows_on = !coming.is_empty() && coming.iter().enumerate().all(|(nth, &at)| at == playing + 1 + nth);
            follows_on || list.dealt.is_some() && onwards * 4 >= run.len().saturating_sub(1) * 3
        };
        // With no more songs to come than a report holds, it held every one, and those missing
        // from it were taken off by hand. Of a longer list it can be short for another reason:
        // a song taken off leaves its place empty until the next one plays. That never leaves it
        // without any: with none to come the list is over there. Going by the deal, the few songs
        // played could look like one they aren't of, and the list began again.
        let is_over = list.tracks.len() <= list.resume_at;
        let all_told = |playing: usize| {
            list.whole && (is_over || order.len() - playing - 1 + list.queued.len() <= SPOTIFY_MAX_NEXT_TRACKS_SIZE)
        };
        let (earlier, behind): (Vec<usize>, Vec<usize>) = match playing {
            // Written order: on from the last song known to come up.
            _ if !shuffled => {
                let last = coming.last().copied().or(playing);
                rest.partition(|&at| last.is_some_and(|last| at < last))
            }
            // It says which have played. One missing from the songs coming up was taken off by
            // hand, and those further on didn't fit in the report.
            Some(playing) if same_deal(playing) && !all_told(playing) => {
                let last = coming.iter().copied().max().unwrap_or(playing);
                rest.partition(|&at| at < last)
            }
            _ if list.whole => (rest.collect(), Vec::new()),
            _ => (Vec::new(), rest.collect()),
        };

        // Those that have played go among the ones the device kept, where they were, as the
        // list comes round again in this order. Ones taken off by hand aren't among them.
        let over: Vec<usize> = over.iter().copied().flatten().collect();
        let (mut played, mut new_order): (Vec<usize>, Vec<usize>) =
            earlier.into_iter().partition(|at| playing.is_some_and(|playing| *at < playing));
        let in_order = over.is_sorted();
        played.extend(over);
        if in_order {
            played.sort_unstable();
        }
        new_order.extend(played);
        let resume_at = new_order.len();
        new_order.extend(&coming);
        new_order.extend(behind);
        let current = playing.filter(|_| list.current.is_some()).and_then(|playing| new_order.iter().position(|&at| at == playing));
        let as_it_is = new_order.iter().enumerate().all(|(new, &at)| new == at);
        // The queued songs come first of all, unless they were moved. They can also be missing:
        // music handed here twice in a row comes without them the second time.
        let mut queue_here = self.next_tracks().iter().filter(|track| track.is_queue());
        let queue_as_it_is =
            list.queued.iter().all(|queued| queued.after == 0 && queue_here.next().map(|track| &track.uri) == queued.track.uri.as_ref());
        if as_it_is && queue_as_it_is && !shuffled {
            return Ok(false);
        }

        // Counted without the songs that aren't in the playlist any more.
        let still_there = |after: usize| places.iter().skip(resume_at_there).take(after).flatten().count();
        let mut queued: Vec<Queued> = list.queued.iter().map(|queued| Queued { after: still_there(queued.after), track: queued.track.clone() }).collect();
        // Songs queued here while the playlist was on its way, or there after the report.
        let mut reported: Vec<_> = list.queued.iter().collect();
        for new in self.next_tracks().iter().filter(|track| track.is_queue()).filter_map(song) {
            match reported.iter().position(|queued| queued.track.uri == new.uri) {
                Some(known) => drop(reported.remove(known)),
                None => {
                    let at = queued.partition_point(|queued| queued.after == 0);
                    queued.insert(at, Queued { after: 0, track: new });
                }
            }
        }
        self.get_context_mut(ContextType::Default)?.tracks.put_in_order(&new_order);
        self.carry_on_from(&HandedOver { current, resume_at, queued, ..Default::default() })?;
        Ok(true)
    }

    /// Carries on from a list that was handed over and has just been loaded: the song playing,
    /// the songs before it for the previous button, then the rest of the list with the queued
    /// songs where they were in it. A shuffled list keeps the order it was dealt.
    pub fn carry_on_from(&mut self, list: &HandedOver) -> Result<(), Error> {
        self.set_active_context(ContextType::Default);
        self.fill_up_context = ContextType::Default;

        match list.current {
            Some(at) => self.set_current_track(at)?,
            // A queued song plays, and stays as the handover gave it.
            None => self.player_mut().index.clear(),
        }

        let context = self.get_context(ContextType::Default)?;
        let played = list.current.unwrap_or(list.resume_at).min(context.tracks.len());
        let prev_tracks = context
            .tracks
            .iter()
            .take(played)
            .skip(played.saturating_sub(SPOTIFY_MAX_PREV_TRACKS_SIZE))
            .cloned()
            .collect();
        self.set_prev_tracks(prev_tracks);
        self.update_context_index(ContextType::Default, list.resume_at)?;

        self.player_mut().next_tracks.clear();
        self.fill_up_next_tracks()?;

        let context_uri = self.context_uri().clone();
        for queued in &list.queued {
            let Ok(mut track) = self.context_to_provided_track(
                &queued.track,
                Some(&context_uri),
                None,
                None,
                Some(Provider::Queue),
            ) else {
                continue;
            };
            track.uid = format!("q{}", self.queue_count);
            self.queue_count += 1;
            track.set_from_queue(true);

            // After as many of the list's songs as it had before it, and after the queued
            // songs already put back there.
            let next_tracks = &mut self.player_mut().next_tracks;
            let mut listed_before = 0;
            let at = next_tracks
                .iter()
                .position(|next| {
                    if next.is_queue() {
                        return false;
                    }
                    let here = listed_before == queued.after;
                    listed_before += usize::from(!is_marker(next));
                    here
                })
                .unwrap_or(next_tracks.len());
            next_tracks.insert(at, track);
        }

        // Songs the queued ones pushed off the end wait in the list again.
        let next_tracks = &mut self.player_mut().next_tracks;
        let pushed_off = next_tracks.split_off(SPOTIFY_MAX_NEXT_TRACKS_SIZE.min(next_tracks.len()));
        self.return_to_context(&pushed_off);

        self.update_queue_revision();
        self.update_restrictions();
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        connect::Device,
        context::Context,
        context_page::ContextPage,
        player::ContextPlayerOptions,
    };
    use protobuf::MessageField;

    /// A song's address, ending in its name.
    fn uri(name: char) -> String {
        format!("spotify:track:{}{name}", "0".repeat(21))
    }

    fn provided(name: char, provider: Provider) -> ProvidedTrack {
        let mut track = ProvidedTrack {
            uri: uri(name),
            uid: format!("u{name}"),
            ..Default::default()
        };
        track.set_provider(provider);
        track
    }

    fn marker(round: u32) -> ProvidedTrack {
        ProvidedTrack {
            uri: format!("spotify:{IDENTIFIER_DELIMITER}"),
            uid: format!("{IDENTIFIER_DELIMITER}{round}"),
            provider: Provider::Context.to_string(),
            ..Default::default()
        }
    }

    /// A device's report: what it played, what plays, what comes up. Capitals are queued
    /// songs, `|` is where the list begins again and `~` starts similar songs.
    fn report(played: &str, playing: char, coming: &str) -> PlayerState {
        let mut similar = false;
        let mut tracks = |text: &str| {
            text.chars()
                .filter_map(|name| match name {
                    '|' => Some(marker(0)),
                    '~' => {
                        similar = true;
                        Some(marker(0))
                    }
                    name if name.is_uppercase() => Some(provided(name, Provider::Queue)),
                    name if similar => Some(provided(name, Provider::Autoplay)),
                    name => Some(provided(name, Provider::Context)),
                })
                .collect::<Vec<_>>()
        };
        let prev_tracks = tracks(played);
        let next_tracks = tracks(coming);
        let provider = if playing.is_uppercase() { Provider::Queue } else { Provider::Context };
        PlayerState {
            track: MessageField::some(provided(playing, provider)),
            prev_tracks,
            next_tracks,
            ..Default::default()
        }
    }

    fn letters(tracks: &[ContextTrack]) -> String {
        tracks
            .iter()
            .map(|track| track.uri.as_deref().and_then(|uri| uri.chars().last()).unwrap_or('?'))
            .collect()
    }

    fn page_track(name: char, provider: &str) -> ContextTrack {
        let mut track = ContextTrack {
            uri: Some(uri(name)),
            uid: Some(format!("u{name}")),
            ..Default::default()
        };
        track.metadata.insert("provider".to_string(), provider.to_string());
        track
    }

    /// A handover naming `context` with `pages` as its songs, on the song marked `current_uid`.
    fn handover(pages: Vec<ContextTrack>, current_uid: &str, queue: Vec<ContextTrack>) -> TransferState {
        let mut transfer = TransferState::new();
        let session = transfer.current_session.mut_or_insert_default();
        session.current_uid = Some(current_uid.to_string());
        let context = session.context.mut_or_insert_default();
        context.uri = Some("spotify:web-api".to_string());
        context.pages = vec![ContextPage::from(pages)];
        transfer.queue.mut_or_insert_default().tracks = queue;
        transfer
    }


    /// The queued songs coming up, each with how many of the list's songs are before it.
    fn queued(list: &HandedOver) -> String {
        list.queued
            .iter()
            .map(|queued| format!("{}{}", letters(std::slice::from_ref(&queued.track)), queued.after))
            .collect()
    }

    fn page_marker() -> ContextTrack {
        ContextTrack {
            uri: Some(format!("spotify:{IDENTIFIER_DELIMITER}")),
            uid: Some(format!("{IDENTIFIER_DELIMITER}0")),
            ..Default::default()
        }
    }

    /// A handover's pages: capitals are queued songs and `|` is where the list begins again.
    fn pages(songs: &str) -> Vec<ContextTrack> {
        songs
            .chars()
            .map(|name| match name {
                '|' => page_marker(),
                name if name.is_uppercase() => page_track(name, "queue"),
                name => page_track(name, "context"),
            })
            .collect()
    }

    #[test]
    fn a_list_part_way_through_keeps_both_sides_of_the_song() {
        let list = HandedOver::from_player(&report("ab", 'c', "de")).unwrap();
        assert_eq!(letters(&list.tracks), "abcde");
        assert_eq!((list.current, list.resume_at), (Some(2), 3));
        assert!(list.queued.is_empty());
    }

    #[test]
    fn queued_songs_stay_queued_and_out_of_the_list() {
        let list = HandedOver::from_player(&report("a", 'b', "XYcd")).unwrap();
        assert_eq!(letters(&list.tracks), "abcd");
        assert_eq!(queued(&list), "X0Y0");
        assert_eq!((list.current, list.resume_at), (Some(1), 2));
    }

    #[test]
    fn queued_songs_moved_down_the_list_keep_their_place() {
        let list = HandedOver::from_player(&report("a", 'b', "XcYdeZ")).unwrap();
        assert_eq!(letters(&list.tracks), "abcde");
        assert_eq!(queued(&list), "X0Y1Z3");
        // Past where a repeating list begins again, the songs before it are still counted.
        let list = HandedOver::from_player(&report("a", 'b', "c|aXbc")).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("abc".to_string(), "X2".to_string()));
        let mut repeating = state();
        repeating.set_repeat_context(true);
        assert!(played(carry_on(repeating, &list).next_tracks()).starts_with("c|aXbc|abc"));
    }

    #[test]
    fn a_queued_song_playing_leaves_the_list_where_it_was() {
        let list = HandedOver::from_player(&report("ab", 'X', "Ycd")).unwrap();
        assert_eq!(letters(&list.tracks), "abcd");
        assert_eq!(queued(&list), "Y0");
        assert_eq!((list.current, list.resume_at), (None, 2));
    }

    #[test]
    fn a_repeating_list_is_whole_even_on_its_last_song() {
        // Twelve songs, the last one playing. Only ten are kept as played, so the first is
        // known just from the list coming round again.
        let list = HandedOver::from_player(&report("bcdefghijk", 'l', "|abcdefghijkl|abc")).unwrap();
        assert_eq!(letters(&list.tracks), "abcdefghijkl");
        assert_eq!((list.current, list.resume_at), (Some(11), 12));
    }

    #[test]
    fn a_repeating_list_that_came_round_starts_where_it_began_again() {
        // The songs before the marker were the end of the round before.
        let list = HandedOver::from_player(&report("yz|a", 'b', "cd|abcd")).unwrap();
        assert_eq!(letters(&list.tracks), "abcd");
        assert_eq!((list.current, list.resume_at), (Some(1), 2));
    }

    #[test]
    fn a_list_marked_anew_as_it_comes_round_isn_t_doubled() {
        let mut player = report("b", 'c', "d|abcd");
        for (place, track) in player.next_tracks.iter_mut().enumerate().skip(2) {
            track.uid = format!("again{place}");
        }
        let list = HandedOver::from_player(&player).unwrap();
        assert_eq!(letters(&list.tracks), "abcd");
        assert_eq!((list.current, list.resume_at), (Some(2), 3));
    }

    #[test]
    fn a_song_that_is_in_a_repeating_list_twice_stays_in_it_twice() {
        // Twelve songs with "a" first and second to last, the last one playing. The ten kept
        // as played have only the second "a".
        let mut player = report("bcdefghija", 'k', "|abcdefghijak|ab");
        player.prev_tracks[9].uid = "second".to_string();
        player.next_tracks[11].uid = "second".to_string();
        let list = HandedOver::from_player(&player).unwrap();
        assert_eq!(letters(&list.tracks), "abcdefghijak");
        assert_eq!((list.current, list.resume_at), (Some(11), 12));
        // And when a device marks its songs anew each round.
        for (place, track) in player.next_tracks.iter_mut().enumerate().skip(1) {
            track.uid = format!("again{place}");
        }
        assert_eq!(letters(&HandedOver::from_player(&player).unwrap().tracks), "abcdefghijak");
    }

    #[test]
    fn a_repeating_list_put_in_another_order_gets_the_songs_it_lacks() {
        // The songs coming up were moved about, so they no longer show where the list is.
        let list = HandedOver::from_player(&report("", 'c', "ba|abcd")).unwrap();
        assert_eq!(letters(&list.tracks), "dcba");
        assert_eq!((list.current, list.resume_at), (Some(1), 2));
    }

    #[test]
    fn similar_songs_after_the_list_are_not_part_of_it() {
        let list = HandedOver::from_player(&report("a", 'b', "c~xyz")).unwrap();
        assert_eq!(letters(&list.tracks), "abc");
    }

    #[test]
    fn songs_that_cant_be_played_are_left_out() {
        let mut player = report("a", 'b', "cd");
        player.next_tracks[0].set_provider(Provider::Unavailable);
        player.next_tracks.push(ProvidedTrack { uri: "nonsense".into(), ..Default::default() });
        let list = HandedOver::from_player(&player).unwrap();
        assert_eq!(letters(&list.tracks), "abd");
    }

    #[test]
    fn nothing_to_carry_on_with_is_nothing() {
        let player = PlayerState::default();
        assert_eq!(HandedOver::from_player(&player), None);
        assert_eq!(HandedOver::from_transfer(&TransferState::new()), None);
    }

    #[test]
    fn a_handover_s_pages_are_the_song_and_those_after_it() {
        let list = HandedOver::from_transfer(&handover(pages("cde"), "uc", Vec::new())).unwrap();
        assert_eq!(letters(&list.tracks), "cde");
        assert_eq!((list.current, list.resume_at), (Some(0), 1));
        assert!(list.tracks.iter().all(|track| track.metadata.is_empty()), "only the song itself is kept");
    }

    #[test]
    fn a_handover_s_queue_is_used_once() {
        let list = HandedOver::from_transfer(&handover(pages("cXd"), "uc", pages("X"))).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("cd".to_string(), "X0".to_string()));
        let list = HandedOver::from_transfer(&handover(pages("cXd"), "uc", Vec::new())).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("cd".to_string(), "X0".to_string()));
    }

    #[test]
    fn a_handover_s_queue_takes_its_places_from_the_pages() {
        // The queue says which songs are queued, the pages where they are among the others.
        let list = HandedOver::from_transfer(&handover(pages("cdXeY"), "uc", pages("YX"))).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("cde".to_string(), "X1Y2".to_string()));
        assert_eq!(played(carry_on(state(), &list).next_tracks()), "dXeY");
        // One the pages don't go as far as comes after the songs they have.
        // No later, or it would fall off the end of a long list.
        let list = HandedOver::from_transfer(&handover(pages("cXd"), "uc", pages("XY"))).unwrap();
        assert_eq!(queued(&list), "X0Y1");
        assert_eq!(played(carry_on(state(), &list).next_tracks()), "XdY");
        // Pages with no queued songs in them: the queue is next, as it always was.
        let list = HandedOver::from_transfer(&handover(pages("cd"), "uc", pages("XY"))).unwrap();
        assert_eq!(played(carry_on(state(), &list).next_tracks()), "XYd");
        // Past where a repeating list begins again, the songs before it are still counted.
        let list = HandedOver::from_transfer(&handover(pages("bc|aXbc|"), "ub", Vec::new())).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("abc".to_string(), "X2".to_string()));
    }

    #[test]
    fn a_handover_s_queued_songs_keep_their_place_among_the_others() {
        let list = HandedOver::from_transfer(&handover(pages("bcXdYeZ"), "uc", Vec::new())).unwrap();
        assert_eq!(letters(&list.tracks), "bcde");
        assert_eq!(queued(&list), "X0Y1Z2");
        assert_eq!((list.current, list.resume_at), (Some(1), 2));
        // One from before the song playing has played, and isn't queued again.
        let list = HandedOver::from_transfer(&handover(pages("aXbcYd"), "uc", Vec::new())).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("abcd".to_string(), "Y0".to_string()));
        let list = HandedOver::from_transfer(&handover(pages("aXbcYd"), "uc", pages("XY"))).unwrap();
        assert_eq!(queued(&list), "Y0X1", "unless the queue itself says it is still to come");
    }

    #[test]
    fn a_handover_with_a_queued_song_playing() {
        let mut transfer = handover(pages("cd"), "", pages("XY"));
        transfer.queue.mut_or_insert_default().is_playing_queue = Some(true);
        let list = HandedOver::from_transfer(&transfer).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("cd".to_string(), "Y0".to_string()));
        assert_eq!((list.current, list.resume_at), (None, 0));
        // The pages can begin before it. The mark is then on the song the list carries on with.
        let mut transfer = handover(pages("bcYd"), "uc", Vec::new());
        transfer.queue.mut_or_insert_default().is_playing_queue = Some(true);
        let list = HandedOver::from_transfer(&transfer).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("bcd".to_string(), "Y1".to_string()));
        assert_eq!((list.current, list.resume_at), (None, 1));
    }

    #[test]
    fn a_handover_s_pages_show_how_a_repeating_list_starts() {
        let list = HandedOver::from_transfer(&handover(pages("cd|abcd|ab"), "uc", Vec::new())).unwrap();
        assert_eq!(letters(&list.tracks), "abcd");
        assert_eq!((list.current, list.resume_at), (Some(2), 3));
        // Similar songs after a list that ends are not its start.
        let mut similar = pages("cd|xy");
        for track in &mut similar[3..] {
            track.metadata.insert("provider".to_string(), "autoplay".to_string());
        }
        let list = HandedOver::from_transfer(&handover(similar, "uc", Vec::new())).unwrap();
        assert_eq!(letters(&list.tracks), "cd");
    }

    #[test]
    fn a_song_known_only_by_spotify_s_id_still_counts() {
        let id = SpotifyId::from_base62(&format!("{}a", "0".repeat(21))).unwrap();
        let by_id = ContextTrack {
            uri: Some(String::new()),
            uid: Some("ua".to_string()),
            gid: Some(id.to_raw().to_vec()),
            ..Default::default()
        };
        let list = HandedOver::from_transfer(&handover(vec![by_id, page_track('b', "context")], "ua", Vec::new())).unwrap();
        assert_eq!(letters(&list.tracks), "ab", "it gets its address from the id");
        assert_eq!((list.current, list.resume_at), (Some(0), 1));
        // So a report, which has addresses, and a handover with ids are of the same songs.
        let mut ids_only = handover(pages("cdgf"), "uc", Vec::new());
        for track in &mut ids_only.current_session.mut_or_insert_default().context.mut_or_insert_default().pages[0].tracks {
            let id = SpotifyUri::from_uri(track.uri.as_deref().unwrap()).unwrap();
            let SpotifyUri::Track { id } = id else { panic!("a track") };
            track.gid = Some(id.to_raw().to_vec());
            track.uri = Some(String::new());
            track.uid = None;
        }
        let playing = ids_only.playback.mut_or_insert_default().current_track.mut_or_insert_default();
        playing.uri = Some(uri('c'));
        let list = HandedOver::of(&ids_only, Some(&report("abd", 'c', "def")), &uri('c')).unwrap();
        assert_eq!(letters(&list.tracks), "abcdgf", "a song played that comes up again is in the list once");
    }

    #[test]
    fn the_report_is_used_when_it_is_of_the_same_song() {
        let transfer = handover(pages("cd"), "uc", Vec::new());
        let of = |transfer: &TransferState, report: Option<&PlayerState>| HandedOver::of(transfer, report, &uri('c')).unwrap();
        let same = report("ab", 'c', "def");
        assert_eq!(letters(&of(&transfer, Some(&same)).tracks), "abcdef", "it has more of the list on both sides");
        let another = report("x", 'y', "z");
        assert_eq!(letters(&of(&transfer, Some(&another)).tracks), "cd", "of another song");
        assert_eq!(letters(&of(&transfer, None).tracks), "cd", "no report");
        // A handover with only the song in it says nothing about the rest.
        let bare = handover(pages("c"), "uc", Vec::new());
        assert_eq!(letters(&of(&bare, Some(&same)).tracks), "abcdef");
    }

    #[test]
    fn a_queue_changed_just_before_the_switch_is_the_handover_s() {
        let of = |transfer: &TransferState, report: &PlayerState| HandedOver::of(transfer, Some(report), &uri('c')).unwrap();
        // The report is from before the change. Its songs played are still right.
        let list = of(&handover(pages("cdgf"), "uc", Vec::new()), &report("ab", 'c', "def"));
        assert_eq!(letters(&list.tracks), "abcdgf", "a song further down was swapped");
        assert_eq!((list.current, list.resume_at), (Some(2), 3));
        let list = of(&handover(pages("cXde"), "uc", Vec::new()), &report("ab", 'c', "de"));
        assert_eq!((letters(&list.tracks), queued(&list)), ("abcde".to_string(), "X0".to_string()), "a song was queued");
        let list = of(&handover(pages("cde"), "uc", Vec::new()), &report("ab", 'c', "d"));
        assert_eq!(letters(&list.tracks), "abcde", "the report is short of a song");
        let list = of(&handover(pages("cad"), "uc", Vec::new()), &report("ab", 'c', "d"));
        assert_eq!(letters(&list.tracks), "bcad", "a song played is coming up again: it is in the list once");
        // The same songs in the same places: the report, which has more.
        let list = of(&handover(pages("cXdYe"), "uc", Vec::new()), &report("ab", 'c', "XdYef"));
        assert_eq!((letters(&list.tracks), queued(&list)), ("abcdef".to_string(), "X0Y1".to_string()));
    }

    #[test]
    fn only_real_lists_are_asked_for() {
        assert!(HandedOver::can_be_asked_for("spotify:playlist:37i9dQZF1E38hYajo1J1J7"));
        assert!(HandedOver::can_be_asked_for("spotify:album:5LFzwirfFwBKXJQGfwmiMY"));
        for made_up in [
            "",
            "-",
            "spotify:web-api",
            "spotify:webapi",
            "spotify:webapi:3W3wJolupcEgGSI9xrX1fC",
            "spotify:unknown",
            "spotify:search:some+words",
        ] {
            assert!(!HandedOver::can_be_asked_for(made_up), "{made_up}");
        }
    }

    fn state() -> ConnectState {
        let mut state = ConnectState::default();
        state.request.device = MessageField::some(Device {
            player_state: MessageField::some(PlayerState {
                options: MessageField::some(ContextPlayerOptions::new()),
                ..Default::default()
            }),
            ..Default::default()
        });
        state
    }

    /// `state` with `list` loaded as its music and carried on from.
    fn carry_on(mut state: ConnectState, list: &HandedOver) -> ConnectState {
        let context = Context {
            uri: Some("spotify:web-api".to_string()),
            pages: vec![ContextPage::from(list.tracks.clone())],
            ..Default::default()
        };
        state.update_context(context, ContextType::Default).unwrap();
        state.carry_on_from(list).unwrap();
        state
    }

    fn played(tracks: &[ProvidedTrack]) -> String {
        tracks
            .iter()
            .map(|track| if is_marker(track) { '|' } else { track.uri.chars().last().unwrap_or('?') })
            .collect()
    }

    #[test]
    fn the_music_carries_on_with_the_list_around_the_song() {
        let list = HandedOver::from_player(&report("ab", 'c', "XdYe")).unwrap();
        let state = carry_on(state(), &list);
        assert_eq!(state.current_track(|track| track.uri.clone()), uri('c'));
        assert_eq!(played(state.prev_tracks()), "ab");
        assert_eq!(played(state.next_tracks()), "XdYe", "queued songs where they were among the others");
        let queued: Vec<bool> = state.next_tracks().iter().map(|track| track.is_queue()).collect();
        assert_eq!(queued, [true, false, true, false]);
        assert_eq!(state.player().index.track, 2);
    }

    #[test]
    fn a_handover_goes_through_the_player_s_own_first_step() {
        // As the player does it: the list is read, loaded, the handover's settings are taken
        // (which empties its pages) and then the list is carried on from.
        let mut transfer = handover(pages("cXde"), "uc", Vec::new());
        transfer.options.mut_or_insert_default().repeating_context = Some(true);
        let mut state = state();
        // A queued song from whatever played here before.
        state.add_to_queue(provided('Q', Provider::Queue), false);

        let list = HandedOver::of(&transfer, None, &uri('c')).unwrap();
        let context = Context {
            uri: Some("spotify:web-api".to_string()),
            pages: vec![ContextPage::from(list.tracks.clone())],
            ..Default::default()
        };
        state.update_context(context, ContextType::Default).unwrap();
        state.handle_initial_transfer(&mut transfer, Some("spotify:web-api".to_string()));
        state.carry_on_from(&list).unwrap();

        assert_eq!(state.current_track(|track| track.uri.clone()), uri('c'));
        assert!(state.repeat_context(), "repeat came over");
        assert!(played(state.next_tracks()).starts_with("Xde|cde|"), "{}", played(state.next_tracks()));
    }

    #[test]
    fn queued_songs_go_back_in_the_order_they_had() {
        let list = HandedOver::from_player(&report("a", 'b', "XYcZdW")).unwrap();
        assert_eq!(played(carry_on(state(), &list).next_tracks()), "XYcZdW");
        let list = HandedOver::from_transfer(&handover(pages("bXYcZdW"), "ub", Vec::new())).unwrap();
        assert_eq!(played(carry_on(state(), &list).next_tracks()), "XYcZdW");
    }

    #[test]
    fn a_queued_song_playing_is_followed_by_the_rest_of_the_list() {
        let list = HandedOver::from_player(&report("ab", 'X', "cd")).unwrap();
        let mut state = state();
        state.set_track(provided('X', Provider::Queue));
        let state = carry_on(state, &list);
        assert_eq!(state.current_track(|track| track.uri.clone()), uri('X'));
        assert_eq!(played(state.prev_tracks()), "ab");
        assert_eq!(played(state.next_tracks()), "cd");
    }

    #[test]
    fn a_repeating_list_goes_round_again_here_too() {
        let list = HandedOver::from_player(&report("bcdefghijk", 'l', "|abcdefghijkl|abc")).unwrap();
        let mut repeating = state();
        repeating.set_repeat_context(true);
        let state = carry_on(repeating, &list);
        assert_eq!(state.current_track(|track| track.uri.clone()), uri('l'));
        assert_eq!(played(state.prev_tracks()), "bcdefghijk");
        assert!(played(state.next_tracks()).starts_with("|abcdefghijkl|abc"));
    }

    #[test]
    fn a_shuffled_list_keeps_the_order_it_was_dealt() {
        let list = HandedOver::from_player(&report("q", 'c', "zam")).unwrap();
        let mut shuffled = state();
        shuffled.set_shuffle(true);
        let state = carry_on(shuffled, &list);
        assert_eq!(played(state.next_tracks()), "zam");
        assert!(state.shuffling_context(), "and still says it's shuffled");
    }

    /// `count` songs of a playlist, as Spotify has them written down.
    fn playlist(count: usize) -> Vec<ContextTrack> {
        (0..count)
            .map(|number| ContextTrack {
                uri: Some(format!("spotify:track:{number:022}")),
                uid: Some(format!("p{number}")),
                ..Default::default()
            })
            .collect()
    }

    const PLAYLIST: &str = "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M";

    fn with_playlist(mut state: ConnectState, songs: &[ContextTrack]) -> ConnectState {
        let context = Context {
            uri: Some(PLAYLIST.to_string()),
            pages: vec![ContextPage::from(songs.to_vec())],
            ..Default::default()
        };
        state.update_context(context, ContextType::Default).unwrap();
        state
    }

    /// A player that has been asked to play `songs`, a playlist, in shuffle, and has gone
    /// `skips` songs on.
    fn playing_shuffled(songs: &[ContextTrack], skips: usize) -> ConnectState {
        let mut state = with_playlist(state(), songs);
        state.set_shuffle(true);
        let first = state.context.as_ref().unwrap().tracks[songs.len() / 2].clone();
        state.set_track(first);
        state.shuffle_new().unwrap();
        for _ in 0..skips {
            state.next_track().unwrap();
        }
        state
    }

    /// Hands what `from` plays to another player, by the player's own steps. `told` says
    /// whether Spotify passes on how the list was dealt.
    fn handed_to_another(from: &ConnectState, songs: &[ContextTrack], told: bool) -> ConnectState {
        handed_to_another_with(from, songs, told, |_| {})
    }

    /// The same, with something done there before the playlist has come.
    fn handed_to_another_with(from: &ConnectState, songs: &[ContextTrack], told: bool, meanwhile: impl Fn(&mut ConnectState)) -> ConnectState {
        let mut there = from.player().clone();
        if !told {
            there.context_metadata.clear();
        }
        let mut transfer = handover(Vec::new(), &there.track.uid, Vec::new());
        transfer.current_session.mut_or_insert_default().context.mut_or_insert_default().uri = Some(PLAYLIST.to_string());
        transfer.options.mut_or_insert_default().shuffling_context = Some(from.shuffling_context());
        transfer.options.mut_or_insert_default().repeating_context = Some(from.repeat_context());
        // Handed to the device that has it, the queue here is still there.
        transfer.queue.mut_or_insert_default().tracks =
            there.next_tracks.iter().filter(|track| track.is_queue()).filter_map(song).collect();
        let mut state = state();
        if there.track.is_queue() {
            transfer.queue.mut_or_insert_default().is_playing_queue = Some(true);
            transfer.queue.mut_or_insert_default().tracks.insert(0, song(&there.track).unwrap());
        }
        state.set_track(there.track.as_ref().unwrap().clone());
        let list = HandedOver::of(&transfer, Some(&there), &there.track.uri);
        let mut list = HandedOver::to_put_in_order_by(None, Some(&there), list, &there.track, from.shuffling_context()).unwrap();
        state.handle_initial_transfer(&mut transfer, Some(PLAYLIST.to_string()));
        list.dealt = state.deal_as(list.dealt.take().or_else(|| HandedOver::dealt_there(Some(&there), PLAYLIST)));
        meanwhile(&mut state);
        let mut state = with_playlist(state, songs);
        state.finish_transfer(transfer).unwrap();
        state.carry_on_in_order_of(&list).unwrap();
        state
    }

    fn to_the_end(mut state: ConnectState) -> Vec<String> {
        let mut heard = Vec::new();
        while state.next_track().unwrap().is_some() {
            heard.push(state.current_track(|track| track.uri.clone()));
        }
        heard
    }

    #[test]
    fn a_shuffled_playlist_keeps_its_order_from_device_to_device() {
        for (count, skips) in [(45, 0), (45, 1), (45, 30), (45, 44), (300, 0), (300, 3), (300, 150), (300, 290)] {
            let songs = playlist(count);
            let first = playing_shuffled(&songs, skips);
            let second = handed_to_another(&first, &songs, true);
            // And back, or on to a third.
            let third = handed_to_another(&second, &songs, true);
            for state in [&second, &third] {
                assert_eq!(state.current_track(|track| track.uri.clone()), first.current_track(|track| track.uri.clone()));
                assert_eq!(uris(state.next_tracks()), uris(first.next_tracks()), "{count} songs, {skips} on");
                assert_eq!(uris(state.prev_tracks()), uris(first.prev_tracks()), "{count} songs, {skips} on");
                assert!(state.shuffling_context());
            }
            let rest = to_the_end(first);
            assert_eq!(rest.len(), count - skips - 1);
            assert_eq!(to_the_end(second), rest, "{count} songs, {skips} on: all the way to the end");
            assert_eq!(to_the_end(third), rest);
        }
    }

    #[test]
    fn a_long_shuffled_playlist_with_a_song_taken_off_doesn_t_bring_back_the_played_ones() {
        let songs = playlist(300);
        let mut first = playing_shuffled(&songs, 150);
        let before = uris(first.next_tracks());
        let mut changed = before.clone();
        let off = changed.remove(4);
        first.set_upcoming(&before, &changed);
        let second = handed_to_another(&first, &songs, true);
        let rest = to_the_end(first);
        assert_eq!(rest.len(), 148);
        assert!(!rest.contains(&off));
        assert_eq!(to_the_end(second), rest);
    }

    #[test]
    fn a_long_shuffled_playlist_comes_round_in_the_same_order() {
        let songs = playlist(100);
        let mut first = playing_shuffled(&songs, 50);
        first.handle_set_repeat_context(true).unwrap();
        let mut second = handed_to_another(&first, &songs, true);
        for song in 0..160 {
            assert_eq!(
                first.current_track(|track| track.uri.clone()),
                second.current_track(|track| track.uri.clone()),
                "{song} songs on"
            );
            first.next_track().unwrap();
            second.next_track().unwrap();
        }
    }

    #[test]
    fn a_song_queued_while_the_playlist_is_on_its_way_stays() {
        let songs = playlist(45);
        let mut first = playing_shuffled(&songs, 3);
        first.add_to_queue(provided('Q', Provider::Queue), true);
        let mut expected = uris(first.next_tracks());
        expected.insert(1, uri('N'));
        let second = handed_to_another_with(&first, &songs, true, |waiting| {
            waiting.add_to_queue(provided('N', Provider::Queue), false);
        });
        assert_eq!(uris(second.next_tracks()), expected);
    }

    #[test]
    fn a_device_still_waiting_for_the_songs_says_nothing_of_their_order() {
        let songs = playlist(45);
        let first = playing_shuffled(&songs, 7);
        let there = first.player().clone();
        let mut transfer = handover(Vec::new(), &there.track.uid, Vec::new());
        let context = transfer.current_session.mut_or_insert_default().context.mut_or_insert_default();
        context.uri = Some(PLAYLIST.to_string());
        context.metadata = there.context_metadata.clone();
        transfer.options.mut_or_insert_default().shuffling_context = Some(true);
        let mut waiting = state();
        waiting.set_track(there.track.as_ref().unwrap().clone());
        waiting.handle_initial_transfer(&mut transfer, Some(PLAYLIST.to_string()));
        let dealt = waiting.deal_as(None);
        assert!(dealt.is_some(), "it knows how to deal them");
        let reported = HandedOver::reported(Some(waiting.player()), &there.track.uri).unwrap();
        assert!(!reported.says_the_order() && !reported.whole);
        assert_eq!(reported.dealt, dealt, "and says so");
        assert_eq!(HandedOver::dealt_there(Some(waiting.player()), PLAYLIST), dealt);
        assert_eq!(HandedOver::dealt_there(Some(waiting.player()), "spotify:album:another"), None);
        assert!(HandedOver::reported(Some(&there), &there.track.uri).unwrap().says_the_order());
    }

    /// `from`'s music on another player whose playlist hasn't come yet.
    fn waiting_for_the_songs_of(from: &ConnectState) -> ConnectState {
        let there = from.player();
        let mut transfer = handover(Vec::new(), &there.track.uid, Vec::new());
        transfer.current_session.mut_or_insert_default().context.mut_or_insert_default().uri = Some(PLAYLIST.to_string());
        transfer.options.mut_or_insert_default().shuffling_context = Some(from.shuffling_context());
        let mut waiting = state();
        waiting.set_track(there.track.as_ref().unwrap().clone());
        waiting.handle_initial_transfer(&mut transfer, Some(PLAYLIST.to_string()));
        waiting.deal_as(HandedOver::dealt_there(Some(there), PLAYLIST));
        waiting
    }

    #[test]
    fn a_shuffled_playlist_moved_on_before_its_songs_came_keeps_its_order() {
        for (count, skips) in [(45, 0), (45, 7), (45, 44), (300, 0), (300, 150)] {
            let songs = playlist(count);
            let first = playing_shuffled(&songs, skips);
            let third = handed_to_another(&waiting_for_the_songs_of(&first), &songs, true);
            assert_eq!(uris(third.next_tracks()), uris(first.next_tracks()), "{count} songs, {skips} on");
            assert_eq!(to_the_end(third), to_the_end(first), "{count} songs, {skips} on: none of the played ones again");
        }
    }

    #[test]
    fn songs_taken_off_the_end_of_a_shuffled_playlist_stay_off() {
        for (count, skips) in [(45, 24), (300, 279)] {
            let songs = playlist(count);
            let mut first = playing_shuffled(&songs, skips);
            let before = uris(first.next_tracks());
            assert_eq!(before.len(), 20);
            first.set_upcoming(&before, &before[..15]);
            let second = handed_to_another(&first, &songs, true);
            assert_eq!(to_the_end(second), before[..15], "{count} songs");
        }
    }

    #[test]
    fn the_last_song_of_a_shuffled_playlist_changed_since_doesn_t_bring_back_the_others() {
        // Each time it's dealt anew. In one of 70 or so, the last songs played were in the same
        // order in the changed playlist too.
        for count in std::iter::once(60).chain([300; 100]) {
            let songs = playlist(count);
            let first = playing_shuffled(&songs, count - 1);
            assert!(first.next_tracks().is_empty());
            let mut changed = songs.clone();
            changed.remove(if changed[3].uri.as_ref() == Some(&first.player().track.uri) { 4 } else { 3 });
            let second = handed_to_another(&first, &changed, true);
            assert_eq!(uris(second.next_tracks()), Vec::<String>::new(), "{count} songs");
        }
    }

    #[test]
    fn a_long_shuffled_playlist_whose_songs_were_all_taken_off_ends_there_too() {
        let songs = playlist(300);
        let mut first = playing_shuffled(&songs, 12);
        let before = uris(first.next_tracks());
        first.set_upcoming(&before, &[]);
        let second = handed_to_another(&first, &songs, true);
        assert_eq!(uris(second.next_tracks()), Vec::<String>::new());
    }

    #[test]
    fn music_handed_to_the_device_that_has_it_keeps_one_of_each_queued_song() {
        for shuffled in [true, false] {
            let songs = playlist(45);
            let mut first = playing_shuffled(&songs, 3);
            if !shuffled {
                first.handle_shuffle(false).unwrap();
            }
            for name in ['Q', 'R', 'Q'] {
                first.add_to_queue(provided(name, Provider::Queue), true);
            }
            let before = uris(first.next_tracks());
            // This one is new to Spotify, and isn't in the handover.
            let again = handed_to_itself(&first, &songs, |queue| queue.truncate(2));
            assert_eq!(uris(again.next_tracks()), before, "shuffled: {shuffled}");
            let again = handed_to_itself(&first, &songs, |_| {});
            assert_eq!(uris(again.next_tracks()), before, "shuffled: {shuffled}");
        }
    }

    /// What `playing` plays, handed to that same player. `told` changes the queue that comes
    /// with it.
    fn handed_to_itself(playing: &ConnectState, songs: &[ContextTrack], told: impl Fn(&mut Vec<ContextTrack>)) -> ConnectState {
        let there = playing.player().clone();
        let mut queue: Vec<_> = there.next_tracks.iter().filter(|track| track.is_queue()).filter_map(song).collect();
        told(&mut queue);
        let mut transfer = handover(Vec::new(), &there.track.uid, queue);
        transfer.current_session.mut_or_insert_default().context.mut_or_insert_default().uri = Some(PLAYLIST.to_string());
        transfer.options.mut_or_insert_default().shuffling_context = Some(playing.shuffling_context());
        let mut state = state();
        *state.player_mut() = there.clone();
        let list = HandedOver::of(&transfer, Some(&there), &there.track.uri);
        let mut list = HandedOver::to_put_in_order_by(None, Some(&there), list, &there.track, playing.shuffling_context()).unwrap();
        state.handle_initial_transfer(&mut transfer, Some(PLAYLIST.to_string()));
        list.dealt = state.deal_as(list.dealt.take());
        let mut state = with_playlist(state, songs);
        state.finish_transfer(transfer).unwrap();
        state.carry_on_in_order_of(&list).unwrap();
        state
    }

    #[test]
    fn music_picked_twice_keeps_the_list_that_is_waited_for() {
        let songs = playlist(45);
        let mut first = playing_shuffled(&songs, 3);
        let playing = first.player().track.as_ref().unwrap().clone();
        let kept = |waited_for: &HandedOver, playing: &ProvidedTrack| {
            HandedOver::to_put_in_order_by(Some(waited_for.clone()), None, None, playing, true).is_some()
        };
        let waited_for = HandedOver::from_player(first.player()).unwrap();
        assert!(kept(&waited_for, &playing));
        // While a queued song plays, too.
        first.add_to_queue(provided('Q', Provider::Queue), true);
        first.next_track().unwrap();
        let queued = first.player().track.as_ref().unwrap().clone();
        let waited_for = HandedOver::from_player(first.player()).unwrap();
        assert!(kept(&waited_for, &queued));
        assert!(!kept(&waited_for, &playing), "a song of the list plays by now");
    }

    #[test]
    fn a_queued_song_missing_from_the_second_handover_comes_from_the_first() {
        let songs = playlist(45);
        let mut first = playing_shuffled(&songs, 3);
        first.handle_shuffle(false).unwrap();
        first.add_to_queue(provided('Q', Provider::Queue), true);
        let expected = uris(first.next_tracks());
        let list = HandedOver::from_player(first.player()).unwrap();
        let mut second = with_playlist(state(), &songs);
        let at = uris_of(&songs).iter().position(|song| *song == first.player().track.uri).unwrap();
        second.reset_playback_to_position(Some(at)).unwrap();
        assert!(second.carry_on_in_order_of(&list).unwrap());
        assert_eq!(uris(second.next_tracks()), expected);
        assert!(!second.carry_on_in_order_of(&list).unwrap(), "nothing left to change");
    }

    #[test]
    fn a_queued_song_playing_stays_the_one_shown_in_a_shuffled_playlist() {
        let songs = playlist(45);
        let mut first = playing_shuffled(&songs, 3);
        first.add_to_queue(provided('Q', Provider::Queue), true);
        first.next_track().unwrap();
        assert!(first.current_track(|track| track.is_queue()));
        let second = handed_to_another(&first, &songs, true);
        assert_eq!(second.current_track(|track| track.uri.clone()), uri('Q'));
        assert_eq!(uris(second.next_tracks()), uris(first.next_tracks()));
    }

    #[test]
    fn a_shuffled_playlist_keeps_its_order_though_how_it_was_dealt_is_not_known() {
        // As from an older Spotlight or Spotify's own app.
        let songs = playlist(300);
        let first = playing_shuffled(&songs, 20);
        let second = handed_to_another(&first, &songs, false);
        assert_eq!(uris(second.next_tracks()), uris(first.next_tracks()));
        let mut heard = to_the_end(second);
        heard.sort();
        heard.dedup();
        assert!(to_the_end(first).iter().all(|song| heard.contains(song)), "no song is lost");
    }

    #[test]
    fn a_shuffled_playlist_changed_by_hand_keeps_that_order() {
        let songs = playlist(45);
        let mut first = playing_shuffled(&songs, 5);
        let mut changed = uris(first.next_tracks());
        let before = changed.clone();
        let last = changed.pop().unwrap();
        changed.insert(0, last);
        changed.remove(3);
        first.set_upcoming(&before, &changed);
        assert_eq!(uris(first.next_tracks()), changed);
        let second = handed_to_another(&first, &songs, true);
        assert_eq!(uris(second.next_tracks()), changed);
        assert_eq!(to_the_end(second), changed, "the song taken out stays out");
    }

    #[test]
    fn a_playlist_changed_by_hand_keeps_that_order_without_shuffle_too() {
        let songs = playlist(200);
        let mut first = with_playlist(state(), &songs);
        first.reset_playback_to_position(Some(4)).unwrap();
        let same = handed_to_another(&first, &songs, true);
        assert_eq!(to_the_end(same).len(), 195);

        let before = uris(first.next_tracks());
        let mut changed = before.clone();
        let moved = changed.remove(20);
        changed.insert(0, moved);
        first.set_upcoming(&before, &changed);
        let second = handed_to_another(&first, &songs, true);
        assert_eq!(uris(second.next_tracks())[..60], changed[..60]);
        let heard = to_the_end(second);
        assert_eq!(heard.len(), 195, "the rest follows, and nothing twice");
        assert_eq!(heard[80..], uris_of(&songs)[85..]);
    }

    #[test]
    fn shuffle_turned_off_after_the_move_goes_on_as_written() {
        let songs = playlist(45);
        let mut second = handed_to_another(&playing_shuffled(&songs, 7), &songs, true);
        let playing = second.current_track(|track| track.uri.clone());
        second.handle_shuffle(false).unwrap();
        let at = uris_of(&songs).iter().position(|song| *song == playing).unwrap();
        assert_eq!(uris(second.next_tracks()), uris_of(&songs)[at + 1..]);
    }

    #[test]
    fn a_shuffled_repeating_playlist_goes_round_in_the_same_order() {
        let songs = playlist(30);
        let mut first = playing_shuffled(&songs, 12);
        first.set_repeat_context(true);
        first.player_mut().next_tracks.clear();
        first.update_context_index(ContextType::Default, 13).unwrap();
        first.fill_up_next_tracks().unwrap();
        let second = handed_to_another(&first, &songs, true);
        assert_eq!(uris(second.next_tracks())[..60], uris(first.next_tracks())[..60]);
    }

    #[test]
    fn queued_songs_keep_their_place_in_a_shuffled_playlist() {
        let songs = playlist(45);
        let mut first = playing_shuffled(&songs, 3);
        first.add_to_queue(provided('Q', Provider::Queue), true);
        let second = handed_to_another(&first, &songs, true);
        assert_eq!(uris(second.next_tracks()), uris(first.next_tracks()));
        assert!(second.next_tracks()[0].is_queue());
    }

    #[test]
    fn a_handover_with_the_playlist_as_written_doesn_t_undo_shuffle() {
        let songs = playlist(45);
        let list = HandedOver { tracks: songs.clone(), current: Some(9), resume_at: 10, ..Default::default() };
        let mut state = with_playlist(state(), &songs);
        state.set_shuffle(true);
        state.set_track(state.context.as_ref().unwrap().tracks[9].clone());
        state.shuffle_new().unwrap();
        let dealt = uris(state.next_tracks());
        assert!(!state.carry_on_in_order_of(&list).unwrap());
        assert_eq!(uris(state.next_tracks()), dealt);
    }

    #[test]
    fn a_playlist_the_song_is_no_longer_in_is_left_as_it_came() {
        let songs = playlist(20);
        let first = playing_shuffled(&songs, 3);
        let list = HandedOver::from_player(first.player()).unwrap();
        let playing = first.current_track(|track| track.uri.clone());
        let without: Vec<_> = songs.into_iter().filter(|song| song.uri.as_ref() != Some(&playing)).collect();
        let mut state = with_playlist(state(), &without);
        state.set_shuffle(true);
        assert!(state.carry_on_in_order_of(&list).is_err());
    }

    fn uris(tracks: &[ProvidedTrack]) -> Vec<String> {
        tracks.iter().map(|track| track.uri.clone()).collect()
    }

    fn uris_of(tracks: &[ContextTrack]) -> Vec<String> {
        tracks.iter().filter_map(|track| track.uri.clone()).collect()
    }

    #[test]
    fn a_long_list_loses_no_song_to_the_queued_ones() {
        // More songs than a device keeps as coming up, and two queued ones among them.
        let numbered = |number: usize| ContextTrack {
            uri: Some(format!("spotify:track:{number:022}")),
            uid: Some(format!("u{number}")),
            ..Default::default()
        };
        let list = HandedOver {
            tracks: (0..120).map(numbered).collect(),
            current: Some(0),
            resume_at: 1,
            queued: vec![Queued { after: 0, track: numbered(500) }, Queued { after: 3, track: numbered(501) }],
            read_from: THE_REPORT,
            ..Default::default()
        };
        let mut state = carry_on(state(), &list);
        assert_eq!(state.next_tracks().len(), SPOTIFY_MAX_NEXT_TRACKS_SIZE);
        let mut heard = Vec::new();
        while let Some(next) = state.next_tracks().first().map(|track| track.uri.clone()) {
            heard.push(next);
            state.next_track().unwrap();
        }
        let mut expected: Vec<String> = (1..120).map(|number| numbered(number).uri.unwrap()).collect();
        expected.insert(0, numbered(500).uri.unwrap());
        expected.insert(4, numbered(501).uri.unwrap());
        assert_eq!(heard, expected);
    }

    #[test]
    fn a_handed_over_list_can_be_handed_on() {
        // What this player then reports is what the next device reads.
        let list = HandedOver::from_player(&report("ab", 'c', "XdYe")).unwrap();
        let state = carry_on(state(), &list);
        let again = HandedOver::from_player(state.player()).unwrap();
        assert_eq!(letters(&again.tracks), "abcde");
        assert_eq!(queued(&again), "X0Y1");
        assert_eq!((again.current, again.resume_at), (Some(2), 3));
    }

    #[test]
    fn a_queued_song_playing_in_both_the_report_and_the_handover() {
        let mut transfer = handover(pages("cd"), "uc", pages("XY"));
        transfer.queue.mut_or_insert_default().is_playing_queue = Some(true);
        let list = HandedOver::of(&transfer, Some(&report("ab", 'X', "Ycd")), &uri('X')).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("abcd".to_string(), "Y0".to_string()));
        assert_eq!((list.current, list.resume_at), (None, 2));
        // They differ: the handover's, as it is. Neither has a song of the list playing.
        let list = HandedOver::of(&transfer, Some(&report("ab", 'X', "cd")), &uri('X')).unwrap();
        assert_eq!((letters(&list.tracks), queued(&list)), ("cd".to_string(), "Y0".to_string()));
    }

    #[test]
    fn a_list_that_doesn_t_fit_what_was_loaded_is_an_error_not_a_crash() {
        let mut list = HandedOver::from_player(&report("ab", 'c', "de")).unwrap();
        let mut state = state();
        let context = Context {
            uri: Some("spotify:web-api".to_string()),
            pages: vec![ContextPage::from(list.tracks[..2].to_vec())],
            ..Default::default()
        };
        state.update_context(context, ContextType::Default).unwrap();
        assert!(state.carry_on_from(&list).is_err(), "the song playing isn't in it");
        list.current = None;
        list.resume_at = 9;
        assert!(state.carry_on_from(&list).is_ok(), "nothing left of it to play");
        assert!(state.next_tracks().is_empty());
    }

    #[test]
    fn a_short_repeating_list_with_a_queued_song_plays_round_and_round() {
        let list = HandedOver::from_player(&report("", 'a', "bXc|abc")).unwrap();
        let mut repeating = state();
        repeating.set_repeat_context(true);
        let mut state = carry_on(repeating, &list);
        let mut heard = String::new();
        for _ in 0..8 {
            state.next_track().unwrap();
            heard.push_str(&played(std::slice::from_ref(state.player().track.as_ref().unwrap())));
        }
        assert_eq!(heard, "bXcabcab", "the queued song once, the list for ever");
    }
}
