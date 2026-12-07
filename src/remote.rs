//! Control from other apps: assistants such as Claude or Mia play, pause and choose music
//! here, over the home network. Off until it's switched on in Settings.
//!
//! Two doors, both behind the same key:
//! - `/mcp`, a Model Context Protocol server over plain HTTP (JSON answers, no streams), so an
//!   assistant that speaks MCP needs only the link.
//! - `/api/tool/<name>`, the same tools for anything else: send the arguments as JSON, get the
//!   answer as JSON.
//!
//! What the tools do is up to `main.rs`, which hands over a `Handler`.

use std::{future::Future, net::SocketAddr, pin::Pin, sync::{Arc, Mutex}};

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

/// Beside the home hub's 4127.
pub const PORT: u16 = 4128;

/// What an app asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    NowPlaying,
    /// Something to find and play: a song, artist, album or playlist, by name or link.
    /// `device`, when given, is where it plays, by its name as Spotify lists it.
    Play { query: String, kind: Kind, device: Option<String> },
    Control(Control),
    Volume { percent: Option<i32>, change: Option<i32> },
    Seek { seconds: f64 },
    Queue { query: String, next: bool },
    Search { query: String, kind: Kind },
    Devices,
    SwitchDevice { name: String },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Any,
    Song,
    Artist,
    Album,
    Playlist,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Control {
    Pause,
    Resume,
    PlayPause,
    Next(u32),
    Previous,
    Shuffle(bool),
    Repeat(&'static str),
    Like(bool),
}

pub type Answer = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
/// Carries out a request and says how it went, as JSON for the app.
pub type Handler = Arc<dyn Fn(Request) -> Answer + Send + Sync>;

/// A new key: 32 random bytes, as hex.
pub fn new_key() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// This computer's address on the home network, as other devices reach it. Nothing is sent:
/// connecting a UDP socket only picks the way out.
pub fn lan_address() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.168.0.1:9").ok()?;
    let address = socket.local_addr().ok()?.ip();
    (!address.is_unspecified() && !address.is_loopback()).then_some(address)
}

/// The link to give an app: where to find Spotlight and the key, in one piece.
pub fn link(key: &str) -> String {
    let host = lan_address().map_or_else(|| "127.0.0.1".to_string(), |address| address.to_string());
    format!("http://{host}:{PORT}/mcp?key={key}")
}

/// The server while it runs. Dropping the sender stops it.
static RUNNING: Mutex<Option<tokio::sync::oneshot::Sender<()>>> = Mutex::new(None);

/// Starts listening with `key`, or stops with `None`. Says why it couldn't start.
pub async fn serve(key: Option<String>, handler: Handler) -> Result<(), String> {
    serve_on(SocketAddr::from(([0, 0, 0, 0], PORT)), key, handler).await
}

async fn serve_on(address: SocketAddr, key: Option<String>, handler: Handler) -> Result<(), String> {
    stop();
    let Some(key) = key.filter(|key| !key.is_empty()) else { return Ok(()) };
    // A server just told to stop can hold the port for a moment, as with a new link.
    let mut tries = 0;
    let listener = loop {
        match tokio::net::TcpListener::bind(address).await {
            Ok(listener) => break listener,
            Err(_) if tries < 10 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            Err(error) => return Err(format!("port {} is taken ({error})", address.port())),
        }
    };
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    *RUNNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stop_tx);
    let shared = Arc::new(Shared { key, handler });
    let app = Router::new()
        .route("/mcp", post(mcp).get(no_stream).delete(no_stream))
        .route("/api/hello", get(hello))
        .route("/api/tool/:name", post(api_tool))
        .with_state(shared);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop_rx.await;
            })
            .await;
    });
    Ok(())
}

pub fn stop() {
    RUNNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
}

struct Shared {
    key: String,
    handler: Handler,
}

#[derive(Deserialize)]
struct KeyQuery {
    key: Option<String>,
}

