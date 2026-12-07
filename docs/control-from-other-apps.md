# Control from other apps

Spotlight can let other apps play, pause and choose its music, so an assistant can do it for
you: "play NF", "skip this", "put on my gym playlist", "what's this song?". It speaks the
[Model Context Protocol](https://modelcontextprotocol.io), so Claude and other assistants
that know MCP only need a link. Anything else can use the same tools over plain HTTP.

It's off until you switch it on, and it only answers on your home network.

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

With `type` left as `any`, `play` picks an artist whose name is exactly what you asked for,
then one of your playlists with that name, then the best matching song. "NF" plays NF; "Let You
Down" plays the song.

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

## Notes

- It listens on port 4128, beside the home hub's 4127. Over plain HTTP, so keep it to your
  home network: don't forward the port on your router.
- What it was asked to do is noted in `spotlight.log`, in lines that start with "Remote:".
