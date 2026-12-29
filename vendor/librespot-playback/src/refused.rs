//! Spotlight: what to make of a song that didn't load, and when to ask Spotify for it again.
//! See SPOTLIGHT-CHANGES.md. Nothing here touches the player, so all of it can be tested alone.

use std::time::{Duration, Instant};

use librespot_audio::AudioFileError;
use librespot_core::{
    Error, FileId, SpotifyId, SpotifyUri, audio_key::AudioKeyError, cdn_url::CdnUrlError,
    error::ErrorKind, http_client::HttpClientError, spclient::SpClientError,
};
use librespot_metadata::MetadataError;

/// How long to wait before each try the player makes by itself. After the last one it stops
/// asking until something is pressed.
const WAITS: [Duration; 3] = [
    Duration::from_secs(4),
    Duration::from_secs(12),
    Duration::from_secs(30),
];
/// A press asks again at once, but never sooner than this after a refusal, so ten quick presses
/// don't become ten requests.
const LEAST_BETWEEN: Duration = Duration::from_secs(4);
/// This many songs in a row are passed over because Spotify says there's nothing there. After
/// that it isn't the songs: an answer without what was asked for is also how it may say no.
const MISSING_IN_A_ROW: usize = 5;
/// After this long without a refusal the waits start over.
const FORGOTTEN_AFTER: Duration = Duration::from_secs(600);

/// Why a song isn't playing though nothing is wrong with the song.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotNow {
    /// Spotify answered, and said no.
    Refused,
    /// No answer came: a lost connection, or one too slow.
    NoAnswer,
}

/// Why a song didn't load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhyNot {
    /// The song itself can't play: gone, not sold here, broken, or in no format known here.
    Song,
    /// Spotify answered that it has nothing for this song. `Refusals::believed` says what to
    /// make of it.
    Missing,
    /// Spotify refuses this song again and again while it still serves another one.
    OnlyThisSong,
    /// Spotify won't hand this song over. It looks the same whether it refuses this song or
    /// every song.
    Denied,
    /// Spotify said it was asked too often.
    TooMany,
    NoAnswer,
    /// Something else was picked before the song had loaded. Nobody is waiting for this.
    NotWanted,
}

impl WhyNot {
    /// The reason, if it isn't about the song.
    pub(crate) fn not_now(self) -> Option<NotNow> {
        match self {
            Self::Song | Self::Missing | Self::OnlyThisSong => None,
            Self::Denied | Self::TooMany => Some(NotNow::Refused),
            Self::NoAnswer | Self::NotWanted => Some(NotNow::NoAnswer),
        }
    }
}

/// What an error on the way to a song says about it.
impl From<&Error> for WhyNot {
    fn from(error: &Error) -> Self {
        // These come with a kind that says "try again later", which isn't so.
        match error.error.downcast_ref() {
            Some(MetadataError::Empty) => return Self::Missing,
            Some(_) => return Self::Song,
            None => (),
        }
        if let Some(SpClientError::ExpectedEntry(_)) = error.error.downcast_ref() {
            return Self::Missing;
        }
        // An answer too: no address to get the file from. That can be this song or all of them.
        if let Some(CdnUrlError::Storage | CdnUrlError::Unresolved) = error.error.downcast_ref() {
            return Self::Denied;
        }
        let of_a_file = |error: &AudioFileError| match error {
            AudioFileError::StatusCode(code) => Some(code.as_u16()),
            _ => None,
        };
        let code = match error.error.downcast_ref() {
            Some(HttpClientError::StatusCode(code)) => Some(code.as_u16()),
            None => error.error.downcast_ref().and_then(of_a_file),
        };
        if let Some(code) = code {
            return match code {
                404 | 410 | 451 => Self::Missing,
                429 => Self::TooMany,
                408 => Self::NoAnswer,
                400..=499 => Self::Denied,
                // A redirect is what a public network sends that wants a sign-in first.
                _ => Self::NoAnswer,
            };
        }
        match error.kind {
            // None of these name the song. What isn't found may be the folder songs are kept in,
            // and what isn't implemented a sign-in step, which would fail every song in turn.
            ErrorKind::NotFound
            | ErrorKind::Unimplemented
            | ErrorKind::PermissionDenied
            | ErrorKind::Unauthenticated
            | ErrorKind::InvalidArgument
            | ErrorKind::FailedPrecondition => Self::Denied,
            ErrorKind::ResourceExhausted => Self::TooMany,
            _ => Self::NoAnswer,
        }
    }
}

