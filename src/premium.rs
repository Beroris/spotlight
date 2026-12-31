//! What Spotlight says and does about an account without Spotify Premium. Spotify lets other apps
//! play music only for Premium accounts, and only takes a developer app whose owner has Premium.
//! The player then stops, and the setup guide says why and what to do about it.

use super::*;

/// The player isn't there because the account has no Premium.
#[derive(Debug)]
pub struct NoPremium;

/// In the few words a note has room for. The setup guide says more.
pub const NO_PREMIUM: &str = "This Spotify account doesn't have Premium, so Spotlight can't play music";

/// Asked again of an account that had none, and Spotify gave no answer.
pub const DIDNT_SAY: &str = "Spotify didn't say whether this account has Premium. Try again in a moment";

/// Spotify refuses what the developer app asks for, because of who made it.
pub const OWNER_WITHOUT_PREMIUM: &str = "Spotify says this Client ID is from an account without Premium, and doesn't accept those. Paste one made with a Premium account. If you just upgraded, it can take a few hours to work.";

impl std::fmt::Display for NoPremium {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(NO_PREMIUM)
    }
}

impl std::error::Error for NoPremium {}

/// What stopped the player from starting, with a missing Premium told from everything else.
pub fn why_no_player(error: librespot_core::Error) -> anyhow::Error {
    if librespot_core::session::is_no_premium(&error) {
        NoPremium.into()
    } else {
        error.into()
    }
}

/// Waits for Spotify to say whether the account has Premium. `None` when it doesn't in time.
pub async fn is_known(mut premium: tokio::sync::watch::Receiver<Option<bool>>, within: Duration) -> Option<bool> {
    let known = tokio::time::timeout(within, premium.wait_for(Option::is_some)).await;
    known.ok()?.ok().and_then(|known| *known)
}

/// Goes by what Spotify says of the account for as long as this player runs: also when Premium
/// runs out, or is there again after an upgrade.
pub async fn follow(
    mut premium: tokio::sync::watch::Receiver<Option<bool>>,
    ui_weak: slint::Weak<AppWindow>,
    state: Arc<StateMutex<AppState>>,
    engine_generation: u64,
) {
    loop {
        let has_premium = *premium.borrow_and_update();
        // Signing out takes the token first and the player a moment later.
        let still_its_player = |guard: &AppState| guard.playback_engine_generation == engine_generation && guard.token.is_some();
        if !still_its_player(&state.lock().unwrap()) {
            return;
        }
        match has_premium {
            Some(true) => account_has_it(&ui_weak, &state, still_its_player),
            Some(false) => return account_has_none(&ui_weak, &state, still_its_player, true),
            None => {}
        }
        if premium.changed().await.is_err() {
            return;
        }
    }
}

fn account_has_it(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, still_about_it: impl FnOnce(&AppState) -> bool) {
    {
        let mut guard = state.lock().unwrap();
        if !still_about_it(&guard) || !std::mem::take(&mut guard.no_premium) {
            return;
        }
    }
    file_log("Premium: the account has it now");
    let (ui_weak, state) = (ui_weak.clone(), Arc::clone(state));
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_no_premium(state.lock().unwrap().no_premium);
        }
    });
}

/// Says so. The setup guide opens the first time. `stops_music` when the player may have been
/// given some already, which then waits in the player bar. Else whoever asked for it is told.
/// Nothing happens unless `still_about_it`: the account may have signed out meanwhile.
pub fn account_has_none(
    ui_weak: &slint::Weak<AppWindow>,
    state: &Arc<StateMutex<AppState>>,
    still_about_it: impl FnOnce(&AppState) -> bool,
    stops_music: bool,
) {
    let is_news = {
        let mut guard = state.lock().unwrap();
        if !still_about_it(&guard) {
            return;
        }
        !std::mem::replace(&mut guard.no_premium, true)
    };
    if stops_music {
        // Nor is another player asked for it.
        *local_start_sent() = None;
        *asked_of_this_player() = None;
    }
    if is_news {
        file_log("Premium: the account has none, so no music plays and the player is stopped");
    }
    let (ui_weak, state) = (ui_weak.clone(), Arc::clone(state));
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        // Signed out meanwhile, or found to have it after all.
        if !state.lock().unwrap().no_premium {
            return;
        }
        ui.set_no_premium(true);
        ui.set_player_status("No Spotify Premium".into());
        let had_music = {
            let guard = state.lock().unwrap();
            guard.local_playing || guard.on_its_way_here().is_some()
        };
        if stops_music && had_music {
            stop_the_start(&ui, &state);
            remote::press_refused(NO_PREMIUM);
            if !is_news {
                show_toast(&ui, NO_PREMIUM, true);
            }
        }
        if is_news {
            ui.set_connect_error("".into());
            ui.invoke_show_account_trouble();
        }
    });
}

