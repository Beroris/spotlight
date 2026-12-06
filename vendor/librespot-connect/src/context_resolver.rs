use crate::{
    core::{Error, Session},
    protocol::{
        autoplay_context_request::AutoplayContextRequest, context::Context,
        transfer_state::TransferState,
    },
    state::{
        ConnectState,
        context::ContextType,
        similar::{LINK_TO_MORE, page_of_more},
    },
};
use std::{
    cmp::PartialEq,
    collections::{HashMap, VecDeque},
    fmt::{Display, Formatter},
    hash::Hash,
    time::Duration,
};
use thiserror::Error as ThisError;
use tokio::time::Instant;

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum Resolve {
    Uri(String),
    Context(Context),
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub(super) enum ContextAction {
    Append,
    Replace,
}

/// Spotlight: which similar songs are being asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SimilarSongs {
    /// The first of them, to follow the list.
    First,
    /// More, by the link Spotify gave with the ones before.
    MoreByLink,
    /// More, by asking for songs like one of those before.
    MoreLike,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub(super) struct ResolveContext {
    resolve: Resolve,
    fallback: Option<String>,
    update: ContextType,
    action: ContextAction,
}

impl ResolveContext {
    fn append_context(uri: impl Into<String>) -> Self {
        Self {
            resolve: Resolve::Uri(uri.into()),
            fallback: None,
            update: ContextType::Default,
            action: ContextAction::Append,
        }
    }

    pub fn from_uri(
        uri: impl Into<String>,
        fallback: impl Into<String>,
        update: ContextType,
        action: ContextAction,
    ) -> Self {
        let fallback_uri = fallback.into();
        Self {
            resolve: Resolve::Uri(uri.into()),
            fallback: (!fallback_uri.is_empty()).then_some(fallback_uri),
            update,
            action,
        }
    }

    pub fn from_context(context: Context, update: ContextType, action: ContextAction) -> Self {
        Self {
            resolve: Resolve::Context(context),
            fallback: None,
            update,
            action,
        }
    }

    /// the uri which should be used to resolve the context, might not be the context uri
    fn resolve_uri(&self) -> Option<&str> {
        // it's important to call this always, or at least for every ResolveContext
        // otherwise we might not even check if we need to fallback and just use the fallback uri
        match self.resolve {
            Resolve::Uri(ref uri) => ConnectState::valid_resolve_uri(uri),
            Resolve::Context(ref ctx) => {
                ConnectState::find_valid_uri(ctx.uri.as_deref(), ctx.pages.first())
            }
        }
        .or(self.fallback.as_deref())
    }

    /// the actual context uri
    fn context_uri(&self) -> &str {
        match self.resolve {
            Resolve::Uri(ref uri) => uri,
            Resolve::Context(ref ctx) => ctx.uri.as_deref().unwrap_or_default(),
        }
    }
}

impl Display for ResolveContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "resolve_uri: <{:?}>, context_uri: <{}>, update: <{:?}>",
            self.resolve_uri(),
            self.context_uri(),
            self.update,
        )
    }
}

#[derive(Debug, ThisError)]
enum ContextResolverError {
    #[error("no next context to resolve")]
    NoNext,
    #[error("tried appending context with {0} pages")]
    UnexpectedPagesSize(usize),
    #[error("tried resolving not allowed context: {0:?}")]
    NotAllowedContext(String),
}

impl From<ContextResolverError> for Error {
    fn from(value: ContextResolverError) -> Self {
        Error::failed_precondition(value)
    }
}

pub struct ContextResolver {
    session: Session,
    queue: VecDeque<ResolveContext>,
    unavailable_contexts: HashMap<ResolveContext, Instant>,
}

// time after which an unavailable context is retried
const RETRY_UNAVAILABLE: Duration = Duration::from_secs(3600);

impl ContextResolver {
    pub fn new(session: Session) -> Self {
        Self {
            session,
            queue: VecDeque::new(),
            unavailable_contexts: HashMap::new(),
        }
    }

    pub fn add(&mut self, resolve: ResolveContext) {
        let last_try = self
            .unavailable_contexts
            .get(&resolve)
            .map(|i| i.duration_since(Instant::now()));

        let last_try = if matches!(last_try, Some(last_try) if last_try > RETRY_UNAVAILABLE) {
            let _ = self.unavailable_contexts.remove(&resolve);
            debug!(
                "context was requested {}s ago, trying again to resolve the requested context",
                last_try.expect("checked by condition").as_secs()
            );
            None
        } else {
            last_try
        };

        if last_try.is_some() {
            debug!("tried loading unavailable context: {resolve}");
            return;
        } else if self.queue.contains(&resolve) {
            debug!("update for {resolve} is already added");
            return;
        } else {
            trace!(
                "added {} to resolver queue",
                resolve.resolve_uri().unwrap_or(resolve.context_uri())
            )
        }

        self.queue.push_back(resolve)
    }

    pub fn add_list(&mut self, resolve: Vec<ResolveContext>) {
        for resolve in resolve {
            self.add(resolve)
        }
    }

