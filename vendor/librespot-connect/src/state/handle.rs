use crate::{
    core::{Error, dealer::protocol::SetQueueCommand},
    protocol::player::ProvidedTrack,
    state::{
        ConnectState,
        context::{ContextType, ResetContext},
        metadata::Metadata,
        provider::IsProvider,
    },
};
use protobuf::MessageField;
use std::{
    collections::{HashMap, HashSet},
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
    /// It was made from such rows, with this many songs queued in it that weren't in them.
    /// Those were added, and the rest left out.
    TooLateButFor(usize),
}

/// Spotlight: the songs coming up as they were sent to Spotify once.
#[derive(Debug, Clone)]
pub(super) struct RowsSent {
    pub(super) revision: String,
    pub(super) songs: Vec<String>,
}

/// Spotlight: the songs coming up being all taken off by hand.
#[derive(Debug)]
pub(super) struct Emptied {
    pub(super) at: Instant,
    /// The rows last sent to Spotify before it.
    pub(super) rows_sent: Vec<RowsSent>,
    /// The songs since queued from queues made before it, so none is queued twice.
    pub(super) added: HashSet<String>,
}

impl ConnectState {
    pub fn handle_shuffle(&mut self, shuffle: bool) -> Result<(), Error> {
        self.set_shuffle(shuffle);

        if shuffle {
            return self.shuffle_new();
        }

        self.reset_context(ResetContext::DefaultIndex);

        if self.current_track(MessageField::is_none) {
            return Ok(());
        }

        match self.current_track(|t| t.get_context_index()) {
            Some(current_index) => self.reset_playback_to_position(Some(current_index)),
            None => {
                let ctx = self.get_context(ContextType::Default)?;
                let current_index = ConnectState::find_index_in_context(ctx, |c| {
                    self.current_track(|t| c.uri == t.uri)
                })?;
                self.reset_playback_to_position(Some(current_index))
            }
        }
    }

    /// Spotlight: notes the revision of the rows as the state goes to Spotify.
    pub(super) fn rows_are_sent(&mut self) {
        let revision = self.player().queue_revision.clone();
        // Before any music the rows have no revision, and a queue that names none isn't
        // one made from rows sent before.
        if revision.is_empty() {
            return;
        }
        self.rows_sent.retain(|sent| sent.revision != revision);
        let songs = self.next_tracks().iter().map(|track| track.uri.clone()).collect();
        self.rows_sent.push_back(RowsSent { revision, songs });
        if self.rows_sent.len() > ROWS_SENT_KEPT {
            self.rows_sent.pop_front();
        }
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
            .map(|sent| sent.songs.clone());
        if let (false, Some(rows_then)) = (made_from_these_rows, rows_it_was_made_from) {
            // It may be a song added, not a reorder: the two come the same way. A queued
            // song in it that wasn't in the rows it was made from was added on the other
            // device, and is queued here as one added there is.
            let added = self.added_in(set_queue.next_tracks, &rows_then);
            let songs = added.len();
            for track in added {
                if let Some(emptied) = self.emptied.as_mut() {
                    emptied.added.insert(track.uri.clone());
                }
                self.queue_by_hand(track);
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

    /// Spotlight: the queued songs in `rows`, a queue another device made from `rows_then`
    /// before the emptying, that weren't in those: the ones added there. Less any that is
    /// coming up here now, or was queued from such a queue already.
    fn added_in(&self, rows: Vec<ProvidedTrack>, rows_then: &[String]) -> Vec<ProvidedTrack> {
        let queued = |track: &ProvidedTrack| track.is_queue() || track.is_from_queue();
        let mut had: HashMap<&str, usize> = HashMap::new();
        for uri in rows_then {
            *had.entry(uri.as_str()).or_default() += 1;
        }
        // The rows it had are told off against the ones it sends, those not queued first:
        // a song of the list that was also added is in it twice, and the queued one is
        // the one over.
        let mut one_it_had = |track: &ProvidedTrack| {
            let left = had.get_mut(track.uri.as_str()).filter(|left| **left > 0);
            left.map(|left| *left -= 1).is_some()
        };
        for track in rows.iter().filter(|track| !queued(track)) {
            one_it_had(track);
        }
        let coming_up: HashSet<&str> =
            self.next_tracks().iter().map(|track| track.uri.as_str()).collect();
        let added_before = self.emptied.as_ref().map(|emptied| &emptied.added);
        let mut seen = HashSet::new();
        rows.iter()
            .filter(|track| queued(track) && !one_it_had(track))
            .filter(|track| {
                !track.uri.is_empty()
                    && !coming_up.contains(track.uri.as_str())
                    && !added_before.is_some_and(|added| added.contains(&track.uri))
                    && seen.insert(track.uri.as_str())
            })
            .cloned()
            .collect()
    }

    pub fn handle_set_repeat_context(&mut self, repeat: bool) -> Result<(), Error> {
        self.set_repeat_context(repeat);

        if repeat {
            if let ContextType::Autoplay = self.fill_up_context {
                self.fill_up_context = ContextType::Default;
            }
        }

        let ctx = self.get_context(ContextType::Default)?;
        let current_track =
            ConnectState::find_index_in_context(ctx, |t| self.current_track(|t| &t.uri) == &t.uri)?;
        self.reset_playback_to_position(Some(current_track))
    }
}
