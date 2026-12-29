//! Every song played on this computer, kept for good, for the "Your year" page: which song,
//! when it began and how long it played. Spotify counts none of what Spotlight's own player
//! plays, so its own yearly summary leaves these out.
//!
//! One gzipped file for each account, in the settings folder. A year of heavy listening is
//! well under a megabyte. The file is written whole each time, to a new file that then takes
//! the old one's place, and a copy from at most a day before is kept beside it.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config;
use crate::history::{safe_account, Heard};
use crate::models::FullTrack;

/// How many songs, artists and albums a summary names.
pub const TOP: usize = 5;

/// A play: when it began (seconds since 1970, UTC), which of `songs`, and seconds listened.
type Play = (i64, u32, u32);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Log {
    #[serde(default)]
    version: u32,
    /// Each song once, in the order first played.
    #[serde(default)]
    songs: Vec<FullTrack>,
    /// Oldest first.
    #[serde(default)]
    plays: Vec<Play>,
    /// Each device's own plays (when each began, seconds heard), as the hub gives them, with
    /// this computer's under no name. Only in a log that `load` joined; never written here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    devices: Vec<DevicePlays>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DevicePlays {
    #[serde(default)]
    name: String,
    #[serde(default)]
    plays: Vec<(i64, u32)>,
}

/// Held while a log is read and written back, so two changes can't cross.
static FILES: Mutex<()> = Mutex::new(());

/// The log's file name. Without an account it holds plays from while the account wasn't
/// known yet, which the next account signed in takes over.
fn file_name(account: Option<&str>) -> String {
    match account {
        None => "listening.json.gz".to_string(),
        Some(account) => format!("listening-{}.json.gz", safe_account(account)),
    }
}

fn path(account: Option<&str>) -> Result<PathBuf> {
    Ok(config::config_dir()?.join(file_name(account)))
}

fn beside(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    name.push(ending);
    path.with_file_name(name)
}

fn unpack(bytes: &[u8]) -> Option<Log> {
    let mut text = Vec::new();
    flate2::read::GzDecoder::new(bytes).read_to_end(&mut text).ok()?;
    serde_json::from_slice(&text).ok()
}

fn pack(log: &Log) -> Result<Vec<u8>> {
    let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    packed.write_all(&serde_json::to_vec(log)?)?;
    Ok(packed.finish()?)
}

/// A missing file is an empty log. One that can't be made sense of is moved aside rather than
/// written over, as it may hold years, and the copy from up to a day before takes its place.
/// One that can't be opened just now, as while a virus scanner has it, is an error: taken as
/// empty, it would be written over with next to nothing.
fn read(path: &Path) -> Result<Log> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Log::default()),
        Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
    };
    if let Some(log) = unpack(&bytes) {
        return Ok(log);
    }
    // Copied rather than moved, and the copy put in its place in one go: whatever goes wrong
    // on the way, the damaged one is still there to come back to, never no log at all.
    let aside = beside(path, ".damaged");
    fs::copy(path, &aside).with_context(|| format!("setting the damaged {} aside", path.display()))?;
    let copy = fs::read(beside(path, ".bak")).ok().and_then(|bytes| unpack(&bytes));
    match &copy {
        Some(log) => put(path, log)?,
        None => fs::remove_file(path).with_context(|| format!("taking the damaged {} away", path.display()))?,
    }
    crate::file_log(&format!(
        "The listening log {} couldn't be read, so it was set aside as {}. {}",
        path.display(),
        aside.display(),
        if copy.is_some() { "The last copy of it is used instead." } else { "Counting starts again." }
    ));
    Ok(copy.unwrap_or_default())
}

fn write(path: &Path, log: &Log) -> Result<()> {
    // A copy from before today's changes, should a write ever go wrong.
    let copy = beside(path, ".bak");
    let copy_age = fs::metadata(&copy).and_then(|data| data.modified()).ok().and_then(|at| SystemTime::now().duration_since(at).ok());
    if path.exists() && copy_age.is_none_or(|age| age > Duration::from_secs(24 * 3600)) {
        // Copied beside it first, so a copy cut short doesn't replace a good one.
        let next = beside(path, ".bak.partial");
        if fs::copy(path, &next).is_ok() {
            let _ = fs::rename(&next, &copy);
        }
    }
    put(path, log)
}