    pub fn remove_used_and_invalid(&mut self) {
        if let Some((_, _, remove)) = self.find_next() {
            let _ = self.queue.drain(0..remove); // remove invalid
        }
        self.queue.pop_front(); // remove used
    }

    pub fn clear(&mut self) {
        self.queue = VecDeque::new()
    }

    fn find_next(&self) -> Option<(&ResolveContext, &str, usize)> {
        for idx in 0..self.queue.len() {
            let next = self.queue.get(idx)?;
            match next.resolve_uri() {
                None => {
                    warn!("skipped {idx} because of invalid resolve_uri: {next}");
                    continue;
                }
                Some(uri) => return Some((next, uri, idx)),
            }
        }
        None
    }

    pub fn has_next(&self) -> bool {
        self.find_next().is_some()
    }

    /// Spotlight: whether the next one to be had is a list itself, not more pages of one or
    /// the similar songs that follow it.
    pub fn next_is_the_list_itself(&self) -> bool {
        self.find_next().is_some_and(|(next, _, _)| {
            next.update == ContextType::Default && next.action == ContextAction::Replace
        })
    }

    /// Spotlight: whether the next one to be had is the similar songs that follow a list, and
    /// if so whether it is more of them by Spotify's link, not an ask for songs like
    /// something. See `state/similar.rs`.
    pub fn next_is_similar_songs(&self) -> Option<SimilarSongs> {
        let (next, resolve_uri, _) = self.find_next()?;
        (next.update == ContextType::Autoplay).then(|| {
            if resolve_uri.starts_with(LINK_TO_MORE) {
                SimilarSongs::MoreByLink
            } else if next.action == ContextAction::Append {
                SimilarSongs::MoreLike
            } else {
                SimilarSongs::First
            }
        })
    }

    /// Spotlight: asks for no more similar songs, as when they are turned off.
    pub fn forget_similar_songs(&mut self) {
        self.queue.retain(|resolve| resolve.update != ContextType::Autoplay);
    }

    /// Spotlight: whether similar songs are being asked for and haven't come yet.
    pub fn asks_for_similar_songs(&self) -> bool {
        self.queue.iter().any(|resolve| resolve.update == ContextType::Autoplay)
    }

    /// Spotlight: whether `resolve` failed before and so isn't asked for again: `add` leaves
    /// it out without a word.
    pub fn gave_up_on(&self, resolve: &ResolveContext) -> bool {
        self.unavailable_contexts.contains_key(resolve)
    }

    pub async fn get_next_context(
        &self,
        recent_track_uri: impl Fn() -> Vec<String>,
    ) -> Result<Context, Error> {
        let (next, resolve_uri, _) = self.find_next().ok_or(ContextResolverError::NoNext)?;

        match next.update {
            ContextType::Default => {
                let mut ctx = self.session.spclient().get_context(resolve_uri).await;
                if let Ok(ctx) = ctx.as_mut() {
                    ctx.uri = Some(next.context_uri().to_string());
                    ctx.url = ctx.uri.as_ref().map(|s| format!("context://{s}"));
                }

                ctx
            }
            ContextType::Autoplay => {
                if resolve_uri.contains("spotify:show:") || resolve_uri.contains("spotify:episode:")
                {
                    // autoplay is not supported for podcasts
                    Err(ContextResolverError::NotAllowedContext(
                        resolve_uri.to_string(),
                    ))?
                }

                // Spotlight: more of the similar songs already here, by the link the last of
                // them came with. It was never followed, so they ended after fifty.
                if resolve_uri.starts_with(LINK_TO_MORE) {
                    let answer = self.session.spclient().get_next_page(resolve_uri).await?;
                    return page_of_more(&answer);
                }

                let request = AutoplayContextRequest {
                    context_uri: Some(resolve_uri.to_string()),
                    recent_track_uri: recent_track_uri(),
                    ..Default::default()
                };
                self.session.spclient().get_autoplay_context(&request).await
            }
        }
    }

    pub fn mark_next_unavailable(&mut self) {
        if let Some((next, _, _)) = self.find_next() {
            self.unavailable_contexts
                .insert(next.clone(), Instant::now());
        }
    }

    pub fn apply_next_context(
        &self,
        state: &mut ConnectState,
        mut context: Context,
    ) -> Result<Option<Vec<ResolveContext>>, Error> {
        let (next, _, _) = self.find_next().ok_or(ContextResolverError::NoNext)?;

        let remaining = match next.action {
            // Spotlight: more similar songs join the similar songs. They were added to the
            // list instead, behind its end, where nothing ever played them.
            ContextAction::Append if next.update == ContextType::Autoplay => {
                state.add_similar_songs(context).map(|_| None)
            }
            ContextAction::Append if context.pages.len() == 1 => state
                .fill_context_from_page(context.pages.remove(0))
                .map(|_| None),
            ContextAction::Replace => {
                let remaining = state.update_context(context, next.update);
                if let Resolve::Context(ref ctx) = next.resolve {
                    state.merge_context(ctx.pages.clone().pop());
                }

                remaining
            }
            ContextAction::Append => {
                warn!("unexpected page size: {context:#?}");
                Err(ContextResolverError::UnexpectedPagesSize(context.pages.len()).into())
            }
        }?;

        Ok(remaining.map(|remaining| {
            remaining
                .into_iter()
                .map(ResolveContext::append_context)
                .collect::<Vec<_>>()
        }))
    }

