# Ember

**An optimized music player for your streaming platform.** Ember plays YouTube Music, Spotify and Apple Music in one light desktop app, for Windows and Mac. It's free.

![Ember's Home page, with lyrics following the song on the right](docs/screenshots/home.webp)

**[Download the latest release](https://github.com/Taxents/Ember/releases/latest)** · [How to install](#download)

## Bring your own service

Sign in with the service you already use, and your library, playlists and recommendations are there. You can stay signed in to all three: click your account at the bottom of the sidebar to switch. Each service keeps its own queue, so you pick up where you left off.

| Service | What you need |
|---|---|
| **YouTube Music** | Any account, free ones included |
| **Spotify** | Spotify Premium, plus a one-time setup in Spotify's developer dashboard. Ember shows you the steps |
| **Apple Music** | An Apple Music subscription |

## Light on your computer

A music player spends most of its life in the background, so Ember does as little as possible there.

| | Memory |
|---|---|
| **YouTube Music** | About 145 MB |
| **Spotify or Apple Music** | About 230 MB, because their songs play in the service's own player (Spotify is an estimate) |
| **Minimized** | Under 5 MB |

While minimized it also sits at 0% CPU and 0% GPU, even with music playing.

## What it does

### Lyrics, word by word

Lyrics light up as they're sung, in the side panel or full screen. In full screen, the background takes its colours from the cover and moves with the music.

![Full screen, with the cover on the left and large lyrics on the right](docs/screenshots/fullscreen.webp)

### Colours from the cover

The window's accent colour follows the song that's playing. If you'd rather keep Ember's own amber, you can turn this off in Settings.

![An album page in the colours of its cover](docs/screenshots/album.webp)

### See what you've been listening to

Your top artists and songs, from the last week to all time. It's one history across all your services, and it's stored only on your computer.

![Top artists of the last month](docs/screenshots/artists.webp)

### Live radio

Tune in to stations from around the world, starting with the ones near you. Search by station, city or country.

![Radio stations in and around Ghent](docs/screenshots/radio.webp)

### Music that keeps going

Start with one song or artist and Ember lines up more like it. On YouTube Music you can also steer it, towards songs you know or ones you don't.

![An artist's page](docs/screenshots/artist.webp)

### Playlists

Ember suggests songs that fit your playlist. Moving from another service? Paste a link to a public playlist or open a file, check the matches, and it's made for you.

![A playlist](docs/screenshots/playlist.webp)

### And also

- **Listen Along:** listen with friends in perfect sync, even if they use a different service.
- **Equalizer:** ten bands, with presets for bass, vocals and treble. It works with YouTube Music and Apple Music.
- **Discord:** show your friends what you're playing, or turn it off in Settings.

## Download

Everything is on the [latest release](https://github.com/Taxents/Ember/releases/latest) page. After the first install, Ember tells you when there's a new version and installs it when you say so.

### Windows

Download **EmberSetup.exe** and run it.

### Mac

You need a Mac with Apple silicon and macOS 14.2 or later.

1. Download **Ember.dmg**, open it, and drag Ember to Applications.
2. Open Ember. macOS will refuse the first time, because the app isn't notarized by Apple.
3. Go to **System Settings › Privacy & Security**, scroll down, and choose **Open Anyway**.

You only have to do this once.