/// Puts the log in its file in one go.
fn put(path: &Path, log: &Log) -> Result<()> {
    let partial = beside(path, ".partial");
    config::write_durably(&partial, &pack(log)?)?;
    fs::rename(&partial, path).context("replacing the listening log")?;
    Ok(())
}

impl Log {
    /// Adds a play, or makes the one already there longer: a song is reported again as it
    /// plays on, with the same beginning.
    fn add(&mut self, track: &FullTrack, began_s: i64, listened_s: u32) {
        let song = match self.songs.iter().position(|song| song.uri == track.uri) {
            Some(index) => index,
            None => {
                self.songs.push(track.clone());
                self.songs.len() - 1
            }
        } as u32;
        if let Some(play) = self.plays.iter_mut().rev().take(16).find(|play| play.0 == began_s && play.1 == song) {
            play.2 = play.2.max(listened_s);
            return;
        }
        // Nearly always the newest, which goes at the end.
        let at = self.plays.partition_point(|play| play.0 <= began_s);
        self.plays.insert(at, (began_s, song, listened_s));
    }

    fn hear(&mut self, heard: &Heard) {
        self.version = 1;
        self.add(&heard.track, heard.began_ms.div_euclid(1000), heard.listened_ms.div_ceil(1000));
    }

    /// Adds the plays of `other` that aren't here, and makes those that are as long as the
    /// longer of the two: a play is known by when it began and which song it was.
    fn take_in(&mut self, other: Log) {
        self.version = 1;
        let mut songs: HashMap<String, u32> = self.songs.iter().enumerate().map(|(index, song)| (song.uri.clone(), index as u32)).collect();
        let mut plays: HashMap<(i64, u32), usize> = self.plays.iter().enumerate().map(|(index, play)| ((play.0, play.1), index)).collect();
        for (began_s, song, listened_s) in other.plays {
            let Some(track) = other.songs.get(song as usize) else { continue };
            let song = match songs.get(&track.uri) {
                Some(index) => *index,
                None => {
                    self.songs.push(track.clone());
                    songs.insert(track.uri.clone(), self.songs.len() as u32 - 1);
                    self.songs.len() as u32 - 1
                }
            };
            match plays.get(&(began_s, song)) {
                Some(index) => self.plays[*index].2 = self.plays[*index].2.max(listened_s),
                None => {
                    plays.insert((began_s, song), self.plays.len());
                    self.plays.push((began_s, song, listened_s));
                }
            }
        }
        self.plays.sort_by_key(|play| play.0);
    }

    #[cfg(test)]
    pub fn plays(&self) -> usize {
        self.plays.len()
    }

    /// The first play there is, in seconds since 1970.
    pub fn since_s(&self) -> Option<i64> {
        self.plays.first().map(|play| play.0)
    }

    /// The years with plays in them, newest first. `date` gives a time's year and month
    /// where the listener is.
    pub fn years(&self, date: &impl Fn(i64) -> (i32, u32)) -> Vec<i32> {
        let mut years: Vec<i32> = Vec::new();
        for play in &self.plays {
            let year = date(play.0).0;
            if years.last() != Some(&year) && !years.contains(&year) {
                years.push(year);
            }
        }
        years.sort_unstable_by(|a, b| b.cmp(a));
        years
    }

