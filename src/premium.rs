//! What Spotlight says and does about an account without Spotify Premium. Spotify lets other apps
//! play music only for Premium accounts, and only takes a developer app whose owner has Premium.
//! The player then stops, and the setup guide says why and what to do about it.

use super::*;

/// The player isn't there because the account has no Premium.
#[derive(Debug)]
pub struct NoPremium;

/// In the few words a note has room for. The setup guide says more.
pub const NO_PREMIUM: &str = "This Spotify account doesn't have Premium, so Spotlight can't play music";

/// Spotify refuses what the developer app asks for, because of who made it.
pub const OWNER_WITHOUT_PREMIUM: &str = "Spotify says the account this app was made with doesn't have Premium, and only takes apps from Premium accounts. Make one with a Premium account and paste its Client ID here. After upgrading, Spotify can take a few hours to notice.";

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
        if state.lock().unwrap().playback_engine_generation != engine_generation {
            return;
        }
        match has_premium {
            Some(true) => account_has_it(&ui_weak, &state),
            Some(false) => return account_has_none(&ui_weak, &state, true),
            None => {}
        }
        if premium.changed().await.is_err() {
            return;
        }
    }
}

fn account_has_it(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>) {
    if !std::mem::take(&mut state.lock().unwrap().no_premium) {
        return;
    }
    file_log("Premium: the account has it now");
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_no_premium(false);
        }
    });
}

/// Says so. The setup guide opens the first time. `stops_music` when the player may have been
/// given some already, which then waits in the player bar. Else whoever asked for it is told.
pub fn account_has_none(ui_weak: &slint::Weak<AppWindow>, state: &Arc<StateMutex<AppState>>, stops_music: bool) {
    let is_news = {
        let mut guard = state.lock().unwrap();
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
        ui.set_player_ready(player_ready);
        let trouble = result.as_ref().err().and_then(player_trouble);
        if let Err(error) = &result {
            write_log(&ui, &format!("Playing on this PC isn't set up: {error}"));
        }
        let Some(trouble) = trouble else {
            ui.set_connect_error("".into());
            ui.set_connect_stage("done".into());
            return;
        };
        ui.set_connect_error(trouble.clone().into());
        ui.set_connect_stage("player-failed".into());
        if result.is_err_and(|error| error.is::<NoPremium>()) {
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
        assert!(failed("Failed to bind server to 127.0.0.1:5544 (in use)").unwrap().contains("still waiting"));
        assert!(failed("Failed to exchange code for access token (error sending request)").unwrap().contains("Couldn't reach"));
        assert!(failed("Failed to parse redirect URI from HTTP request").unwrap().contains("second sign-in"));
        assert!(player_trouble(&NoPremium.into()).unwrap().contains("doesn't have Premium"));
        // Nothing technical in any of them.
        assert_eq!(player_trouble(&anyhow!("os error 5")).unwrap(), "Spotify's player didn't start. Try again.");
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