/// What a key that didn't come says. Spotify's own answer is only yes or no, and anything else
/// is no answer at all.
pub(crate) fn no_key(error: &Error) -> WhyNot {
    match error.error.downcast_ref() {
        Some(AudioKeyError::AesKey) => WhyNot::Denied,
        _ => WhyNot::NoAnswer,
    }
}

/// What a decoder that gave up says. It only has words for it, and it also stops when the
/// download does.
pub(crate) fn decoder_gave_up(said: &str) -> WhyNot {
    let said = said.to_ascii_lowercase();
    let no_download = ["timeout", "timed out", "deadline expired", "channel closed", "disconnected"];
    if no_download.iter().any(|words| said.contains(words)) {
        WhyNot::NoAnswer
    } else {
        WhyNot::Song
    }
}

/// Whether a file plays without a key, by its first bytes. Few do, some podcasts among them.
/// Without this a refused key showed only once the decoder had read through a file of noise,
/// seconds later, and as a broken file.
pub(crate) fn plays_without_key(start: &[u8]) -> bool {
    start.starts_with(b"OggS")
        || start.starts_with(b"ID3")
        || start.starts_with(b"fLaC")
        // The start of an MP3 frame: eleven set bits, then a version and a layer that exist.
        || matches!(start, [0xff, second, third, ..]
            if second & 0xe0 == 0xe0
                && second & 0x18 != 0x08
                && second & 0x06 != 0
                && third & 0xf0 != 0xf0
                && third & 0x0c != 0x0c)
}

/// Whether a song has to be asked of Spotify at all. One that doesn't is never held back.
pub(crate) fn needs_spotify(song: &SpotifyUri) -> bool {
    !matches!(song, SpotifyUri::Local { .. })
}

/// Every refusal so far that still counts, and what follows from them.
#[derive(Debug, Clone)]
pub(crate) struct Refusals {
    waits: [Duration; 3],
    least_between: Duration,
    /// How many of the waits have been used.
    waited: usize,
    /// When a song last didn't load, for a reason that isn't about the song.
    last: Option<Instant>,
    /// When Spotify last said no.
    last_no: Option<Instant>,
    /// The song refused last, and how many times in a row.
    song: Option<(SpotifyUri, u32)>,
    /// A song has been passed over as the only one refused, and none has loaded since.
    one_passed_over: bool,
    /// The songs in a row Spotify had nothing for.
    missing: Vec<SpotifyUri>,
    /// The last key Spotify gave. Asked for again to tell a refused song from a refused listener.
    last_key: Option<(SpotifyId, FileId)>,
}

impl Default for Refusals {
    fn default() -> Self {
        Self {
            waits: WAITS,
            least_between: LEAST_BETWEEN,
            waited: 0,
            last: None,
            last_no: None,
            song: None,
            one_passed_over: false,
            missing: vec![],
            last_key: None,
        }
    }
}

impl Refusals {
    /// Spotify gave a key.
    pub(crate) fn got_key(&mut self, track: SpotifyId, file: FileId) {
        self.last_key = Some((track, file));
    }

    /// A song came from Spotify whole, so it's serving songs again.
    pub(crate) fn loaded(&mut self) {
        *self = Self {
            waits: self.waits,
            least_between: self.least_between,
            last_key: self.last_key,
            ..Self::default()
        };
    }

    /// What to make of Spotify having nothing for `song`: a few in a row are gone, more are not.
    pub(crate) fn believed(&mut self, song: &SpotifyUri, why: WhyNot) -> WhyNot {
        if why != WhyNot::Missing {
            return why;
        }
        if !self.missing.contains(song) {
            // The next ones say no more than this one does.
            self.missing.truncate(MISSING_IN_A_ROW);
            self.missing.push(song.clone());
        }
        match self.missing.iter().position(|missing| missing == song) {
            Some(place) if place < MISSING_IN_A_ROW => WhyNot::Song,
            _ => WhyNot::Denied,
        }
    }

