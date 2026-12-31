# Control from other apps

Spotlight can let other apps play, pause and choose its music, so an assistant can do it for
you: "play NF", "skip this", "put on my gym playlist", "what's this song?". It speaks the
[Model Context Protocol](https://modelcontextprotocol.io), so Claude and other assistants
that know MCP only need a link. Anything else can use the same tools over plain HTTP.

It's off until you switch it on. Then it answers devices on the same network as this computer, if
they have the key, and never an address on the internet. That goes for any network, so on a laptop
switch it off before you join one you share with strangers, such as a café's.

## Switch it on

Settings → Shortcuts → Other apps → **Control from other apps**. A Link row appears under it.
**Copy** puts the link on the clipboard. It looks like this:

```
http://192.168.1.20:4128/mcp?key=3f9c…
```

The address is this computer on your network, and the key is made the first time you switch it
on. Anyone with the link can control Spotlight, so treat it like a password. **New link** makes
a new key, and the old link stops working.

Spotlight has to be open for the link to work, in the window or the tray.

## Claude

Claude Code, on any computer at home:

```sh
claude mcp add --scope user --transport http spotlight "<the link>"
```

Then ask in any conversation: "play some NF on Spotlight", "what's playing?". Claude Desktop
and other MCP apps take the same link as a remote (HTTP) MCP server.

## The tools

| Tool | What it does |
|---|---|
| `now_playing` | The song, where it plays, how far in, volume, shuffle, repeat and the next few songs. |
| `play` | Finds and plays a song, an artist, an album or a playlist. Your own playlists and Liked Songs come first. `query` is what you said (or a Spotify link), `type` is `any`, `song`, `artist`, `album` or `playlist`. `device` (optional) plays it on a device by name, such as "iPhone"; with none named and nothing playing anywhere, nothing starts and the answer asks which device. |
| `control` | `pause`, `resume`, `play_pause`, `next` (with `count`), `previous`, `shuffle_on`, `shuffle_off`, `repeat_off`, `repeat_list`, `repeat_song`, `like`, `unlike`. |
| `set_volume` | `percent`, or `change` to turn it up or down. |
| `seek` | Jump to `seconds` into the song. |
| `add_to_queue` | Find a song and add it to the end of Next up, or play it `next`. |
| `search` | Look things up without playing them. Each result has a `uri` to pass to `play`. |
| `devices` | Where Spotify can play, and which device plays now. |
| `switch_device` | Move the music to another device by name, or to "this computer". |
| `playlists` | Liked Songs and your playlists, each with a `uri` to pass to `play`. |

With `type` left as `any`, `play` picks an artist whose name is exactly what you asked for,
then one of your playlists with that name, then the best matching song. "NF" plays NF; "Let You
Down" plays the song.

When Spotify asks Spotlight to wait, which it does after many requests, other devices can't be
reached for a while. Playing, pausing or skipping their music then comes back with an `error` that
says how long. Nothing moves to this computer unless you name it: `play` with `device` set to
"this computer" still works for your own playlists.

The same goes for a device that has gone, such as a phone whose app was closed: the `error` says
"iPhone didn't answer, so nothing was started", and nothing plays on this computer in its place.
After that, `resume`, `next` or a `play` that names no device doesn't play anything here either.
Name one with `play`, or press play at the computer.
Spotify can take a while to notice that a device has gone. An answer that has to come before that
has `not_sure`, with why, and `/api/changes` then has the outcome under `refused`. It's there too
when a wait began as something was being done.

A playlist is always looked for among yours first. "My NF playlist" means one of your own and
never a stranger's. If none is called NF, nothing plays: the answer lists
your playlists with names like it ("NF mix", "Best of NF") and the ones with the most NF songs,
so the assistant can ask which you meant. Looking through your playlists the first time takes a
few seconds; after that Spotlight remembers them until they change.

## Without MCP

Every tool is also at `POST /api/tool/<name>`, with its arguments as a JSON body and the key in
an `Authorization: Bearer <key>` header (or the link's `?key=`). The answer is JSON. Mistakes
come back with an `error` and a 4xx status. `GET /api/hello` checks a link.

```sh
curl -X POST http://192.168.1.20:4128/api/tool/play \
  -H "Authorization: Bearer <key>" -H "Content-Type: application/json" \
  -d '{"query": "nf", "type": "artist"}'
```

### Showing what's playing

For an app with a player of its own, `now_playing` also has these here. They're left out over
MCP, where an assistant would have to read them each time.

- `cover`: the album picture's address, about 300 px, or `null`.
- `position_ms` and `length_ms`. The position is right at the moment of the answer.
- `up_to_date`: `false` while another device has the music and Spotlight hasn't been able to find
  out for a while what it plays. The song and its position are then the last it knew of, and it may
  be another one by now. An assistant gets this too, but only when it's `false`.
- `next`: up to 10 songs coming up, each with `song`, `artists`, `cover`, `uri` and `length_ms`.
- `rev`: a number that is different after every change.

`GET /api/changes?since=<rev>&wait=<seconds>` gives the same answer, but only once something is
different from `since`, or after `wait` seconds (25 at most). Ask again with the new `rev` each
time. A change is another song, play or pause, a jump in the song, the volume, shuffle, repeat, a
like, the device, the songs coming up, or the list of devices. Time passing isn't one. Only
compare `rev` for being the same: after a restart it's never one from before.

If Spotify turns down a press, the answer has `refused` for 30 seconds: the `text` Spotlight shows
in its window, and `at_ms`, when that was.

None of this asks Spotify for anything. What another device plays comes over the connection of this
computer's own player, also while Spotify has Spotlight wait.

## Notes

- It listens on port 4128, beside the home hub's 4127. It's plain HTTP, so someone who can listen in
  on the network can read the link's key while it's used. Keep it to networks you trust.
- It answers private addresses only (such as 192.168.x.x and 10.x.x.x, and Tailscale's 100.64.0.0/10).
  Don't forward the port on your router.
- What it was asked to do is noted in `spotlight.log`, in lines that start with "Remote:".
