# A hub at home

Spotify counts nothing that Spotlight's own player plays, so Spotlight keeps its own listening
log, and the "Your year" page reads it. Each device keeps its own log, so on its own each one
only knows what it played itself.

The hub joins them. It's a small program you run on one computer at home that stays on. Every
Spotlight sends its log there and gets everyone's back, and Your year then counts all your
devices together. Nothing leaves your home network, and nothing here is needed to listen: with
the hub out of reach, plays wait on the device and go the next time it answers.

The hub isn't in the release downloads. It lives in this repository's [`hub`](../hub) folder
and you build it yourself.

## Set it up

You need a computer that's always on (a spare laptop, a mini PC, a home server) and a
[Rust toolchain](https://rustup.rs) on it. It builds in about a minute.

```sh
git clone https://github.com/Beroris/spotlight
cd spotlight/hub
cargo build --release
target/release/spotlight-hub
```

It prints a link that looks like this:

```
http://192.168.1.20:4127/#3f9c…
```

The part before `#` is the hub's address on your network. The part after is its key, made the
first time it runs. Anyone with the link can read and add to your listening log, so treat it
like a password.

On each device, open Spotlight's Settings → Account → Home hub and paste the link. The row
then shows how many plays the hub has. `spotlight-hub --link` prints the link again.

### Keep it running (Linux)

```sh
mkdir -p ~/.local/bin ~/.config/systemd/user
cp target/release/spotlight-hub ~/.local/bin/
cp spotlight-hub.service ~/.config/systemd/user/
systemctl --user enable --now spotlight-hub
loginctl enable-linger "$USER"   # so it runs while nobody is signed in
```

If the computer has a firewall, let your home network reach port 4127.

## What it keeps, and where

Everything is in one folder, `~/.local/share/spotlight-hub` unless you pass `--data FOLDER`:

| | |
| --- | --- |
| `key` | The key in the link. Delete it and restart to make a new one; every device then needs the new link. |
| `logs/<account>/<device>.json.gz` | Each device's log, one file per device, per Spotify account. |
| `backups/<date>/` | The logs as they were before that day's first change. Thirty days are kept, and the first of each month for good. |

A log is gzipped JSON: each song once (name, artists, album, cover link, Spotify URI), and for
each play when it began, which song, and how many seconds were heard. A year of heavy listening
is well under a megabyte.

A play is known by when it began and which song it was. Sending the same log twice changes
nothing, and the hub never takes a play out. A device that lost its own log gets its plays back
from the hub.

## A second copy

Run the hub on a second computer too, and start the first one with the second one's link:

```sh
spotlight-hub --mirror 'http://192.168.1.30:4127/#its-key'
```

Every log is then sent on to the second hub within five minutes of a change. In the service
file, add the option to the `ExecStart` line.

## Options

| | |
| --- | --- |
| `--data FOLDER` | Where the key, logs and backups go. |
| `--port N` | The port to listen on. 4127 unless given. |
| `--mirror LINK` | Another hub that gets a copy of every log. |
| `--link` | Print the link and stop. |

## Good to know

- The hub speaks plain HTTP, so the key crosses your network unencrypted. Keep it on a home
  network you trust and don't open the port to the internet.
- Devices reach the hub only while they're on that network. Plays made elsewhere go up when
  the device is back.
- A device sends its log shortly after opening, then when it has changed (checked every ten
  minutes), and once an hour regardless to pick up what the others played.
- Disconnecting a device in Settings forgets the link and the joined copy on that device. Its
  own log stays, and so does everything on the hub.

## How devices talk to it

For anyone writing another client. Every request carries `Authorization: Bearer <key>`.

- `GET /hello` answers `{"hub":"spotlight","status":"ok","version":1}`. A wrong key gets 401.
- `POST /listening/<account>/<device>` takes the device's whole log, gzipped, as the body. The
  hub joins it into that device's file and answers with every device's log for that account,
  joined and gzipped. Names may hold ASCII letters, digits, `-`, `_` and `.`.

Send a `Content-Length` with a body; one sent in chunks is answered with 411. The hub closes the
connection after each answer. A device has a minute to send its request, and is let go after that.

```json
{
  "version": 1,
  "songs": [
    {
      "name": "Song",
      "uri": "spotify:track:…",
      "duration_ms": 201000,
      "album": { "id": null, "name": "Album", "release_date": null, "images": [{ "url": "https://…" }] },
      "artists": [{ "id": null, "name": "Artist" }]
    }
  ],
  "plays": [[1796493645, 0, 187]]
}
```

Each play is `[began, song, listened]`: seconds since 1970 (UTC), the song's place in `songs`,
and seconds heard. The hub looks only at a song's `uri` and keeps the rest as it came.
