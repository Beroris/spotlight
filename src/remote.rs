//! Control from other apps: assistants such as Claude or Mia play, pause and choose music
//! here, over the home network. Off until it's switched on in Settings. A device with an address
//! out on the internet gets no answer, but any network Spotlight's computer joins can reach it.
//!
//! Three doors, all behind the same key:
//! - `/mcp`, a Model Context Protocol server over plain HTTP (JSON answers, no streams), so an
//!   assistant that speaks MCP needs only the link.
//! - `/api/tool/<name>`, the same tools for anything else: send the arguments as JSON, get the
//!   answer as JSON.
//! - `/api/changes`, for an app that shows what's playing: it answers once something changes.
//!
//! What the tools do is up to `main.rs`, which hands over a `Handler`.

use std::{future::Future, net::{IpAddr, SocketAddr}, pin::Pin, sync::{Arc, LazyLock, Mutex}, time::{Duration, Instant, SystemTime}};

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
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
    Playlists,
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

/// Goes up each time the server is started or stopped, so one still waiting for the port when it's
/// switched off or given a new link doesn't start after all.
static TURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

async fn serve_on(address: SocketAddr, key: Option<String>, handler: Handler) -> Result<(), String> {
    let turn = stop_for_next();
    let still_wanted = || TURN.load(std::sync::atomic::Ordering::SeqCst) == turn;
    let Some(key) = key.filter(|key| !key.is_empty()) else { return Ok(()) };
    // A server just told to stop can hold the port for a moment, as with a new link.
    let mut tries = 0;
    let listener = loop {
        match tokio::net::TcpListener::bind(address).await {
            Ok(listener) => break listener,
            Err(_) if tries < 10 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
                if !still_wanted() {
                    return Ok(());
                }
            }
            Err(error) => return Err(format!("port {} is taken ({error})", address.port())),
        }
    };
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let mut running = RUNNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !still_wanted() {
            return Ok(());
        }
        *running = Some(stop_tx);
    }
    let shared = Arc::new(Shared { key, handler, turn });
    let app = Router::new()
        .route("/mcp", post(mcp).get(no_stream).delete(no_stream))
        .route("/api/hello", get(hello))
        .route("/api/tool/:name", post(api_tool))
        .route("/api/changes", get(api_changes))
        .with_state(shared)
        // Around everything else, so that nothing they send is read.
        .layer(middleware::from_fn(only_nearby));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                let _ = stop_rx.await;
            })
            .await;
    });
    Ok(())
}

#[cfg(test)]
fn stop() {
    stop_for_next();
}