/// The key, from `Authorization: Bearer` or the link's `?key=`.
fn allowed(shared: &Shared, headers: &HeaderMap, query: &KeyQuery) -> bool {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim);
    let given = bearer.or(query.key.as_deref()).unwrap_or_default();
    same(given.as_bytes(), shared.key.as_bytes())
}

/// Compares without stopping at the first difference, so timing says nothing of the key.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn refused() -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Spotlight needs its key. Copy the link again from Settings." }))).into_response()
}

async fn no_stream() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn hello(State(shared): State<Arc<Shared>>, headers: HeaderMap, Query(query): Query<KeyQuery>) -> Response {
    if !allowed(&shared, &headers, &query) {
        return refused();
    }
    Json(json!({ "app": "Spotlight", "version": env!("CARGO_PKG_VERSION") })).into_response()
}

async fn api_tool(
    State(shared): State<Arc<Shared>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(query): Query<KeyQuery>,
    body: Bytes,
) -> Response {
    if !allowed(&shared, &headers, &query) {
        return refused();
    }
    let arguments = if body.is_empty() { json!({}) } else { serde_json::from_slice(&body).unwrap_or(Value::Null) };
    let request = match request_for(&name, &arguments) {
        Ok(request) => request,
        Err(error) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
    };
    match (shared.handler)(request).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": error }))).into_response(),
    }
}

/// The protocol versions this answers to, newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Spotlight is a Spotify player on the user's computer. Use play for any \
request to hear something (\"play NF\", \"put on my gym playlist\", \"play Let You Down\"): pass the \
words as query, and type when the user said which kind. Use control for pause, resume, skip and \
the like, and now_playing to say what's on. Keep \"my\" in the query when the user says it (\"my nf \
playlist\"): it means one of their own playlists, and when none has that name, play answers with \
choices instead of playing: offer them and play the one picked by its uri. Answer the user \
briefly; music starts a moment later.";

async fn mcp(State(shared): State<Arc<Shared>>, headers: HeaderMap, Query(query): Query<KeyQuery>, body: Bytes) -> Response {
    if !allowed(&shared, &headers, &query) {
        return refused();
    }
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return Json(rpc_error(Value::Null, -32700, "That isn't JSON.")).into_response();
    };
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // An answer or a batch: nothing here asks the client anything.
        return StatusCode::ACCEPTED.into_response();
    };
    let Some(id) = message.get("id").cloned() else {
        // A notification, such as `notifications/initialized`.
        return StatusCode::ACCEPTED.into_response();
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let answer = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
            let version = PROTOCOL_VERSIONS.iter().find(|version| **version == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
            rpc_result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "spotlight", "title": "Spotlight", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({ "tools": tools() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
            let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let (text, failed) = match request_for(name, &arguments) {
                Err(error) => (error, true),
                Ok(request) => match (shared.handler)(request).await {
                    Ok(answer) => (serde_json::to_string_pretty(&answer).unwrap_or_default(), false),
                    Err(error) => (error, true),
                },
            };
            rpc_result(id, json!({ "content": [{ "type": "text", "text": text }], "isError": failed }))
        }
        _ => rpc_error(id, -32601, "Spotlight doesn't know that method."),
    };
    ([(header::CONTENT_TYPE, "application/json")], answer.to_string()).into_response()
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn kind_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["any", "song", "artist", "album", "playlist"],
        "description": "What kind of thing the query names, when the user said. \"any\" lets Spotlight decide: an artist whose name matches exactly, one of the user's own playlists, otherwise the best matching song.",
    })
}

