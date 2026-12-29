# Why this crate is here

This is librespot-connect 0.8.0 from crates.io with one addition and one fix (at the end).
Spotify's public API can't reorder a queue, only start a new list, which restarts the song. So
this adds a command that reorders the player's own list directly and leaves the song alone.

The addition, which needs carrying over when moving to a newer librespot:

- `src/spirc.rs`: `SpircCommand::SetUpcoming`, `Spirc::set_upcoming`, and its branch in `handle_command`.
- `src/state/tracks.rs`: `ConnectState::set_upcoming`, `ConnectState::return_to_context` and the `set_upcoming_tests` module.

Run its tests with `cargo test -p librespot-connect set_upcoming`.

## Shutting down when Spotify can't be reached

Two changes in `src/spirc.rs` make sure a player that is told to stop really stops:

- `SpircCommand::Shutdown` sets `shutdown` even when telling Spotify fails, as it does without a
  network. Before, a failed disconnect left the task running.
- When the command channel closes, because the `Spirc` handle was dropped, the task shuts down.
  Before, `recv()` returned `None` straight away on every pass, so the loop spun a whole core
  until the session ended.

Both are marked with a `Spotlight:` comment.

## Saying when it stops being the active device

`handle_cluster_update` in `src/spirc.rs` has two ways of going inactive. One went through
`handle_disconnect`, which sends `SessionDisconnected`. The other, for an update with no cluster
in it, said nothing. It now sends the same event, so the app always knows whether this player is
the active device. Commands sent to it while it isn't are dropped without an error.

## Keeping the songs coming up when the music moves here

Most music Spotlight starts is a plain list of songs, which librespot plays under the made-up
name `spotify:web-api`. Spotify has no such list, so when the music moved to this player from
another device, asking Spotify for it failed and only the song playing was kept: the songs
before and after it were gone. The same happened for any list Spotify couldn't give at that
moment.

The player now takes the list from what it was handed:

- `src/state/handed_over.rs` (new): `HandedOver` reads the songs played, the song playing, the
  songs coming up and the ones added to the queue, from the other device's last report of what
  it plays (`Cluster.player_state`) and from the handover itself (`TransferState`).
  `HandedOver::of` uses the report when the two agree, as it has more of the list, and
  otherwise the handover's songs coming up after the report's songs played.
  `ConnectState::carry_on_from` sets the player up with them, queued songs where they were
  among the others. Its tests are in the same file.
- `src/state.rs`: declares that module.
- `src/state/tracks.rs`: `return_to_context` is `pub(super)`, for `carry_on_from`.
- `src/spirc.rs`:
  - `playing_elsewhere` keeps the other device's last report, from `handle_cluster_update` and
    `handle_connection_id_update`. A handover to the device that already has the music reads
    this player's own state instead.
  - `handle_transfer` uses the handed-over list at once for a list Spotify can't be asked for
    (`HandedOver::can_be_asked_for`) or couldn't give before (`ContextResolver::gave_up_on`),
    and keeps it in `handed_over` as a fallback otherwise. If the list can't be carried on
    from, the song still plays, set up as before.
  - `handle_next_context` falls back to it, through `carry_on_with_what_came`, when a named
    list can't be had or applied during a handover, or when the last of its later pages
    fails and nothing is left that would finish the handover. Before, `transfer_state` stayed
    set after such a failure and was applied to whatever list came next.
  - `handle_load`, `handle_transfer` and `handle_disconnect` forget a handover that never
    finished. The first two also stop waiting for its playlist, which would otherwise
    replace the new music when it arrived.
  - `WEB_API_URI` is now one constant for the file.
- `src/context_resolver.rs`: `next_is_the_list_itself`, which tells a failure to get the list
  from one to get more pages of it or the similar songs after it, and `gave_up_on`. Its test
  is in the same file.

All are marked with a `Spotlight:` comment. A shuffled list keeps the order it arrived in
rather than being dealt again. Spotify passes on at most about 10 songs played and 80 coming
up (about 50 in the handover alone), so a longer plain list arrives without its far end.

Run its tests with `cargo test -p librespot-connect handed_over` and
`cargo test -p librespot-connect context_resolver`.

## Playing the songs a play command brings when its list can't be had