    /// A song didn't load.
    pub(crate) fn did_not_load(&mut self, song: &SpotifyUri, why: WhyNot, now: Instant) {
        match why {
            WhyNot::Song | WhyNot::Missing | WhyNot::NotWanted => return,
            WhyNot::OnlyThisSong => {
                self.one_passed_over = true;
                self.song = None;
                return;
            }
            WhyNot::Denied | WhyNot::TooMany | WhyNot::NoAnswer => (),
        }
        let forgotten = |last: Instant| now.saturating_duration_since(last) >= FORGOTTEN_AFTER;
        if self.last.is_some_and(forgotten) {
            self.loaded();
        }
        self.last = Some(now);
        if why.not_now() == Some(NotNow::Refused) {
            self.last_no = Some(now);
        }
        if why == WhyNot::Denied {
            self.song = match self.song.take() {
                Some((same, times)) if same == *song => Some((same, times + 1)),
                _ => Some((song.clone(), 1)),
            };
        }
    }

    /// The key to ask for if `song` is refused once more. If Spotify gives it, it serves songs,
    /// and it's this one it won't. That passes over one song at most until another has loaded,
    /// so it never becomes a run through the whole list.
    pub(crate) fn key_to_compare(&self, song: &SpotifyUri) -> Option<(SpotifyId, FileId)> {
        let refused_before = matches!(&self.song, Some((refused, _)) if refused == song);
        // Its own key says nothing: if that comes now, the song plays on the next try.
        let its_own = SpotifyId::try_from(song).ok();
        self.last_key
            .filter(|(track, _)| refused_before && !self.one_passed_over && its_own != Some(*track))
    }

    /// How long until the player tries again by itself, or `None` if it has tried enough.
    pub(crate) fn next_wait(&mut self) -> Option<Duration> {
        let wait = self.waits.get(self.waited).copied()?;
        self.waited += 1;
        Some(wait)
    }

    /// How long something pressed now still has to wait. `None` if it can be asked at once.
    pub(crate) fn hold(&self, now: Instant) -> Option<Duration> {
        let since = now.saturating_duration_since(self.last_no?);
        self.least_between.checked_sub(since).filter(|left| !left.is_zero())
    }