    /// One year's listening, or all of it.
    pub fn summary(&self, year: Option<i32>, date: &impl Fn(i64) -> (i32, u32)) -> Summary {
        #[derive(Default, Clone, Copy)]
        struct Tally {
            plays: u32,
            listened_s: u64,
        }
        impl Tally {
            fn count(&mut self, listened_s: u32) {
                self.plays += 1;
                self.listened_s += listened_s as u64;
            }
        }
        let mut summary = Summary::default();
        let mut by_song: HashMap<u32, Tally> = HashMap::new();
        for &(began_s, song, listened_s) in &self.plays {
            let (in_year, month) = date(began_s);
            if year.is_some_and(|year| year != in_year) || self.songs.get(song as usize).is_none() {
                continue;
            }
            summary.plays += 1;
            summary.listened_s += listened_s as u64;
            if year.is_some() {
                summary.months[(month.clamp(1, 12) - 1) as usize] += listened_s as u64;
            }
            by_song.entry(song).or_default().count(listened_s);
        }
        summary.songs = by_song.len() as u32;

        // How much each device played. A device that played nothing in the year isn't named.
        for device in &self.devices {
            let mut tally = DeviceTally { name: device.name.clone(), plays: 0, listened_s: 0 };
            for &(began_s, listened_s) in &device.plays {
                if year.is_none_or(|year| year == date(began_s).0) {
                    tally.plays += 1;
                    tally.listened_s += listened_s as u64;
                }
            }
            if tally.plays > 0 {
                summary.devices.push(tally);
            }
        }
        summary.devices.sort_by(|a, b| (b.listened_s, b.plays).cmp(&(a.listened_s, a.plays)).then_with(|| a.name.cmp(&b.name)));

        // An artist's or an album's picture is the cover of its most played song.
        struct Group {
            tally: Tally,
            detail: String,
            best: (u32, Option<String>),
            songs: u32,
        }
        let mut by_artist: HashMap<String, Group> = HashMap::new();
        let mut by_album: HashMap<String, Group> = HashMap::new();
        let mut songs: Vec<(Tally, &FullTrack)> = Vec::with_capacity(by_song.len());
        for (song, tally) in &by_song {
            let track = &self.songs[*song as usize];
            let cover = cover_of(track);
            let join = |groups: &mut HashMap<String, Group>, key: String, detail: String| {
                let group = groups.entry(key).or_insert_with(|| Group { tally: Tally::default(), detail, best: (0, None), songs: 0 });
                group.tally.plays += tally.plays;
                group.tally.listened_s += tally.listened_s;
                group.songs += 1;
                if tally.plays > group.best.0 && cover.is_some() {
                    group.best = (tally.plays, cover.clone());
                }
            };
            for artist in track.artists.iter().filter(|artist| !artist.name.is_empty()) {
                join(&mut by_artist, artist.name.clone(), String::new());
            }
            if !track.album.name.is_empty() {
                // Two albums can share a name, so its first artist is part of what it is.
                let by = track.artists.first().map(|artist| artist.name.clone()).unwrap_or_default();
                let key = track.album.id.clone().unwrap_or_else(|| format!("{}\n{by}", track.album.name));
                join(&mut by_album, key, by);
            }
            songs.push((*tally, track));
        }
        summary.artists = by_artist.len() as u32;

        // Songs by how often they played, artists and albums by time: a long song played
        // once isn't a favourite, and an artist is their songs together.
        songs.sort_by(|a, b| (b.0.plays, b.0.listened_s).cmp(&(a.0.plays, a.0.listened_s)).then_with(|| a.1.name.cmp(&b.1.name)));
        summary.top_songs = songs
            .into_iter()
            .take(TOP)
            .map(|(tally, track)| Entry {
                title: track.name.clone(),
                detail: track.artists.iter().map(|artist| artist.name.as_str()).filter(|name| !name.is_empty()).collect::<Vec<_>>().join(", "),
                cover: cover_of(track),
                plays: tally.plays,
                listened_s: tally.listened_s,
            })
            .collect();
        let top_groups = |groups: HashMap<String, Group>, title: &dyn Fn(&str) -> String| {
            let mut all: Vec<(String, Group)> = groups.into_iter().collect();
            all.sort_by(|a, b| (b.1.tally.listened_s, b.1.tally.plays).cmp(&(a.1.tally.listened_s, a.1.tally.plays)).then_with(|| a.0.cmp(&b.0)));
            all.into_iter()
                .take(TOP)
                .map(|(key, group)| Entry { title: title(&key), detail: group.detail, cover: group.best.1, plays: group.tally.plays, listened_s: group.tally.listened_s })
                .collect::<Vec<_>>()
        };
        summary.top_artists = top_groups(by_artist, &|name| name.to_string());
        let album_names: HashMap<String, String> = by_song
            .keys()
            .map(|song| &self.songs[*song as usize])
            .filter_map(|track| track.album.id.clone().map(|id| (id, track.album.name.clone())))
            .collect();
        summary.top_albums = top_groups(by_album, &|key| {
            album_names.get(key).cloned().unwrap_or_else(|| key.split('\n').next().unwrap_or_default().to_string())
        });
        summary
    }
}

/// The smallest picture of a song's album, which is all a row needs. Spotify lists them
/// largest first.
fn cover_of(track: &FullTrack) -> Option<String> {
    track.album.images.last().map(|image| image.url.clone())
}

