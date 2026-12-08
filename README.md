<h1 align="center">UFO Gallery</h1>
<p align="center">See your VRChat photos in VR the moment you take them, like the screen at a photo studio.<br>
A <a href="https://github.com/soumt-r/UFOverlay">UFOverlay</a> add-on.</p>
<p align="center"><a href="README.ko.md">한국어</a></p>

<p align="center"><img src="docs/images/gallery.png" width="640" alt="One large photo on top, five thumbnails below with page buttons on both sides"></p>

## What it does

- **New photos appear at once.** Take a photo in VRChat and it shows up large, on page 1. It waits while the game is still saving the file.
- **One large photo, five thumbnails.** Point at a thumbnail to show it large. The buttons on either side flip pages.
- **Wheel / stick:** over the large photo it steps through photos; over the strip it flips pages. Up means newer.
- **Header buttons:**
  - **Copy** puts the photo on the clipboard. You can paste it into a chat app, an image editor or Explorer.
  - **Show in folder** opens Explorer with the file selected.
  - **Newest** jumps back to the latest photo. It only shows when you're not on the latest one.
- **Motion.** A new photo comes in with a camera-shutter flash and pushes the thumbnails along. Pages slide, photos crossfade, and pictures fade in as they finish decoding. Turn it off with `animations = false`.
- **Both hands.** Each hand is its own pointer.

## Install

1. In UFOverlay go to **Settings → Add-ons → Open**. Put `UfoGallery.exe` there, either directly or as `UfoGallery\UfoGallery.exe`.
2. Switch it on in **Settings → Add-ons**. It starts with UFOverlay from then on.

## Settings

`UfoGallery.toml` is created next to the exe on first start:

```toml
# Empty: the folder set in VRChat, else Pictures\VRChat
folder = ''

# Subfolders to skip: a folder name (skipped wherever it is)
# or a path inside the photo folder, like '2024-01'
ignore = ['Framed']

# Panel size (1 = 1200 x 869 px)
scale = 1.0

# Slides and fades. false: everything changes at once
animations = true
```

When `folder` is empty, it uses the folder set in VRChat (`picture_output_folder` in VRChat's
`config.json`), or `Pictures\VRChat` if none is set. Subfolders (`2026-12\...`) are
included, except the ones in `ignore`. Use single quotes for Windows paths
(`folder = 'D:\Photos\VRChat'`). `%USERPROFILE%` style variables work. Restart the
add-on after a change.

Other command-line options:

- `--onscreen` puts the panel on the desktop, to try it without a headset.
- `--folder <path>` watches a different folder.
- `--no-ask` starts it off-screen without the "run anyway?" prompt.

## Keeping it light

- One small exe (about 310 KB). It uses Direct2D and WIC from Windows and has no other dependencies.
- **No network code.**
- **No polling.** One thread sleeps in `ReadDirectoryChangesW` until a file appears. The UI
  thread sleeps until a message arrives, and it redraws only when something changes.
  It draws frames on a timer only while something is moving, at about 90 fps, or 45 fps
  for a hover glow. Then it goes back to sleep.
- **Decoding** runs on a single background-priority thread (lowest CPU, I/O and memory
  priority). It decodes only the photos on screen and the next page, and scales them down
  to the size they are shown at. One decode makes both the large view and the thumbnail.
  When you page away, the photos you skipped are dropped from the queue.
- **Bounded memory.** It keeps at most 6 large photos and 60 thumbnails, and drops the least recently used.

Measured on my machine (release build, 25 photos at 3840 × 2160):

| | CPU |
|---|---|
| Idle | 0.0 ms/s (at most 1–3 Windows timer ticks a minute) |
| A new 4K photo arrives | ~60 ms once |
| Flip a page (5 thumbnails + prefetch) | ~110–160 ms once |
| Laser sweeping over the thumbnails nonstop | ~20 ms/s |
| Memory | ~57 MB working set |

## Build

```powershell
.\build.ps1 --release     # cargo build at below-normal priority, -j 6
```

The result is `target\release\UfoGallery.exe`. It needs Rust (MSVC) and Windows 10 or later.

## License

MIT
