use crate::{
    core::{Error, dealer::protocol::SetQueueCommand},
    protocol::player::ProvidedTrack,
    state::{
        ConnectState, SPOTIFY_MAX_NEXT_TRACKS_SIZE,
        context::{ContextType, ResetContext},
        metadata::Metadata,
        provider::IsProvider,
        tracks::is_marker,
    },
};
use protobuf::MessageField;
use std::{
    collections::HashMap,
    ops::Range,
    time::{Duration, Instant},
};

/// How long after the songs coming up were emptied by hand a queue made from the rows
/// before that can still be on its way here.
const ON_ITS_WAY: Duration = Duration::from_secs(5);

/// How many of the revisions last sent to Spotify are kept: another device makes a queue
/// from the latest it has, which may be one or two behind.
const ROWS_SENT_KEPT: usize = 4;

/// Spotlight: what became of a queue another device sent whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentQueue {
    /// It was made from the rows as they are here now.
    Taken,
    /// It names other rows than the ones here now, and was taken all the same.
    TakenFromOtherRows,
    /// It was made from rows sent out before they were emptied here a moment ago, and left
    /// out.
    TooLate,
    /// It was made from such rows, with this many songs queued in it that weren't in them,
    /// nor queued here already from such a queue of the same device. Those were added, and
    /// the rest left out, as are songs that found the rows full of queued ones.
    TooLateButFor(usize),
}

/// Spotlight: one of the songs coming up as they were sent to Spotify once.
#[derive(Debug, Clone)]
pub(super) struct RowSent {
    pub(super) uri: String,
    /// What the row is known by, which tells it from another row with the same song.
    pub(super) uid: String,
    /// Whether it was queued, and not a song of the list or one like it.
    pub(super) queued: bool,
}

/// Spotlight: the songs coming up as they were sent to Spotify once.
#[derive(Debug, Clone)]
pub(super) struct RowsSent {
    pub(super) revision: String,
    pub(super) songs: Vec<RowSent>,
    /// How many times each song was queued here since, from a queue a device made from
    /// rows sent before an emptying, as these were: by the device that sent it, then by
    /// song. Its next queue from such rows may hold those songs again, and they aren't
    /// queued again for that. The same song from another device is another one added.
    pub(super) added: HashMap<String, HashMap<String, usize>>,
}

/// Spotlight: the songs coming up being all taken off by hand.
#[derive(Debug)]
pub(super) struct Emptied {
    pub(super) at: Instant,
    /// The rows last sent to Spotify before it.
    pub(super) rows_sent: Vec<RowsSent>,
}

pub(super) fn is_queued(track: &ProvidedTrack) -> bool {
    track.is_queue() || track.is_from_queue()
}

/// Spotlight: the queued songs in `rows`, a queue the device `sent_by` made from
/// `rows_then` before the emptying, that weren't in those: the ones added there. Less as
/// many of each as were queued here from such a queue of its already.
fn added_in(rows: &[ProvidedTrack], rows_then: &RowsSent, sent_by: &str) -> Vec<ProvidedTrack> {
    let then = &rows_then.songs;
    // The rows it had are told off against the ones it sends, one for one.
    let mut told_off = vec![false; then.len()];
    let mut one_it_had = |uri: &str, uid: Option<&str>, queued: bool, among: Range<usize>| {
        let is_it = |at: &usize| {
            let row = &then[*at];
            let same_row = uid.is_none_or(|uid| !uid.is_empty() && row.uid == uid);
            !told_off[*at] && row.queued == queued && row.uri == uri && same_row
        };
        let at = among.into_iter().find(is_it)?;
        told_off[at] = true;
        Some(at)
    };
    // The songs of the list first: one that was also added is in the queue twice, and
    // the queued one is the one over. A list may hold a song twice, so each is the row
    // it is known by where the device names it as given, and only then the first row
    // with that song.
    let list: Vec<&ProvidedTrack> =
        rows.iter().filter(|track| !is_queued(track) && !is_marker(track)).collect();
    let mut found = vec![false; list.len()];
    let mut sent_back_to = 0;
    for by_row in [true, false] {
        for (track, found) in list.iter().zip(found.iter_mut()) {
            let uid = by_row.then_some(track.uid.as_str());
            if *found {
                continue;
            }
            if let Some(at) = one_it_had(&track.uri, uid, false, 0..then.len()) {
                *found = true;
                sent_back_to = sent_back_to.max(at + 1);
            }
        }
    }
    // A queued song was queued then too, or was a song of the list moved into the queue
    // there, which leaves a gap among the ones sent back. Else it may be one added.
    let mut may_be_added: Vec<&ProvidedTrack> = rows
        .iter()
        .filter(|track| is_queued(track) && !is_marker(track) && !track.uri.is_empty())
        .filter(|track| {
            one_it_had(&track.uri, None, true, 0..then.len()).is_none()
                && one_it_had(&track.uri, None, false, 0..sent_back_to).is_none()
        })
        .collect();
    // The songs of the list after the last one sent back: the device moved them into the
    // queue too if a queued song accounts for every one of them. If not, it sent back
    // fewer rows than it was sent, and a queued song that is also one of those was added.
    let not_sent_back: Vec<&str> = (sent_back_to..then.len())
        .filter(|at| !then[*at].queued && !told_off[*at])
        .map(|at| then[at].uri.as_str())
        .collect();
    let mut moved = vec![false; may_be_added.len()];
    let all_moved = not_sent_back.iter().all(|uri| {
        let by = (0..moved.len()).find(|by| !moved[*by] && may_be_added[*by].uri == *uri);
        by.map(|by| moved[by] = true).is_some()
    });
    if all_moved {
        let mut moved = moved.into_iter();
        may_be_added.retain(|_| !moved.next().unwrap_or_default());
    }
    let mut added_before = rows_then.added.get(sent_by).cloned().unwrap_or_default();
    may_be_added
        .into_iter()
        .filter(|track| {
            let times = added_before.get_mut(&track.uri).filter(|times| **times > 0);
            times.map(|times| *times -= 1).is_none()
        })
        .cloned()
        .collect()
}