/// Stops the server, and gives the number the next one goes by.
fn stop_for_next() -> u64 {
    let mut running = RUNNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    running.take();
    TURN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

struct Shared {
    key: String,
    handler: Handler,
    /// `TURN` as this server was started.
    turn: u64,
}

#[derive(Deserialize)]
struct KeyQuery {
    key: Option<String>,
}

async fn only_nearby(ConnectInfo(from): ConnectInfo<SocketAddr>, request: axum::extract::Request, next: Next) -> Response {
    // Some offices and universities give computers addresses from the internet. One of those still
    // answers itself.
    if !is_nearby(from.ip()) && lan_address() != Some(from.ip()) {
        return (StatusCode::FORBIDDEN, "Spotlight only answers private addresses.").into_response();
    }
    next.run(request).await
}

/// Whether an address is one that networks give out themselves, at home or in a VPN, and not one
/// on the internet, as when a router passes the port on.
fn is_nearby(address: IpAddr) -> bool {
    match address.to_canonical() {
        // 100.64.0.0/10 is what Tailscale gives a person's own devices.
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local() || (v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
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

#[derive(Deserialize)]
struct SinceQuery {
    since: Option<String>,
    wait: Option<f64>,
}

/// The longest an app can ask to be kept waiting.
const LONGEST_WAIT: f64 = 25.0;

/// What's playing, once it's no longer as it was at `since`, or when the time is up. It's looked
/// at a few times a second, and only while an app waits: nothing is asked of Spotify for it.
async fn api_changes(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    Query(query): Query<KeyQuery>,
    Query(asked): Query<SinceQuery>,
) -> Response {
    if !allowed(&shared, &headers, &query) {
        return refused();
    }
    let until = Instant::now() + Duration::from_secs_f64(asked.wait.filter(|wait| wait.is_finite()).unwrap_or(LONGEST_WAIT).clamp(0.0, LONGEST_WAIT));
    loop {
        match (shared.handler)(Request::NowPlaying).await {
            Ok(answer) if asked.since == Some(answer["rev"].to_string()) && Instant::now() < until => {}
            Ok(answer) => return Json(answer).into_response(),
            Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": error }))).into_response(),
        }
        tokio::time::sleep(LOOK_EVERY.min(until.saturating_duration_since(Instant::now()))).await;
        // Switched off or given a new link meanwhile: this key no longer counts.
        if TURN.load(std::sync::atomic::Ordering::SeqCst) != shared.turn {
            return refused();
        }
    }
}

const LOOK_EVERY: Duration = Duration::from_millis(250);

/// Tells whether what's playing is still as it was when it was last looked at.
struct Watched {
    /// Goes up with every change. It begins at the time Spotlight started, so that one an app
    /// kept from before never matches.
    rev: u64,
    seen: Option<Value>,
    /// Where the song was, and when that was.
    at: Option<(Instant, i32)>,
    refused: Option<Refused>,
}

/// A press Spotify turned down, in the words the window shows.
struct Refused {
    text: String,
    at_ms: u64,
    since: Instant,
}

/// How far the song may be from where it should have got to by now. Spotify's word on it is up
/// to a second off, and following it isn't a jump.
const A_JUMP_MS: i64 = 1_500;

/// How long a refusal is told, so an app that was between two requests doesn't miss it.
const REFUSAL_TOLD_FOR: Duration = Duration::from_secs(30);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

impl Watched {
    fn new() -> Self {
        Self { rev: now_ms(), seen: None, at: None, refused: None }
    }

    /// `answer` with `rev`, and with a press that was just refused. `devices` counts as well,
    /// though it isn't in the answer.
    fn look(&mut self, mut answer: Value, devices: Value, now: Instant) -> Value {
        let position = answer["position_ms"].as_i64().unwrap_or_default() as i32;
        let mut seen = answer.clone();
        for moving in ["position", "position_ms"] {
            seen.as_object_mut().map(|seen| seen.remove(moving));
        }
        seen["devices"] = devices;
        let jumped = self.at.is_some_and(|(at, was)| {
            // The time of a song that may be over by now stands still.
            let passed = if answer["playing"] == true && answer["up_to_date"] != false { now.saturating_duration_since(at).as_millis() as i64 } else { 0 };
            let mut expected = i64::from(was) + passed;
            if let Some(length) = answer["length_ms"].as_i64().filter(|length| *length > 0) {
                expected = expected.min(length);
            }
            (i64::from(position) - expected).abs() > A_JUMP_MS
        });
        if jumped || self.seen.as_ref() != Some(&seen) {
            self.rev += 1;
            self.seen = Some(seen);
        }
        self.at = Some((now, position));
        answer["rev"] = json!(self.rev);
        if let Some(refused) = self.refused.as_ref().filter(|refused| now.saturating_duration_since(refused.since) < REFUSAL_TOLD_FOR) {
            answer["refused"] = json!({ "text": refused.text, "at_ms": refused.at_ms });
        }
        answer
    }

    fn refuse(&mut self, text: &str, now: Instant) {
        self.rev += 1;
        self.refused = Some(Refused { text: text.into(), at_ms: now_ms(), since: now });
    }
}

static WATCHED: LazyLock<Mutex<Watched>> = LazyLock::new(|| Mutex::new(Watched::new()));

fn watched() -> std::sync::MutexGuard<'static, Watched> {
    WATCHED.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `answer`, which says what's playing, with the `rev` it goes by and any press just refused.
pub fn with_rev(answer: Value, devices: Value) -> Value {
    watched().look(answer, devices, Instant::now())
}

/// Something pressed was turned down, and the window says so with `text`.
pub fn press_refused(text: &str) {
    watched().refuse(text, Instant::now());
}

/// An answer without what only an app with a window of its own needs. An assistant reads all
/// of it each time.
fn for_an_assistant(mut answer: Value) -> Value {
    fn trim(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.retain(|name, value| {
                    let of_no_use = matches!(name.as_str(), "rev" | "cover" | "position_ms" | "length_ms") || name == "next" && value.is_array();
                    // Only worth a word when it isn't.
                    !of_no_use && !(name == "up_to_date" && *value == true)
                });
                fields.values_mut().for_each(trim);
            }
            Value::Array(items) => items.iter_mut().for_each(trim),
            _ => {}
        }
    }
    trim(&mut answer);
    answer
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
                    Ok(answer) => (serde_json::to_string_pretty(&for_an_assistant(answer)).unwrap_or_default(), false),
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
        {
            "name": "playlists",
            "title": "List the user's playlists",
            "description": "Liked Songs and the playlists in the user's library, with how many songs each has. Each has a uri to pass to play.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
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
        "playlists" => Request::Playlists,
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
/// in them ("iphone" for "Alex's iPhone").
pub fn device_named(names: &[String], own_name: &str, wanted: &str) -> Option<usize> {
    let wanted = plain(wanted);
    // "my phone", "the kitchen speaker": the name is what follows.
    let wanted = wanted.strip_prefix("my ").or_else(|| wanted.strip_prefix("the ")).unwrap_or(&wanted).to_string();
    if means_this_computer(&wanted) {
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

/// Whether a device is asked for as the computer Spotlight runs on, rather than by its name.
pub fn means_this_computer(wanted: &str) -> bool {
    let wanted = plain(wanted);
    let wanted = wanted.strip_prefix("my ").or_else(|| wanted.strip_prefix("the ")).unwrap_or(&wanted);
    matches!(wanted, "this computer" | "here" | "this pc" | "computer" | "pc" | "spotlight")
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
        let names: Vec<String> = ["Spotlight Laptop", "Alex's iPhone", "Kitchen", "Spotlight PC"].map(String::from).to_vec();
        assert_eq!(device_named(&names, "Spotlight Laptop", "this computer"), Some(0));
        assert_eq!(device_named(&names, "Spotlight Laptop", "iphone"), Some(1));
        assert_eq!(device_named(&names, "Spotlight Laptop", "my iPhone"), Some(1));
        assert_eq!(device_named(&names, "Spotlight Laptop", "kitchen"), Some(2));
        assert_eq!(device_named(&names, "Spotlight Laptop", "Spotlight PC"), Some(3));
        assert_eq!(device_named(&names, "Spotlight Laptop", "bedroom"), None);
        assert_eq!(device_named(&names, "Spotlight Laptop", "   "), None);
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

    fn playing(position_ms: i32) -> Value {
        json!({ "song": "Let You Down", "playing": true, "position": "0:01", "position_ms": position_ms, "length_ms": 200_000, "next": [] })
    }

    #[test]
    fn time_passing_is_no_change_and_a_jump_is() {
        let mut watched = Watched::new();
        let start = Instant::now();
        let after = |ms: u64| start + Duration::from_millis(ms);
        let mut look = |answer: Value, ms: u64| watched.look(answer, json!([]), after(ms))["rev"].as_u64().unwrap();
        let first = look(playing(1_000), 0);
        assert!(first > 1_600_000_000_000, "one from before a restart can't come again");
        assert_eq!(look(playing(1_250), 250), first);
        // Spotify's word on it was a little off.
        assert_eq!(look(playing(2_100), 500), first);
        // Nobody asked for a minute.
        assert_eq!(look(playing(61_000), 60_000), first);
        let jumped = look(playing(90_000), 60_250);
        assert_eq!(jumped, first + 1);
        assert_eq!(look(playing(90_250), 60_500), jumped);
        // At its end it stays there until the next song is told.
        assert_eq!(look(playing(200_000), 60_500 + 115_000), jumped);
        assert_eq!(look(playing(0), 60_500 + 115_250), jumped + 1, "on repeat it begins again");
    }

    #[test]
    fn a_song_that_may_be_over_changes_once() {
        let mut watched = Watched::new();
        let start = Instant::now();
        let mut look = |answer: Value, after_ms: u64| watched.look(answer, json!([]), start + Duration::from_millis(after_ms))["rev"].as_u64().unwrap();
        let old = |position_ms| {
            let mut answer = playing(position_ms);
            answer["up_to_date"] = json!(false);
            answer
        };
        let first = look(playing(0), 0);
        assert_eq!(look(old(50_000), 50_000), first + 1);
        // Its time stands still, which is no jump, however often it's asked about.
        assert_eq!(look(old(50_000), 80_000), first + 1);
        assert_eq!(look(old(50_000), 200_000), first + 1);
    }

    #[test]
    fn anything_shown_and_the_devices_count_as_a_change() {
        let mut watched = Watched::new();
        let now = Instant::now();
        let mut look = |answer: Value, devices: Value| watched.look(answer, devices, now)["rev"].as_u64().unwrap();
        let first = look(playing(0), json!(["PC"]));
        assert_eq!(look(playing(0), json!(["PC"])), first);
        assert_eq!(look(playing(0), json!(["PC", "iPhone"])), first + 1);
        for (nth, (field, value)) in [("playing", json!(false)), ("volume", json!(40)), ("liked", json!(true)), ("next", json!([{ "uri": "x" }]))].into_iter().enumerate() {
            let mut answer = playing(0);
            answer[field] = value;
            assert_eq!(look(answer, json!(["PC", "iPhone"])), first + 2 + nth as u64, "{field}");
        }
    }

    #[test]
    fn a_refused_press_is_told_for_a_while() {
        let mut watched = Watched::new();
        let now = Instant::now();
        let first = watched.look(playing(0), json!([]), now);
        assert!(first.get("refused").is_none());
        watched.refuse("The device didn't answer", now);
        let told = watched.look(playing(0), json!([]), now);
        assert_eq!(told["refused"]["text"], "The device didn't answer");
        assert!(told["refused"]["at_ms"].as_u64().is_some());
        assert_ne!(told["rev"], first["rev"]);
        let later = watched.look(playing(40_000), json!([]), now + Duration::from_secs(40));
        assert!(later.get("refused").is_none());
        assert_eq!(later["rev"], told["rev"], "its passing is no change");
    }

    #[test]
    fn an_assistant_gets_the_short_answer() {
        let now = json!({ "song": "a", "rev": 5, "position": "0:01", "position_ms": 1, "length_ms": 2, "cover": null, "next": [{ "song": "b" }], "next_up": ["b"] });
        let short = json!({ "song": "a", "position": "0:01", "next_up": ["b"] });
        assert_eq!(for_an_assistant(now.clone()), short);
        assert_eq!(for_an_assistant(json!({ "done": "Went back", "now": now })), json!({ "done": "Went back", "now": short }));
        assert_eq!(for_an_assistant(json!({ "queued": "a", "next": true })), json!({ "queued": "a", "next": true }));
        assert_eq!(for_an_assistant(json!({ "song": "a", "up_to_date": true })), json!({ "song": "a" }));
        assert_eq!(for_an_assistant(json!({ "song": "a", "up_to_date": false })), json!({ "song": "a", "up_to_date": false }));
    }

    /// There is one server, so the tests that run it take turns.
    static TURNS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn answers_private_addresses_only() {
        for near in ["127.0.0.1", "192.168.1.20", "10.0.0.5", "172.16.4.4", "169.254.1.1", "100.100.1.2", "::1", "fe80::1", "fd00::5", "::ffff:192.168.1.20"] {
            assert!(is_nearby(near.parse().unwrap()), "{near}");
        }
        for far in ["8.8.8.8", "172.32.0.1", "100.128.0.1", "100.63.0.1", "2001:4860::8888", "::ffff:8.8.8.8"] {
            assert!(!is_nearby(far.parse().unwrap()), "{far}");
        }
    }

    /// The real server, on this computer only, with a handler that says what it was asked.
    #[tokio::test]
    async fn speaks_mcp_and_wants_the_key() {
        let _turn = TURNS.lock().await;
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

    #[tokio::test]
    async fn an_app_can_wait_for_a_change() {
        let _turn = TURNS.lock().await;
        let rev = Arc::new(std::sync::atomic::AtomicU64::new(7));
        let shown = Arc::clone(&rev);
        let handler: Handler = Arc::new(move |request| {
            assert_eq!(request, Request::NowPlaying);
            let rev = shown.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { Ok(json!({ "rev": rev })) })
        });
        serve_on(SocketAddr::from(([127, 0, 0, 1], 41291)), Some("k3y".into()), handler).await.unwrap();
        let http = reqwest::Client::new();
        let ask = |query: &'static str| http.get(format!("http://127.0.0.1:41291/api/changes?{query}")).send();
        let rev_in = |answer: reqwest::Response| async { answer.json::<Value>().await.unwrap()["rev"].as_u64() };

        assert_eq!(ask("key=nope").await.unwrap().status(), 401);
        // Without a `rev`, or with another one, there's nothing to wait for.
        let began = Instant::now();
        for query in ["key=k3y", "key=k3y&since=6&wait=20", "key=k3y&since=nonsense&wait=20"] {
            assert_eq!(rev_in(ask(query).await.unwrap()).await, Some(7));
        }
        assert!(began.elapsed() < Duration::from_secs(5));
        // Nothing changes: the same again once the time is up.
        let began = Instant::now();
        assert_eq!(rev_in(ask("key=k3y&since=7&wait=0.4").await.unwrap()).await, Some(7));
        assert!(began.elapsed() >= Duration::from_millis(400));
        // Something changes.
        let (answer, ()) = tokio::join!(ask("key=k3y&since=7&wait=20"), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            rev.store(8, std::sync::atomic::Ordering::SeqCst);
        });
        assert_eq!(rev_in(answer.unwrap()).await, Some(8));
        // Switched off while an app waits: its key no longer counts.
        let (answer, ()) = tokio::join!(ask("key=k3y&since=8&wait=20"), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop();
        });
        assert_eq!(answer.unwrap().status(), 401);
    }

    /// Switched off while it waits for the port, it must not start after all.
    #[tokio::test]
    async fn switched_off_while_waiting_for_the_port_it_stays_off() {
        let _turn = TURNS.lock().await;
        let address = SocketAddr::from(([127, 0, 0, 1], 41290));
        let taken = tokio::net::TcpListener::bind(address).await.unwrap();
        let handler: Handler = Arc::new(|_| Box::pin(async move { Ok(json!({})) }));
        let starting = tokio::spawn(serve_on(address, Some("k3y".into()), handler));
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop();
        drop(taken);
        assert_eq!(starting.await.unwrap(), Ok(()));
        assert!(tokio::net::TcpStream::connect(address).await.is_err());
    }

    #[test]
    fn keys_compare_fully() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"abcd"));
        assert_eq!(new_key().len(), 64);
    }
}
