# Why this crate is here

This is librespot-playback 0.8.0 from crates.io with four additions. The main one is crossfade, a
song fading into the next as it ends. librespot plays one song at a time, and only its player
knows where a song ends and has the next one ready, so it has to happen here. The others are a
counter that lets the sink see a seek or a skip as soon as it happens, one name for a song in
every event, and staying on a song that Spotify won't hand over (see below).

## How it works

- `set_crossfade(duration)` sets the length. Zero, the default, turns it off.
- Many songs end in seconds of silence, and a fade over that is only a gap with the next song
  fading in after it. So from the crossfade plus 10 s before the end, the song is read ahead
  (a few milliseconds of decoding at a time) to find where its sound stops: the last packet
  louder than about -36 dB. What is read plays in turn, so nothing is decoded twice, and it is
  dropped on a seek, a stop or a load. Reloading the same song puts its decoder back where
  playing had got to.
- A song that is close enough to where its sound stops, with the next song preloaded, ends
  early. The player sends `EndOfTrack` as at any end, so Spirc moves on and loads the next song
  as usual. If the song couldn't be read to its end in time, or runs past its listed length,
  its listed end is used instead.
- The ended song keeps its decoder and plays on by itself until the next song starts. Then its
  remaining audio is mixed under the new song's first packets, with equal-power gains, until the
  fade is over. Each song is normalised as it would be alone before they are mixed.
- The fade's length is fixed when the song ends early: the setting, or what was left of the
  song's sound if that was less. Changing the setting during a fade doesn't change it.
- Two loud songs at once can add up past full scale. In the middle of a fade, peaks bend smoothly
  towards full scale instead of clipping. At either end of the fade nothing bends.
- No fade when either song is shorter than two fades, or when the next song comes straight after
  this one on the same album, so albums played in order keep their gaps or lack of them. No fade
  with passthrough on either, as that audio is still encoded.
- Only the first song loaded after the early end fades in. Any other load, a seek or a stop drops
  the fading song at once, so skipping is as quick as ever. Pausing holds both.
- Stopped after the early end but before the next song is loaded, the fading song is the only one
  playing, so the player sends `Stopped` for it, as it would for any song.

## Knowing when a seek or a skip has happened

Spotlight silences what's buffered the moment a seek or skip is pressed, and drops whatever the
player hands over until the player has moved. It used to learn that from the `Seeked` or
`PlayRequestIdChanged` event, but the player keeps decoding while the event waits to be read,
so music from the new place could be dropped too. `POSITION_GENERATION` in `player.rs` goes up
just before either event is sent, from the player's own thread, so Spotlight's sink can see the
move with the very next packet.

## A replaced song keeps its name

Spotify replaces songs, and then the player plays another version of the one asked for. The
`TrackChanged` event named that version, and every other event the one asked for, as the list
being played does. Spotlight took them for two songs. `name_as_asked_for` in `player.rs` gives
the event the address asked for.

## Songs Spotify won't hand over

Asked for many songs in a short time, Spotify stops giving out the keys to them for a while.
librespot took that for a song that can't play: it said `Unavailable`, the Connect side marked the
song and went on to the next, which was refused too, and so on down the songs coming up. Each was
another request, which kept the refusals going, and it went on while paused.

Now the player tells a song that can't play from one it isn't given (`WhyNot` in `refused.rs`):

- `Unavailable` is only for a song that itself can't play: gone, not sold here, broken, or in no
  format known here. It's never sent while paused. The song is tried again on play, and passed
  over then. An error that doesn't name the song never counts as this, or whatever is wrong runs
  through the whole list: not a redirect, a file that isn't found on this device or an address
  that didn't come. For the same reason only five songs in a row are passed over because Spotify
  says it has nothing for them (`Refusals::believed`). The next one is taken for refused.
- For anything else the player stays on the song, keeps the place in it, and sends `Refused`. It
  says whether Spotify said no or didn't answer, and when the player tries again by itself: after
  4, 12 and 30 seconds, and then not until play is pressed or another song is picked. The waits
  go on from song to song, and start over once a song has loaded, or after 10 minutes without a
  refusal.