/// A song, an artist or an album in a summary.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub title: String,
    /// A song's artists, or an album's.
    pub detail: String,
    pub cover: Option<String>,
    pub plays: u32,
    pub listened_s: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub listened_s: u64,
    pub plays: u32,
    /// Different songs, and different artists.
    pub songs: u32,
    pub artists: u32,
    pub top_songs: Vec<Entry>,
    pub top_artists: Vec<Entry>,
    pub top_albums: Vec<Entry>,
    /// Seconds listened in each month of the year, January first. Nothing for all time.
    pub months: [u64; 12],
    /// Each device that played something, most listened first. Only with a hub's copy.
    pub devices: Vec<DeviceTally>,
}

/// How much one device played. This computer has no name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceTally {
    pub name: String,
    pub plays: u32,
    pub listened_s: u64,
}

/// The year and month (1 to 12) of a time, where this computer is.
pub fn local_date(at_s: i64) -> (i32, u32) {
    use chrono::{Datelike, TimeZone};
    match chrono::Local.timestamp_opt(at_s, 0).single() {
        Some(when) => (when.year(), when.month()),
        None => (1970, 1),
    }
}

/// Moves the plays not yet in an account's log into `account`'s.
fn claim(account: &str) -> Result<()> {
    let unclaimed = path(None)?;
    if !unclaimed.exists() {
        return Ok(());
    }
    let own = path(Some(account))?;
    let mut log = read(&own)?;
    log.take_in(read(&unclaimed)?);
    write(&own, &log)?;
    // Gone already if it was damaged, which moved it aside.
    let _ = fs::remove_file(unclaimed);
    Ok(())
}

/// Where the hub's copy is kept: every device's plays, as the hub last gave them.
fn hub_copy(account: &str) -> Result<PathBuf> {
    Ok(beside(&path(Some(account))?, ".hub"))
}

/// Whether a hub device's plays are all this computer's own: its log under the name it had
/// before the hub was connected again, which gives it a new one. Shown as a device of its
/// own, this computer would be counted twice. A play is told by when it began, and is no
/// longer there than here: how long it was heard for may have grown here since the hub was
/// last sent it, and never shrinks.
fn is_an_old_copy_of(theirs: &[(i64, u32)], here: &[(i64, u32)]) -> bool {
    let mut longest: HashMap<i64, u32> = HashMap::new();
    for (began_s, listened_s) in here {
        let longest = longest.entry(*began_s).or_default();
        *longest = (*longest).max(*listened_s);
    }
    !theirs.is_empty() && theirs.iter().all(|(began_s, listened_s)| longest.get(began_s).is_some_and(|here| here >= listened_s))
}

/// Everything `account` played here, and on its other devices if a hub joins them.
/// `own_device` is what the hub knows this computer by: its plays there are replaced by the
/// ones here, which are newer.
pub fn load(account: Option<&str>, own_device: Option<&str>) -> Log {
    let _files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(account) = account {
        let _ = claim(account);
    }
    let mut log = path(account).and_then(|path| read(&path)).unwrap_or_default();
    let everywhere = account.and_then(|account| hub_copy(account).ok()).and_then(|path| fs::read(path).ok()).and_then(|bytes| unpack(&bytes));
    if let Some(mut everywhere) = everywhere {
        let here: Vec<(i64, u32)> = log.plays.iter().map(|play| (play.0, play.2)).collect();
        let mut devices: Vec<DevicePlays> = std::mem::take(&mut everywhere.devices)
            .into_iter()
            .filter(|device| !device.name.is_empty() && Some(device.name.as_str()) != own_device)
            .filter(|device| !is_an_old_copy_of(&device.plays, &here))
            .collect();
        devices.push(DevicePlays { name: String::new(), plays: here });
        log.take_in(everywhere);
        log.devices = devices;
    }
    log
}

/// This computer's log as it is on disk, to send to the hub. An empty one if nothing has
/// played here yet, which still asks the hub for the others'.
pub fn packed(account: &str) -> Result<Vec<u8>> {
    let _files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = claim(account);
    match fs::read(path(Some(account))?) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => pack(&Log::default()),
        Err(error) => Err(error.into()),
    }
}

/// When this computer's log last changed.
pub fn changed_at(account: &str) -> Option<SystemTime> {
    fs::metadata(path(Some(account)).ok()?).and_then(|data| data.modified()).ok()
}