/// The tools, as MCP lists them.
pub fn tools() -> Value {
    json!([
        {
            "name": "now_playing",
            "title": "What's playing",
            "description": "The song playing or paused in Spotlight, where it plays, how far in, the volume, shuffle and repeat, and the next few songs.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "play",
            "title": "Play something",
            "description": "Finds and plays a song, an artist's songs, an album or a playlist (the user's own playlists and Liked Songs included), here or on another device. Replaces what's playing. For \"my … playlist\" with no playlist of that name, nothing plays: the answer lists `choices` (playlists named like it, or holding the most songs by an artist of that name) to offer the user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "What to play, as the user said it (\"nf\", \"let you down nf\", \"my gym playlist\", \"liked songs\"), or a Spotify link or URI." },
                    "type": kind_schema(),
                    "device": { "type": "string", "description": "Where to play it: a device's name as devices lists it (\"iPhone\", \"kitchen speaker\", \"this computer\"). Leave it out to play where the music is now; when nothing plays anywhere the answer has `ask_device` and the `devices` to offer the user." },
                },
                "required": ["query"],
            },
        },
        {
            "name": "control",
            "title": "Control playback",
            "description": "Pause, resume, skip, go back, shuffle, repeat, or like the song playing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["pause", "resume", "play_pause", "next", "previous", "shuffle_on", "shuffle_off", "repeat_off", "repeat_list", "repeat_song", "like", "unlike"],
                    },
                    "count": { "type": "integer", "minimum": 1, "maximum": 10, "description": "For next: how many songs to skip." },
                },
                "required": ["action"],
            },
        },
        {
            "name": "set_volume",
            "title": "Set the volume",
            "description": "Sets Spotlight's volume to a percent, or turns it up or down by some points.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "percent": { "type": "integer", "minimum": 0, "maximum": 100 },
                    "change": { "type": "integer", "minimum": -100, "maximum": 100, "description": "Points to add, or take away when negative. 10 is a fair step." },
                },
            },
        },
        {
            "name": "seek",
            "title": "Jump in the song",
            "description": "Jumps to a point in the song playing.",
            "inputSchema": {
                "type": "object",
                "properties": { "seconds": { "type": "number", "minimum": 0, "description": "From the start of the song." } },
                "required": ["seconds"],
            },
        },
        {
            "name": "add_to_queue",
            "title": "Add a song to the queue",
            "description": "Finds a song and adds it to the end of what's coming up, or plays it next.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "The song, with its artist if known, or a Spotify link." },
                    "next": { "type": "boolean", "description": "Play it right after this song instead of at the end. Only while Spotlight itself plays." },
                },
                "required": ["query"],
            },
        },
        {
            "name": "search",
            "title": "Search Spotify",
            "description": "Looks up songs, artists, albums and playlists without playing anything. Each has a uri to pass to play.",
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string" }, "type": kind_schema() },
                "required": ["query"],
            },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "devices",
            "title": "List devices",
            "description": "The speakers, phones and computers Spotify can play on, and which one plays now.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "switch_device",
            "title": "Move the music",
            "description": "Moves playback to another device, by its name as devices lists it (or \"this computer\").",
            "inputSchema": {
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"],
            },
        },
    ])
}

fn text(arguments: &Value, field: &str) -> Result<String, String> {
    arguments
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{field} is missing."))
}

fn kind(arguments: &Value) -> Result<Kind, String> {
    Ok(match arguments.get("type").and_then(Value::as_str).unwrap_or("any") {
        "any" | "" => Kind::Any,
        "song" | "track" => Kind::Song,
        "artist" => Kind::Artist,
        "album" => Kind::Album,
        "playlist" => Kind::Playlist,
        other => return Err(format!("type can't be \"{other}\": use any, song, artist, album or playlist.")),
    })
}

