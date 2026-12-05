//! The hub at home: an always-on computer running `spotlight-hub` (in `hub/`), which keeps
//! the listening log of every Spotlight on the account. This computer sends its own log
//! there every so often and gets everyone's back, so "Your year" counts every device.
//!
//! Nothing here is needed to listen: with the hub out of reach the log stays on this
//! computer as always, and goes the next time the hub answers.

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::history::safe_account;
use crate::listening;

/// The hub this computer sends to.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HubLink {
    /// As in "http://192.168.1.20:4127".
    pub address: String,
    pub key: String,
    /// What the hub knows this computer's log by.
    pub device: String,
}

impl HubLink {
    /// The address as it's shown: without "http://" and the port.
    pub fn host(&self) -> String {
        let host = self.address.split("://").last().unwrap_or_default();
        host.rsplit_once(':').map_or(host, |(host, _)| host).to_string()
    }
}

/// The link a hub shows, "http://192.168.1.20:4127/#key", as its address and key.
pub fn split_link(link: &str) -> Option<(String, String)> {
    let (address, key) = link.trim().split_once('#')?;
    let address = address.trim().trim_end_matches('/');
    let key = key.trim();
    let fine = (address.starts_with("http://") || address.starts_with("https://")) && address.len() > 8 && !key.is_empty();
    fine.then(|| (address.to_string(), key.to_string()))
}

/// A name for this computer's log on the hub: its name among Spotify's devices, and a few
/// letters of its own so two computers called the same don't share a log.
pub fn device_for(name: &str) -> String {
    let name: String = name.chars().filter(|letter| letter.is_ascii_alphanumeric()).take(40).collect();
    let own = uuid::Uuid::new_v4().simple().to_string();
    format!("{}-{}", if name.is_empty() { "Spotlight" } else { &name }, &own[..6])
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("Spotlight/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default()
    })
}

/// Whether a hub is there and takes the key.
pub async fn hello(address: &str, key: &str) -> Result<()> {
    let answer = client().get(format!("{address}/hello")).bearer_auth(key).send().await.context("the hub didn't answer")?;
    if answer.status() == reqwest::StatusCode::UNAUTHORIZED {
        bail!("the hub doesn't take that key");
    }
    let said: serde_json::Value = answer.error_for_status()?.json().await.context("that isn't a Spotlight hub")?;
    if said.get("hub").and_then(|hub| hub.as_str()) != Some("spotlight") {
        bail!("that isn't a Spotlight hub");
    }
    Ok(())
}

/// Sends this computer's log and keeps every device's, which the hub answers with. Gives how
/// many plays the hub has in all.
pub async fn sync(link: &HubLink, account: &str) -> Result<usize> {
    let name = account.to_string();
    let own = tokio::task::spawn_blocking(move || listening::packed(&name)).await??;
    let answer = client()
        .post(format!("{}/listening/{}/{}", link.address, safe_account(account), link.device))
        .bearer_auth(&link.key)
        .body(own)
        .send()
        .await
        .context("the hub didn't answer")?;
    if answer.status() == reqwest::StatusCode::UNAUTHORIZED {
        bail!("the hub doesn't take the key any more");
    }
    let everyone = answer.error_for_status()?.bytes().await?;
    let name = account.to_string();
    tokio::task::spawn_blocking(move || listening::keep_hub_copy(&name, &everyone)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hubs_link_is_its_address_and_key() {
        assert_eq!(split_link(" http://192.168.1.20:4127/#abc123 \n"), Some(("http://192.168.1.20:4127".into(), "abc123".into())));
        assert_eq!(split_link("http://homeserver.local:4127#k"), Some(("http://homeserver.local:4127".into(), "k".into())));
        assert_eq!(split_link("192.168.1.20:4127/#abc"), None);
        assert_eq!(split_link("http://192.168.1.20:4127/"), None);
        assert_eq!(split_link("http://192.168.1.20:4127/#"), None);
        let link = HubLink { address: "http://192.168.1.20:4127".into(), ..Default::default() };
        assert_eq!(link.host(), "192.168.1.20");
    }

    #[test]
    fn this_computers_name_on_the_hub_is_safe_and_its_own() {
        let (one, two) = (device_for("Spotlight PC"), device_for("Spotlight PC"));
        assert!(one.starts_with("SpotlightPC-") && one.len() == "SpotlightPC-".len() + 6);
        assert_ne!(one, two);
        assert!(device_for("../…").starts_with("Spotlight-"));
    }
}
