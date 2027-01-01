# Spotlight

A Spotify player for Windows, the Mac and Linux that feels instant. It's native Rust and Slint
with no browser inside, it animates at your monitor's full refresh rate, and when you leave it
alone it all but disappears: no frames drawn, next to no CPU, and its idle memory handed back.

**You need Spotify Premium.** Spotify only lets apps like this one play music for Premium
accounts, and the Spotify app you make while setting up only works if the account that made it has
Premium. With a free account, Spotlight can't play anything.

## Install

Download **`Spotlight-1.13.0-Setup.exe`** from the
[latest release](https://github.com/Beroris/spotlight/releases/latest) and run it. It installs for
your account, adds Spotlight to the Start menu and can start it in the tray when you sign in.
Uninstall it from Settings → Apps.

Rather not install anything? Take **`Spotlight-1.13.0-Portable.exe`** instead. It runs from
anywhere and keeps its settings in a "Spotlight settings" folder beside itself.

You need Spotify Premium and Windows 10 (version 1809) or later, 64-bit.

### On a Mac

Download **`Spotlight-1.13.0-macOS.zip`**, open it and drag Spotlight into Applications. It's for
Macs with Apple silicon (M1 or later) on macOS 11 or later. The app isn't signed by Apple, so the
first time, macOS refuses to open it: go to System Settings → Privacy & Security and press
**Open Anyway** beside Spotlight.

### On Linux

Download **`Spotlight-1.13.0-Linux-x86_64.tar.gz`**, unpack it and run its install script:

```sh
tar -xzf Spotlight-1.13.0-Linux-x86_64.tar.gz
Spotlight-1.13.0/install.sh
```

It installs for your user, without root, and adds Spotlight to your app launcher. Settings live in
`~/.local/share/spotlight`. `install.sh --uninstall` takes it away again and keeps them. It runs
on 64-bit Intel and AMD PCs with Ubuntu 22.04, Debian 12, Fedora 36 or anything newer (glibc 2.35
or later), on X11 or Wayland.

On the Mac and Linux, the tray, global shortcuts and the update check are Windows only for now:
to update, install the new download over the old one.

## Updating

Spotlight looks for a new version when it opens and once a day. When one is out, a dot appears on
the Settings button, and the update waits at the top of Settings. Press **Update**: it downloads
the new version, checks it against the release, installs it and opens Spotlight again, with your
settings and sign-in as they were. The portable copy replaces itself and keeps its name, so
shortcuts to it keep working.

You can also check by hand in Settings → General, or turn the daily check off there. Running a
newer Setup over an older Spotlight works too.

## Connect Spotify

Spotlight signs in through a Spotify app of your own, which takes a minute to make. The setup
guide walks you through it the first time Spotlight opens, and opens again whenever you're
signed out. By hand:

1. Open the [Spotify developer dashboard](https://developer.spotify.com/dashboard), sign in
   with your Premium account and create an app. If you already have one, you can use that.
2. Add this redirect URI to it, exactly:

   ```text
   http://127.0.0.1:5543/callback/
   ```

3. Tick Web API, save, and paste the app's Client ID into Spotlight.

Your browser then opens twice: once to let Spotlight see your music, and once more, through
librespot's own sign-in on `http://127.0.0.1:5544/login`, to play it on this PC.

## What's in it

- **Home** with your mixes and favorite artists first, and **Recently played** beside Next up,
  with the songs played here and on your other devices.
- **Your library**: playlists and Liked Songs, a filter for any list (Ctrl+F), and one box to
  search songs, artists, albums and playlists or jump to one of your own (Ctrl+K).
- **Goes back the way you came**: the Back arrow, Alt+Left or the mouse's Back button retrace
  every page.
- **Undo** for clearing Next up, unliking a song or deleting a mix.
- **Make playlists** and add songs to them, and save songs to Liked Songs.
- **Right-click a song**, also in Next up and Recently played, to play it next, queue
  it, go to its artist or album, start its radio or copy its link.
- **Artist pages** with their best-known songs, newest albums and similar artists. Play takes
  every song they have.
- **Mix lists together**: right-click a playlist, artist or album and add it to the mix, and
  Spotlight shuffles all their songs into one list, carrying on from the song playing. Drag
  the lists in the mix into order: the higher one is, the more of its songs come up. Save a mix
  and it waits on Home.
- **Never runs dry**: put on one song, or play a list to its end, and Spotlight carries on
  with songs like it for as long as you let it. That is Spotify's Autoplay, and Settings can
  turn it off.
- **Synced lyrics**, big in the middle of the window, that follow the song. Click a line to
  jump to it.
- **Picks up where you left off**: open Spotlight and the last song is there, paused at the same
  spot, with the same songs coming up, shuffle and repeat as you left them. Press play to carry on.
- **Your year**: Spotify never counts what Spotlight plays, so Spotlight keeps its own count.
  Home has a page with your minutes, your top songs, artists and albums, and a bar for each
  month, for any year or for all time.
- **Saved songs**: the songs you play are kept on disk, 10 GB of them unless you change it, so
  a replay starts at once and uses no data.
- **Counts your plays elsewhere too**: send what you play to ListenBrainz, or to a
  [hub of your own](#a-hub-at-home) that adds up every device.
- **A mini player** that stays on top while you work. Drag it anywhere, double-click it to come back.
- **Both sidebars resize**: drag their edges, double-click to reset.
- **Plays here or anywhere**: Spotlight is a Spotify Connect device called "Spotlight PC", and it
  can control your other devices too. A song, a skip or a heart on one shows up here at once. It
  never takes over playback on its own, and a computer that should only be the remote can stay
  out of every list of devices.
- **Fits into Windows**: the media controls by the volume and on the lock screen, play and skip
  buttons on the taskbar preview, media keys and your own global shortcuts.
- **Assistants can drive it**: switch on control from other apps and Claude, or any assistant that
  speaks MCP, can play what you ask for ("play NF"), skip, pause and tell you what's on.
  [Control from other apps](docs/control-from-other-apps.md) has the setup.

## A hub at home

Your year counts the computer it runs on. To count every device together, run the small
`spotlight-hub` program on one computer at home that stays on. Each Spotlight sends its plays
there and gets everyone's back, and nothing leaves your home network. It isn't in the
downloads: it's in this repository's `hub` folder and you build it yourself.
[A hub at home](docs/home-hub.md) has the steps and what it keeps.

## Build from source

You need a Rust toolchain on Windows.

```powershell
cargo build --release
```

To build both release files into `dist/`, install [Inno Setup 6](https://jrsoftware.org/isinfo.php)
(`winget install JRSoftware.InnoSetup`) and run:

```powershell
pwsh scripts/package-windows.ps1
```

### On a Mac

`sh scripts/package-macos.sh` builds `dist/Spotlight.app` and the zipped download beside it.

### On Linux

Spotlight runs on X11 and Wayland, with the desktop's media controls (MPRIS) and sound through
PipeWire, PulseAudio or ALSA. You need a Rust toolchain, a C compiler and the development files
for ALSA, OpenSSL, fontconfig, Wayland and xkbcommon. Then, to build it and install it for your
user, with a launcher entry and icon and without root:

```sh
scripts/package-linux.sh --install
```

Leave out `--install` to only build, into `dist/linux` and the download beside it.
`scripts/package-linux.sh --uninstall` takes the install away again.

## Notes

- Settings, the sign-in, saved covers and songs, your mixes, where the music was left and what was
  played here live in `%LOCALAPPDATA%\Spotlight`, or in "Spotlight settings" beside the portable
  copy. The sign-in tokens are stored unencrypted. To erase it, switch on
  Developer options in Settings, then use Reset app data on the Developer page.
- Spotify doesn't count songs that Spotlight plays: they don't reach your Spotify listening
  history or Wrapped, or a Last.fm account you linked to Spotify. Spotlight keeps its own list for
  Recently played, and sends your plays to ListenBrainz or your own hub only if you connect one.
  The downloads can't send to Last.fm: that needs a build with your own Last.fm API key.
- If Spotlight ever closes on an error, what went wrong is in `crash.log` in that same folder.
- The update check asks GitHub's public API for the latest release. It sends nothing about you.
- "Report a problem" in Settings opens a form on GitHub in your browser. The address has Spotlight's
  version and your system's in it, and nothing is posted until you press Submit there.
- Sound goes through librespot. The Web API login asks Spotify for these permissions:
  `app-remote-control`, `streaming`, `user-read-email`, `user-read-private`,
  `user-read-playback-state`, `user-modify-playback-state`, `user-read-currently-playing`,
  `playlist-read-private`, `playlist-read-collaborative`, `playlist-modify-public`,
  `playlist-modify-private`, `user-library-read`, `user-library-modify` and
  `user-read-recently-played`.

## Support

Spotlight is free. If you enjoy it, you can [support me on Ko-fi](https://ko-fi.com/beroris).

## License

GPL-3.0. See [LICENSE](LICENSE). The Geist font in `assets/fonts` keeps its own SIL Open Font
License. The changed copies of librespot (MIT) and Slint's winit backend in `vendor` keep their own
licenses, and each folder's `SPOTLIGHT-CHANGES.md` says what was changed.
