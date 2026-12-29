//! Spotlight: which songs are put into Liked Songs and taken out, on any of the account's
//! devices, as Spotify tells them all over the player's own connection.

use crate::core::{
    Error, Session,
    dealer::protocol::{Message, PayloadValue},
};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::mpsc;

/// A song that was just put into Liked Songs, or taken out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heart {
    /// Its URI.
    pub song: String,
    /// Whether it is in Liked Songs now.
    pub liked: bool,
}

/// The hearts pressed from now on, wherever that is: also the ones pressed here. It isn't counted
/// among the requests Spotify's web service allows. Ends with the connection of `session`. To be
/// called from within a tokio runtime.
pub fn hearts(session: &Session) -> Result<mpsc::UnboundedReceiver<Heart>, Error> {
    let mut told = session.dealer().listen_for("hm://collection/collection/", read)?;
    let (tell, hearts) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(change) = told.next().await {
            match change {
                Ok(change) => {
                    for heart in change {
                        if tell.send(heart).is_err() {
                            return;
                        }
                    }
                }
                Err(why) => warn!("a change of Liked Songs couldn't be read: {why}"),
            }
        }
    });
    Ok(hearts)
}

fn read(message: Message) -> Result<Vec<Heart>, Error> {
    // The same news can come in other forms too, which have other addresses.
    if !message.uri.ends_with("/json") {
        return Ok(Vec::new());
    }
    let PayloadValue::Json(json) = message.payload else {
        return Err(Error::unavailable("it isn't in the form that is known"));
    };
    let change: Value = serde_json::from_str(&json)?;
    let items = change["items"].as_array().ok_or_else(|| Error::unavailable("it names no songs"))?;
    Ok(items.iter().filter_map(heart_of).collect())
}

/// `None` for what has no heart, as an album or an artist.
fn heart_of(item: &Value) -> Option<Heart> {
    let id = item["identifier"].as_str().filter(|id| !id.is_empty() && item["type"] == "track")?;
    Some(Heart { song: format!("spotify:track:{id}"), liked: item["removed"] != true })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(uri: &str, payload: PayloadValue) -> Result<Vec<Heart>, Error> {
        read(Message { headers: Default::default(), payload, uri: uri.into() })
    }

    fn told(json: &str) -> Result<Vec<Heart>, Error> {
        at("hm://collection/collection/someone/json", PayloadValue::Json(json.into()))
    }

    #[test]
    fn a_heart_pressed_elsewhere_is_heard() {
        let heart = |song: &str, liked| Heart { song: format!("spotify:track:{song}"), liked };
        assert_eq!(told(r#"{"items":[{"type":"track","unheard":false,"addedAt":1800000000,"removed":false,"identifier":"a"}]}"#).unwrap(), [heart("a", true)]);
        // Several at once, and an album saved, which has no heart.
        let mixed = r#"{"items":[{"type":"track","addedAt":0,"removed":true,"identifier":"a"},{"type":"album","removed":false,"identifier":"b"},{"type":"track","identifier":"c"}]}"#;
        assert_eq!(told(mixed).unwrap(), [heart("a", false), heart("c", true)]);
        assert_eq!(told(r#"{"items":[{"type":"track"},7]}"#).unwrap(), []);
        assert!(told("{}").is_err() && told("[1]").is_err());
        assert_eq!(at("hm://collection/collection/someone", PayloadValue::Raw(vec![1])).unwrap(), []);
    }
}