impl ConnectState {
    pub fn handle_shuffle(&mut self, shuffle: bool) -> Result<(), Error> {
        let done = self.shuffle_or_not(shuffle);
        self.the_list_may_be_back();
        done
    }

    /// Spotlight: shuffle and repeat put the list's songs back into what comes up, also after
    /// they were all taken off by hand. The list then ends as any other does.
    fn the_list_may_be_back(&mut self) {
        let of_the_list = |track: &ProvidedTrack| track.is_context() && !is_marker(track);
        if self.next_tracks().iter().any(of_the_list) {
            self.list_ended_by_hand = false;
        }
    }

    fn shuffle_or_not(&mut self, shuffle: bool) -> Result<(), Error> {
        self.set_shuffle(shuffle);

        if shuffle {
            return self.shuffle_new();
        }

        self.reset_context(ResetContext::DefaultIndex);

        if self.current_track(MessageField::is_none) {
            return Ok(());
        }

        // Spotlight: a queued song has no place in the list, also when the same song is in it.
        if self.current_track(|t| t.is_queue()) {
            return self.goes_on_in_order();
        }

        match self.current_track(|t| t.get_context_index()) {
            Some(current_index) => self.reset_playback_to_position(Some(current_index)),
            None => {
                let ctx = self.get_context(ContextType::Default)?;
                let current_index = ConnectState::find_index_in_context(ctx, |c| {
                    self.current_track(|t| c.uri == t.uri)
                });
                match current_index {
                    Ok(current_index) => self.reset_playback_to_position(Some(current_index)),
                    // Spotlight: the error left the shuffled songs coming up, with shuffle
                    // noted as off.
                    Err(_) => self.goes_on_in_order(),
                }
            }
        }
    }

    /// Spotlight: notes the rows, by their revision, as the state goes to Spotify.
    pub(super) fn rows_are_sent(&mut self) {
        let revision = self.player().queue_revision.clone();
        // Before any music the rows have no revision, and a queue that names none isn't
        // one made from rows sent before.
        if revision.is_empty() {
            return;
        }
        // Sent again, as they are with every state that goes out, they are the latest.
        let sent_before = self.rows_sent.iter().position(|sent| sent.revision == revision);
        if let Some(sent) = sent_before.and_then(|at| self.rows_sent.remove(at)) {
            self.rows_sent.push_back(sent);
            return;
        }
        let songs = self
            .next_tracks()
            .iter()
            .filter(|track| !is_marker(track))
            .map(|track| RowSent {
                uri: track.uri.clone(),
                uid: track.uid.clone(),
                queued: is_queued(track),
            })
            .collect();
        self.rows_sent.push_back(RowsSent { revision, songs, added: HashMap::new() });
        if self.rows_sent.len() > ROWS_SENT_KEPT {
            self.rows_sent.pop_front();
        }
    }

    /// Spotlight: notes a song queued from a queue `sent_by` made before the emptying,
    /// with all the rows sent before it: the ones kept too, which the next emptying takes
    /// its from.
    fn is_added_late(&mut self, sent_by: &str, uri: &str) {
        let Some(emptied) = self.emptied.as_mut() else { return };
        let one_more = |sent: &mut RowsSent| {
            let by_it = sent.added.entry(sent_by.to_string()).or_default();
            *by_it.entry(uri.to_string()).or_default() += 1;
        };
        for sent in emptied.rows_sent.iter_mut() {
            one_more(sent);
            let kept = self.rows_sent.iter_mut().find(|kept| kept.revision == sent.revision);
            if let Some(kept) = kept {
                one_more(kept);
            }
        }
    }

