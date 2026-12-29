//! Follows what the account's other devices play: the song, where in it, what comes up, and
//! which devices there are.
//!
//! Spotify tells this computer's player all of it over the player's own connection, as it
//! happens. Spotlight took that only for a hint that something had changed, and then asked
//! Spotify's web service what. That one allows only so many requests a day, and once they had
//! run out the player bar went on showing the song it last knew of while the iPhone was songs
//! further on. Now the player's word is gone by, and the web service is asked when there is none,
//! or when it may be out of date, and once in a while to see that the two agree.

use super::*;
use librespot_connect::{Heard, PlayingThere};

/// The time now, for what is told apart here by how long ago it was. The tests' clock runs a day
/// ahead: on a computer switched on minutes ago there is no time from before that.
pub fn now() -> Instant {
    if cfg!(test) { Instant::now() + Duration::from_secs(24 * 3_600) } else { Instant::now() }
}

/// How long ago `at` was, by the same clock.
fn age(at: Instant) -> Duration {
    now().saturating_duration_since(at)
}

/// How often the web service is asked whether the player's word is right, while music plays on
/// another device. Each time counts towards what Spotify allows in a day.
const COMPARE_PLAYING: Duration = Duration::from_secs(15 * 60);
/// The same, while none does.
const COMPARE_QUIET: Duration = Duration::from_secs(60 * 60);
/// How long after a song should have ended word of the next one may take. Later, some went missing.
const NEXT_SONG_WITHIN: Duration = Duration::from_secs(30);
/// Where the two differ, the player's word wins if it's this fresh. The web service lags behind.
const FRESH_WORD: Duration = Duration::from_secs(30);
/// An answer to a question asked this soon after a change can still be from before it.
const MAY_LAG: Duration = Duration::from_secs(3);
/// The web service is asked about word that has stood this long. Right after a change it can still
/// say what was before.
const SETTLED: Duration = Duration::from_secs(10);
/// How long the names and covers of the songs may take.
const DETAILS_WITHIN: Duration = Duration::from_secs(5);
/// A song that couldn't be named is looked up again after this. Until then its word isn't gone by.
const NAME_AGAIN: Duration = Duration::from_secs(10);
/// After news of a device that wasn't there by the web service's word, that is asked again no
/// sooner than this. Each time counts, and a phone that has gone can stay in the news.
const THERE_AGAIN: Duration = Duration::from_secs(60);
/// How long another device may take to say it went to the place in the song that was picked here.
const PLACE_TOLD_WITHIN: Duration = Duration::from_secs(3);
/// How close to that place its word must be to be of after it went there.
const NEAR_THE_PLACE_MS: i32 = 3_000;
/// The web service is asked this long after the last time whether a device with a paused song is
/// still there. Then the time between is as long as the song had been paused.
const COMPARE_PAUSED: Duration = Duration::from_secs(5 * 60);
/// How long the song that couldn't be paused elsewhere waits in the player bar to play here, while
/// it plays on there. After that the bar shows what plays again.
const WAITS_TO_PLAY_HERE: Duration = Duration::from_secs(10 * 60);
/// A device that is paused for longer than this has stopped, and isn't between two songs.
const BETWEEN_SONGS: Duration = Duration::from_secs(5);
/// How long the player bar may go without news of another device's song before it says so.
const BAR_GETS_OLD: Duration = Duration::from_secs(45);
/// How far apart two reports may put the end of what is the same song.
const SAME_LENGTH_MS: i32 = 3_000;

/// What Spotlight keeps about the player's word.
#[derive(Default)]
pub struct Followed {
    /// When the web service was last asked what plays, or tried.
    compared_at: Option<Instant>,
    /// Whether this computer's player has heard of the others since it began to, or since waking.
    has_heard: bool,
    /// The word the web service didn't bear out, by when it was heard. Newer word is gone by again.
    doubted: Option<Instant>,
    /// The devices the player last heard of, as id and name.
    devices: Vec<(String, String)>,
    /// The ids of those that came while Spotlight was open, and when.
    came: Vec<(String, Instant)>,
    /// The songs last looked up, with their details. They stay the same for a whole song.
    named: Option<Named>,
    /// The song that couldn't be looked up, and when.
    unnamed: Option<(String, Instant)>,
    /// The song paused on another device, by the last word looked at.
    paused: Option<PausedThere>,
    /// What the web service said while the player's word couldn't be gone by, if nothing plays.
    quiet: Option<Quiet>,
    /// When a song was kept in the player bar because the device playing it couldn't be told to
    /// pause. `None` again once it stopped there, so that music that begins there later is shown.
    pub plays_on_there: Option<Instant>,
    /// When another place in the song was last picked here.
    pub place_picked_at: Option<Instant>,
    /// Whether another device had the song in the player bar when it was put there. Which device
    /// is the active one is forgotten sooner, as after waking.
    pub bar_shows_theirs: bool,
    /// Whether the player bar says that its song may be over by now.
    bar_is_old: bool,
    /// What a test has the player hear.
    #[cfg(test)]
    heard: Option<Heard>,
    /// What a test has this computer's player go by.
    #[cfg(test)]
    pub own_id: Option<String>,
}

/// The song on another device and those coming up there, in Spotify's addresses and in full.
#[derive(Clone)]
struct Named {
    song_uri: String,
    coming_up_uris: Vec<String>,
    song: FullTrack,
    coming_up: Vec<FullTrack>,
}

/// A song that is paused on another device, by which one and where in the song.
#[derive(PartialEq, Eq)]
struct Paused {
    device: String,
    song: String,
    position_ms: u32,
}

/// The same, with what the web service said of it. The player can go on hearing of a phone that
/// has gone, and only the web service knows that.
struct PausedThere {
    paused: Paused,
    /// When it was first heard of.
    since: Instant,
    /// Whether it was the first that was heard after a start or after waking. Its device may have
    /// been put away long ago. Any other did something just now.
    is_from_before: bool,
    answer: Option<Answer>,
}

/// What the web service said when it was asked about a device with a paused song.
struct Answer {
    said: Option<PlaybackState>,
    asked_at: Instant,
}

/// What the web service said when nothing played, about word that couldn't be gone by: of a song
/// that must be over, or that it hadn't borne out. A phone that ran out of power in the middle of
/// a song can go on being named for hours.
struct Quiet {
    device: Option<String>,
    song: Option<String>,
    /// When it first said so.
    since: Instant,
    answer: Answer,
}

impl PausedThere {
    /// Whether the web service said that its device isn't there: nothing is, or another one. Some
    /// devices it names without an address.
    fn is_gone(&self) -> bool {
        let is_another = |device: &Device| device.id.as_ref().is_some_and(|id| *id != self.paused.device);
        self.answer.as_ref().is_some_and(|answer| answer.device().is_none_or(is_another))
    }

    /// Whether the device, which wasn't there, may be by now, as `heard` came after that answer or
    /// just before it.
    fn may_be_back(&self, heard: &Heard) -> bool {
        let Some(answer) = self.answer.as_ref().filter(|_| self.is_gone()) else { return false };
        let came_too_soon = answer.asked_at < heard.at + SETTLED && age(heard.at) >= MAY_LAG;
        came_too_soon && (answer.asked_at < self.since + MAY_LAG || age(answer.asked_at) >= THERE_AGAIN)
    }
}

impl Answer {
    fn device(&self) -> Option<&Device> {
        self.said.as_ref()?.device.as_ref()
    }
}

impl Quiet {
    /// Whether this still answers for `heard`. The longer it has been quiet, the less soon the web
    /// service is asked again. Said only once, it can be wrong for a moment.
    fn answers_for(&self, heard: &Heard) -> bool {
        let quiet_for = self.answer.asked_at.saturating_duration_since(self.since);
        self.is_about(heard) && !quiet_for.is_zero() && age(self.answer.asked_at) < quiet_for.clamp(COMPARE_PAUSED, COMPARE_QUIET)
    }

    fn is_about(&self, heard: &Heard) -> bool {
        self.device == heard.active && self.song.as_ref() == heard.playing.as_ref().map(|there| &there.song)
    }
}

impl Paused {
    fn by(heard: &Heard) -> Option<Self> {
        let there = heard.playing.as_ref();
        if there.is_some_and(|there| there.is_playing) {
            return None;
        }
        let (song, position_ms) = there.map(|there| (there.song.clone(), there.position_ms)).unwrap_or_default();
        Some(Self { device: heard.active.clone()?, song, position_ms })
    }
}

impl Followed {
    /// This computer woke, or has a new player. What it hears first can be of a phone that was
    /// put away in the meantime.
    pub fn starts_anew(&mut self) {
        self.has_heard = false;
        self.paused = None;
        self.quiet = None;
    }

    /// Keeps up with `heard`, which is about to be gone by.
    fn note(&mut self, heard: &Heard) {
        self.quiet = None;
        if heard.active.is_none() {
            self.plays_on_there = None;
        }
        let is_from_before = !std::mem::replace(&mut self.has_heard, true);
        let paused = Paused::by(heard);
        if self.paused.as_ref().map(|there| &there.paused) == paused.as_ref() {
            return;
        }
        let paused = paused.map(|paused| PausedThere { paused, since: heard.at, is_from_before, answer: None });
        let before = std::mem::replace(&mut self.paused, paused);
        if before.is_some_and(|before| heard.at.saturating_duration_since(before.since) >= BETWEEN_SONGS) {
            self.plays_on_there = None;
        }
    }

    /// What is known of the song that is paused by `heard`.
    fn paused_by(&self, heard: &Heard) -> Option<&PausedThere> {
        self.paused.as_ref().filter(|there| Paused::by(heard).as_ref() == Some(&there.paused))
    }

    /// What the web service said instead, if the device with the music by `heard` has gone.
    fn instead_of(&self, heard: &Heard) -> Option<&Answer> {
        self.paused_by(heard).filter(|there| there.is_gone()).and_then(|there| there.answer.as_ref())
    }