A play command names a list, brings songs along, or both. A list that was named and isn't
the one already here was asked for from Spotify, also when the name was one Spotify has no
list for. Asking failed, the command failed with "context is not available", and nothing
started: Spotify answered the app with "Restriction violated". This was seen once in the
app's log, for a start with a plain list of songs. The log doesn't show which name came; the
`-` Spotify uses for a plain list is the likely one.

In `src/spirc.rs`:

- `named_or_brought` decides what a play command plays. A name Spotify can't be asked for
  plays the songs brought along, as a command with no name always did, and the log says
  which name came. A search plays as before, and so does a song picked in the list this
  player already has. A command that names the list here but brings songs that aren't all
  in it (`all_in_list`) is a new list under the same made-up name, and its songs play.
- `handle_load` takes the songs brought (`brought`), as they came. When the list that was
  named was asked for and couldn't be had, and no list is left to play from, those songs
  play and the log says which name failed. A command whose name and page are both unusable
  still fails before that.
- Songs brought are loaded as they came, with the ids Spotify knows them by. Before, a
  command with no name was loaded from the songs' uris alone and the ids put back by song,
  which gave the first of two alike the id of the second.
- Starting a list of songs no longer leaves the list before it being asked for: its later
  pages and the similar songs after it would have been added to the new list.
- `load_context_from_uri` only plays from the list already here when there is one. A
  handover names its playlist before it has it, so the same playlist asked for again after
  that failed was not fetched at all.

Not changed: a list Spotify couldn't give is never asked for again by that player.
`ContextResolver::add` means to try again after an hour but measures the time backwards
(`i.duration_since(Instant::now())`), so it never does. `gave_up_on` goes by the same rule.

Run its tests with `cargo test -p librespot-connect spirc::tests`.

## The volume: set while the music is elsewhere, and said when set from elsewhere

`handle_command` dropped every command while this device wasn't the active one, a volume
among them. A volume chosen in the app while the music was elsewhere or nowhere changed what
was heard at once (the app sets its output itself) but never reached the player, which gave
its old volume back when the music came. `SpircCommand::SetVolume` is now taken either way,
as a volume Spotify passes on always was.

`set_volume` says the new volume (`VolumeChanged`) whether or not the music is here. Before,
one set while the music was elsewhere was only said once the music came. An app that keeps
the volume for the player's next start missed it when the player started again first.
The volume the player starts with is still not said (`take_volume`): the app gave it, and
hearing it back late would undo a volume chosen while the player was still connecting.

A volume Spotify passes on (`hm://connect-state/v1/connect/volume`) comes from another device
or app. `volume_asked_through_spotify` in `src/spirc.rs` notes that, and once the volume has
settled the app's log says "Another device or app set this player's volume to N%", unless
one was chosen here in between. Spotify doesn't say which device asked, and a volume this
app sends to its own player through Spotify's API counts as from elsewhere too.

The line goes on with what there is to tell one asker from another by (`volume_command`):
how many commands came before the volume settled (one is a jump, many are steps, as volume
buttons make), and what came with the last: its connection type, interaction and page ids,
message id and the message's headers. A header that holds a connection id or a token is
written as "(hidden)".

A player made with `ConnectConfig::disable_volume` tells Spotify its volume isn't for others
to set. librespot only said so and still took any volume that came. It now refuses one and
says so in the app's log ("Refused a volume of N% another device or app asked for"), at most
every five seconds, with how many were refused since; the ones after that line are said once
no more have come for five seconds. Nothing is said back to Spotify, so an
asker that sends again whenever the volume isn't the one it wants gets no reason to. The
app's own volume (`Spirc::set_volume`) works as before.

## Taking a volume only from Spotlight on another device

Spotify passes a volume on with nothing that says which device or app asked for it. So that
a player can take the volumes Spotlight asks for and no others, Spotlight marks them, and
the mark is a volume too: an app asking for N% first asks for one percent more (one less for
100%), `mark_for_volume`, and for N% straight after. A player that takes any volume is at
the mark for as long as the second request takes: one percent off, which for a mute is 1%
rather than silence, and stays so if that request fails.

A player made with the new `ConnectConfig::only_marked_volume` takes a volume only when the
ask just before it, within three seconds, was its mark (`VolumeMarks` in `src/spirc.rs`).
The mark itself is not taken. An ask that was neither marked nor followed by the volume it
would mark is refused and said in the log like any other. The log says "Spotlight on another
device, going by its mark, set this player's volume" for a marked one.