/// Why playing on this computer isn't set up, for the setup guide to say. Nothing when the
/// person chose to leave it for later.
pub fn player_trouble(error: &anyhow::Error) -> Option<String> {
    let said = error.to_string();
    if said.contains("error=cancelled") {
        return None;
    }
    let unreachable = playback_trouble(&said).starts_with("Couldn't reach Spotify");
    Some(if error.is::<NoPremium>() {
        as_sentence(NO_PREMIUM)
    } else if said.contains(DIDNT_SAY) {
        as_sentence(DIDNT_SAY)
    } else if said.contains(auth::TOOK_TOO_LONG) {
        "The sign-in in your browser wasn't finished in time. Try again.".to_string()
    } else if said.contains("error=access_denied") {
        "You didn't agree in the browser. Music can't play here until you do.".to_string()
    } else if said.contains("Failed to bind server") {
        "Another sign-in is still waiting on the browser. Finish it or close its tab, then try again.".to_string()
    } else if unreachable {
        "Couldn't reach Spotify. Check your connection and try again.".to_string()
    } else if said.contains("local playback token") {
        "Spotify didn't finish the second sign-in. Try again.".to_string()
    } else {
        "Spotify's player didn't start. Try again.".to_string()
    })
}

/// Gets this computer's player going, with its sign-in in the browser if it needs one, and has
/// the setup guide say how that went.
pub async fn set_up_player(ui_weak: slint::Weak<AppWindow>, state: Arc<StateMutex<AppState>>) {
    let session = state.lock().unwrap().session;
    let result = ensure_local_playback(Arc::clone(&state), ui_weak.clone()).await;
    let player_ready = {
        let guard = state.lock().unwrap();
        // Signed out, or in again, while it was out.
        if guard.session != session {
            return;
        }
        guard.local_playback_token.is_some()
    };
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        // Signing out happens on this thread, so from here on it can't come in between.
        if state.lock().unwrap().session != session {
            return;
        }
        ui.set_player_ready(player_ready);
        let trouble = result.as_ref().err().and_then(player_trouble);
        if let Err(error) = &result {
            write_log(&ui, &format!("Playing on this PC isn't set up: {error}"));
        }
        let Some(trouble) = trouble else {
            ui.set_connect_error("".into());
            // Skipping the browser after "Check again" doesn't give the account Premium.
            let still_none = result.is_err() && state.lock().unwrap().no_premium;
            ui.set_connect_stage(if still_none { "player-failed" } else { "done" }.into());
            return;
        };
        let no_premium = result.is_err_and(|error| error.is::<NoPremium>());
        // The guide has more to say about that than this.
        ui.set_connect_error(if no_premium { "" } else { trouble.as_str() }.into());
        ui.set_connect_stage("player-failed".into());
        if no_premium {
            ui.invoke_show_account_trouble();
        } else if ui.get_onboarding_step() == 0 || ui.get_show_settings() {
            // Connected from Settings, with the guide closed.
            show_toast(&ui, &trouble, true);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use librespot_core::{session::SessionError, Session, SessionConfig};

    /// librespot closed the whole app at this, tests included.
    #[tokio::test]
    async fn an_account_without_premium_stops_the_player_and_not_the_app() {
        let session = Session::new(SessionConfig::default(), None);
        assert_eq!(is_known(session.premium(), Duration::from_millis(1)).await, None);
        session.set_user_attribute("type", "open");
        assert_eq!(is_known(session.premium(), Duration::from_secs(1)).await, Some(false));
        assert!(session.is_invalid());
        let why = why_no_player(session.check_premium().unwrap_err());
        assert!(why.is::<NoPremium>());
        assert_eq!(playback_trouble(&why.to_string()), NO_PREMIUM);
        assert!(!device_may_be_gone(&why), "another device wouldn't get past it");
    }

    #[tokio::test]
    async fn a_premium_account_plays() {
        let session = Session::new(SessionConfig::default(), None);
        session.set_user_attribute("type", "premium");
        assert_eq!(is_known(session.premium(), Duration::from_secs(1)).await, Some(true));
        assert!(!session.is_invalid());
        assert!(!why_no_player(SessionError::NotConnected.into()).is::<NoPremium>());
    }

    #[test]
    fn the_guide_says_why_the_second_sign_in_failed() {
        let failed = |said: &str| player_trouble(&anyhow!("failed to get local playback token: {said}"));
        // "Skip for now" is no trouble.
        assert_eq!(failed("Auth code param not found in URI http://localhost/login?error=cancelled"), None);
        assert!(failed("Auth code param not found in URI http://localhost/login?error=access_denied").unwrap().contains("didn't agree"));
        // Left alone until it was given up, which nobody chose.
        assert!(failed("Auth code param not found in URI http://localhost/login?error=took-too-long").unwrap().contains("in time"));
        assert!(player_trouble(&anyhow!(DIDNT_SAY)).unwrap().contains("didn't say"));
        assert_eq!(playback_trouble(DIDNT_SAY), DIDNT_SAY);
        assert!(failed("Failed to bind server to 127.0.0.1:5544 (in use)").unwrap().contains("still waiting"));
        assert!(failed("Failed to exchange code for access token (error sending request)").unwrap().contains("Couldn't reach"));
        assert!(failed("Failed to parse redirect URI from HTTP request").unwrap().contains("second sign-in"));
        assert!(player_trouble(&NoPremium.into()).unwrap().contains("doesn't have Premium"));
        // Nothing technical in any of them.
        assert_eq!(player_trouble(&anyhow!("os error 5")).unwrap(), "Spotify's player didn't start. Try again.");
    }

    /// What the player before said can come in just as its account signs out.
    #[tokio::test]
    async fn an_account_that_signed_out_is_not_in_trouble() {
        let session = Session::new(SessionConfig::default(), None);
        session.set_user_attribute("type", "open");
        let state = Arc::new(StateMutex::new(AppState::new(AppConfig::default(), Vec::new())));
        let generation = state.lock().unwrap().playback_engine_generation;
        follow(session.premium(), slint::Weak::default(), Arc::clone(&state), generation).await;
        assert!(!state.lock().unwrap().no_premium);
        let token = TokenStore { access_token: "a".into(), refresh_token: "r".into(), expires_at_epoch: u64::MAX };
        state.lock().unwrap().token = Some(token);
        follow(session.premium(), slint::Weak::default(), Arc::clone(&state), generation).await;
        assert!(state.lock().unwrap().no_premium);
    }

    /// The next start finds the sign-in kept, and nothing brings the player back by itself.
    #[tokio::test]
    async fn no_player_is_started_unasked_without_premium() {
        let token = TokenStore { access_token: "a".into(), refresh_token: "r".into(), expires_at_epoch: u64::MAX };
        let config = AppConfig { token: Some(token.clone()), local_playback_token: Some(token), ..AppConfig::default() };
        let state = Arc::new(StateMutex::new(AppState::new(config, Vec::new())));
        state.lock().unwrap().no_premium = true;
        let error = start_local_playback(Arc::clone(&state), slint::Weak::default(), false).await.unwrap_err();
        assert!(error.is::<NoPremium>());
        assert!(state.lock().unwrap().playback_engine.is_none());
    }
}