/// Reads a tool call. Bad arguments are said plainly, for the assistant to fix.
pub fn request_for(name: &str, arguments: &Value) -> Result<Request, String> {
    let number = |field: &str| arguments.get(field).and_then(Value::as_f64);
    Ok(match name {
        "now_playing" => Request::NowPlaying,
        "play" => Request::Play { query: text(arguments, "query")?, kind: kind(arguments)?, device: text(arguments, "device").ok() },
        "search" => Request::Search { query: text(arguments, "query")?, kind: kind(arguments)? },
        "add_to_queue" => Request::Queue {
            query: text(arguments, "query")?,
            next: arguments.get("next").and_then(Value::as_bool).unwrap_or(false),
        },
        "control" => {
            let count = number("count").unwrap_or(1.0).clamp(1.0, 10.0) as u32;
            Request::Control(match text(arguments, "action")?.as_str() {
                "pause" => Control::Pause,
                "resume" | "play" => Control::Resume,
                "play_pause" => Control::PlayPause,
                "next" | "skip" => Control::Next(count),
                "previous" | "back" => Control::Previous,
                "shuffle_on" => Control::Shuffle(true),
                "shuffle_off" => Control::Shuffle(false),
                "repeat_off" => Control::Repeat("off"),
                "repeat_list" => Control::Repeat("context"),
                "repeat_song" => Control::Repeat("track"),
                "like" => Control::Like(true),
                "unlike" => Control::Like(false),
                other => return Err(format!("Spotlight can't \"{other}\".")),
            })
        }
        "set_volume" => {
            let percent = number("percent").map(|value| value.round().clamp(0.0, 100.0) as i32);
            let change = number("change").map(|value| value.round().clamp(-100.0, 100.0) as i32);
            if percent.is_none() && change.is_none() {
                return Err("Give percent or change.".into());
            }
            Request::Volume { percent, change }
        }
        "seek" => Request::Seek { seconds: number("seconds").ok_or("seconds is missing.")?.max(0.0) },
        "devices" => Request::Devices,
        "switch_device" => Request::SwitchDevice { name: text(arguments, "name")? },
        _ => return Err(format!("Spotlight has no tool called \"{name}\".")),
    })
}

/// A Spotify link or URI as `(kind, id)`: `spotify:artist:…` or `https://open.spotify.com/artist/…?si=…`.
pub fn spotify_link(text: &str) -> Option<(&str, &str)> {
    let text = text.trim();
    let (kind, rest) = if let Some(rest) = text.strip_prefix("spotify:") {
        rest.split_once(':')?
    } else {
        let path = text.split_once("open.spotify.com/")?.1;
        // Links can carry a language first, as in `/intl-de/track/…`.
        let path = path.strip_prefix("intl-").map_or(path, |rest| rest.split_once('/').map_or(rest, |(_, path)| path));
        path.split_once('/')?
    };
    let id = rest.split(['?', '/', '#']).next()?;
    let known = matches!(kind, "track" | "artist" | "album" | "playlist");
    (known && id.len() == 22 && id.chars().all(|c| c.is_ascii_alphanumeric())).then_some((kind, id))
}

/// Words as compared: small letters, no punctuation, single spaces. "N.F." and "nf" match.
/// Which of `names` (devices as Spotify lists them) a request means: "this computer" and the
/// like mean `own_name`, then a name said in full, then one that holds the words or is held
/// in them ("iphone" for "Sean's iPhone").
pub fn device_named(names: &[String], own_name: &str, wanted: &str) -> Option<usize> {
    let wanted = plain(wanted);
    // "my phone", "the kitchen speaker": the name is what follows.
    let wanted = wanted.strip_prefix("my ").or_else(|| wanted.strip_prefix("the ")).unwrap_or(&wanted).to_string();
    if matches!(wanted.as_str(), "this computer" | "here" | "this pc" | "computer" | "pc" | "spotlight") {
        return names.iter().position(|known| known == own_name);
    }
    if wanted.is_empty() {
        return None;
    }
    names.iter().position(|known| plain(known) == wanted).or_else(|| {
        names.iter().position(|known| {
            let known = plain(known);
            !known.is_empty() && (known.contains(&wanted) || wanted.contains(&known))
        })
    })
}