    /// Spotlight: whether a song queued now stays. Rows full of queued songs take no more.
    fn has_room_for_a_queued_song(&self) -> bool {
        let rows = self.next_tracks();
        rows.len() < SPOTIFY_MAX_NEXT_TRACKS_SIZE || rows.iter().any(|track| !track.is_queue())
    }

    pub fn handle_set_queue(&mut self, set_queue: SetQueueCommand) -> SentQueue {
        self.set_queue_at(set_queue, Instant::now())
    }

    pub(super) fn set_queue_at(&mut self, set_queue: SetQueueCommand, now: Instant) -> SentQueue {
        // Spotlight: Spotify's phone app adds a song by sending the queue whole. The command
        // names the revision of the rows it was made from. Made from the rows as they are
        // now, with songs in it, it is a song added just now, which lifts the mark left by
        // emptying what comes up here. A reorder made before the emptying and arriving
        // after it names an older revision, and lifts nothing.
        let made_from_these_rows = set_queue.queue_revision == self.player().queue_revision;
        // Such a reorder was also taken, which put back the rows just emptied. It is left
        // out now: a queue that names rows sent out before the emptying, for the moment
        // one can be on its way. Not the rows as they were when emptied: they may never
        // have been sent, as the state goes out a moment after it changes. One that names
        // any other rows is taken, so an app that doesn't name the revision as it was
        // given loses nothing, and neither does a song added to rows changed again since.
        // Rows made after the emptying never have a revision from before it, whatever
        // songs are in them (`times_emptied`).
        let rows_it_was_made_from = self
            .emptied
            .as_ref()
            .filter(|emptied| now.saturating_duration_since(emptied.at) < ON_ITS_WAY)
            .and_then(|emptied| {
                let named = |sent: &&RowsSent| sent.revision == set_queue.queue_revision;
                emptied.rows_sent.iter().find(named)
            })
            .cloned();
        if let (false, Some(rows_then)) = (made_from_these_rows, rows_it_was_made_from) {
            // It may be a song added, not a reorder: the two come the same way. A queued
            // song in it that wasn't in the rows it was made from was added on the other
            // device, and is queued here as one added there is.
            let sent_by = self.request.last_command_sent_by_device_id.clone();
            let mut songs = 0;
            for track in added_in(&set_queue.next_tracks, &rows_then, &sent_by) {
                // One that wouldn't stay isn't one queued, for the next such queue.
                if !self.has_room_for_a_queued_song() {
                    break;
                }
                self.is_added_late(&sent_by, &track.uri);
                self.queue_by_hand(track);
                songs += 1;
            }
            return if songs > 0 { SentQueue::TooLateButFor(songs) } else { SentQueue::TooLate };
        }
        if made_from_these_rows && !set_queue.next_tracks.is_empty() {
            self.songs_are_put_back();
        }
        self.set_next_tracks(set_queue.next_tracks);
        self.set_prev_tracks(set_queue.prev_tracks);
        self.update_queue_revision();
        if made_from_these_rows { SentQueue::Taken } else { SentQueue::TakenFromOtherRows }
    }

    pub fn handle_set_repeat_context(&mut self, repeat: bool) -> Result<(), Error> {
        // Spotlight: nothing to work out anew, which would undo what was changed by hand in
        // what comes up.
        if self.repeat_context() == repeat {
            return Ok(());
        }
        self.set_repeat_context(repeat);
        let done = self.repeat_or_not(repeat);
        self.the_list_may_be_back();
        done
    }

    fn repeat_or_not(&mut self, repeat: bool) -> Result<(), Error> {
        if repeat {
            // Asked for by hand, so the list is wanted again.
            self.list_ended_by_hand = false;
            if let ContextType::Autoplay = self.fill_up_context {
                self.fill_up_context = ContextType::Default;
            }
        }

        // Spotlight: a queued song has no place in the list, also when the same song is in it.
        if self.current_track(|t| t.is_queue()) {
            return self.repeats_from_now_on();
        }

        let ctx = self.get_context(ContextType::Default)?;
        let current_track =
            ConnectState::find_index_in_context(ctx, |t| self.current_track(|t| &t.uri) == &t.uri);
        match current_track {
            Ok(current_track) => self.reset_playback_to_position(Some(current_track)),
            // Spotlight: a queued song isn't in the list. The error left the repeat on without
            // the songs that come round again, or the other way about.
            Err(_) => self.repeats_from_now_on(),
        }
    }
}
