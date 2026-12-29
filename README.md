# Rosorah Studio

Free, open-source streaming and recording studio for **Windows and Linux**. It aims to be an
easier all-in-one alternative to running OBS, a chat bot and an alert service side by side:
scenes, multistreaming, unified chat, alerts and automations live in one app.

![What viewers see: a game with Rosorah's chat, sub goal and raid alert widgets](docs/screenshots/stream.png)

**[Download the latest release](https://github.com/iBustcherries/RosorahStudio-releases/releases/latest)**
· Windows 10/11 installer, Fedora `.rpm`, Ubuntu/Debian `.deb`

## What's new in 0.61.0

- **A new output engine that works like OBS, using a fraction of the processor:** Rosorah now
  encodes inside itself straight from the graphics card instead of handing every frame to FFmpeg
  programs. On Linux with VA-API the finished frame never leaves the graphics card (a 1080p60
  recording took about a quarter of the processor time it did). Every platform gets its own
  connection inside Rosorah too.
- **Streams ride out a slow connection like OBS:** when a platform can't keep up, Rosorah drops the
  least important frames first (never sound or keyframes) instead of falling behind until it
  reconnects.
- **Performance details** (Help) shows how much of the processor Rosorah and its FFmpeg programs
  use, and each platform's bitrate, backlog and dropped frames, logged to a file while you're live.
- The previous engine is still there as **Classic** in Settings > Video & recording, and Rosorah
  uses it by itself when the new one can't start.

## 0.60.0

- **Games keep more of their frame rate with NVIDIA (Windows):** the NVIDIA encoder now gets
  frames through Direct3D 11, and while a game is captured, Rosorah and its encoder wait behind
  the game on the graphics card.
- **Auto (prefer GPU) picks the best encoder:** it tries your best graphics card's encoder first,
  tells you when an old NVIDIA driver forces software, and can use Intel Quick Sync on Windows.
- **Streams don't end when the encoder falls behind** for a moment, such as when a game starts.
- **League of Legends:** game capture shows the League client between matches, then the next
  match.
- **Headphone monitoring no longer stutters on Linux.**

## 0.59.0

- **Change your category right under the stream title:** the Stream panel shows your Twitch and
  Kick category with its box art. Search as you type, and one click sets the game on both
  platforms at once, keeping your title.

## Screenshots

| | |
|---|---|
| ![The studio: chat, scenes, canvas preview and mixer](docs/screenshots/studio.png) | ![Alerts and automations](docs/screenshots/alerts.png) |
| **The studio** with unified chat, scenes, the canvas and the mixer | **Alerts & automation**: one list of alerts grouped by event |
| ![The widget studio](docs/screenshots/widgets.png) | ![Chat widget themes](docs/screenshots/chat-themes.png) |
| **Widget studio** with a live preview | **Chat widget** in a few of its themes |

![Alert card themes](docs/screenshots/alert-themes.png)

*Names in these pictures are made up.*

## Features

- **Scenes and layers**: game, window, screen and camera capture, NDI and Spout, images, videos and playlists,
  browser sources, text with 68 bundled fonts, widgets, scenes inside scenes, crop, align and group
  tools, layer effects, colour correction, masks and a green-screen key.
- **Main and vertical videos**: a second canvas for TikTok, YouTube Shorts and Reels, with linked
  scenes.
- **Capture**: automatic game capture on Linux (Vulkan/OpenGL, with Vulkan frames kept on the graphics
  card) and Windows (Windows Graphics Capture), PipeWire desktop and window capture, cameras and DroidCam, per-app sound.
- **Sound**: mixer with per-scene volumes, noise suppression, gate, compressor, EQ and more,
  monitoring, delay and six recording tracks, with a DRM free track and a choice of track for
  each platform.
- **Themes**: make and share your own look with simple theme files.
- **Recording and streaming**: hardware encoders (AMD/NVIDIA, with a software fallback),
  multistreaming to Twitch, YouTube, Kick, TikTok and custom RTMP, a replay buffer, a Go live
  checklist and a virtual camera.
- **Accounts and chat**: Twitch, YouTube and Kick sign-in, titles and categories, automatic stream
  keys, unified Twitch/YouTube/Kick/TikTok chat with moderation, emotes and colour emoji.
- **Alerts and automations**: follows, subs, gifts, bits and Kicks, raids, channel points, Super
  Chats, donations (StreamElements, Streamlabs, Ko-fi) and chat commands trigger alerts, sounds,
  chat replies, scene switches and widget updates, and paid messages can be read aloud. Guided setup,
  built-in sounds and animations, bot accounts and timers.
- **Widgets**: chat, alerts, goals, now playing (follows your music app), timers, counters, polls,
  checklists, schedules, credits, QR codes and more, in 26 themes.
- **Studio Mode, transitions and projectors**: prepare a scene before sending it live; cut, fade,
  wipe, move and stinger transitions; projector windows and Multiview.
- **Hotkeys, remote control and scripts**: system-wide hotkeys, Stream Deck / Touch Portal / phone
  apps (including tools made for OBS), and sandboxed Lua scripts.
- **"I'm live" announcements** to Discord, Bluesky and Threads, and a ready-to-send post on X.
- **Projects**: profiles, automatic backups, recording recovery, and OBS and Firebot import.

See [the roadmap](docs/roadmap.md) for what's planned and current limits.

## Install

| System | File | Install |
|---|---|---|
| Windows 10/11 | `Rosorah-Studio-<version>-Setup.exe` | Run the installer (Windows may warn because it's unsigned) |
| Fedora 44 | `rosorah-studio-<version>-1.fc44.x86_64.rpm` | `sudo dnf install ./rosorah-studio-<version>-1.fc44.x86_64.rpm` |
| Ubuntu 24.04+ / Debian 13+ | `rosorah-studio_<version>-1_amd64.deb` | `sudo apt install ./rosorah-studio_<version>-1_amd64.deb` |

Each release includes `SHA256SUMS.txt`. Rosorah checks for new versions and can install them
for you (Settings → Advanced → Updates). Builds are unsigned.

## Build from source

Rust 1.90+, GStreamer (with the base plugins) and GLib/GIO development packages, pkg-config and a
native toolchain. Run `cargo build --release --locked`. The native capture source is under
`native/`, and the installer and package scripts are under `packaging/`.

## Privacy

Account connections are optional. See the [Privacy Policy](https://ibustcherries.github.io/Rosorah-Studio/privacy.html)
for how Rosorah handles account information, chat, recordings and connected services.

## License

Rosorah Studio's original project code is licensed under the [GNU General Public License, version 3 only](LICENSE) (`GPL-3.0-only`), except where a file or component carries a different license notice. You may use, modify, and redistribute the covered code under that license. Distributed binaries must be accompanied by corresponding source as required by GPLv3.

Third-party dependencies, vendored code, fonts, and media retain their respective licenses and notices. This license does not grant rights to third-party content you capture or stream, and does not require your recordings or broadcasts to be GPL-licensed merely because you created them with Rosorah.