The mark shows what was sent, not who sent it, and a volume one percent under the one before
it is what a slider drawn slowly in another app sends too:

- A marked volume is no mark for the next, so such a slider doesn't mark each step with the
  last. Every other step of it drawn down can still pass.
- Drawn up to the top, its last step is 99% and then 100%, which passes.
- 99% and 100% are each the other's mark. Should Spotify hand a mark and its volume over the
  wrong way round, both are refused, except at the top, where the player ends one percent
  from what was asked.

None of these is what the setting is for: a volume that jumps to another without anyone
asking, as between the steps of a phone's volume buttons, never comes with a mark.

Spotlight's "Volume from other devices" setting chooses between any app (as librespot was),
Spotlight (`only_marked_volume`) and no one (`disable_volume`). The app sends a mark and its
volume one change at a time (`send_marked_volume` in the app's `src/main.rs`, called by one
task that the slider and the mute button both go through), as two changes mixed together
mark nothing. It asks once more for a volume that failed after its mark went, when that is
still within the three seconds (`VOLUME_MARK_WINDOW`, which the app reads from here) and
after as long as Spotify said to wait; a mark Spotify answered with "slow down" is not
followed by its volume at all. The app's log says when a mark and its volume took over a
second to send: a volume refused for coming late shows nowhere else on the sending side.

The choice can be changed on a running player, with the music playing on:
`Spirc::set_volume_from` (`SpircCommand::SetVolumeFrom`, `take_volumes_from`) sets both
rules at once, with the music here or elsewhere. A volume still waiting to prove a mark is
refused, as the rule it came under didn't take it. When whether the volume is for others to
set changed (`ConnectState::set_disable_volume` in `src/state.rs`), Spotify is told with
the player's state; whether its apps then show or hide the device's volume straight away
hasn't been seen. The player goes by its own word either way.

Run its tests with `cargo test -p librespot-connect spirc::tests`.

## Music started on this device without going through Spotify

Spotlight used to start every song on its own PC by asking Spotify to tell this player to
play, which took a request there and back before the song began to load, and couldn't be
done until Spotify listed the device, some seconds after the app opens. The app now hands
the music straight to the player (`Spirc::load`). In `src/spirc.rs`:

- A `SpircCommand::Load` that arrives while this isn't the active device makes it the
  active one first (`handle_activate`) and is then loaded. librespot dropped it with
  "not the active device". Nothing else activates on its own: play, pause, next and the
  rest are still refused while the music is elsewhere.
- A command that fails is said in the app's log ("A command to this player failed"), not
  only in debug output. The app sends commands without getting an answer, so a failure
  showed nowhere.

In `src/state/handed_over.rs`, `spotify:webapi` and `spotify:webapi:<id>` joined the names
that are no real list (`can_be_asked_for`). Spotify gives them to plain lists of songs
started through its public API, by Spotlight on another device or by any other app, and
asking for the list by that name failed with a 400 on every such start before the songs
that came with the command were played.

## Similar songs when the music runs out (Autoplay)

librespot can carry on with songs like the list once it ends, as Spotify's Autoplay does,
but in Spotlight it never did. Checked against Spotify on 2026-12-05:

