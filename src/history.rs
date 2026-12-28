//! The songs played on this PC. Spotify's list of recently played songs leaves out what
//! Spotlight's own player plays, so Spotlight keeps a short list of its own and puts the two
//! together for Recently played. Each account has its own list, so signing in as someone else
//! never shows what the last one played.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config;
use crate::models::FullTrack;

/// As many as Spotify gives back, which is as many as the page shows.
pub const KEPT: usize = 50;

/// How long a song plays before it counts, as Spotify counts it.
const COUNTS_AFTER_MS: u32 = 30_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Play {
    /// When it counted, in milliseconds since 1970 (UTC).
    pub at_ms: i64,
    pub track: FullTrack,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    /// Newest first.
    plays: Vec<Play>,
}

/// Held while a list is read and written back, so two changes can't cross.
static FILES: Mutex<()> = Mutex::new(());

/// An account's name as part of a file name.
pub fn safe_account(account: &str) -> String {
    account
        .chars()
        .map(|letter| if letter.is_ascii_alphanumeric() || matches!(letter, '-' | '_' | '.') { letter } else { '_' })
        .collect()
}

/// The list's file name. Without an account it's the list from before lists were kept by
/// account, which also holds plays from while the account wasn't known yet. The next account
/// signed in takes those over.
fn file_name(account: Option<&str>) -> String {
    match account {
        None => "history.json".to_string(),
        Some(account) => format!("history-{}.json", safe_account(account)),
    }
}

fn path(account: Option<&str>) -> Result<PathBuf> {
    Ok(config::config_dir()?.join(file_name(account)))
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as i64)
}

/// A missing file is an empty list, and so is a damaged one, which is set aside. One that can't
/// be opened just now is an error, so it isn't written over with next to nothing.
fn read(path: &Path) -> Result<Vec<Play>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    match serde_json::from_slice::<File>(&bytes) {
        Ok(file) => Ok(file.plays),
        Err(_) => {
            fs::rename(path, path.with_extension("json.damaged"))?;
            Ok(Vec::new())
        }
    }
}

fn write(path: &Path, plays: Vec<Play>) -> Result<()> {
    let partial = path.with_extension("json.partial");
    config::write_durably(&partial, &serde_json::to_vec(&File { plays })?)?;
    fs::rename(&partial, path)?;
    Ok(())
}

/// Two lists as one, newest first.
fn combined(mut plays: Vec<Play>, more: Vec<Play>) -> Vec<Play> {
    plays.extend(more);
    plays.sort_by_key(|play| std::cmp::Reverse(play.at_ms));
    plays.truncate(KEPT);
    plays
}

/// Moves the plays not yet in an account's list into `account`'s.
fn claim(account: &str) -> Result<()> {
    let unclaimed = path(None)?;
    if !unclaimed.exists() {
        return Ok(());
    }
    let own = path(Some(account))?;
    write(&own, combined(read(&own)?, read(&unclaimed)?))?;
    fs::remove_file(unclaimed)?;
    Ok(())
}

/// Gives `account` the plays recorded before it was known.
pub fn adopt(account: &str) {
    let _files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = claim(account);
}

/// The songs `account` played here, newest first.
pub fn load(account: Option<&str>) -> Vec<Play> {
    let _files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(account) = account {
        let _ = claim(account);
    }
    path(account).and_then(|path| read(&path)).unwrap_or_default()
}

/// Adds a song to the front of the list of the account `whose` names.
pub fn record(whose: impl FnOnce() -> Option<Option<String>>, play: Play) -> Result<()> {
    let _files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    // Asked only now, with the files held, so the play can't go into the unclaimed list just
    // after its account claimed it. `None` leaves it out.
    let Some(account) = whose() else { return Ok(()) };
    if let Some(account) = account.as_deref() {
        let _ = claim(account);
    }
    let path = path(account.as_deref())?;
    write(&path, combined(vec![play], read(&path)?))
}

/// A song that counted, and how long it has played so far. The listening log is told again
/// whenever that grows, with the same `began_ms`, which is how it knows the play.
#[derive(Clone, Debug, PartialEq)]
pub struct Heard {
    pub account: Option<String>,
    /// When it first played, in milliseconds since 1970 (UTC).
    pub began_ms: i64,
    /// Time it spent playing, which leaves out pauses and never passes the song's length.
    pub listened_ms: u32,
    pub track: FullTrack,
}

