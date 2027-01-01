# Why this crate is here

This is librespot-core 0.8.0 from crates.io with one addition, in `src/dealer/protocol.rs`, and three
smaller changes.

Spotify tells every device of an account at once when a song is put into Liked Songs or taken
out, over the connection the player has anyway. The message's payload is JSON as plain text.
librespot takes every payload that is text for base64, so it gave up on it with "failure during
data parsing". Now text that isn't base64 but is a JSON object is passed on as JSON.

`hearts.rs` in the vendored librespot-connect reads it.

To move to a newer librespot: put its `src` here and make that change again, unless librespot
does it itself by then. The test `a_payload_can_be_plain_json` says whether it's there.

In `src/authentication.rs` an `expect(deprecated)` is an `allow`, as what it expects isn't deprecated
in the version built here, which gave a warning.

`build.rs` no longer looks up a git commit. librespot tells Spotify the commit it was built from,
which within this repository would be Spotlight's. It now says what the crate from crates.io says.

## An account without Premium

librespot closed the whole app, with `exit(1)`, as soon as Spotify said that the account has no
Premium. In `src/session.rs` `check_catalogue` now ends the session instead, `premium` says whether
the account has it, and `is_no_premium` tells that apart in an error. `Spirc::new` in the vendored
librespot-connect gives it as the reason, and its task ends when it's said later.

Test it with `cargo test --manifest-path vendor/librespot-core/Cargo.toml no_premium`.