    /// Whether the device with the music by `heard` may have gone long ago, and the web service
    /// hasn't said yet. Its song is shown, but new music isn't to go there.
    fn is_unsure(&self, heard: &Heard) -> bool {
        self.paused_by(heard).is_some_and(|there| there.is_from_before && there.answer.is_none())
    }

    fn cant_name(&self, song: &str) -> bool {
        self.unnamed.as_ref().is_some_and(|(unnamed, at)| unnamed == song && age(*at) < NAME_AGAIN)
    }

    /// The device that has the music by `heard`, or by the web service if that one has gone.
    fn active_in<'a>(&'a self, heard: &'a Heard) -> Option<&'a String> {
        self.instead_of(heard).map_or(heard.active.as_ref(), |instead| instead.device()?.id.as_ref())
    }

    /// Whether `heard`, by which the song is at `said_ms`, is from before another place in it was
    /// picked here a moment ago, which the player bar has at `shown_ms` by now.
    fn is_before_the_pick(&self, heard: &Heard, said_ms: i32, shown_ms: i32) -> bool {
        let is_from_before = |at: Instant| heard.at < at || (said_ms - shown_ms).abs() > NEAR_THE_PLACE_MS;
        self.place_picked_at.is_some_and(|at| age(at) < PLACE_TOLD_WITHIN && is_from_before(at))
    }
}

/// What plays, as far as could be found out.
#[derive(Default)]
pub struct Looked {
    /// What plays on which device, or `None` if nothing does.
    pub playback: Option<PlaybackState>,
    /// The songs coming up, or none if the device doesn't say or nothing follows.
    pub coming_up: Vec<FullTrack>,
    /// This computer's own player has the music, and says the rest itself.
    pub is_here: bool,
    /// Why the web service couldn't be asked. What the player heard is given all the same.
    pub error: Option<anyhow::Error>,
}

impl Looked {
    pub fn at(playback: Option<PlaybackState>) -> Self {
        Self { playback, ..Self::default() }
    }
}

/// What the player last heard of all devices, if that can be gone by.
pub fn word(guard: &AppState) -> Option<Heard> {
    word_if(guard, Heard::clone)
}

/// Whether there is word to go by, of a song that can be shown.
pub fn has_word(guard: &AppState) -> bool {
    word_if(guard, |heard| !heard.playing.as_ref().is_some_and(|there| guard.elsewhere.cant_name(&there.song))) == Some(true)
}

fn word_if<T>(guard: &AppState, read: impl FnOnce(&Heard) -> T) -> Option<T> {
    last_word(guard, |heard| may_be_gone_by(heard, guard.elsewhere.doubted, now()).then(|| read(heard))).flatten()
}

/// What the player last heard, whether it can be gone by or not.
fn last_word<T>(guard: &AppState, read: impl FnOnce(&Heard) -> T) -> Option<T> {
    #[cfg(test)]
    if let Some(heard) = &guard.elsewhere.heard {
        return Some(read(heard));
    }
    let engine = guard.playback_engine.as_ref().filter(|engine| !engine.is_finished())?;
    let heard = engine.heard();
    let heard = heard.borrow();
    heard.as_ref().map(read)
}

fn may_be_gone_by(heard: &Heard, doubted: Option<Instant>, now: Instant) -> bool {
    doubted.is_none_or(|doubted| heard.at > doubted) && !song_is_over(heard, now)
}

/// Whether the song should have ended a while ago, by what was last heard of it.
fn song_is_over(heard: &Heard, now: Instant) -> bool {
    let Some(playing) = heard.playing.as_ref().filter(|playing| playing.is_playing && playing.length_ms > 0) else { return false };
    let position = Duration::from_millis(playing.position_ms.into()) + now.saturating_duration_since(heard.at);
    position > Duration::from_millis(playing.length_ms.into()) + NEXT_SONG_WITHIN
}

/// Whether the web service is to be asked if it says the same. `paused_since` is when the song on
/// the other device was first heard to be paused, if it is.
fn is_to_be_compared(heard: &Heard, paused_since: Option<Instant>, compared_at: Option<Instant>, now: Instant) -> bool {
    let every = match (&heard.playing, paused_since) {
        (Some(playing), _) if playing.is_playing => COMPARE_PLAYING,
        // The longer it has been paused, the less soon its device goes.
        (_, Some(since)) => compared_at.map_or(Duration::ZERO, |at| at.saturating_duration_since(since)).clamp(COMPARE_PAUSED, COMPARE_QUIET),
        _ => COMPARE_QUIET,
    };
    now.saturating_duration_since(heard.at) >= SETTLED && compared_at.is_none_or(|at| now.saturating_duration_since(at) >= every)
}

/// Finds out what plays. The web service is only asked where the player's word won't do, and
/// never while Spotify has Spotlight wait.
pub async fn look(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi) -> Result<Looked> {
    look_through(state, spotify::rate_limited(), async || ask(state, spotify_api).await).await
}

/// The same, with `limit` as the wait Spotify asked for and `ask` to ask the web service.
async fn look_through(
    state: &Arc<StateMutex<AppState>>,
    limit: Option<spotify::RateLimitError>,
    ask: impl AsyncFnOnce() -> Result<Option<PlaybackState>>,
) -> Result<Looked> {
    let (heard, stays) = {
        let mut guard = state.lock().unwrap();
        let heard = word(&guard);
        if let Some(heard) = &heard {
            guard.elsewhere.note(heard);
        } else if let Some(said) = guard.still_quiet().filter(|_| limit.is_none()) {
            return Ok(Looked::at(said));
        }
        // The web service is asked first, or can't be.
        let heard = heard.filter(|heard| limit.is_some() || !guard.is_to_ask_about(heard));
        let stays = limit.is_some() && heard.as_ref().is_some_and(|heard| guard.kept_song_stays(heard));
        (heard, stays)
    };
    if let Some(heard) = heard.filter(|_| !stays) {
        if let Some(looked) = as_heard(state, &heard).await {
            return Ok(looked);
        }
    }
    if let Some(limit) = limit {
        return Err(limit.into());
    }
    let asked_at = now();
    let said = ask().await;
    // Whatever the player heard while Spotify answered counts too.
    let heard = {
        let mut guard = state.lock().unwrap();
        let heard = word(&guard);
        if let Some(heard) = &heard {
            guard.elsewhere.note(heard);
        }
        heard.filter(|heard| said.is_ok() || !guard.kept_song_stays(heard))
    };
    let looked = match &heard {
        Some(heard) => as_heard(state, heard).await,
        None => None,
    };
    let (heard, looked, said) = match (heard, looked, said) {
        (Some(heard), Some(looked), Ok(said)) => (heard, looked, said),
        (_, Some(looked), Err(error)) => return Ok(Looked { error: Some(error), ..looked }),
        (_, _, Ok(said)) => {
            state.lock().unwrap().note_if_quiet(&said, asked_at);
            return Ok(Looked::at(said));
        }
        (_, _, Err(error)) => return Err(error),
    };
    let goes_by_the_player = age(heard.at) < FRESH_WORD;
    let agree = {
        let guard = state.lock().unwrap();
        if looked.is_here {
            !said.as_ref().is_some_and(|said| plays_on_another(&guard, said))
        } else {
            say_the_same(looked.playback.as_ref(), said.as_ref())
        }
    };
    if agree {
        // Paused, neither says much of it. The web service knows whether the device is there: it
        // can name another one, or the song without any.
        let is_answered = state.lock().unwrap().note_answer(&heard, &said, asked_at);
        return Ok(if is_answered { as_heard(state, &heard).await.unwrap_or_else(|| Looked::at(said)) } else { looked });
    }
    let note = {
        let mut guard = state.lock().unwrap();
        if !goes_by_the_player {
            guard.elsewhere.doubted = Some(heard.at);
            guard.note_if_quiet(&said, asked_at);
        }
        format!(
            "Spotify's web service says {}. The player heard {} s ago: {}. Going by the {}.",
            in_words(&guard, said.as_ref()),
            age(heard.at).as_secs(),
            if looked.is_here { "the music is here".to_string() } else { in_words(&guard, looked.playback.as_ref()) },
            if goes_by_the_player { "player" } else { "web service" }
        )
    };
    file_log(&note);
    Ok(if goes_by_the_player { looked } else { Looked::at(said) })
}

/// What plays by the web service's word alone.
pub async fn ask(state: &Arc<StateMutex<AppState>>, spotify_api: &spotify::SpotifyApi) -> Result<Option<PlaybackState>> {
    if let Some(limit) = spotify::rate_limited() {
        return Err(limit.into());
    }
    let token = current_token(state).await?;
    let said = spotify_api.current_playback(&token).await;
    state.lock().unwrap().elsewhere.compared_at = Some(now());
    said
}

/// The devices there are by the player's word, as the web service would list them.
pub fn devices(guard: &AppState, heard: &Heard) -> Vec<Device> {
    let active = guard.elsewhere.active_in(heard).filter(|_| !guard.elsewhere.is_unsure(heard));
    let devices = heard
        .devices
        .iter()
        .map(|device| Device {
            id: Some(device.id.clone()),
            is_active: active == Some(&device.id),
            name: device.name.clone(),
            device_type: if device.is_laptop { LAPTOP.into() } else { device.kind.to_string() },
            volume_percent: device.volume_percent.and_then(|percent| i32::try_from(percent).ok()),
        })
        .collect::<Vec<_>>();
    guard.devices_to_pick(devices).0
}

/// What a laptop is called where Spotify's web service would say "Computer".
pub const LAPTOP: &str = "Laptop";

/// Whether `id` is a laptop: this computer, or one that said so to its player.
pub fn is_laptop(guard: &AppState, id: Option<&str>) -> bool {
    let Some(id) = id else { return false };
    let is_this_one = guard.own_device_id().as_deref() == Some(id) && machine::is_laptop();
    is_this_one || last_word(guard, |heard| heard.devices.iter().any(|device| device.is_laptop && device.id == id)) == Some(true)
}