/// Keeps what the hub answered with: every device's plays. Gives how many there are.
pub fn keep_hub_copy(account: &str, bytes: &[u8]) -> Result<usize> {
    let log = unpack(bytes).context("the hub's answer isn't a listening log")?;
    let _files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    let path = hub_copy(account)?;
    let partial = beside(&path, ".partial");
    fs::write(&partial, bytes)?;
    fs::rename(&partial, &path).context("replacing the hub's copy")?;
    Ok(log.plays.len())
}

/// Forgets the hub's copy, as when the hub is disconnected. This computer's own log stays.
pub fn forget_hub_copy(account: Option<&str>) {
    let _files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(path) = account.and_then(|account| hub_copy(account).ok()) {
        let _ = fs::remove_file(path);
    }
}

/// Writes plays into the logs of the accounts they belong to.
pub fn record(heard: &[Heard]) -> Result<()> {
    let _files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
    let mut accounts: Vec<&Option<String>> = Vec::new();
    for play in heard {
        if !accounts.contains(&&play.account) {
            accounts.push(&play.account);
        }
    }
    for account in accounts {
        if let Some(account) = account.as_deref() {
            let _ = claim(account);
        }
        let path = path(account.as_deref())?;
        let mut log = read(&path)?;
        for play in heard.iter().filter(|play| &play.account == account) {
            log.hear(play);
        }
        write(&path, &log)?;
    }
    Ok(())
}