pub fn plain(text: &str) -> String {
    let kept: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else if c == '.' || c == '\'' || c == '’' { '\0' } else { ' ' })
        .filter(|c| *c != '\0')
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether a request names the Liked Songs list.
pub fn means_liked_songs(query: &str) -> bool {
    let words = plain(query);
    let words = words.strip_prefix("my ").unwrap_or(&words);
    matches!(words, "liked songs" | "liked" | "likes" | "liked music" | "saved songs" | "favourites" | "favorites" | "liked songs playlist")
}

/// A playlist name from a request: "my gym playlist" is looked for as "gym".
pub fn playlist_words(query: &str) -> String {
    let words = plain(query);
    let words = words.strip_prefix("my ").unwrap_or(&words);
    let words = words.strip_prefix("the ").unwrap_or(words);
    words.strip_suffix(" playlist").unwrap_or(words).to_string()
}

/// Whether a request asks for one of the user's own lists: "my nf playlist".
pub fn says_mine(query: &str) -> bool {
    plain(query).starts_with("my ")
}

/// Whether a request says it wants a playlist: "the nf playlist", "my playlists with nf".
pub fn says_playlist(query: &str) -> bool {
    plain(query).split(' ').any(|word| word == "playlist" || word == "playlists")
}

/// Whether a playlist's name holds the words asked for as whole words: "NF mix" and "best of
/// nf" are near "nf", "Infinity" isn't.
pub fn name_is_near(name: &str, wanted: &str) -> bool {
    !wanted.is_empty() && format!(" {} ", plain(name)).contains(&format!(" {wanted} "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_playlists_are_asked_for_by_whole_words() {
        assert!(says_mine("My NF playlist"));
        assert!(!says_mine("nf playlist"));
        assert!(says_playlist("the NF playlist"));
        assert!(!says_playlist("Playlistic"));
        assert_eq!(playlist_words("my nf playlist"), "nf");
        assert!(name_is_near("NF mix", "nf"));
        assert!(name_is_near("Best of N.F.", "nf"));
        assert!(!name_is_near("Infinity", "nf"));
        assert!(!name_is_near("Conference calls", "nf"));
    }

    #[test]
    fn devices_are_found_by_the_name_said() {
        let names: Vec<String> = ["Spotlight Mia", "Sean's iPhone", "Kitchen", "Spotlight PC"].map(String::from).to_vec();
        assert_eq!(device_named(&names, "Spotlight Mia", "this computer"), Some(0));
        assert_eq!(device_named(&names, "Spotlight Mia", "iphone"), Some(1));
        assert_eq!(device_named(&names, "Spotlight Mia", "my iPhone"), Some(1));
        assert_eq!(device_named(&names, "Spotlight Mia", "kitchen"), Some(2));
        assert_eq!(device_named(&names, "Spotlight Mia", "Spotlight PC"), Some(3));
        assert_eq!(device_named(&names, "Spotlight Mia", "bedroom"), None);
        assert_eq!(device_named(&names, "Spotlight Mia", "   "), None);
        let asked = request_for("play", &serde_json::json!({ "query": "nf", "device": "iPhone" })).unwrap();
        assert_eq!(asked, Request::Play { query: "nf".into(), kind: Kind::Any, device: Some("iPhone".into()) });
    }

    #[test]
    fn links_and_uris_are_read() {
        assert_eq!(spotify_link("spotify:artist:6fOMl44jA4Sp5b9PpYCkzz"), Some(("artist", "6fOMl44jA4Sp5b9PpYCkzz")));
        assert_eq!(
            spotify_link("https://open.spotify.com/track/7vS3Y0IKjde7Xg85LWIEdP?si=abc"),
            Some(("track", "7vS3Y0IKjde7Xg85LWIEdP"))
        );
        assert_eq!(
            spotify_link("https://open.spotify.com/intl-de/album/2Mp9x1ZEbkfuqvQqbsHnGE"),
            Some(("album", "2Mp9x1ZEbkfuqvQqbsHnGE"))
        );
        assert_eq!(spotify_link("nf"), None);
        assert_eq!(spotify_link("spotify:show:6fOMl44jA4Sp5b9PpYCkzz"), None);
    }

    #[test]
    fn names_compare_plainly() {
        assert_eq!(plain("N.F."), "nf");
        assert_eq!(plain("  Let You   Down! "), "let you down");
        assert_eq!(plain("Don't"), "dont");
        assert!(means_liked_songs("my Liked Songs"));
        assert!(!means_liked_songs("liked by you"));
        assert_eq!(playlist_words("my Gym playlist"), "gym");
    }

    #[test]
    fn tool_calls_are_read() {
        assert_eq!(
            request_for("play", &json!({ "query": "nf", "type": "artist" })),
            Ok(Request::Play { query: "nf".into(), kind: Kind::Artist, device: None })
        );
        assert_eq!(request_for("play", &json!({ "query": " " })), Err("query is missing.".into()));
        assert_eq!(request_for("control", &json!({ "action": "next", "count": 3 })), Ok(Request::Control(Control::Next(3))));
        assert_eq!(
            request_for("set_volume", &json!({ "change": -10 })),
            Ok(Request::Volume { percent: None, change: Some(-10) })
        );
        assert!(request_for("set_volume", &json!({})).is_err());
        assert!(request_for("format_disk", &json!({})).is_err());
        // Every listed tool can be called.
        for tool in tools().as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let arguments = json!({ "query": "x", "action": "pause", "percent": 5, "seconds": 1, "name": "x" });
            assert!(request_for(name, &arguments).is_ok(), "{name}");
        }
    }

    /// The real server, on this computer only, with a handler that says what it was asked.
    #[tokio::test]
    async fn speaks_mcp_and_wants_the_key() {
        let handler: Handler = Arc::new(|request| Box::pin(async move { Ok(json!({ "asked": format!("{request:?}") })) }));
        serve_on(SocketAddr::from(([127, 0, 0, 1], 41289)), Some("k3y".into()), handler).await.unwrap();
        let http = reqwest::Client::new();
        let rpc = |body: Value, key: &'static str| {
            let http = http.clone();
            async move {
                http.post(format!("http://127.0.0.1:41289/mcp?key={key}")).json(&body).send().await.unwrap()
            }
        };

        let refused = rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }), "nope").await;
        assert_eq!(refused.status(), 401);

        let hello = rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } }), "k3y").await;
        let hello: Value = hello.json().await.unwrap();
        assert_eq!(hello["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(hello["result"]["serverInfo"]["name"], "spotlight");

        let noted = rpc(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), "k3y").await;
        assert_eq!(noted.status(), 202);

        let listed: Value = rpc(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }), "k3y").await.json().await.unwrap();
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), tools().as_array().unwrap().len());

        let call = json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "play", "arguments": { "query": "nf", "type": "artist" } } });
        let called: Value = rpc(call, "k3y").await.json().await.unwrap();
        assert_eq!(called["id"], 3);
        assert_eq!(called["result"]["isError"], false);
        assert!(called["result"]["content"][0]["text"].as_str().unwrap().contains("Play { query: \\\"nf\\\", kind: Artist, device: None }"));

        let wrong = json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "play", "arguments": {} } });
        let wrong: Value = rpc(wrong, "k3y").await.json().await.unwrap();
        assert_eq!(wrong["result"]["isError"], true);

        // The plain door, with the key as a header.
        let plain: Value = http
            .post("http://127.0.0.1:41289/api/tool/control")
            .bearer_auth("k3y")
            .json(&json!({ "action": "pause" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(plain["asked"], "Control(Pause)");
        stop();
    }

    #[test]
    fn keys_compare_fully() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"abcd"));
        assert_eq!(new_key().len(), 64);
    }
}