/// Has the web service's `listed` devices name the one with the music that the player heard of a
/// moment ago, which the web service can lag behind. A paused one it knows best of.
pub fn name_the_active_one(guard: &AppState, listed: &mut Vec<Device>) {
    let own = guard.own_device_id();
    let is_paused_there = |heard: &Heard| Paused::by(heard).is_some_and(|there| Some(&there.device) != own.as_ref());
    let Some(heard) = word(guard).filter(|heard| age(heard.at) < FRESH_WORD && !is_paused_there(heard)) else { return };
    let active = devices(guard, &heard).into_iter().find(|device| device.is_active && device.id != own);
    for device in listed.iter_mut() {
        device.is_active = active.as_ref().is_some_and(|active| active.id == device.id);
    }
    listed.extend(active.filter(|active| !listed.iter().any(|device| device.id == active.id)));
}

/// The web service calls a laptop a computer like any other.
pub fn name_the_laptops(guard: &AppState, listed: &mut [Device]) {
    for device in listed.iter_mut().filter(|device| is_laptop(guard, device.id.as_deref())) {
        device.device_type = LAPTOP.into();
    }
}

/// The web service's list has taken the place of the one other apps are given. Devices that came
/// a moment ago, which it can lag behind, are added again, and so is this computer if music plays
/// on it. It knows best of the others: Spotify can go on telling the player of a phone that has
/// gone.
pub fn list_replaced(guard: &mut AppState) {
    let Followed { devices, came, .. } = &mut guard.elsewhere;
    devices.retain(|(id, _)| !came.iter().any(|(new, at)| new == id && age(*at) < FRESH_WORD));
    follow_devices(guard);
    if !guard.config.plays_here {
        return;
    }
    if let Some(own) = guard.own_device_id().filter(|own| !guard.available_device_ids.contains(own)) {
        guard.available_device_ids.push(own);
        guard.available_device_names.push(guard.config.device_name.clone());
    }
}

/// Takes devices that have come or gone since the last word into the list other apps are given.
/// Only those: what the web service lists besides stays.
pub fn follow_devices(guard: &mut AppState) {
    let Some(heard) = word(guard) else { return };
    let there = devices(guard, &heard).into_iter().filter_map(|device| Some((device.id?, device.name))).collect::<Vec<_>>();
    let before = std::mem::replace(&mut guard.elsewhere.devices, there.clone());
    if before == there {
        return;
    }
    // The first word says who is there, and not who came. Only this computer is sure to be there.
    let own = guard.own_device_id();
    let before = if before.is_empty() && !guard.available_device_ids.is_empty() {
        there.iter().filter(|(id, _)| Some(id) != own.as_ref()).cloned().collect()
    } else {
        before
    };
    let is_in = |devices: &[(String, String)], id: &str| devices.iter().any(|(other, _)| other == id);
    let came = &mut guard.elsewhere.came;
    came.retain(|(id, _)| is_in(&there, id));
    for (id, _) in there.iter().filter(|(id, _)| !before.is_empty() && !is_in(&before, id)) {
        if !came.iter().any(|(other, _)| other == id) {
            came.push((id.clone(), heard.at));
        }
    }
    let known = std::mem::take(&mut guard.available_device_ids).into_iter().zip(std::mem::take(&mut guard.available_device_names)).collect();
    let (ids, names) = with_changes(known, &before, &there).into_iter().unzip();
    guard.available_device_ids = ids;
    guard.available_device_names = names;
}

/// `known`, without the devices that were `before` and aren't `there` any more, and with the ones
/// that are new.
fn with_changes(mut known: Vec<(String, String)>, before: &[(String, String)], there: &[(String, String)]) -> Vec<(String, String)> {
    let is_in = |devices: &[(String, String)], id: &str| devices.iter().any(|(other, _)| other == id);
    known.retain(|(id, _)| is_in(there, id) || !is_in(before, id));
    for (id, name) in there {
        match known.iter_mut().find(|(other, _)| other == id) {
            Some((_, known_as)) => known_as.clone_from(name),
            // The web service's list went without the others.
            None if !is_in(before, id) => known.push((id.clone(), name.clone())),
            None => {}
        }
    }
    known
}

/// Whether some device has the music, playing or paused, by the player's word. `None` without
/// word to go by, and for a phone that may have been put away long ago.
pub fn music_is_somewhere(guard: &AppState) -> Option<bool> {
    let heard = word(guard).filter(|heard| !guard.elsewhere.is_unsure(heard))?;
    // Spotify can go on naming this computer after its player let go of the music.
    let there = devices(guard, &heard).into_iter().find(|device| device.is_active && device.id != guard.own_device_id());
    Some(there.is_some_and(|device| guard.may_have_the_music(&device)))
}

/// `heard` in the web service's words. `None` if the song can't be named.
async fn as_heard(state: &Arc<StateMutex<AppState>>, heard: &Heard) -> Option<Looked> {
    let device = {
        let guard = state.lock().unwrap();
        if let Some(instead) = guard.elsewhere.instead_of(heard) {
            // Its song without a device isn't anywhere.
            return Some(Looked::at(instead.said.clone().filter(|_| instead.device().is_some())));
        }
        let Some(active) = heard.active.as_ref() else { return Some(Looked::at(None)) };
        if guard.own_device_id().as_ref() == Some(active) {
            // Without the music being here by the player's own word, nothing can be heard, and
            // what is left of it waits in the player bar.
            return Some(Looked { is_here: guard.local_is_active(), ..Looked::at(None) });
        }
        devices(&guard, heard).into_iter().find(|device| device.id.as_ref() == Some(active)).unwrap_or_else(|| {
            // One left out of the devices to pick has a name all the same: by it, the player this
            // computer had until just now is known for what it is.
            let told = heard.devices.iter().find(|device| device.id == *active).map(|device| &device.name);
            let known = || guard.available_device_ids.iter().position(|id| id == active).and_then(|at| guard.available_device_names.get(at));
            Device {
                id: Some(active.clone()),
                is_active: !guard.elsewhere.is_unsure(heard),
                name: told.or_else(known).cloned().unwrap_or_else(|| "Another device".to_string()),
                device_type: String::new(),
                volume_percent: None,
            }
        })
    };
    let Some(there) = heard.playing.as_ref() else {
        return Some(Looked::at(Some(PlaybackState { device: Some(device), ..Default::default() })));
    };
    // A podcast or an advert is no song, which the web service puts the same way.
    let is_song = there.song.starts_with("spotify:track:") || there.song.starts_with("spotify:local:");
    let (item, coming_up) = if is_song {
        let Named { song, coming_up, .. } = named(state, there).await?;
        let length_ms = if song.duration_ms > 0 { song.duration_ms } else { i32::try_from(there.length_ms).unwrap_or(0) };
        (Some(FullTrack { duration_ms: length_ms, ..song }), coming_up)
    } else {
        (None, Vec::new())
    };
    let since = if there.is_playing { age(heard.at) } else { Duration::ZERO };
    let mut progress_ms = i32::try_from(u128::from(there.position_ms) + since.as_millis()).unwrap_or(i32::MAX);
    {
        // Its device hasn't said yet that it went to the place picked here.
        let guard = state.lock().unwrap();
        let shown_ms = guard.playback_clock.displayed_progress_ms();
        if guard.current_track_uri.as_ref() == Some(&there.song) && guard.elsewhere.is_before_the_pick(heard, progress_ms, shown_ms) {
            progress_ms = shown_ms;
        }
    }
    let playback = PlaybackState {
        is_playing: there.is_playing,
        progress_ms: Some(item.as_ref().map_or(progress_ms, |song| progress_ms.min(song.duration_ms))),
        item,
        shuffle_state: there.shuffle,
        repeat_state: repeat_in_words(there.repeat_song, there.repeat_list).to_string(),
        context: Some(models::PlaybackContext { uri: Some(there.list.clone()).filter(|list| list.starts_with("spotify:")) }),
        device: Some(device),
    };
    Some(Looked { coming_up, ..Looked::at(Some(playback)) })
}

/// The songs of `there` with their names, artists and covers, or `None` if the one playing can't
/// be found.
async fn named(state: &Arc<StateMutex<AppState>>, there: &PlayingThere) -> Option<Named> {
    let before = {
        let guard = state.lock().unwrap();
        if guard.elsewhere.cant_name(&there.song) {
            return None;
        }
        guard.elsewhere.named.clone()
    };
    if let Some(before) = before.filter(|before| before.song_uri == there.song && before.coming_up_uris == there.coming_up) {
        return Some(before);
    }
    let details = own_player::with_details(state, &there.song, &there.coming_up);
    let (song, coming_up, all_known) = tokio::time::timeout(DETAILS_WITHIN, details).await.unwrap_or_default();
    let song = song.or_else(|| there.song.starts_with("spotify:local:").then(|| own_player::stand_in(&there.song)));
    let mut guard = state.lock().unwrap();
    let Some(song) = song else {
        guard.elsewhere.unnamed = Some((there.song.clone(), now()));
        return None;
    };
    let named = Named { song_uri: there.song.clone(), coming_up_uris: there.coming_up.clone(), song, coming_up };
    if all_known {
        guard.elsewhere.named = Some(named.clone());
    }
    Some(named)
}

pub fn repeat_in_words(song: bool, list: bool) -> &'static str {
    match (song, list) {
        (true, _) => "track",
        (false, true) => "context",
        (false, false) => "off",
    }
}