/// Where the play clock sends what it hears. One thread writes it all, in the order it came,
/// so the player never waits on the disk.
pub fn writer() -> Sender<Heard> {
    static WRITER: OnceLock<Sender<Heard>> = OnceLock::new();
    WRITER
        .get_or_init(|| {
            let (log, heard) = channel::<Heard>();
            let _ = std::thread::Builder::new().name("spotlight-listening".into()).spawn(move || {
                while let Ok(first) = heard.recv() {
                    let mut plays = vec![first];
                    plays.extend(heard.try_iter());
                    if let Err(error) = record(&plays) {
                        crate::file_log(&format!("Couldn't write the listening log: {error}"));
                    }
                }
            });
            log
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Album, AlbumImage, Artist};

    #[test]
    fn another_devices_log_joins_without_counting_a_play_twice() {
        let (a, b) = (song("a", "A", &["One"], "First"), song("b", "B", &["Two"], "Second"));
        let mut here = Log::default();
        for at in 0..40 {
            here.hear(&heard(&a, at * 500, 100));
        }
        // The hub's copy: all of this computer's plays again, one of them longer, and the phone's.
        let mut everywhere = here.clone();
        everywhere.hear(&heard(&a, 0, 150));
        everywhere.hear(&heard(&b, 250, 60));
        everywhere.hear(&heard(&b, 90_000, 30));
        let packed = pack(&everywhere).unwrap();
        here.take_in(unpack(&packed).unwrap());
        assert_eq!(here.plays(), 42);
        assert_eq!(here.songs.len(), 2);
        assert_eq!(here.plays[0], (0, 0, 150));
        assert_eq!(here.plays[1], (250, 1, 60));
        assert_eq!(here.plays.last(), Some(&(90_000, 1, 30)));
        // Joined again, nothing changes.
        let before = here.clone();
        here.take_in(unpack(&packed).unwrap());
        assert_eq!(here, before);
        assert!(unpack(b"not a log").is_none());
    }

    #[test]
    fn this_computers_log_under_an_old_name_isnt_another_device() {
        let here = [(10, 30), (50, 200), (300, 45)];
        assert!(is_an_old_copy_of(&[(10, 30), (50, 200)], &here), "from before more was played");
        assert!(is_an_old_copy_of(&here, &here));
        assert!(!is_an_old_copy_of(&[(10, 30), (60, 200)], &here), "a play that isn't from here");
        assert!(is_an_old_copy_of(&[(10, 12)], &here), "sent to the hub while it was still playing");
        assert!(!is_an_old_copy_of(&[(10, 90)], &here), "another device's longer play that began in the same second");
        assert!(is_an_old_copy_of(&[(10, 80)], &[(10, 30), (10, 80)]), "two songs here began in one second");
        assert!(!is_an_old_copy_of(&[], &here), "nothing to tell by");
    }

    #[test]
    fn a_summary_says_how_much_each_device_played_in_the_year() {
        let mut log = Log::default();
        let a = song("a", "A", &["One"], "First");
        log.hear(&heard(&a, 10, 30));
        log.devices = vec![
            DevicePlays { name: "phone".into(), plays: vec![(20, 100), (30, 50), (1300, 70)] },
            DevicePlays { name: String::new(), plays: vec![(10, 30)] },
            DevicePlays { name: "laptop".into(), plays: vec![(1400, 10)] },
        ];
        let tally = |name: &str, plays, listened_s| DeviceTally { name: name.into(), plays, listened_s };
        assert_eq!(log.summary(Some(2026), &date).devices, vec![tally("phone", 2, 150), tally("", 1, 30)]);
        assert_eq!(log.summary(None, &date).devices, vec![tally("phone", 3, 220), tally("", 1, 30), tally("laptop", 1, 10)]);
        // Kept out of what is written.
        let written = unpack(&pack(&Log { devices: Vec::new(), ..log.clone() }).unwrap()).unwrap();
        assert!(written.devices.is_empty());
    }

    fn song(uri: &str, name: &str, artists: &[&str], album: &str) -> FullTrack {
        FullTrack {
            name: name.to_string(),
            uri: uri.to_string(),
            duration_ms: 200_000,
            album: Album {
                id: Some(format!("id-{album}")),
                name: album.to_string(),
                release_date: None,
                images: vec![AlbumImage { url: format!("https://covers/{album}/large") }, AlbumImage { url: format!("https://covers/{album}/small") }],
            },
            artists: artists.iter().map(|name| Artist { id: None, name: name.to_string() }).collect(),
        }
    }

    fn heard(track: &FullTrack, began_s: i64, listened_s: u32) -> Heard {
        Heard { account: None, began_ms: began_s * 1000, listened_ms: listened_s * 1000, track: track.clone() }
    }

    /// Every 100 seconds is a month, and every 1200 a year, from 2026.
    fn date(at_s: i64) -> (i32, u32) {
        (2026 + (at_s / 1200) as i32, (at_s % 1200 / 100) as u32 + 1)
    }

    #[test]
    fn a_song_reported_again_as_it_plays_on_is_one_play() {
        let mut log = Log::default();
        let a = song("a", "A", &["One"], "First");
        log.hear(&heard(&a, 10, 30));
        log.hear(&heard(&a, 10, 90));
        // An older report arriving late doesn't shorten it.
        log.hear(&heard(&a, 10, 60));
        log.hear(&heard(&a, 400, 45));
        assert_eq!(log.songs.len(), 1);
        assert_eq!(log.plays, vec![(10, 0, 90), (400, 0, 45)]);
    }

    #[test]
    fn plays_stay_in_order_when_one_arrives_late() {
        let mut log = Log::default();
        let (a, b) = (song("a", "A", &["One"], "First"), song("b", "B", &["Two"], "Second"));
        log.hear(&heard(&a, 500, 30));
        log.hear(&heard(&b, 100, 30));
        assert_eq!(log.plays, vec![(100, 1, 30), (500, 0, 30)]);
        assert_eq!(log.since_s(), Some(100));
    }

    #[test]
    fn a_summary_counts_a_year_and_names_its_most_played() {
        let mut log = Log::default();
        let a = song("a", "A", &["One", "Guest"], "First");
        let b = song("b", "B", &["One"], "First");
        let c = song("c", "C", &["Two"], "Second");
        // 2026: A twice (January, March), B once for long, C once.
        log.hear(&heard(&a, 0, 100));
        log.hear(&heard(&a, 200, 100));
        log.hear(&heard(&b, 210, 190));
        log.hear(&heard(&c, 1100, 150));
        // 2027: C only.
        log.hear(&heard(&c, 1300, 60));

        assert_eq!(log.years(&date), vec![2027, 2026]);
        let year = log.summary(Some(2026), &date);
        assert_eq!((year.plays, year.listened_s, year.songs, year.artists), (4, 540, 3, 3));
        assert_eq!(year.months[0], 100);
        assert_eq!(year.months[2], 290);
        assert_eq!(year.months[11], 150);
        // Songs by plays.
        assert_eq!(year.top_songs.iter().map(|song| song.title.as_str()).collect::<Vec<_>>(), ["A", "B", "C"]);
        assert_eq!(year.top_songs[0].detail, "One, Guest");
        assert_eq!(year.top_songs[0].plays, 2);
        assert_eq!(year.top_songs[0].cover.as_deref(), Some("https://covers/First/small"));
        // Artists by time, each one on a song credited with it.
        let artists: Vec<(&str, u64)> = year.top_artists.iter().map(|artist| (artist.title.as_str(), artist.listened_s)).collect();
        assert_eq!(artists, [("One", 390), ("Guest", 200), ("Two", 150)]);
        // Albums by time, named, with their artist.
        let albums: Vec<(&str, &str, u64)> = year.top_albums.iter().map(|album| (album.title.as_str(), album.detail.as_str(), album.listened_s)).collect();
        assert_eq!(albums, [("First", "One", 390), ("Second", "Two", 150)]);

        let next = log.summary(Some(2027), &date);
        assert_eq!((next.plays, next.listened_s, next.songs, next.artists), (1, 60, 1, 1));
        let all = log.summary(None, &date);
        assert_eq!((all.plays, all.listened_s, all.songs), (5, 600, 3));
        assert_eq!(all.months, [0; 12]);
    }

    #[test]
    fn a_summary_names_no_more_than_five_of_each() {
        let mut log = Log::default();
        for index in 0..8 {
            let track = song(&format!("u{index}"), &format!("Song {index}"), &[&format!("Artist {index}")], &format!("Album {index}"));
            for play in 0..=index {
                log.hear(&heard(&track, (index * 20 + play) as i64, 40));
            }
        }
        let all = log.summary(None, &date);
        assert_eq!(all.top_songs.len(), TOP);
        assert_eq!(all.top_artists.len(), TOP);
        assert_eq!(all.top_albums.len(), TOP);
        assert_eq!(all.top_songs[0].title, "Song 7");
        assert_eq!(all.artists, 8);
    }

    #[test]
    fn the_file_comes_back_as_it_was_written_and_a_broken_one_is_kept_aside() {
        let folder = std::env::temp_dir().join(format!("spotlight-listening-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("listening.json.gz");
        assert_eq!(read(&path).unwrap(), Log::default());

        let mut log = Log::default();
        log.hear(&heard(&song("a", "A", &["One"], "First"), 10, 30));
        write(&path, &log).unwrap();
        assert_eq!(read(&path).unwrap(), log);
        // Gzipped: no song name in the clear.
        assert!(!fs::read(&path).unwrap().windows(5).any(|window| window == b"First"));

        // A second write keeps the first as the copy.
        log.hear(&heard(&song("b", "B", &["Two"], "Second"), 50, 30));
        write(&path, &log).unwrap();
        assert_eq!(read(&beside(&path, ".bak")).unwrap().plays.len(), 1);
        assert_eq!(read(&path).unwrap().plays.len(), 2);

        fs::write(&path, b"not a log").unwrap();
        assert_eq!(read(&path).unwrap().plays.len(), 1, "the copy from before");
        assert_eq!(fs::read(beside(&path, ".damaged")).unwrap(), b"not a log");
        assert_eq!(read(&path).unwrap().plays.len(), 1, "and it stays, for the next song to be added to");
        // Without a copy it starts again, and the damaged one is kept.
        fs::remove_file(beside(&path, ".bak")).unwrap();
        fs::write(&path, b"nor this").unwrap();
        assert_eq!(read(&path).unwrap(), Log::default());
        assert!(!path.exists());
        assert_eq!(fs::read(beside(&path, ".damaged")).unwrap(), b"nor this");
        // One that is there but can't be opened isn't an empty log.
        fs::create_dir(&path).unwrap();
        assert!(read(&path).is_err());
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn plays_from_before_the_account_was_known_join_its_log() {
        let mut own = Log::default();
        let a = song("a", "A", &["One"], "First");
        own.hear(&heard(&a, 500, 30));
        let mut unclaimed = Log::default();
        unclaimed.hear(&heard(&song("b", "B", &["Two"], "Second"), 100, 40));
        unclaimed.hear(&heard(&a, 500, 60));
        own.take_in(unclaimed);
        assert_eq!(own.songs.len(), 2);
        assert_eq!(own.plays, vec![(100, 1, 40), (500, 0, 60)]);
    }
}