/// The song the player has, and whether it has counted yet. Everything that starts or stops
/// the clock bumps `generation`, so a wait from before does nothing.
#[derive(Default)]
pub struct Watch {
    song: Option<FullTrack>,
    /// Whose plays these are.
    account: Option<String>,
    /// When the song first played, or zero before it has.
    began_ms: i64,
    /// How long it had played by the last time it stopped.
    listened: Duration,
    /// Since when it has been playing, while it is.
    playing_since: Option<Instant>,
    /// What the listening log was last told, so it hears only of more.
    told_ms: u32,
    /// Where the listening log hears of plays. Nowhere, in tests.
    heard_to: Option<Sender<Heard>>,
    /// How long a song must really have played before the log hears of it.
    heard_after_ms: u32,
    counted: bool,
    /// Sent to Last.fm and ListenBrainz, which count a play later than Spotify does.
    scrobbled: bool,
    /// Told to them as the song playing now.
    announced: bool,
    generation: u64,
}

/// How long a song has played when it is scrobbled, by Last.fm's rule, which ListenBrainz follows too:
/// half of it, or four minutes of a long one. Songs of 30 seconds or less never are.
pub fn scrobbles_at_ms(duration_ms: i32) -> Option<u32> {
    let duration = duration_ms.max(0) as u32;
    (duration > 30_000).then(|| (duration / 2).min(240_000))
}

impl Watch {
    /// Sends every counted song, and how long it played, to the listening log.
    pub fn report_to(&mut self, log: Sender<Heard>) {
        self.heard_to = Some(log);
        self.heard_after_ms = COUNTS_AFTER_MS;
    }

    /// Whose plays the next songs are.
    pub fn listener(&mut self, account: Option<String>) {
        self.account = account;
    }

    fn stop_clock(&mut self) {
        if let Some(since) = self.playing_since.take() {
            self.listened += since.elapsed();
        }
    }

    /// How long the song has played, once it has counted and if that is more than was last
    /// told. A song counts by where it has got to, so one picked up near its end counts at
    /// once: the log waits until it has really played half a minute, or nearly all of a
    /// shorter song.
    fn heard(&mut self) -> Option<Heard> {
        let song = self.song.as_ref().filter(|_| self.counted)?;
        let running = self.playing_since.map_or(Duration::ZERO, |since| since.elapsed());
        // Never more than the song: a computer that sleeps mid-song sends no pause.
        let listened_ms = (self.listened + running).as_millis().min(song.duration_ms.max(0) as u128) as u32;
        let needed = self.heard_after_ms.min((song.duration_ms.max(0) as u32).saturating_sub(1_000));
        if listened_ms < needed {
            return None;
        }
        if listened_ms <= self.told_ms {
            return None;
        }
        self.told_ms = listened_ms;
        Some(Heard { account: self.account.clone(), began_ms: self.began_ms, listened_ms, track: song.clone() })
    }

    /// Tells the listening log how long the song has played.
    fn tell(&mut self) {
        if let Some(heard) = self.heard() {
            if let Some(log) = &self.heard_to {
                let _ = log.send(heard);
            }
        }
    }

    /// Asked every so often while a counted song plays on, with the generation `playing`
    /// gave: tells the listening log how far it has got, so closing Spotlight mid-song loses
    /// little. False once the clock has stopped or started again since.
    pub fn plays_on(&mut self, generation: u64) -> bool {
        if generation != self.generation {
            return false;
        }
        self.tell();
        true
    }

    /// Spotlight is closing: what the listening log hasn't heard yet, to write before it goes.
    pub fn closing(&mut self) -> Option<Heard> {
        self.stop_clock();
        self.heard()
    }