- It asked for songs like the list by the list's name. A plain list of songs, which is how
  Spotlight starts most music, plays under the made-up name `spotify:web-api`, and Spotify
  answers that with "400 Bad Request" (21 times in one PC's log). Asked for songs like a
  song, it sends fifty.
- With the fifty comes a link to fifty more (`next_page_url`), which librespot dropped. The
  link works once more and then answers "404 Not Found".
- Songs that did come later were added to the list, behind its end, where nothing played
  them, so the music ended after the first fifty either way.
- Whether any of this was tried went by the Spotify account's own Autoplay setting, which
  Spotlight can neither show nor change.

Now:

- `src/state/similar.rs` (new) says what was wrong and holds the state's side of it:
  - `song_to_be_like`: the last song there is, which a list with no real name is followed
    by songs like. A local file is passed over.
  - `add_similar_songs`: more of them join the similar songs, and the link to the ones
    after is kept (`more_similar_songs_at`).
  - `not_here_yet`: a song of the list, a similar one already here, the song playing or
    one that has played doesn't come again. If nothing else came, the ones that played
    are let back in, and if that leaves nothing either they are all kept. A song that
    couldn't be played before doesn't count as something else. The songs that played are
    remembered (`is_heard`, the latest 500), also when other music starts: `src/spirc.rs`
    notes each when the player says it plays, by the song the player names, so one
    passed over on the way to a row picked further down isn't noted, nor one loaded
    paused and never played. Before, the similar songs let go when Next up was emptied
    took with them which of them had played, and the ones that came for the next song
    put on could bring back one heard minutes earlier.
  - `page_of_more`: reads what Spotify sends for the link.
  - `end_similar_songs`: takes them out of what comes up when they are turned off. One
    that is playing plays on as the last. During a queued song that followed a similar
    one, or a similar song from ones let go before, the list played from is the list
    itself again.
  - `ended_by_hand`: every song coming up was taken off by hand, which ends the music after
    the song playing. No similar songs are asked for until other music starts, or a song is
    put back by hand, as when one is played from search: the app puts it first in what
    comes up and skips to it.
  - `list_ended_by_hand`: the list was ended that way at some time. Songs put back after
    that are followed by songs like the last of them, not like the list.
  - `stays_ended` and `stay_on`: once the music has run out in such a list, the player stays
    on the last song with nothing coming up. A list that runs out by itself goes back to its
    first song with the rest behind it, and that put back every song taken off. `handle_stop`,
    `handle_next` and `handle_prev` in `src/spirc.rs` go by them. Such a list doesn't come round
    again with repeat on either (`fill_up_next_tracks`), until shuffle or repeat is pressed,
    which puts its songs back (`the_list_may_be_back` in `src/state/handle.rs`).
  - Its tests are in the same file.
- `src/state.rs`: `ConnectConfig::similar_songs`, the app's own setting, and the fields
  the above keeps (`more_similar_songs_at`, `ended_by_hand`, `list_ended_by_hand`,
  `rows_sent`, `emptied`, `times_emptied`, `heard`). `send_state` notes the rows it
  sends, and `update_queue_revision` takes in the number of emptyings.
  `reset_playback_to_position`
  hands the similar songs out from their first again when it rebuilds what comes up for
  the list: turning repeat on and off again left the list with nothing after it.
- `src/state/context.rs`: `update_context` keeps the link and leaves out the songs already
  in the list when the first similar songs come. `reset_context` forgets the link with the
  list, and a list ended by hand when other music starts.
- `src/state/tracks.rs`:
  - `set_upcoming` notes a list emptied by hand, and ends the similar songs with it. Songs
    put into the emptied rows lift that again, and the old similar songs are let go
    (`songs_are_put_back` in `similar.rs`). A song another device adds does the same
    (`queue_by_hand`, for `AddToQueue` in `src/spirc.rs`), and so does a whole queue it
    sends (`SetQueue`, how Spotify's phone app adds a song) when it names the revision of
    the rows as they are now (`handle_set_queue` in `src/state/handle.rs`). One that
    names an older revision was made before the emptying and lifts nothing, nor do the
    queued songs a handover brings.
  - A whole queue that names a revision of the rows sent to Spotify before the emptying
    (`rows_sent`, `emptied`) and that arrives within five seconds of it is left out. The
    number of emptyings goes into the revision (`times_emptied`), so the same songs put
    back afterwards never have a revision from before. Such a queue was a reorder on its
    way here, and taking it put back the rows just emptied. It may also be a song added
    there, which comes the same way: a queued song in it that wasn't in the rows it was
    made from, which are kept with their revision, is queued as one added on another
    device is (`added_in`). The rows are kept with whether each was queued, which goes
    into the revision too, as does what each row of the list is known by (`uid`), so a
    song of the list and the same song queued never share one, nor do two rows with the
    same song that changed places. They are told off one for one: a queued song is one
    added unless it was queued then too, or is a song of the list moved into the queue
    there. A moved one leaves a gap among the songs of the list sent back. A song the list
    holds twice is the row the device names (`uid`), where it names one of them. For the
    songs after the last one sent back, they were moved if queued songs account for every
    one of them. If not, the device sent back fewer rows than it was sent, and a queued
    song that is also one of those was added. The hidden row where a list begins again
    counts as no row. Each song queued this way is counted with the rows sent before the
    emptying, for the device that sent it (`RowsSent::added`), and that device's next such
    queue, which may hold it again, queues only what is over that count: the same song
    added twice is queued twice, and the same queue twice queues nothing twice. The count
    stays with the rows through another emptying, so a song queued late and then taken off
    isn't put back by the next late queue. A song that finds the rows full of queued songs
    isn't queued or counted. One that names any other revision is taken as before, as is
    one that comes later, since it isn't known that every app names the revision as it was
    given. `handle_set_queue` says which of these it was (`SentQueue`), and `src/spirc.rs`
    writes it to the app's log.
  - `next_track_to` moves on to a row picked on another device, for `handle_next` in
    `src/spirc.rs`. A row that isn't coming up, as when the rows shown there were out
    of date, changes nothing and the song plays on. Before, it was looked for song after
    song without end, and the player took no more commands.
  - `next_track` goes back to the list when a song of it follows a similar one, as after a
    similar song was moved up by hand. A similar song played again after they were let
    go doesn't make them the list played from.
  - `preview_next_track` passes over the marker where similar songs take over or a list
    begins again. With the marker first nothing was loaded ahead, so the next song began
    after a gap and without the crossfade.
- `src/context_resolver.rs`: a link is fetched as a page of more (`get_next_context`), and
  more similar songs go to `add_similar_songs` (`apply_next_context`).
  `next_is_similar_songs` says which kind is next and `forget_similar_songs` drops the asks.
- `src/spirc.rs`:
  - `add_autoplay_resolving_when_required` goes by the app's setting, asks for songs like
    the last song when the list has no real name or was ended by hand, and for more by the link, or like the
    last similar song once the link has run out.
  - `handle_next_context` asks again at once when the link gives nothing, and says in the
    app's log how many similar songs came, or that Spotify gave none.
  - `SpircCommand::SetSimilarSongs`, `Spirc::set_similar_songs` and
    `follow_with_similar_songs` turn it on or off while the player runs.
  - `Spirc::playing_a_similar_song` tells the app that a similar song is playing. Spotify
    takes no shuffle or repeat meanwhile (`update_restrictions`, unchanged), and the app
    says so instead of sending a command that is turned down.
  - `handle_next_pressed` passes over a press of Next when nothing is left to move on to
    while the similar songs are still on their way, as in the moment after one song was put
    on. Before, the music stopped and the songs arrived to a silent player.
    The app drops its sound for the next song at the press and waits for the player to
    move, so a press made in the app comes with the number of that skip
    (`Spirc::next_after_skip`) and is answered with `a_skip_moved_nothing` (in
    librespot-playback) for that number: the song goes on, less what was dropped between
    the press and the answer, which is what the app held (about 300 ms) and what was
    decoded until this was reached. The app's sink drops at about the speed the song plays
    (for each dropped packet it sleeps the packet's playing time, kept within 2 to
    25 ms), so that is about as long as the answer took. A skip made since isn't ended
    by it. "Repeat this song" goes off, as Next always does.
  - Taking every song off what comes up (`SetUpcoming`) lets go of similar songs still
    being asked for, which would have put songs back.
  - `handle_transfer` asks for them when a plain list came over near its end: the ones the
    other device had lined up don't come with it.
  - Similar songs that come back unusable count as not had (`mark_next_unavailable`), so
    the same ones aren't asked for again with every song.

All are marked with a `Spotlight:` comment. Not changed: the account's Autoplay setting is
still read and its changes still noted, but nothing goes by them any more.

Run its tests with `cargo test -p librespot-connect similar`.

## The app hears from the player what it has on

The app asked Spotify's web service what plays and what comes up, also while this very player
had the music. That used up the number of requests Spotify allows in a day, and Next up went
empty when it ran out.

- `src/state/on_here.rs` (new): `OnHere` is the song, its list, what comes up without the
  hidden rows, shuffle and repeat. `ConnectState::on_here` reads it.
- `src/spirc.rs`:
  - `Spirc::on_here` is a watch channel with the latest of it, sent whenever it changed
    (`say_what_is_on_here`): after each thing the player deals with, and before Spotify is
    told. `None` while another device has the music.
  - `Spirc::skip_to` (`SpircCommand::SkipTo`) plays a song that is coming up, passing over
    the ones before it. The list, its shuffle and its repeat stay as they are.
  - `changes_told` and `note_change` count the times Spotify said that something changed on
    any device, so the app asks after that and not every few seconds.
- `src/state/tracks.rs`: `next_track_to` takes which of them it is, for a song that is coming
  up more than once. `repeats_from_now_on` is for repeat turned on or off during a queued song.
- `src/state/handle.rs`: `handle_set_repeat_context` failed during a queued song, with repeat
  noted as on but nothing coming round again. What follows the list is now worked out anew.
  Asked for what it already is, it changes nothing. `handle_shuffle` failed the same way when
  shuffle was turned off, with the shuffled songs still coming up. `goes_on_in_order`
  (`tracks.rs`) now goes on after the last song of the list that played, which `shuffle`
  (`options.rs`) keeps for it. A queued song that is also in the list no longer moves the
  place in the list for either.

Run its tests with `cargo test -p librespot-connect on_here`.

## A list that couldn't be loaded is tried again

`src/context_resolver.rs`: a list Spotify didn't send is left alone for an hour. The time since
was worked out backwards, which always gives none, so it was left alone until Spotlight closed.

## A song can be moved in as soon as it has begun

`src/spirc.rs`: `handle_seek` leaves out a place past the end of the song, and measured it
against the length of the song before until the player had said how long the new one is. The
move was dropped. `length_is_known` says whether it has.

## A song Spotify won't hand over isn't skipped

The player tells a song that can't play (`Unavailable`) from one Spotify won't hand over just now
(`Refused`, see librespot-playback's notes). On `Refused`, `src/spirc.rs` doesn't mark the song and
doesn't move on. The song stands where it was to start (`waiting_at`): loading while the player
tries again by itself, else paused. Word of a press that isn't the last one is passed over: the
player still has to answer that one. Every press of play and pause is passed on to the player, also
one this side takes for made already, as it may be behind. On a song that waits, play tries at once.

## Pause and play in quick succession

The player's word of a pause could arrive after play had been pressed again. It was believed over
the press, and the player's next word, that it plays, was passed over. The music then played while
this device said it was paused, so a pause did nothing. `Playing` is now believed after `Paused`
too: the player says both in the order they happened.

## A song put in front of Next up is the queued one

`set_upcoming` goes by which songs are in the rows. When a song was put in front that was coming up
already, it took the list's own for the new one, and the one left in its place for a song queued
by hand. Moved to another device, that one came next, so it was heard twice, and it stayed when
other music was started. One song in front of the rows as they were is now taken for the new one.

## A shuffled playlist keeps its order on another device

A handover names a playlist, and the device taking over asked Spotify for it and shuffled it
again, so every move changed what came next and what had been played. A plain list of songs
kept its order already.

Now the order comes along, from the other device's last report or from the handover:

- `src/state/options.rs`: `shuffle` puts the number it shuffled by, and the song it began with,
  in the device's own report (`context_metadata`). The same list shuffled by the same number
  comes out the same.
- `src/state/handed_over.rs`: `HandedOver` keeps that number (`dealt`), and `HandedOver::reported`
  prefers the report, as a handover can hold a shuffled playlist as it's written.
  `carry_on_in_order_of` puts the playlist's songs in the order they had once Spotify has sent
  them: the reported ones around the song playing, the rest as they were dealt. A device
  without this fix sends no number. The songs in its report, up to 80 to come, keep their order.
- `src/state/transfer.rs`: `deal_as` takes over the number before the list is there, and says it
  from then on, so music moved on at once still keeps its order on the next device.
  `leave_out_the_queue_of`: music handed to the device that has it had every queued song twice.
- `src/shuffle_vec.rs`: `put_in_order`.
- `src/spirc.rs`: `put_in_the_order_it_had`, once the playlist has come. Nothing is waited for or
  asked for beyond what a handover did already. A device that still waits for the playlist has no
  songs to come, which doesn't mean the list has ended (`HandedOver::whole`). It keeps what it
  was told when the same music is handed to it once more (`HandedOver::to_put_in_order_by`).
- `finish_transfer` (`src/state/transfer.rs`): a queued song playing was put down as a song of the
  playlist when that one is shuffled.

A song that isn't in the playlist any more, or a playlist that has changed, leaves the order as
Spotify and the shuffle give it for what can't be placed.

Run its tests with `cargo test -p librespot-connect handed_over`.

## Late word of the device before

A playlist was started on the PC and the iPhone picked 0.3 s later. The iPhone took the music and
stopped 0.07 s after that, and nothing played on either (27 December 2026, both logs). A device
reports that it has the music 0.2 s after it was asked to play. Until then Spotify says that the
music is on the device before, and the iPhone heard so just after it began: it took that for the PC
having taken the music back.

In `src/spirc.rs`:

- `MusicHere`: whether Spotify has been told that the music is here, and Spotify's own time as it
  was. It starts anew with each music this device is given. `handle_cluster_update` passes over
  word of another device from before that. Once the first report has gone out, or couldn't, word
  without a time and all later word is believed as before. If Spotify's answer to the report still
  names another device after such word, that was right, and the music stops here (`is_told`).
- `Spirc::let_go`: stops the music here and says when Spotify has been told everything about it.
  Spotlight waits for that before it asks another device to play, which helps devices without
  the above. A list still being asked for, for music started just before, isn't waited for
  (`SpircTask::load`).
- `tell_of_the_player`: what the player still has to say once the music has left isn't reported.
- A device asked for music it couldn't get stayed the active one, unknown to Spotify, and said how
  the music stopped as it left. That took the music from the device that had it. Asked through
  Spotify, to play or to take over the music, it now leaves at once, and it says nothing of music
  that never began (`nothing_began`, `MusicHere::is_known`, `leave`). Music that did begin stays
  when Spotify can't be told of it.

`src/spirc/two_devices.rs` has two players and a stand-in for Spotify (`StandIn` in `src/state.rs`,
only in tests), and hands them the messages in the order of the logs.

Run its tests with `cargo test -p librespot-connect two_devices`.

## What the other devices play

Spotify sends every connected player a message (`Cluster`) whenever something changes on any of the
account's devices: which one has the music, its song, position, songs to come, shuffle and repeat,
and all devices with their volume. The player only used the part about itself. Spotlight asked
Spotify's web service for the rest, which allows only so many requests in a day; after that the
player bar showed a song the iPhone had long finished (27 December 2026).

- `src/state/heard.rs`: `Heard` is that message in the words the app needs. The position is worked
  out for the moment it was heard, from Spotify's own time. Only devices music can be played on are
  listed, and always the one that has it.
- `Spirc::heard` in `src/spirc.rs`: the last one, for the app to follow. It is brought up to date
  before `changes_told` counts, by each message and by Spotify's answer when the player connects.
- Word from before the music began here (`MusicHere`) changes only the list of devices
  (`Heard::take`). When the music comes here or leaves, `say_what_is_on_here` says so at once, but
  only at that moment: on its way out this player is still the active one, and would otherwise wipe
  out the name of the device Spotify just said has the music.

- `Spirc::look_again` asks for it, for when word should have come and didn't: the song another device
  plays is over and nothing was heard of the next one. The player says again that it is there, as it
  does when it connects, and Spotify answers with what all devices play. That isn't one of the web
  service's requests. It does nothing while the music is here.

Run its tests with `cargo test -p librespot-connect heard`.

## A device that only listens, and laptops

A laptop may run Spotlight only to show and control what plays elsewhere, yet every list of devices
offered it as a place to play (28 December 2026).

- `ConnectConfig::takes_music` (default: true) in `src/state.rs`. Off, the player still connects
  and hears what the other devices play (`Spirc::heard`), but it registers as hidden, not
  controllable and unable to play, so neither Spotify's apps nor its web service list it. Tried with
  two players on a real account: word of every change went on arriving.
- In `src/spirc.rs` such a player refuses music that reaches it all the same (`TakesNoMusic`), from
  Spotify or from the app, and doesn't take up the music left off last as it connects.
- `ConnectConfig::is_laptop`: to Spotify a laptop is a computer like any other. The device says it is
  one in `metadata_map`, under `spotlight_form`, which Spotify passes on as it is. Other Spotlight
  apps read it as `DeviceThere::is_laptop` (`src/state/heard.rs`).

Run its tests with `cargo test -p librespot-connect no_music_is_played` and `cargo test -p librespot-connect laptop`.

## Hearts pressed on other devices

`src/hearts.rs` (new): `hearts(&session)` gives every song put into Liked Songs or taken out, on any
of the account's devices, as Spotify tells them all at once. It isn't counted among the web
service's requests. Call it before `Spirc::new`, so nothing is missed. It needs the vendored
librespot-core, which reads the message. Run its test with `cargo test -p librespot-connect hearts`.