    #[cfg(test)]
    pub(crate) fn quicker(waits_ms: [u64; 3], least_between_ms: u64) -> Self {
        Self {
            waits: waits_ms.map(Duration::from_millis),
            least_between: Duration::from_millis(least_between_ms),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(n: u8) -> SpotifyUri {
        SpotifyUri::Track { id: SpotifyId { id: n as u128 } }
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn it_waits_longer_each_time_and_then_stops_asking() {
        let mut refusals = Refusals::default();
        let mut now = Instant::now();
        let mut waits = vec![];
        for _ in 0..6 {
            refusals.did_not_load(&song(1), WhyNot::Denied, now);
            let wait = refusals.next_wait();
            now += wait.unwrap_or(secs(60));
            waits.push(wait);
        }
        assert_eq!(waits, [Some(secs(4)), Some(secs(12)), Some(secs(30)), None, None, None]);
    }

    #[test]
    fn the_waits_start_over_once_a_song_has_loaded() {
        let mut refusals = Refusals::default();
        let now = Instant::now();
        for _ in 0..4 {
            refusals.did_not_load(&song(1), WhyNot::Denied, now);
            refusals.next_wait();
        }
        refusals.loaded();
        assert_eq!(refusals.hold(now), None);
        refusals.did_not_load(&song(2), WhyNot::Denied, now);
        assert_eq!(refusals.next_wait(), Some(secs(4)));
    }

    #[test]
    fn the_waits_start_over_after_ten_quiet_minutes() {
        let mut refusals = Refusals::default();
        let now = Instant::now();
        for _ in 0..4 {
            refusals.did_not_load(&song(1), WhyNot::Denied, now);
            refusals.next_wait();
        }
        refusals.did_not_load(&song(1), WhyNot::Denied, now + secs(599));
        assert_eq!(refusals.next_wait(), None);
        refusals.did_not_load(&song(1), WhyNot::Denied, now + secs(599 + 600));
        assert_eq!(refusals.next_wait(), Some(secs(4)));
    }

    #[test]
    fn a_press_never_asks_sooner_than_four_seconds_after_a_no() {
        let mut refusals = Refusals::default();
        let now = Instant::now();
        assert_eq!(refusals.hold(now), None);
        refusals.did_not_load(&song(1), WhyNot::TooMany, now);
        assert_eq!(refusals.hold(now + secs(1)), Some(secs(3)));
        assert_eq!(refusals.hold(now + secs(4)), None);
        assert_eq!(refusals.hold(now + secs(40)), None);
    }

    /// Nothing is spared by waiting for a connection that may be back already.
    #[test]
    fn a_press_after_a_lost_connection_asks_at_once() {
        let mut refusals = Refusals::default();
        let now = Instant::now();
        refusals.did_not_load(&song(1), WhyNot::NoAnswer, now);
        assert_eq!(refusals.hold(now), None);
        assert_eq!(refusals.next_wait(), Some(secs(4)));
    }

    #[test]
    fn a_song_is_only_suspected_once_refused_and_once_a_key_was_given() {
        let mut refusals = Refusals::default();
        let now = Instant::now();
        let key = (SpotifyId { id: 9 }, FileId([9; 20]));
        refusals.did_not_load(&song(1), WhyNot::Denied, now);
        assert_eq!(refusals.key_to_compare(&song(1)), None, "no key to compare with");

        refusals.got_key(key.0, key.1);
        refusals.loaded();
        assert_eq!(refusals.key_to_compare(&song(1)), None, "not refused since");
        refusals.did_not_load(&song(1), WhyNot::Denied, now);
        assert_eq!(refusals.key_to_compare(&song(1)), Some(key));
        assert_eq!(refusals.key_to_compare(&song(2)), None, "another song");

        // The song that played last, started again.
        refusals.did_not_load(&song(9), WhyNot::Denied, now);
        assert_eq!(refusals.key_to_compare(&song(9)), None, "its own key says nothing");
    }

    #[test]
    fn one_song_is_passed_over_until_another_has_loaded() {
        let mut refusals = Refusals::default();
        let now = Instant::now();
        let key = (SpotifyId { id: 9 }, FileId([9; 20]));
        refusals.got_key(key.0, key.1);
        refusals.did_not_load(&song(1), WhyNot::Denied, now);
        refusals.did_not_load(&song(1), WhyNot::OnlyThisSong, now);

        refusals.did_not_load(&song(2), WhyNot::Denied, now);
        assert_eq!(refusals.key_to_compare(&song(2)), None);

        refusals.loaded();
        refusals.did_not_load(&song(2), WhyNot::Denied, now);
        assert_eq!(refusals.key_to_compare(&song(2)), Some(key));
    }

    /// Being asked too often, or no answer, is never held against a song.
    #[test]
    fn only_a_plain_no_counts_against_a_song() {
        let mut refusals = Refusals::default();
        let now = Instant::now();
        refusals.got_key(SpotifyId { id: 9 }, FileId([9; 20]));
        refusals.did_not_load(&song(1), WhyNot::TooMany, now);
        refusals.did_not_load(&song(1), WhyNot::NoAnswer, now);
        assert_eq!(refusals.key_to_compare(&song(1)), None);
    }

    #[test]
    fn many_missing_songs_in_a_row_are_not_the_songs_doing() {
        let mut refusals = Refusals::default();
        for n in 1..=5 {
            assert_eq!(refusals.believed(&song(n), WhyNot::Missing), WhyNot::Song);
            assert_eq!(refusals.believed(&song(n), WhyNot::Missing), WhyNot::Song, "tried again");
        }
        for n in [6, 6, 7, 6] {
            assert_eq!(refusals.believed(&song(n), WhyNot::Missing), WhyNot::Denied);
        }
        assert_eq!(refusals.believed(&song(8), WhyNot::Song), WhyNot::Song, "known to be broken");
        assert_eq!(refusals.believed(&song(8), WhyNot::NoAnswer), WhyNot::NoAnswer);
        refusals.loaded();
        assert_eq!(refusals.believed(&song(6), WhyNot::Missing), WhyNot::Song);
    }

    #[test]
    fn a_song_nobody_waits_for_and_a_broken_one_change_nothing() {
        let mut refusals = Refusals::default();
        let now = Instant::now();
        refusals.did_not_load(&song(1), WhyNot::NotWanted, now);
        refusals.did_not_load(&song(1), WhyNot::Song, now);
        assert_eq!(refusals.hold(now), None);
        assert_eq!(refusals.next_wait(), Some(secs(4)));
    }

    #[test]
    fn a_refused_key_is_a_no_and_a_late_one_is_no_answer() {
        assert_eq!(no_key(&AudioKeyError::AesKey.into()), WhyNot::Denied);
        assert_eq!(no_key(&AudioKeyError::Timeout.into()), WhyNot::NoAnswer);
        assert_eq!(no_key(&AudioKeyError::Channel.into()), WhyNot::NoAnswer);
    }

    #[test]
    fn errors_are_told_apart() {
        let why = |error: Error| WhyNot::from(&error);
        let answers = [
            (302, WhyNot::NoAnswer),
            (400, WhyNot::Denied),
            (401, WhyNot::Denied),
            (403, WhyNot::Denied),
            (404, WhyNot::Missing),
            (408, WhyNot::NoAnswer),
            (410, WhyNot::Missing),
            (416, WhyNot::Denied),
            (429, WhyNot::TooMany),
            (451, WhyNot::Missing),
            (503, WhyNot::NoAnswer),
        ];
        for (code, expected) in answers {
            let status = || code.try_into().expect("a status code");
            assert_eq!(why(HttpClientError::StatusCode(status()).into()), expected, "{code}");
            assert_eq!(why(AudioFileError::StatusCode(status()).into()), expected, "a file's {code}");
        }
        assert_eq!(why(SpClientError::ExpectedEntry("data").into()), WhyNot::Missing);
        assert_eq!(why(Error::unavailable(MetadataError::Empty)), WhyNot::Missing);
        assert_eq!(why(SpClientError::NoData.into()), WhyNot::Denied);
        assert_eq!(why(CdnUrlError::Unresolved.into()), WhyNot::Denied);
        assert_eq!(why(CdnUrlError::Expired.into()), WhyNot::NoAnswer);
        // Neither names the song: the folder songs are kept in, and a sign-in step.
        assert_eq!(why(Error::not_found("no such folder")), WhyNot::Denied);
        assert_eq!(why(Error::unimplemented("a code challenge")), WhyNot::Denied);
        assert_eq!(why(Error::resource_exhausted("rate limited")), WhyNot::TooMany);
        assert_eq!(why(Error::deadline_exceeded("late")), WhyNot::NoAnswer);
        assert_eq!(why(Error::unavailable("3 URLs failed")), WhyNot::NoAnswer);
        assert_eq!(why(Error::unavailable(MetadataError::ExplicitContentFiltered)), WhyNot::Song);
        assert_eq!(why(AudioFileError::WaitTimeout.into()), WhyNot::NoAnswer);
    }

    #[test]
    fn a_decoder_stopped_by_the_download_is_not_a_broken_song() {
        let late = "Deadline expired before operation could complete { wait timeout exceeded }";
        assert_eq!(decoder_gave_up(late), WhyNot::NoAnswer);
        assert_eq!(decoder_gave_up("Symphonia Decoder Error: end of stream"), WhyNot::Song);
        assert_eq!(decoder_gave_up("Unsupported sample rate: 48000"), WhyNot::Song);
    }

    #[test]
    fn a_file_that_needs_no_key_is_known_by_its_start() {
        assert!(plays_without_key(b"OggS\0\x02"));
        assert!(plays_without_key(b"ID3\x04"));
        assert!(plays_without_key(&[0xff, 0xfb, 0x90, 0x00]));
        assert!(!plays_without_key(&[0x8b, 0x12, 0xf0, 0x77]));
        assert!(!plays_without_key(&[0xff, 0xff, 0xff, 0xff]));
        assert!(!plays_without_key(&[]));
    }

    #[test]
    fn a_file_on_this_device_is_never_held_back() {
        assert!(needs_spotify(&song(1)));
        let local = SpotifyUri::from_uri("spotify:local:Artist:Album:Title:180").expect("a local file");
        assert!(!needs_spotify(&local));
    }
}