- A press asks at once, but no sooner than 4 seconds after Spotify said no. Ten quick presses
  make one request.
- Paused, nothing is asked for: pausing drops the next try, and a song loaded paused that was
  refused is asked for on play. `Refused` then has `paused` set, and there's nothing to tell anyone.
  A song picked or skipped to while paused is still asked for that once, so play begins at once.
- A song refused again and again while others play is only found out by asking: after its second
  refusal the player asks for the last key it was given. If that comes, it's this song Spotify
  won't give, and it's passed over. Only one song is, until another has loaded. A song's own key is
  no use for this: if it comes, the song plays on the next try.
- A next song loaded ahead that is refused is no news. It's asked for when its turn comes.

A refused key ends the load there. librespot went on without one, as a few files need none: the
decoder read noise for seconds, a saved file was thrown away as broken and the key asked for a
second time. Now the file's first bytes say whether it plays without a key (`plays_without_key`).

`PlayerConfig::needs_spotify` says which songs have to be asked of Spotify. The others are never
held back. By default those are files on this device.

Run its tests with `cargo test -p librespot-playback refused` and
`cargo test -p librespot-playback player::tests`, which run the real player with a stand-in for
Spotify.

## A paused sink doesn't keep the player from hearing of it

Spotlight pauses its sink itself, at once, and the player hears of the pause a moment later. A sink
that takes no more meanwhile holds the player, which then hears of nothing. `a_command_waits` tells
the sink that the player has been sent something, so it can let go. Without that, six seconds of the
song before were heard two seconds after a pause, when the pause was held up behind a playlist
Spotify was being asked for.

## What to carry over to a newer librespot

- `src/crossfade.rs`: all of the above that doesn't touch the player's state, with its tests.
- `src/refused.rs`: what to make of a song that didn't load, and when to ask again, with its tests.
- `src/lib.rs`: `mod crossfade` and `mod refused`.
- `src/config.rs`: `PlayerConfig::needs_spotify`.
- `src/player.rs`:
  - The `fading` and `tail` fields of `PlayerInternal`.
  - `start_crossfade_if_due`, `fading_plays_alone` and `play_fading_alone`, called from `poll`, which also stays awake while the old song plays alone.
  - In `poll`, packets come through the `tail` while there is one for the song playing.
  - `normalise`, moved out of `handle_packet` so both songs can be normalised, and the mixing in `handle_packet`.
  - `drop_tail`, and the `fading` and `tail` lines in `handle_player_stop`, `handle_play`, `handle_pause`, `handle_command_load` and `handle_command_seek`.
  - `POSITION_GENERATION`, and the two lines that raise it, before `PlayRequestIdChanged` in `handle_command_load` and before `Seeked` in `handle_command_seek`. `SKIP_THAT_MOVED_NOTHING` and `a_skip_moved_nothing` are for a Next that the Connect side passes over (see its notes, "Similar songs"): no move comes, so the app's sink is told which of its skips that was, stops dropping and the song goes on.
  - `waiting` in `Player` and `PlayerInternal`, `WAITING_HERE` and `a_command_waits`.
  - `name_as_asked_for`, called at the top of `start_playback`.
  - `PlayerEvent::Refused`. The loader says why it failed (`Result<_, WhyNot>` where it was an `Option`), stops at a refused key, and asks for nothing once the song isn't wanted any more (`still_wanted`).
  - `position_ms` and `next_try` in `PlayerState::Loading`; `ask_when_allowed`, `ask_again` and `handle_not_loaded`; the lines for a song that waits in `handle_play`, `handle_pause`, `handle_command_load` and `handle_command_seek`; and in `poll`, the wait for the next try and what is said of a next song that didn't load.
  - The `tests` module, with `PlayerCommand::SetStandIn`.
  - Everything is marked with a `Spotlight:` comment.

The dynamic normalisation method keeps a limiter's state from sample to sample. During a fade
it runs over both songs in turn, which is close enough. Spotlight uses the basic method, which has
no state.

Run its tests with `cargo test -p librespot-playback crossfade`.