    /// A new song, or the same one started again.
    pub fn song_changed(&mut self, song: FullTrack) {
        self.stop_clock();
        self.tell();
        self.began_ms = 0;
        self.listened = Duration::ZERO;
        self.told_ms = 0;
        self.song = Some(song);
        self.counted = false;
        self.scrobbled = false;
        self.announced = false;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Which start of the clock it is now, for a wait begun by `playing`, even one for a song
    /// that has counted already.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Asked just after `playing`, with the generation it gave: how long until the song is
    /// scrobbled, unless it has been already or never will be. It goes by how long the song has
    /// played, so one moved forward or picked up near its end isn't scrobbled for that.
    pub fn scrobble_wait(&self, uri: &str) -> Option<Duration> {
        let song = self.song.as_ref().filter(|song| song.uri == uri && !self.scrobbled)?;
        let needed = scrobbles_at_ms(song.duration_ms)?;
        Some(Duration::from_millis(u64::from(needed)).saturating_sub(self.listened))
    }

    /// The song, if it is still playing as it was when the wait began. Sent only once.
    pub fn scrobbles(&mut self, generation: u64) -> Option<FullTrack> {
        if generation != self.generation || self.scrobbled {
            return None;
        }
        self.scrobbled = true;
        self.song.clone()
    }

    /// The song playing, the first time it plays, to tell the scrobblers about.
    pub fn announce(&mut self, uri: &str) -> Option<FullTrack> {
        let song = self.song.as_ref().filter(|song| song.uri == uri && !self.announced)?.clone();
        self.announced = true;
        Some(song)
    }

    pub fn stopped(&mut self) {
        self.stop_clock();
        self.tell();
        self.generation = self.generation.wrapping_add(1);
    }

    /// The song is playing from `position_ms`. Gives how long to wait before it counts, and
    /// the generation to hand back to `counts`, unless it has counted already.
    pub fn playing(&mut self, uri: &str, position_ms: u32) -> Option<(Duration, u64)> {
        self.generation = self.generation.wrapping_add(1);
        if self.song.as_ref().is_some_and(|song| song.uri == uri) {
            // Also sent for a seek while playing, which is no pause.
            self.stop_clock();
            self.playing_since = Some(Instant::now());
            if self.began_ms == 0 {
                self.began_ms = now_ms();
            }
        }
        let song = self.song.as_ref().filter(|song| song.uri == uri && !self.counted)?;
        // A song shorter than the usual wait counts just before its end.
        let needed = COUNTS_AFTER_MS.min((song.duration_ms.max(0) as u32).saturating_sub(1_000));
        Some((Duration::from_millis(needed.saturating_sub(position_ms) as u64), self.generation))
    }

    /// The song, if it is still playing as it was when the wait began. It counts only once.
    pub fn counts(&mut self, generation: u64) -> Option<FullTrack> {
        if generation != self.generation || self.counted {
            return None;
        }
        self.counted = true;
        self.tell();
        self.song.clone()
    }
}

/// Spotify's recently played songs and the ones played here, newest first, with a song
/// played twice in a row listed once.
pub fn merge(from_spotify: Vec<(i64, FullTrack)>, played_here: Vec<Play>) -> Vec<FullTrack> {
    let mut all: Vec<(i64, FullTrack)> = from_spotify
        .into_iter()
        // Should Spotify list a song played here too, it's the same play: a song counts here
        // after 30 seconds, and Spotify lists it when it ends.
        .filter(|(at, song)| {
            !played_here.iter().any(|play| {
                play.track.uri == song.uri && (at - play.at_ms).abs() <= song.duration_ms.max(0) as i64 + 120_000
            })
        })
        .collect();
    all.extend(played_here.into_iter().map(|play| (play.at_ms, play.track)));
    all.sort_by(|a, b| b.0.cmp(&a.0));
    let mut songs: Vec<FullTrack> = Vec::with_capacity(all.len().min(KEPT));
    for (_, song) in all {
        if songs.last().is_some_and(|last| last.uri == song.uri) {
            continue;
        }
        songs.push(song);
        if songs.len() == KEPT {
            break;
        }
    }
    songs
}

/// Milliseconds since 1970 from a time as Spotify writes it, such as
/// `2026-11-08T22:01:28.123Z`.
pub fn parse_time_ms(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let number = |from: usize, to: usize| -> Option<i64> { text.get(from..to)?.parse().ok() };
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let mut rest = &text[19..];
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        let padded = format!("{:0<3}", &fraction[..digits.min(3)]);
        millis = padded.parse::<i64>().ok()?;
        rest = &fraction[digits..];
    }
    let offset_minutes = match rest {
        "Z" | "z" => 0,
        _ if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) => {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            sign * (rest.get(1..3)?.parse::<i64>().ok()? * 60 + rest.get(4..6)?.parse::<i64>().ok()?)
        }
        _ => return None,
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days since 1970 for a date in the Gregorian calendar (Howard Hinnant's method).
    let year_from_march = if month <= 2 { year - 1 } else { year };
    let era = year_from_march.div_euclid(400);
    let year_of_era = year_from_march - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_minutes * 60;
    Some(seconds * 1_000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Album;

    #[test]
    fn a_damaged_list_is_set_aside_rather_than_written_over() {
        let folder = std::env::temp_dir().join(format!("spotlight-history-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("history-me.json");
        assert!(read(&path).unwrap().is_empty());
        write(&path, vec![Play { at_ms: 5, track: song("a", 200_000) }]).unwrap();
        assert_eq!(read(&path).unwrap().len(), 1);
        fs::write(&path, b"{\"plays\": [{").unwrap();
        assert!(read(&path).unwrap().is_empty());
        assert!(!path.exists());
        assert_eq!(fs::read(folder.join("history-me.json.damaged")).unwrap(), b"{\"plays\": [{");
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_listening_log_hears_how_long_a_counted_song_played() {
        let (log, heard) = std::sync::mpsc::channel();
        let mut watch = Watch::default();
        watch.report_to(log);
        watch.heard_after_ms = 0;
        watch.listener(Some("me".to_string()));
        watch.song_changed(song("a", 200_000));
        let (_, generation) = watch.playing("a", 0).unwrap();
        // Not before it counts.
        watch.stopped();
        assert!(heard.try_recv().is_err());
        let (_, generation_again) = watch.playing("a", 0).unwrap();
        assert_ne!(generation, generation_again);
        std::thread::sleep(Duration::from_millis(15));
        assert!(watch.counts(generation_again).is_some());
        let first = heard.try_recv().unwrap();
        assert_eq!(first.account.as_deref(), Some("me"));
        assert_eq!(first.track.uri, "a");
        assert!(first.began_ms > 0);
        assert!(first.listened_ms >= 15, "{}", first.listened_ms);
        // More once it has played on, as the same play. A pause in between isn't listening.
        std::thread::sleep(Duration::from_millis(15));
        watch.stopped();
        let second = heard.try_recv().unwrap();
        assert_eq!(second.began_ms, first.began_ms);
        assert!(second.listened_ms >= first.listened_ms + 15);
        std::thread::sleep(Duration::from_millis(30));
        watch.song_changed(song("b", 200_000));
        assert!(heard.try_recv().is_err(), "nothing new to tell");
        // The next song is a play of its own.
        let (_, generation) = watch.playing("b", 0).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        watch.counts(generation);
        let next = heard.try_recv().unwrap();
        assert_eq!(next.track.uri, "b");
        assert!(next.listened_ms < second.listened_ms);
    }

    #[test]
    fn a_song_picked_up_near_its_end_is_no_play_until_it_has_really_played() {
        let (log, heard) = std::sync::mpsc::channel();
        let mut watch = Watch::default();
        watch.report_to(log);
        watch.heard_after_ms = 40;
        watch.song_changed(song("a", 200_000));
        // Picked up three minutes in, it counts at once for Recently played.
        let (wait, generation) = watch.playing("a", 180_000).unwrap();
        assert_eq!(wait, Duration::ZERO);
        assert!(watch.counts(generation).is_some());
        assert!(heard.try_recv().is_err(), "a moment's play isn't in the log");
        // The next song comes right after: still nothing of the first.
        std::thread::sleep(Duration::from_millis(5));
        watch.song_changed(song("b", 200_000));
        assert!(heard.try_recv().is_err());
        // One that plays on is in once it has played long enough.
        let (_, generation) = watch.playing("b", 180_000).unwrap();
        watch.counts(generation);
        assert!(heard.try_recv().is_err());
        std::thread::sleep(Duration::from_millis(45));
        assert!(watch.plays_on(generation));
        let play = heard.try_recv().unwrap();
        assert_eq!(play.track.uri, "b");
        assert!(play.listened_ms >= 40);
        // A song shorter than the wait needs all but its last second.
        watch.heard_after_ms = COUNTS_AFTER_MS;
        watch.song_changed(song("c", 1_020));
        let (_, generation) = watch.playing("c", 0).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        watch.counts(generation);
        assert_eq!(heard.try_recv().unwrap().track.uri, "c");
    }

    #[test]
    fn a_song_is_never_heard_for_longer_than_it_lasts() {
        let (log, heard) = std::sync::mpsc::channel();
        let mut watch = Watch::default();
        watch.report_to(log);
        watch.heard_after_ms = 0;
        watch.song_changed(song("a", 20));
        let (_, generation) = watch.playing("a", 0).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        watch.counts(generation);
        assert_eq!(heard.try_recv().unwrap().listened_ms, 20);
    }

    #[test]
    fn a_song_playing_on_keeps_the_log_up_to_date_until_the_clock_stops() {
        let (log, heard) = std::sync::mpsc::channel();
        let mut watch = Watch::default();
        watch.report_to(log);
        watch.heard_after_ms = 0;
        watch.song_changed(song("a", 200_000));
        let (_, generation) = watch.playing("a", 0).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        watch.counts(generation);
        let counted = heard.try_recv().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        assert!(watch.plays_on(generation));
        let later = heard.try_recv().unwrap();
        assert!(later.listened_ms > counted.listened_ms);
        // Closing gives the rest itself, as the log's own thread may not get to it in time.
        std::thread::sleep(Duration::from_millis(5));
        let last = watch.closing().unwrap();
        assert!(last.listened_ms > later.listened_ms);
        assert!(heard.try_recv().is_err());
        assert!(watch.closing().is_none());
        watch.stopped();
        assert!(!watch.plays_on(generation));
    }

    fn song(uri: &str, duration_ms: i32) -> FullTrack {
        FullTrack {
            name: uri.into(),
            uri: uri.into(),
            duration_ms,
            album: Album { id: None, name: String::new(), release_date: None, images: Vec::new() },
            artists: Vec::new(),
        }
    }

    fn uris(songs: &[FullTrack]) -> Vec<&str> {
        songs.iter().map(|song| song.uri.as_str()).collect()
    }

    #[test]
    fn each_account_has_a_file_of_its_own() {
        assert_eq!(file_name(None), "history.json");
        assert_eq!(file_name(Some("31abcxyz")), "history-31abcxyz.json");
        // Old accounts have names, which mustn't reach outside the folder.
        assert_eq!(file_name(Some("../a b\\c")), "history-.._a_b_c.json");
    }

    #[test]
    fn unclaimed_plays_join_the_account_by_time() {
        let own = vec![Play { at_ms: 3, track: song("c", 1) }, Play { at_ms: 1, track: song("a", 1) }];
        let unclaimed = vec![Play { at_ms: 2, track: song("b", 1) }];
        let plays = combined(own, unclaimed);
        assert_eq!(plays.iter().map(|play| play.track.uri.as_str()).collect::<Vec<_>>(), ["c", "b", "a"]);
        let many = (0..KEPT as i64 + 5).map(|at_ms| Play { at_ms, track: song("x", 1) }).collect();
        assert_eq!(combined(many, Vec::new()).len(), KEPT);
    }

    #[test]
    fn times_read_as_spotify_writes_them() {
        assert_eq!(parse_time_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time_ms("2026-11-08T22:01:28.123Z"), Some(1_794_175_288_123));
        assert_eq!(parse_time_ms("2026-11-08T22:01:28Z"), Some(1_794_175_288_000));
        assert_eq!(parse_time_ms("2026-11-08T22:01:28.5Z"), Some(1_794_175_288_500));
        assert_eq!(parse_time_ms("2026-11-08T23:01:28+01:00"), Some(1_794_175_288_000));
        assert_eq!(parse_time_ms("2024-02-29T12:00:00Z"), Some(1_709_208_000_000));
        assert_eq!(parse_time_ms("yesterday"), None);
    }

    #[test]
    fn songs_played_here_go_in_among_spotifys_by_time() {
        let from_spotify = vec![(5_000_000, song("a", 200_000)), (1_000_000, song("b", 200_000))];
        let here = vec![Play { at_ms: 9_000_000, track: song("c", 200_000) }, Play { at_ms: 3_000_000, track: song("d", 200_000) }];
        assert_eq!(uris(&merge(from_spotify, here)), ["c", "a", "d", "b"]);
    }

    #[test]
    fn a_play_spotify_also_lists_shows_once() {
        // Counted here 30 s in; Spotify lists it when it ends, three minutes later.
        let from_spotify = vec![(1_210_000, song("a", 210_000)), (900_000, song("b", 200_000))];
        let here = vec![Play { at_ms: 1_030_000, track: song("a", 210_000) }];
        assert_eq!(uris(&merge(from_spotify, here)), ["a", "b"]);
    }

    #[test]
    fn the_same_song_hours_apart_shows_twice() {
        let from_spotify = vec![(10_000_000, song("a", 200_000)), (5_000_000, song("b", 200_000))];
        let here = vec![Play { at_ms: 1_000_000, track: song("a", 200_000) }];
        assert_eq!(uris(&merge(from_spotify, here)), ["a", "b", "a"]);
    }

    #[test]
    fn a_song_played_twice_in_a_row_shows_once() {
        let here = vec![Play { at_ms: 2_000_000, track: song("a", 200_000) }, Play { at_ms: 1_000_000, track: song("a", 200_000) }];
        assert_eq!(uris(&merge(Vec::new(), here)), ["a"]);
    }

    #[test]
    fn a_song_counts_after_thirty_seconds_once() {
        let mut watch = Watch::default();
        watch.song_changed(song("a", 200_000));
        let (wait, generation) = watch.playing("a", 10_000).unwrap();
        assert_eq!(wait, Duration::from_secs(20));
        assert!(watch.counts(generation).is_some());
        assert!(watch.counts(generation).is_none());
        assert!(watch.playing("a", 40_000).is_none());
    }

    #[test]
    fn a_pause_or_a_new_song_cancels_the_wait() {
        let mut watch = Watch::default();
        watch.song_changed(song("a", 200_000));
        let (_, generation) = watch.playing("a", 0).unwrap();
        watch.stopped();
        assert!(watch.counts(generation).is_none());
        let (wait, generation) = watch.playing("a", 25_000).unwrap();
        assert_eq!(wait, Duration::from_secs(5));
        watch.song_changed(song("b", 200_000));
        assert!(watch.counts(generation).is_none());
        assert!(watch.playing("a", 0).is_none());
    }

    #[test]
    fn a_short_song_counts_just_before_its_end() {
        let mut watch = Watch::default();
        watch.song_changed(song("a", 12_000));
        let (wait, _) = watch.playing("a", 0).unwrap();
        assert_eq!(wait, Duration::from_secs(11));
    }

    #[test]
    fn a_song_is_scrobbled_halfway_or_after_four_minutes_once() {
        assert_eq!(scrobbles_at_ms(30_000), None);
        assert_eq!(scrobbles_at_ms(200_000), Some(100_000));
        assert_eq!(scrobbles_at_ms(600_000), Some(240_000));

        let mut watch = Watch::default();
        watch.song_changed(song("a", 200_000));
        // Picked up part way in: what was skipped doesn't count.
        let _ = watch.playing("a", 40_000);
        let generation = watch.generation();
        assert_eq!(watch.scrobble_wait("a"), Some(Duration::from_secs(100)));
        assert!(watch.announce("a").is_some());
        assert!(watch.announce("a").is_none());
        assert!(watch.scrobbles(generation).is_some());
        assert!(watch.scrobbles(generation).is_none());
        assert_eq!(watch.scrobble_wait("a"), None);

        // A pause cancels it, and playing on waits only for what's left.
        watch.song_changed(song("b", 200_000));
        let (_, generation) = watch.playing("b", 0).unwrap();
        watch.stopped();
        assert!(watch.scrobbles(generation).is_none());
        watch.listened = Duration::from_secs(90);
        let _ = watch.playing("b", 90_000);
        assert_eq!(watch.scrobble_wait("b").map(|wait| wait.as_secs()), Some(10));
    }
}