/// Whether the two mean the same music on the same device. A song can go by two addresses, and
/// one that is paused may be forgotten by either of them first.
fn say_the_same(heard: Option<&PlaybackState>, said: Option<&PlaybackState>) -> bool {
    let plays = |playback: Option<&PlaybackState>| playback.is_some_and(|playback| playback.is_playing);
    if !plays(heard) && !plays(said) {
        return true;
    }
    let (Some(heard), Some(said)) = (heard, said) else { return false };
    let device = |playback: &PlaybackState| playback.device.as_ref().and_then(|device| device.id.clone());
    let same_song = match (&heard.item, &said.item) {
        (Some(heard), Some(said)) => heard.uri == said.uri || heard.name == said.name && (heard.duration_ms - said.duration_ms).abs() <= SAME_LENGTH_MS,
        (None, None) => true,
        _ => false,
    };
    heard.is_playing == said.is_playing && device(heard) == device(said) && same_song
}

fn in_words(guard: &AppState, playback: Option<&PlaybackState>) -> String {
    let Some(playback) = playback else { return "nothing plays".to_string() };
    let device = playback.device.as_ref().map_or("no device", |device| device.name.as_str());
    let device = if device == guard.config.device_name { "this computer" } else { device };
    let song = playback.item.as_ref().map_or("no song".to_string(), |song| format!("\"{}\"", song.name));
    format!("{song} is {} on {device}", if playback.is_playing { "playing" } else { "paused" })
}

/// Whether the player bar shows a song of another device that may be over by now. `failed` is
/// whether the last look came to nothing, and `ago` how long ago one did come to something.
fn is_old(shows_another_devices: bool, failed: bool, ago: Option<Duration>) -> bool {
    shows_another_devices && failed && ago.is_none_or(|ago| ago >= BAR_GETS_OLD)
}

/// What a look that ended in `result` says of whether the player bar may be old: whether it came
/// to nothing. `None` for the first miss after `misses` before it, which the next look, moments
/// later, mostly makes up for.
pub fn came_to_nothing(result: &Result<()>, misses: u32) -> Option<bool> {
    match result {
        Ok(()) => Some(false),
        Err(error) if misses == 0 && !error.is::<spotify::RateLimitError>() => None,
        Err(_) => Some(true),
    }
}

impl AppState {
    /// Whether the web service is to be asked before `heard` is gone by.
    fn is_to_ask_about(&self, heard: &Heard) -> bool {
        let there = self.elsewhere.paused_by(heard).filter(|there| Some(&there.paused.device) != self.own_device_id().as_ref());
        // After a start, Spotify can still name a phone that was put away yesterday. New music
        // would go to it, and the song that waits here would make way for its song.
        let is_unknown = there.is_some_and(|there| match &there.answer {
            None => self.parked.is_some() || there.is_from_before,
            Some(_) => there.may_be_back(heard),
        });
        is_unknown || is_to_be_compared(heard, there.map(|there| there.since), self.elsewhere.compared_at, now())
    }

    /// Keeps what the web service `said`, asked at `asked_at`, of the device with a paused song by
    /// `heard`. Returns whether there is one.
    fn note_answer(&mut self, heard: &Heard, said: &Option<PlaybackState>, asked_at: Instant) -> bool {
        let own = self.own_device_id();
        let is_theirs = |there: &&mut PausedThere| Paused::by(heard).as_ref() == Some(&there.paused) && Some(&there.paused.device) != own.as_ref();
        let Some(there) = self.elsewhere.paused.as_mut().filter(is_theirs) else { return false };
        there.answer = Some(Answer { said: said.clone(), asked_at });
        true
    }

    /// Keeps what the web service `said`, asked at `asked_at`, if nothing plays by it and the
    /// player's last word can't be gone by.
    fn note_if_quiet(&mut self, said: &Option<PlaybackState>, asked_at: Instant) {
        let is_quiet = !said.as_ref().is_some_and(|said| said.is_playing) && word_if(self, |_| ()).is_none();
        let quiet = last_word(self, |heard| {
            let since = self.elsewhere.quiet.as_ref().filter(|quiet| quiet.is_about(heard)).map_or(asked_at, |quiet| quiet.since);
            let song = heard.playing.as_ref().map(|there| there.song.clone());
            Quiet { device: heard.active.clone(), song, since, answer: Answer { said: said.clone(), asked_at } }
        });
        self.elsewhere.quiet = quiet.filter(|_| is_quiet);
    }

    /// What the web service said a while ago, when nothing played, if the player has heard nothing
    /// else since.
    fn still_quiet(&self) -> Option<Option<PlaybackState>> {
        let quiet = self.elsewhere.quiet.as_ref()?;
        last_word(self, |heard| quiet.answers_for(heard))?.then(|| quiet.answer.said.clone())
    }

    /// Whether another device has a paused song by `heard`.
    fn is_paused_there(&self, heard: &Heard) -> bool {
        self.is_there(heard) && Paused::by(heard).is_some()
    }

    /// Whether another device has the music by `heard`.
    fn is_there(&self, heard: &Heard) -> bool {
        self.elsewhere.active_in(heard).is_some_and(|active| Some(active) != self.own_device_id().as_ref())
    }

    /// Whether the song that waits in the player bar goes on waiting there, though another device
    /// has the music by `heard`. Only asked while the web service can't say anything of it.
    fn kept_song_stays(&self, heard: &Heard) -> bool {
        if self.is_there(heard) && Paused::by(heard).is_none() {
            // It couldn't be paused there, so play was to go on here. Music that begins there
            // later is shown.
            return self.parked.is_some() && self.elsewhere.plays_on_there.is_some_and(|at| age(at) < WAITS_TO_PLAY_HERE);
        }
        // Moved to another place here, which the other device wasn't told of, or left from last
        // time, when that device may be long gone.
        self.parked.is_some() && self.is_paused_there(heard)
    }

    /// Whether the song in the player bar is one another device has on.
    fn bar_shows_another_devices(&self) -> bool {
        self.elsewhere.bar_shows_theirs && self.current_track_uri.is_some() && self.parked.is_none() && !self.local_is_active() && self.on_its_way_here().is_none()
    }

    /// Notes whether the bar's song may be over by now, and returns that if it's news. `failed` is
    /// whether the last look came to nothing.
    fn note_if_the_bar_is_old(&mut self, failed: bool) -> Option<bool> {
        let old = is_old(self.bar_shows_another_devices(), failed, self.playback_reported_at.map(|at| at.elapsed()));
        if old {
            // Where the song is by now isn't known either, nor is it once another place is picked.
            self.playback_clock.stop_where_it_is();
        }
        (std::mem::replace(&mut self.elsewhere.bar_is_old, old) != old).then_some(old)
    }

    /// Whether the player bar shows another device's song that may be over by now.
    pub fn bar_is_old(&self) -> bool {
        self.elsewhere.bar_is_old && self.bar_shows_another_devices()
    }
}