    pub fn try_finish(
        &self,
        state: &mut ConnectState,
        transfer_state: &mut Option<TransferState>,
    ) -> bool {
        let (next, _, _) = match self.find_next() {
            None => return false,
            Some(next) => next,
        };

        // when there is only one update type, we are the last of our kind, so we should update the state
        if self
            .queue
            .iter()
            .filter(|resolve| resolve.update == next.update)
            .count()
            != 1
        {
            return false;
        }

        match (next.update, state.active_context) {
            (ContextType::Default, ContextType::Default) | (ContextType::Autoplay, _) => {
                debug!(
                    "last item of type <{:?}>, finishing state setup",
                    next.update
                );
            }
            (ContextType::Default, _) => {
                debug!("skipped finishing default, because it isn't the active context");
                return false;
            }
        }

        let active_ctx = state.get_context(state.active_context);
        let res = if let Some(transfer_state) = transfer_state.take() {
            state.finish_transfer(transfer_state)
        } else if state.shuffling_context() && next.update == ContextType::Default {
            state.shuffle_new()
        } else if matches!(active_ctx, Ok(ctx) if ctx.index.track == 0) {
            // has context, and context is not touched
            // when the index is not zero, the next index was already evaluated elsewhere
            let ctx = active_ctx.expect("checked by precondition");
            let idx = ConnectState::find_index_in_context(ctx, |t| {
                state.current_track(|c| t.uri == c.uri)
            })
            .ok();

            state.reset_playback_to_position(idx)
        } else {
            state.fill_up_next_tracks()
        };

        if let Err(why) = res {
            error!("setup of state failed: {why}, last used resolve {next:#?}")
        }

        state.update_restrictions();
        state.update_queue_revision();

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::SessionConfig;

    /// Spotlight: what `SpircTask::handle_transfer` goes by when it uses the songs a handover
    /// brought instead of waiting on a playlist.
    #[test]
    fn a_list_that_failed_is_known_not_to_be_asked_for_again() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let _in_runtime = runtime.enter();
        let mut resolver = ContextResolver::new(Session::new(SessionConfig::default(), None));
        let playlist = ResolveContext::from_uri(
            "spotify:playlist:37i9dQZF1E38hYajo1J1J7",
            "spotify:track:4uLU6hMCjMI75M1A2tKUQC",
            ContextType::Default,
            ContextAction::Replace,
        );
        assert!(!resolver.gave_up_on(&playlist));
        resolver.add(playlist.clone());
        assert!(resolver.next_is_the_list_itself());

        // Spotify couldn't give it.
        resolver.mark_next_unavailable();
        resolver.remove_used_and_invalid();
        assert!(resolver.gave_up_on(&playlist));
        resolver.add(playlist.clone());
        assert!(!resolver.has_next(), "nothing would ever come back for a handover waiting on it");

        let more_of_it = ResolveContext::append_context("spotify:playlist:37i9dQZF1E38hYajo1J1J7");
        resolver.add(more_of_it);
        assert!(resolver.has_next() && !resolver.next_is_the_list_itself(), "more pages of a list aren't the list");
    }

    /// Spotlight: what `SpircTask::handle_next_context` goes by when the last page of a
    /// handover's playlist fails: nothing is left that would finish the handover.
    #[test]
    fn a_last_page_that_fails_leaves_nothing_to_wait_for() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let _in_runtime = runtime.enter();
        let mut resolver = ContextResolver::new(Session::new(SessionConfig::default(), None));
        resolver.add(ResolveContext::from_uri(
            "spotify:playlist:37i9dQZF1E38hYajo1J1J7",
            "spotify:track:4uLU6hMCjMI75M1A2tKUQC",
            ContextType::Default,
            ContextAction::Replace,
        ));
        // Its first page came, and said there are two more.
        resolver.add_list(vec![
            ResolveContext::append_context("hm://playlist/37i9dQZF1E38hYajo1J1J7?page=1"),
            ResolveContext::append_context("hm://playlist/37i9dQZF1E38hYajo1J1J7?page=2"),
        ]);
        resolver.remove_used_and_invalid();
        assert!(resolver.has_next() && !resolver.next_is_the_list_itself());

        // The first of them fails. The other is still to come, and finishes the handover.
        resolver.mark_next_unavailable();
        resolver.remove_used_and_invalid();
        assert!(resolver.has_next());
        // That one fails too.
        resolver.mark_next_unavailable();
        resolver.remove_used_and_invalid();
        assert!(!resolver.has_next());
    }
}