/// Has the player bar say so once it hasn't been possible for a while to find out what another
/// device plays, and stop saying it when it is. `failed` is whether the last look came to nothing.
pub fn say_if_the_bar_is_old(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, failed: bool) {
    let news = state.lock().unwrap().note_if_the_bar_is_old(failed);
    let Some(old) = news else { return };
    file_log(if old { "The player bar's song is from a while ago: what the other device plays can't be found out" } else { "The player bar is up to date again" });
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_bar_is_old(old);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use librespot_connect::DeviceThere;

    const SONG: &str = "spotify:track:a";

    fn ago(secs: u64) -> Instant {
        now() - Duration::from_secs(secs)
    }

    /// The same by the clock the player bar goes by, which runs on time in tests too.
    fn ago_for_the_bar(secs: u64) -> Instant {
        Instant::now() - Duration::from_secs(secs)
    }

    /// One time, and times so long before it to the nanosecond.
    fn one_time() -> (Instant, impl Fn(u64) -> Instant) {
        let now = now();
        (now, move |secs| now - Duration::from_secs(secs))
    }

    /// The iPhone plays a song of 3:20, 10 s in as it was heard.
    fn phone_plays(at: Instant) -> Heard {
        let device = |id: &str, name: &str, kind| DeviceThere { id: id.into(), name: name.into(), kind, is_laptop: false, volume_percent: Some(40) };
        Heard {
            at,
            active: Some("phone".into()),
            playing: Some(PlayingThere {
                song: SONG.into(),
                list: "spotify:playlist:x".into(),
                coming_up: vec!["spotify:track:b".into(), "spotify:track:c".into()],
                is_playing: true,
                position_ms: 10_000,
                length_ms: 200_000,
                shuffle: true,
                ..Default::default()
            }),
            devices: vec![device("phone", "Spotlight iPhone", "Smartphone"), device("pc", "Spotlight PC", "Computer")],
        }
    }

    /// The same song, paused.
    fn paused(at: Instant) -> Heard {
        let mut heard = phone_plays(at);
        heard.playing.as_mut().unwrap().is_playing = false;
        heard
    }

    fn song(uri: &str, name: &str) -> FullTrack {
        FullTrack {
            name: name.into(),
            uri: uri.into(),
            duration_ms: 200_000,
            album: models::Album { name: "Album".into(), images: vec![models::AlbumImage { url: "https://i.scdn.co/image/x".into() }], ..Default::default() },
            ..Default::default()
        }
    }

    /// A Spotlight that has the songs the iPhone plays in a list of its own.
    fn spotlight() -> Arc<StateMutex<AppState>> {
        let mut state = AppState::new(AppConfig { device_name: "Spotlight PC".into(), plays_here: true, ..AppConfig::default() }, Vec::new());
        let songs = vec![song(SONG, "First"), song("spotify:track:b", "Second"), song("spotify:track:c", "Third")];
        state.playlist_track_cache.insert("spotify:playlist:x".into(), songs);
        Arc::new(StateMutex::new(state))
    }

    #[tokio::test]
    async fn what_the_iphone_plays_is_shown_without_asking_the_web_service() {
        let looked = as_heard(&spotlight(), &phone_plays(ago(5))).await.unwrap();
        let playback = looked.playback.unwrap();
        assert_eq!(playback.item.unwrap().name, "First");
        assert!(playback.is_playing && !looked.is_here);
        let at = playback.progress_ms.unwrap();
        assert!((15_000..16_000).contains(&at), "5 s on from where it was heard, not {at} ms");
        assert_eq!(looked.coming_up.iter().map(|song| song.name.as_str()).collect::<Vec<_>>(), ["Second", "Third"]);
        assert_eq!((playback.shuffle_state, playback.repeat_state.as_str()), (true, "off"));
        assert_eq!(playback.context.unwrap().uri.as_deref(), Some("spotify:playlist:x"));
        let device = playback.device.unwrap();
        assert_eq!((device.name.as_str(), device.device_type.as_str(), device.volume_percent), ("Spotlight iPhone", "Smartphone", Some(40)));
    }

    /// Music is switched off on this computer, and Spotify goes on for a moment about the player
    /// it had. Left out of the devices to pick, that one was shown as "Another device", and the
    /// music went on there.
    #[tokio::test]
    async fn the_player_this_computer_had_is_no_other_device() {
        let state = spotlight();
        {
            let mut guard = state.lock().unwrap();
            guard.config.plays_here = false;
            guard.elsewhere.own_id = Some("listens".into());
        }
        let mut heard = phone_plays(ago(1));
        heard.active = Some("pc".into());
        assert!(devices(&state.lock().unwrap(), &heard).iter().all(|device| device.id.as_deref() == Some("phone") && !device.is_active));
        let playback = as_heard(&state, &heard).await.unwrap().playback.unwrap();
        assert_eq!(playback.device.as_ref().unwrap().name, "Spotlight PC");
        assert!(crate::is_this_pcs_old_player(&state.lock().unwrap(), &playback));
    }

    #[tokio::test]
    async fn a_paused_song_stands_where_it_was_heard() {
        let mut heard = phone_plays(ago(600));
        heard.playing.as_mut().unwrap().is_playing = false;
        let playback = as_heard(&spotlight(), &heard).await.unwrap().playback.unwrap();
        assert_eq!((playback.is_playing, playback.progress_ms), (false, Some(10_000)));
    }

    #[tokio::test]
    async fn what_isnt_a_song_or_cant_be_named() {
        let state = spotlight();
        let mut heard = phone_plays(ago(1));
        let mut plays = async |song: &str| {
            heard.playing.as_mut().unwrap().song = song.into();
            as_heard(&state, &heard).await
        };
        // The web service is asked about a song that can't be looked up, if it may be.
        assert!(plays("spotify:track:unknown").await.is_none());
        let podcast = plays("spotify:episode:x").await.unwrap().playback.unwrap();
        assert!(podcast.is_playing && podcast.item.is_none());
        let file = plays("spotify:local:Some+Band:An+Album:A%20Song:200").await.unwrap().playback.unwrap().item.unwrap();
        assert_eq!((file.name.as_str(), file.duration_ms), ("A Song", 200_000));
        // It took the music and hasn't said what with.
        heard.playing = None;
        let nothing = as_heard(&state, &heard).await.unwrap().playback.unwrap();
        assert_eq!((nothing.is_playing, nothing.item.is_none(), nothing.device.unwrap().name.as_str()), (false, true, "Spotlight iPhone"));
        heard.active = None;
        assert!(as_heard(&state, &heard).await.unwrap().playback.is_none());
    }

    #[test]
    fn word_is_gone_by_until_its_song_must_be_over() {
        let (now, ago) = one_time();
        let good = |heard: &Heard| may_be_gone_by(heard, None, now);
        // It has 190 s to go.
        assert!(good(&phone_plays(ago(200))), "the next one may take a moment to be told");
        assert!(!good(&phone_plays(ago(230))), "word of the next one went missing");
        let mut paused = phone_plays(ago(5_000));
        paused.playing.as_mut().unwrap().is_playing = false;
        assert!(good(&paused));
        let mut long_past_its_end = phone_plays(ago(1));
        long_past_its_end.playing.as_mut().unwrap().position_ms = 1_400_000;
        assert!(!good(&long_past_its_end), "a phone that was switched off, just heard of");
        let mut of_no_length = phone_plays(ago(5_000));
        of_no_length.playing.as_mut().unwrap().length_ms = 0;
        assert!(good(&of_no_length));
    }

    #[test]
    fn word_that_was_wrong_isnt_gone_by_until_there_is_newer() {
        let now = now();
        let heard = phone_plays(ago(60));
        assert!(!may_be_gone_by(&heard, Some(heard.at), now));
        assert!(may_be_gone_by(&phone_plays(ago(5)), Some(heard.at), now));
    }

    #[test]
    fn the_web_service_is_seldom_asked() {
        let (now, ago) = one_time();
        let is_due = |heard_ago, compared| is_to_be_compared(&phone_plays(ago(heard_ago)), None, compared, now);
        assert!(is_due(60, None));
        assert!(!is_due(2, None), "it may not know of the change yet");
        assert!(!is_due(60, Some(ago(14 * 60))));
        assert!(is_due(60, Some(ago(15 * 60))));
        // Paused, its device may be put away: asked after 5 minutes, and less and less often.
        // However often other devices have news.
        let paused_is_due = |since, compared| is_to_be_compared(&paused(ago(20)), Some(ago(since)), Some(ago(compared)), now);
        assert!(!paused_is_due(20, 4 * 60) && paused_is_due(20, 5 * 60));
        assert!(!paused_is_due(35 * 60, 14 * 60) && paused_is_due(40 * 60, 20 * 60 + 1));
        assert!(!paused_is_due(10 * 3_600, 59 * 60) && paused_is_due(10 * 3_600, 60 * 60));
        let nothing = Heard { active: None, playing: None, ..phone_plays(ago(100)) };
        assert!(!is_to_be_compared(&nothing, None, Some(ago(59 * 60)), now));
        assert!(is_to_be_compared(&nothing, None, Some(ago(60 * 60)), now));
    }

    #[test]
    fn two_reports_are_told_apart() {
        let plays = |id: &str, uri: &str, name: &str| PlaybackState {
            is_playing: true,
            item: Some(song(uri, name)),
            device: Some(Device { id: Some(id.into()), is_active: true, name: id.into(), device_type: String::new(), volume_percent: None }),
            ..Default::default()
        };
        let heard = plays("phone", SONG, "First");
        let same = |said: Option<PlaybackState>| say_the_same(Some(&heard), said.as_ref());
        assert!(same(Some(heard.clone())));
        assert!(same(Some(plays("phone", "spotify:track:first-elsewhere", "First"))), "one song has two addresses");
        assert!(!same(Some(plays("phone", "spotify:track:b", "Second"))));
        assert!(!same(Some(plays("tv", SONG, "First"))));
        assert!(!same(Some(PlaybackState { is_playing: false, ..heard.clone() })));
        assert!(!same(None));
        let paused = PlaybackState { is_playing: false, ..heard.clone() };
        assert!(say_the_same(Some(&paused), None) && say_the_same(None, None), "either may forget a paused song first");
    }

    /// Looks with the iPhone's word heard `heard_ago` seconds ago and the web service last asked
    /// a while back. It answers with `said`, if it's asked.
    async fn looks(state: &Arc<StateMutex<AppState>>, limit: Option<u64>, said: Option<Result<Option<PlaybackState>>>) -> (Result<Looked>, bool) {
        let mut asked = false;
        let looked = look_through(state, limit.map(|retry_after_secs| spotify::RateLimitError { retry_after_secs }), async || {
            asked = true;
            let said = said.expect("it isn't to be asked");
            state.lock().unwrap().elsewhere.compared_at = Some(now());
            said
        })
        .await;
        (looked, asked)
    }

    fn hears(state: &Arc<StateMutex<AppState>>, heard: Heard) {
        state.lock().unwrap().elsewhere.heard = Some(heard);
    }

    fn song_of(looked: Result<Looked>) -> Option<String> {
        looked.unwrap().playback.and_then(|playback| playback.item).map(|song| song.name)
    }

    fn said_by_the_web(song: Option<FullTrack>, is_playing: bool) -> Option<PlaybackState> {
        let device = Device { id: Some("phone".into()), is_active: true, name: "Spotlight iPhone".into(), device_type: String::new(), volume_percent: None };
        song.map(|song| PlaybackState { is_playing, item: Some(song), device: Some(device), ..Default::default() })
    }

    #[tokio::test]
    async fn during_a_wait_the_players_word_is_all_there_is() {
        let state = spotlight();
        assert!(looks(&state, Some(60), None).await.0.is_err_and(|error| error.is::<spotify::RateLimitError>()), "nothing heard yet");
        // Long overdue for a comparison, which has to wait too.
        hears(&state, phone_plays(ago(100)));
        assert_eq!(song_of(looks(&state, Some(60), None).await.0).as_deref(), Some("First"));
        // The song must be over by now, and nothing says what came after it.
        hears(&state, phone_plays(ago(400)));
        assert!(looks(&state, Some(60), None).await.0.is_err());
    }

    #[tokio::test]
    async fn the_web_service_settles_what_the_player_heard_a_while_ago() {
        let state = spotlight();
        let second = || Some(Ok(said_by_the_web(Some(song("spotify:track:b", "Second")), true)));
        hears(&state, phone_plays(ago(100)));
        let (looked, asked) = looks(&state, None, second()).await;
        assert_eq!((song_of(looked).as_deref(), asked), (Some("Second"), true));
        // That word isn't gone by any more, not even in a wait. Newer word is.
        state.lock().unwrap().elsewhere.compared_at = Some(now());
        assert!(looks(&state, Some(60), None).await.0.is_err());
        hears(&state, phone_plays(ago(1)));
        assert_eq!(song_of(looks(&state, None, None).await.0).as_deref(), Some("First"));
    }

    #[tokio::test]
    async fn fresh_word_wins_from_a_web_service_that_lags() {
        let state = spotlight();
        hears(&state, phone_plays(ago(12)));
        let (looked, asked) = looks(&state, None, Some(Ok(said_by_the_web(Some(song("spotify:track:b", "Second")), true)))).await;
        assert_eq!((song_of(looked).as_deref(), asked), (Some("First"), true));
        // Not asked again so soon.
        state.lock().unwrap().elsewhere.compared_at = Some(now());
        assert_eq!(song_of(looks(&state, None, None).await.0).as_deref(), Some("First"));
    }

    #[tokio::test]
    async fn a_comparison_that_fails_still_shows_what_was_heard() {
        let state = spotlight();
        hears(&state, phone_plays(ago(60)));
        let (looked, _) = looks(&state, None, Some(Err(anyhow!("no network")))).await;
        let looked = looked.unwrap();
        assert!(looked.error.is_some());
        assert_eq!(looked.playback.unwrap().item.unwrap().name, "First");
    }

    #[tokio::test]
    async fn a_song_that_cant_be_named_is_asked_about_at_the_old_pace() {
        let state = spotlight();
        let mut heard = phone_plays(ago(1));
        heard.playing.as_mut().unwrap().song = "spotify:track:unknown".into();
        hears(&state, heard);
        assert!(has_word(&state.lock().unwrap()));
        let (looked, asked) = looks(&state, None, Some(Ok(said_by_the_web(Some(song("spotify:track:unknown", "New")), true)))).await;
        assert_eq!((song_of(looked).as_deref(), asked), (Some("New"), true));
        assert!(!has_word(&state.lock().unwrap()), "so checks don't come as quickly as for free word");
        assert!(looks(&state, Some(60), None).await.0.is_err());
        state.lock().unwrap().elsewhere.unnamed.as_mut().unwrap().1 = ago(11);
        assert!(has_word(&state.lock().unwrap()), "then it's looked up again");
    }

    #[tokio::test]
    async fn a_paused_phone_that_has_gone_is_let_go_of() {
        let state = spotlight();
        let compared = |ago| state.lock().unwrap().elsewhere.compared_at = Some(ago);
        hears(&state, paused(ago(60)));
        assert!(looks(&state, None, Some(Ok(None))).await.0.unwrap().playback.is_none());
        // And it stays so, without asking, also when something else changes.
        compared(now());
        assert!(looks(&state, None, None).await.0.unwrap().playback.is_none());
        hears(&state, paused(ago(1)));
        assert!(looks(&state, None, None).await.0.unwrap().playback.is_none());
        assert_eq!(music_is_somewhere(&state.lock().unwrap()), Some(false));
        // The web service was wrong for a moment.
        hears(&state, paused(ago(20)));
        compared(ago(400));
        let still_there = Some(Ok(said_by_the_web(Some(song(SONG, "First")), false)));
        assert_eq!(song_of(looks(&state, None, still_there).await.0).as_deref(), Some("First"));
        compared(now());
        assert_eq!(song_of(looks(&state, None, None).await.0).as_deref(), Some("First"));
        assert_eq!(music_is_somewhere(&state.lock().unwrap()), Some(true));
        // It's picked up again and paused further on.
        compared(ago(400));
        assert!(looks(&state, None, Some(Ok(None))).await.0.unwrap().playback.is_none());
        compared(now());
        let mut further = paused(ago(1));
        further.playing.as_mut().unwrap().position_ms = 50_000;
        hears(&state, further);
        assert_eq!(song_of(looks(&state, None, None).await.0).as_deref(), Some("First"));
    }

    fn keeps_a_song(state: &Arc<StateMutex<AppState>>) {
        let mut guard = state.lock().unwrap();
        guard.current_track_uri = Some(SONG.into());
        guard.parked = Some(left_off::LeftOff { track: song(SONG, "First"), ..Default::default() });
    }

    #[tokio::test]
    async fn what_couldnt_be_paused_there_waits_here() {
        let state = spotlight();
        let stays = async || looks(&state, Some(60), None).await.0.is_err();
        hears(&state, phone_plays(ago(5)));
        assert!(!stays().await);
        keeps_a_song(&state);
        state.lock().unwrap().elsewhere.plays_on_there = Some(now());
        assert!(stays().await, "it was to go on here");
        // It isn't played here, and the phone plays on.
        state.lock().unwrap().elsewhere.plays_on_there = Some(ago(601));
        assert!(!stays().await);
        // Paused on the phone itself, and playing again later.
        state.lock().unwrap().elsewhere.plays_on_there = Some(now());
        hears(&state, paused(ago(3)));
        assert!(stays().await);
        hears(&state, phone_plays(ago(1)));
        assert!(stays().await, "it was only between two songs");
        hears(&state, paused(ago(20)));
        assert!(stays().await);
        hears(&state, phone_plays(ago(1)));
        assert!(!stays().await, "music began there");
        state.lock().unwrap().elsewhere.plays_on_there = Some(now());
        hears(&state, Heard { active: None, playing: None, ..phone_plays(ago(2)) });
        assert!(looks(&state, Some(60), None).await.0.unwrap().playback.is_none(), "nothing has the music");
        hears(&state, phone_plays(ago(1)));
        assert!(!stays().await, "it was closed there and opened again");
        // The wait is over.
        state.lock().unwrap().elsewhere.plays_on_there = Some(now());
        assert_eq!(song_of(looks(&state, None, None).await.0).as_deref(), Some("First"));
        // What played took over from the song that waited.
        let mut guard = state.lock().unwrap();
        assert!(guard.unpark() && guard.elsewhere.plays_on_there.is_none());
    }

    #[tokio::test]
    async fn a_paused_song_makes_way_only_for_one_the_web_service_knows_of() {
        let state = spotlight();
        keeps_a_song(&state);
        hears(&state, paused(ago(1)));
        assert!(looks(&state, Some(60), None).await.0.is_err(), "it was moved here, or left from last time");
        assert!(looks(&state, None, Some(Err(anyhow!("no network")))).await.0.is_err());
        assert!(looks(&state, None, Some(Err(anyhow!("no network")))).await.0.is_err(), "nor the next time");
        assert!(looks(&state, None, Some(Ok(None))).await.0.unwrap().playback.is_none(), "that phone was put away");
        // Somebody picks it up and moves the song on.
        let mut further = paused(now());
        further.playing.as_mut().unwrap().position_ms = 50_000;
        hears(&state, further);
        let there = Some(Ok(said_by_the_web(Some(song(SONG, "First")), false)));
        let (looked, asked) = looks(&state, None, there).await;
        assert_eq!((song_of(looked).as_deref(), asked), (Some("First"), true));
        // It's asked once, however often it's looked at.
        assert!(!looks(&state, None, None).await.1);
    }

    #[tokio::test]
    async fn an_answer_that_came_too_soon_is_asked_for_again() {
        let state = spotlight();
        keeps_a_song(&state);
        let there = || Some(Ok(said_by_the_web(Some(song(SONG, "First")), false)));
        // The phone was opened `heard` seconds ago, and the web service didn't know of it
        // `answered` seconds ago.
        let passes = |heard: u64, answered: u64| {
            let mut guard = state.lock().unwrap();
            guard.elsewhere.heard = Some(paused(ago(heard)));
            let there = guard.elsewhere.paused.as_mut().unwrap();
            there.since = ago(heard);
            there.answer.as_mut().unwrap().asked_at = ago(answered);
        };
        hears(&state, paused(ago(1)));
        assert!(looks(&state, None, Some(Ok(None))).await.0.unwrap().playback.is_none());
        assert!(!looks(&state, None, None).await.1, "not yet");
        passes(4, 3);
        assert!(looks(&state, None, Some(Ok(None))).await.0.unwrap().playback.is_none(), "it's slow today");
        passes(63, 59);
        assert!(!looks(&state, None, None).await.1);
        passes(64, 60);
        assert_eq!(song_of(looks(&state, None, there()).await.0).as_deref(), Some("First"));
        assert!(!looks(&state, None, None).await.1);
    }

    #[tokio::test]
    async fn a_phone_that_comes_back_with_the_same_song_is_asked_about() {
        let state = spotlight();
        hears(&state, paused(ago(100)));
        assert!(looks(&state, None, Some(Ok(None))).await.0.unwrap().playback.is_none());
        let answered = |secs| state.lock().unwrap().elsewhere.paused.as_mut().unwrap().answer.as_mut().unwrap().asked_at = ago(secs);
        // It's opened, and nothing on it is touched.
        answered(90);
        hears(&state, paused(ago(1)));
        assert!(!looks(&state, None, None).await.1, "the web service may not know yet");
        hears(&state, paused(ago(4)));
        let (looked, asked) = looks(&state, None, Some(Ok(None))).await;
        assert!(asked && looked.unwrap().playback.is_none(), "it was something else");
        // However much other news there is, it's asked once a minute at most.
        answered(50);
        hears(&state, paused(ago(4)));
        assert!(!looks(&state, None, None).await.1);
        answered(61);
        let there = Some(Ok(said_by_the_web(Some(song(SONG, "First")), false)));
        assert_eq!(song_of(looks(&state, None, there).await.0).as_deref(), Some("First"));
    }

    /// The TV has another song, paused.
    fn the_tv_is_paused() -> Option<Result<Option<PlaybackState>>> {
        let device = Device { id: Some("tv".into()), is_active: true, name: "TV".into(), device_type: String::new(), volume_percent: None };
        Some(Ok(said_by_the_web(Some(song("spotify:track:b", "Second")), false).map(|playback| PlaybackState { device: Some(device), ..playback })))
    }

    #[tokio::test]
    async fn a_song_paused_on_another_device_than_was_heard_is_that_ones() {
        let state = spotlight();
        let mut heard = paused(ago(60));
        heard.devices.push(DeviceThere { id: "tv".into(), name: "TV".into(), kind: "TV", is_laptop: false, volume_percent: None });
        hears(&state, heard.clone());
        let is_the_tvs = |looked: Result<Looked>| {
            let playback = looked.unwrap().playback.unwrap();
            assert_eq!((playback.item.unwrap().name.as_str(), playback.device.unwrap().name.as_str()), ("Second", "TV"));
        };
        is_the_tvs(looks(&state, None, the_tv_is_paused()).await.0);
        // It stays so, in a wait too, and nothing takes the phone for the one with the music.
        is_the_tvs(looks(&state, None, None).await.0);
        is_the_tvs(looks(&state, Some(60), None).await.0);
        let active = devices(&state.lock().unwrap(), &heard).into_iter().find(|device| device.is_active).unwrap();
        assert_eq!(active.name, "TV");
        assert_eq!(music_is_somewhere(&state.lock().unwrap()), Some(true));
        // The phone is picked up and plays.
        hears(&state, phone_plays(ago(1)));
        assert_eq!(song_of(looks(&state, None, None).await.0).as_deref(), Some("First"));
    }

    #[tokio::test]
    async fn a_song_paused_on_this_computer_is_no_other_devices() {
        let state = spotlight();
        state.lock().unwrap().elsewhere.own_id = Some("pc".into());
        hears(&state, Heard { active: Some("pc".into()), playing: None, ..phone_plays(ago(60)) });
        assert!(looks(&state, None, the_tv_is_paused()).await.0.unwrap().playback.is_none());
        assert!(state.lock().unwrap().elsewhere.paused.as_ref().unwrap().answer.is_none());
    }

    #[tokio::test]
    async fn a_phone_that_died_while_it_played_is_seldom_asked_about() {
        let state = spotlight();
        // Spotify goes on saying that it plays, minutes past the end of its song.
        let still_named = || hears(&state, phone_plays(ago(400)));
        still_named();
        for _ in 0..2 {
            let (looked, asked) = looks(&state, None, Some(Ok(None))).await;
            assert!(asked && looked.unwrap().playback.is_none(), "once more, as it can be wrong for a moment");
        }
        still_named();
        assert!(looks(&state, None, None).await.0.unwrap().playback.is_none());
        assert!(looks(&state, Some(60), None).await.0.is_err());
        let been_quiet = |since, asked_at| {
            let mut guard = state.lock().unwrap();
            let quiet = guard.elsewhere.quiet.as_mut().unwrap();
            (quiet.since, quiet.answer.asked_at) = (ago(since), ago(asked_at));
        };
        been_quiet(310, 301);
        let paused_on_the_tv = looks(&state, None, the_tv_is_paused()).await;
        assert_eq!((song_of(paused_on_the_tv.0).as_deref(), paused_on_the_tv.1), (Some("Second"), true));
        assert_eq!(song_of(looks(&state, None, None).await.0).as_deref(), Some("Second"));
        been_quiet(650, 301);
        assert!(!looks(&state, None, None).await.1, "less and less often");
        // Something plays by the web service, which the player hears nothing of.
        been_quiet(310, 301);
        for _ in 0..2 {
            let plays = Some(Ok(said_by_the_web(Some(song("spotify:track:b", "Second")), true)));
            assert!(looks(&state, None, plays).await.1);
        }
        // The phone is on again, and plays the song to its end. Word of the next one goes missing.
        still_named();
        for _ in 0..2 {
            assert!(looks(&state, None, Some(Ok(None))).await.1);
        }
        hears(&state, phone_plays(ago(1)));
        assert_eq!(song_of(looks(&state, None, None).await.0).as_deref(), Some("First"));
        still_named();
        assert!(looks(&state, None, Some(Ok(None))).await.1, "what was said before that is no answer");
    }

    #[tokio::test]
    async fn word_that_was_wrong_is_seldom_asked_about_while_nothing_plays() {
        let state = spotlight();
        hears(&state, phone_plays(ago(100)));
        assert!(looks(&state, None, Some(Ok(None))).await.0.unwrap().playback.is_none());
        assert!(looks(&state, None, Some(Ok(None))).await.1);
        assert!(!looks(&state, None, None).await.1);
        // Waking forgets that too.
        state.lock().unwrap().elsewhere.starts_anew();
        assert!(looks(&state, None, Some(Ok(None))).await.1);
    }

    #[tokio::test]
    async fn new_music_doesnt_go_to_a_phone_that_may_have_gone_long_ago() {
        let state = spotlight();
        let is_active = |looked: Result<Looked>| looked.unwrap().playback.unwrap().device.unwrap().is_active;
        let heard = paused(ago(1));
        hears(&state, heard.clone());
        // The first word after a start, in a wait or without a network.
        assert!(!is_active(looks(&state, Some(60), None).await.0));
        assert!(!is_active(looks(&state, None, Some(Err(anyhow!("no network")))).await.0));
        {
            let guard = state.lock().unwrap();
            assert!(!devices(&guard, &heard).iter().any(|device| device.is_active));
            assert_eq!(music_is_somewhere(&guard), None, "it's to be asked");
        }
        let there = Some(Ok(said_by_the_web(Some(song(SONG, "First")), false)));
        assert!(is_active(looks(&state, None, there).await.0));
        assert_eq!(music_is_somewhere(&state.lock().unwrap()), Some(true));
        // One that is paused just now is there, asked about or not.
        state.lock().unwrap().elsewhere.starts_anew();
        hears(&state, phone_plays(ago(3)));
        assert!(is_active(looks(&state, Some(60), None).await.0));
        hears(&state, paused(ago(1)));
        assert!(is_active(looks(&state, Some(60), None).await.0));
    }

    #[tokio::test]
    async fn a_paused_podcast_is_asked_about_once() {
        let state = spotlight();
        keeps_a_song(&state);
        let podcast = |at| {
            let mut heard = paused(at);
            heard.playing.as_mut().unwrap().song = "spotify:episode:x".into();
            heard
        };
        hears(&state, podcast(ago(1)));
        let there = said_by_the_web(Some(song(SONG, "First")), false).map(|playback| PlaybackState { item: None, ..playback });
        assert!(looks(&state, None, Some(Ok(there))).await.1);
        // Its volume is changed, and the song goes on waiting here.
        hears(&state, podcast(now()));
        assert!(!looks(&state, None, None).await.1);
    }

    #[tokio::test]
    async fn a_song_named_without_its_device_has_no_device() {
        let state = spotlight();
        hears(&state, paused(ago(60)));
        let nowhere = said_by_the_web(Some(song(SONG, "First")), false).map(|playback| PlaybackState { device: None, ..playback });
        assert!(looks(&state, None, Some(Ok(nowhere))).await.0.unwrap().playback.is_none());
        assert_eq!(music_is_somewhere(&state.lock().unwrap()), Some(false));
        // One that is named without its address is there.
        state.lock().unwrap().elsewhere.starts_anew();
        let somewhere = said_by_the_web(Some(song(SONG, "First")), false).map(|mut playback| {
            playback.device.as_mut().unwrap().id = None;
            playback
        });
        assert_eq!(song_of(looks(&state, None, Some(Ok(somewhere))).await.0).as_deref(), Some("First"));
        assert_eq!(music_is_somewhere(&state.lock().unwrap()), Some(true));
    }

    #[tokio::test]
    async fn after_waking_the_web_service_is_asked_about_a_paused_phone() {
        let state = spotlight();
        let there = || Some(Ok(said_by_the_web(Some(song(SONG, "First")), false)));
        hears(&state, paused(ago(1)));
        assert!(looks(&state, None, there()).await.1, "after a start too");
        assert!(!looks(&state, None, None).await.1);
        state.lock().unwrap().elsewhere.starts_anew();
        let (looked, asked) = looks(&state, None, Some(Ok(None))).await;
        assert!(asked && looked.unwrap().playback.is_none(), "it was put away while the computer slept");
        // One that plays is heard to play.
        state.lock().unwrap().elsewhere.starts_anew();
        hears(&state, phone_plays(ago(1)));
        assert!(!looks(&state, None, None).await.1);
    }

    #[tokio::test]
    async fn a_place_picked_here_stays_until_its_device_says_so() {
        let state = spotlight();
        let at = async |heard_ago| as_heard(&state, &phone_plays(ago(heard_ago))).await.unwrap().playback.unwrap().progress_ms.unwrap() / 1_000;
        {
            let mut guard = state.lock().unwrap();
            guard.current_track_uri = Some(SONG.into());
            guard.playback_clock.sync(90_000, 200_000, true);
            guard.elsewhere.place_picked_at = Some(ago(1));
        }
        assert_eq!(at(20).await, 90, "word from before the pick");
        assert_eq!(at(0).await, 90, "newer word of something else, still with the place before it");
        let mut answer = phone_plays(ago(0));
        answer.playing.as_mut().unwrap().position_ms = 89_000;
        assert_eq!(as_heard(&state, &answer).await.unwrap().playback.unwrap().progress_ms.unwrap() / 1_000, 89, "its own answer");
        state.lock().unwrap().elsewhere.place_picked_at = Some(ago(4));
        assert_eq!(at(20).await, 30, "it never went there");
    }

    #[test]
    fn the_player_names_the_active_device_first() {
        let state = spotlight();
        let listed = |ids: &[&str], active: &str| {
            let device = |id: &&str| Device { id: Some(id.to_string()), is_active: *id == active, name: id.to_string(), device_type: String::new(), volume_percent: None };
            ids.iter().map(device).collect::<Vec<_>>()
        };
        let named = |heard: Heard, mut devices: Vec<Device>| {
            hears(&state, heard);
            name_the_active_one(&state.lock().unwrap(), &mut devices);
            devices.into_iter().filter(|device| device.is_active).map(|device| device.name).collect::<Vec<_>>()
        };
        assert_eq!(named(phone_plays(ago(2)), listed(&["pc", "phone"], "pc")), ["phone"]);
        assert_eq!(named(phone_plays(ago(2)), listed(&["pc"], "pc")), ["Spotlight iPhone"], "not in the web service's list yet");
        assert_eq!(named(phone_plays(ago(60)), listed(&["pc", "tv"], "tv")), ["tv"], "the web service has had time to know");
        assert!(named(Heard { active: None, playing: None, ..phone_plays(ago(2)) }, listed(&["pc", "phone"], "phone")).is_empty());
        assert_eq!(named(paused(ago(2)), listed(&["pc", "tv"], "tv")), ["tv"], "a paused phone may have gone");
    }

    #[test]
    fn devices_the_player_knows_of_come_back_into_a_new_list() {
        let state = spotlight();
        hears(&state, phone_plays(ago(2)));
        let mut guard = state.lock().unwrap();
        follow_devices(&mut guard);
        assert_eq!(guard.available_device_names, ["Spotlight iPhone", "Spotlight PC"]);
        let mut and_a_tv = phone_plays(ago(1));
        and_a_tv.devices.push(DeviceThere { id: "tv".into(), name: "TV".into(), kind: "TV", is_laptop: false, volume_percent: None });
        guard.elsewhere.heard = Some(and_a_tv.clone());
        follow_devices(&mut guard);
        assert_eq!(guard.available_device_names, ["Spotlight iPhone", "Spotlight PC", "TV"]);
        let mut lists_the_speaker = || {
            guard.available_device_ids = vec!["pc".into(), "speaker".into()];
            guard.available_device_names = vec!["Spotlight PC".into(), "Kitchen".into()];
            list_replaced(&mut guard);
            guard.available_device_names.clone()
        };
        // The web service doesn't know of the TV yet. The phone has gone, whatever the player hears.
        assert_eq!(lists_the_speaker(), ["Spotlight PC", "Kitchen", "TV"]);
        assert_eq!(lists_the_speaker(), ["Spotlight PC", "Kitchen", "TV"]);
        guard.elsewhere.came[0].1 = ago(31);
        guard.available_device_ids = vec!["pc".into()];
        guard.available_device_names = vec!["Spotlight PC".into()];
        list_replaced(&mut guard);
        assert_eq!(guard.available_device_names, ["Spotlight PC"], "it has had time to know");
        // Nor does other news bring the phone back.
        and_a_tv.devices[1].name = "Desk".into();
        guard.elsewhere.heard = Some(and_a_tv);
        follow_devices(&mut guard);
        assert_eq!(guard.available_device_names, ["Desk"]);
    }

    #[test]
    fn this_computer_is_always_in_the_list() {
        let state = spotlight();
        hears(&state, phone_plays(ago(1)));
        let mut guard = state.lock().unwrap();
        guard.elsewhere.own_id = Some("pc".into());
        follow_devices(&mut guard);
        for _ in 0..2 {
            // The web service doesn't know of this computer's player yet.
            guard.available_device_ids = vec!["speaker".into()];
            guard.available_device_names = vec!["Kitchen".into()];
            list_replaced(&mut guard);
            assert_eq!(guard.available_device_names, ["Kitchen", "Spotlight PC"]);
            // Nor is there word to go by.
            guard.elsewhere.heard = Some(phone_plays(ago(400)));
        }
    }

    #[test]
    fn a_computer_where_no_music_plays_isnt_put_in_the_list() {
        let state = spotlight();
        hears(&state, phone_plays(ago(1)));
        let mut guard = state.lock().unwrap();
        guard.elsewhere.own_id = Some("pc".into());
        follow_devices(&mut guard);
        assert_eq!(guard.available_device_names, ["Spotlight iPhone", "Spotlight PC"]);
        guard.config.plays_here = false;
        follow_devices(&mut guard);
        assert_eq!(guard.available_device_names, ["Spotlight iPhone"], "it goes with the setting");
        guard.available_device_ids = vec!["speaker".into()];
        guard.available_device_names = vec!["Kitchen".into()];
        list_replaced(&mut guard);
        assert_eq!(guard.available_device_names, ["Kitchen"]);
    }

    #[test]
    fn a_laptop_that_says_so_is_shown_as_one() {
        let state = spotlight();
        let mut heard = phone_plays(ago(1));
        let laptop = |id: &str, is_laptop| DeviceThere { id: id.into(), name: id.into(), kind: "Computer", is_laptop, volume_percent: None };
        heard.devices.extend([laptop("macbook", true), laptop("imac", false)]);
        hears(&state, heard.clone());
        let guard = state.lock().unwrap();
        let kinds = |devices: &[Device]| devices.iter().skip(1).map(|device| device.device_type.clone()).collect::<Vec<_>>();
        assert_eq!(kinds(&devices(&guard, &heard)), ["Computer", "Laptop", "Computer"]);
        // Spotify's web service only knows computers.
        let mut listed = ["phone", "macbook", "imac", "unknown"].map(|id| Device { id: Some(id.into()), is_active: false, name: id.into(), device_type: "Computer".into(), volume_percent: None });
        name_the_laptops(&guard, &mut listed);
        assert_eq!(kinds(&listed), ["Laptop", "Computer", "Computer"]);
        assert!(is_laptop(&guard, Some("macbook")) && !is_laptop(&guard, Some("imac")) && !is_laptop(&guard, None));
    }

    #[test]
    fn the_first_word_doesnt_add_to_the_web_services_list() {
        let state = spotlight();
        hears(&state, phone_plays(ago(1)));
        let mut guard = state.lock().unwrap();
        guard.available_device_ids = vec!["pc".into()];
        guard.available_device_names = vec!["Spotlight PC".into()];
        follow_devices(&mut guard);
        assert_eq!(guard.available_device_names, ["Spotlight PC"]);
    }

    #[test]
    fn a_song_from_before_the_computer_slept_is_old() {
        let state = spotlight();
        let mut guard = state.lock().unwrap();
        guard.current_track_uri = Some(SONG.into());
        guard.elsewhere.bar_shows_theirs = true;
        guard.active_device_id = Some("phone".into());
        guard.playback_reported_at = Some(ago_for_the_bar(20));
        guard.playback_clock.sync(10_000, 200_000, true);
        assert_eq!(guard.note_if_the_bar_is_old(true), None, "one miss");
        // Waking forgets which device had the music, and that anything was reported.
        guard.active_device_id = None;
        guard.playback_reported_at = None;
        assert_eq!(guard.note_if_the_bar_is_old(true), Some(true));
        assert!(guard.bar_is_old());
        // Another place is picked, which can't be told to the phone.
        guard.playback_clock.move_to(90_000);
        assert_eq!(guard.note_if_the_bar_is_old(true), None);
        assert!(guard.playback_clock.stopped_at.is_some(), "its time stands still there too");
        guard.playback_reported_at = Some(Instant::now());
        assert_eq!(guard.note_if_the_bar_is_old(false), Some(false));
        assert!(!guard.bar_is_old());
        // A song this computer played is never old.
        guard.elsewhere.bar_shows_theirs = false;
        guard.playback_reported_at = None;
        assert_eq!(guard.note_if_the_bar_is_old(true), None);
    }

    #[test]
    fn devices_come_and_go() {
        let list = |ids: &[&str]| ids.iter().map(|id| (id.to_string(), id.to_uppercase())).collect::<Vec<_>>();
        // The speaker is only in the web service's list, and stays.
        let known = with_changes(list(&["pc", "speaker"]), &list(&["pc"]), &list(&["pc", "phone"]));
        assert_eq!(known, list(&["pc", "speaker", "phone"]));
        assert_eq!(with_changes(known, &list(&["pc", "phone"]), &list(&["pc"])), list(&["pc", "speaker"]));
        let renamed = with_changes(list(&["pc"]), &list(&["pc"]), &[("pc".into(), "Desk".into())]);
        assert_eq!(renamed, [("pc".to_string(), "Desk".to_string())]);
    }

    #[test]
    fn devices_are_listed_as_the_web_service_does() {
        let state = spotlight();
        let guard = state.lock().unwrap();
        let listed = devices(&guard, &phone_plays(ago(1)));
        assert_eq!(listed.iter().map(|device| (device.name.as_str(), device.is_active)).collect::<Vec<_>>(), [("Spotlight iPhone", true), ("Spotlight PC", false)]);
    }

    #[test]
    fn the_bar_says_when_its_song_is_old() {
        let secs = |secs| Some(Duration::from_secs(secs));
        assert!(is_old(true, true, secs(50)) && is_old(true, true, None));
        assert!(!is_old(true, true, secs(20)), "one miss is no matter");
        assert!(!is_old(true, false, secs(50)), "it was looked at just now");
        assert!(!is_old(false, true, secs(50)), "this computer's own song is never old");
    }

    #[test]
    fn a_first_miss_says_nothing() {
        assert_eq!(came_to_nothing(&Ok(()), 0), Some(false));
        assert_eq!(came_to_nothing(&Err(anyhow!("no network")), 0), None);
        assert_eq!(came_to_nothing(&Err(anyhow!("no network")), 1), Some(true));
        assert_eq!(came_to_nothing(&Err(spotify::RateLimitError { retry_after_secs: 60 }.into()), 0), Some(true));
    }

    #[test]
    fn a_song_that_is_old_doesnt_play_on() {
        let mut clock = PlaybackClock::default();
        clock.sync(10_000, 200_000, true);
        clock.last_sync = ago_for_the_bar(20);
        clock.stop_where_it_is();
        let stopped = clock.displayed_progress_ms();
        assert_eq!(stopped / 1_000, 30);
        std::thread::sleep(Duration::from_millis(30));
        clock.stop_where_it_is();
        assert_eq!(clock.displayed_progress_ms(), stopped);
        clock.move_to(90_000);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(clock.displayed_progress_ms(), 90_000, "nor from another place that was picked");
        clock.sync(40_000, 200_000, true);
        clock.last_sync = ago_for_the_bar(5);
        assert_eq!(clock.displayed_progress_ms() / 1_000, 45, "news of it has it go on");
    }
}
