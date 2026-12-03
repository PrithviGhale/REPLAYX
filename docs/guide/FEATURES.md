# Features

> [!NOTE]
> This guide and its screenshots (sample data) describe **0.3.1-alpha.9**, available as an alpha prerelease. Points marked *alpha.9* were added in this release.

<p align="center">
  <img src="../images/replay.png" alt="Instant Replay page: replay length slider with the size of a saved replay, buffer progress and disk budget" width="49%">
  <img src="../images/video.png" alt="Video settings: display, resolution, frame rate, codec, quality presets and a storage estimate" width="49%">
</p>

## Instant Replay
Turn it on before you play. REPLAYX keeps a rolling window of the last 30 seconds to 30 minutes **on disk** (not in memory), bounded by a disk budget you choose. Press <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>F10</kbd> and the last moments are saved as a clip; buffering carries on, and overlapping saves are fine. Clips are joined from finished 2-second segments without re-encoding, so a 60-second replay is usually ready about a second after you press save. *alpha.9:* choose the length with a slider (30 seconds to 10 minutes in 15-second steps, then 15 and 30 minutes); it shows how much space a saved replay takes. At 1080p60 *Balanced*, 2 minutes is estimated at about 230 MB; the real size depends on the game (see Presets).

## Recording
<kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>F9</kbd> starts and stops a normal recording. If Instant Replay is running, the recording joins it instantly, without restarting capture or leaving a gap. Files are Matroska (`.mkv`), which survives crashes, and an interrupted session can be recovered from the Instant Replay page.

## Quality and hardware encoding
- **Exact output size:** 720p, 1080p, 1440p, 4K, your display's shape or custom. 1920 × 1080 always saves a 1920 × 1080 file; stretched 4:3 gameplay can be recorded full-frame.
- **Presets:** Performance, Balanced, High quality or a custom bitrate, with a *Recommended* tag for your hardware. *alpha.9:* each preset aims at an average bitrate on every encoder, so clip sizes follow their length. Balanced at 1080p60 targets 15 Mb/s; re-encoding one 60-second Fortnite clip averaged 15.8 Mb/s on Intel Quick Sync and 15.2 Mb/s on NVIDIA NVENC (about 223–233 MB per 2 minutes as Windows shows sizes). Very detailed scenes can briefly use up to 23 Mb/s.
- **Codecs:** H.264 (default, plays everywhere), HEVC and AV1 (about 25% smaller than H.264 at the same measured quality). Only codecs your PC can encode are offered, and REPLAYX never switches codec by itself.
- **Encoders:** NVIDIA NVENC, Intel Quick Sync and AMD AMF, chosen by real probes, with a CPU fallback. A storage estimate shows MB per minute, GB per hour and the recording time left on your drive.

## Microphone and Voice Enhancer

<p align="center">
  <img src="../images/audio.png" alt="Audio page: microphone with Voice Enhancer presets, noise suppression and Test mic, plus game and Discord on their own tracks" width="80%">
</p>

Your microphone is recorded on **its own track**, cleaned up by REPLAYX's own real-time processing:

| Preset | What it does |
| --- | --- |
| **Off** | Your microphone exactly as Windows delivers it. |
| **Natural** | Removes rumble and a little background noise; sounds like your mic, only cleaner. |
| **Clear** (recommended) | Removes background noise, makes words easier to understand, evens out levels gently. |
| **Broadcast** | A fuller, steadier "streamer" voice: warmth, presence, stronger compression, softer S sounds. |
| **Noise-Free** | The strongest background-noise removal, quiet between words. |

Noise suppression (Off, Light, Balanced, Strong) uses **RNNoise**; in our tests on speech mixed with fan noise it removed about 10, 17 and 25 dB of the noise while leaving the speech practically unchanged, using about 1% of one CPU core. **Test mic** plays you back live, switching between *Enhanced* and *Original* at the same loudness; **Compare** records one short take (kept in memory only) to hear both versions of the same words. Fine-tune gives you gain, a rumble filter, a soft gate, compressor, EQ and de-esser, and you can save your own presets. REPLAYX never changes your Windows microphone level.

## Separate audio tracks
The home page has a **microphone switch**: turn your microphone off and on in recordings with one click, also in the middle of a recording (the mute shortcut and the tray do the same). System sound, individual apps (game, Discord, music) and your microphone each get their own track, plus a full mix on track 1 so every player plays everything. New microphones and headsets are picked up automatically.

## Clips library and game detection

<p align="center">
  <img src="../images/clips.png" alt="Clips library: all clips with game, date, length, resolution and size, filters and sorting" width="49%">
  <img src="../images/clips-by-game.png" alt="Clips by game: one tile per game with its clip count and total length" width="49%">
</p>

REPLAYX recognises 140 games (Fortnite, Roblox, Valorant, Minecraft, Counter-Strike 2, Apex Legends, Call of Duty, Overwatch 2, League of Legends, Genshin Impact and more, plus games in Steam, Epic, Xbox and other store folders) by the name of the program in front. It never injects into or reads from games. Clips are saved as `Videos\REPLAYX\<Game>\<Game>_2026-11-07_21-30-12.mkv`.

Browse **All clips** or **By game**; sort by date, game, length, size or type; filter by game, type and dates; search; rename, change the game, export to MP4 or delete to the Recycle Bin. Each game shows its own icon, taken from the game installed on your PC or from its executable once you've played it. Nothing is downloaded.

## Games and playtime

<p align="center">
  <img src="../images/games.png" alt="Games page: playtime in the last 7 days, a daily chart, most played games and game tiles" width="80%">
</p>

The **Games** page shows how long you played each game today, yesterday, this week, this month, over the last 7 or 30 days, all time or any dates you choose, with a daily chart, your most-played games and a page per game. It counts only time while the game is the window in front and REPLAYX is running, skips idle stretches (15 minutes without keyboard or mouse, adjustable) and sleep, and stays on your PC. Pause it, exclude games, export it to CSV, clear it or turn it off in **Settings**.

## Crosshair Studio

*Not released yet.* This is on the `feature/crosshair-studio-v1` branch.

<p align="center">
  <img src="../images/crosshair.png" alt="Crosshair Studio: color, length, thickness, gap, opacity, center dot and outline controls beside a large live preview" width="80%">
</p>

A free crosshair overlay, built in, in **Tools → Crosshair Studio**.

- **Style:** start from one of 16 styles: Classic, Dot, Cross + dot,
  Precision, Circle + dot, T, Micro, Bold, Wide gap, Long lines, X, X + dot,
  Scope, Round dot, Box and Chevron.
- **Shape:** cross, T, circle, dot, box or chevron. Turn each of a cross's
  four lines on or off, and turn the whole crosshair by 0–90° (45° makes an
  X).
- **Look:** adjust color, length, thickness, gap, opacity, a square or round
  center dot, a ring around the center (with any shape) and an outline.
- **Preview:** a large preview shows exactly what appears on screen, over a
  dark, bright or split background, at actual size or zoomed.
- **Saving:** changes save automatically and show on screen at once.

**When it shows:**
- *In-game only* (default) shows it while a recognized game is in front. A
  quick Alt+Tab never makes it flicker.
- The page tells you when a recognized game is already running behind other
  windows (switch to it), and when a game was in exclusive full screen, where
  no window can show.
- *Always on* shows it everywhere.
- <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>F6</kbd> hides or shows it; you can
  change the shortcut. The shortcut is only taken while the crosshair is on.
- You can choose the display, and nudge the crosshair if your game's center
  differs.

**How it works:**
- It is a tiny native window that Windows draws over the game. REPLAYX draws
  it once per change; there is no render loop.
- It never takes focus, and mouse clicks go through it.
- It doesn't read or change the game.
- It shows over windowed and borderless full-screen games, not over
  exclusive full screen.
- REPLAYX's clips don't include it.

Design and measurements: [Crosshair Studio V1](../engineering/CROSSHAIR_STUDIO_V1.md).

## Status overlay and pop-ups

<p align="center">
  <img src="../images/settings-overlay.png" alt="Settings: status overlay with a live preview, pop-up switch and playtime tracking" width="80%">
</p>

Small icons in a corner of your screen show Instant Replay, your microphone and a red dot while recording (with an optional timer), over games, apps and the desktop. Since 0.4.1 they are part of the screen like any other window, so screen capture and REPLAYX's display recordings show them; **Settings → Status overlay → Hide from screen capture** keeps them out (NVIDIA's overlay and recording then pause while they are on screen). A short pop-up slides in for *Recording started*, *Instant Replay saved*, *Recording saved* or *Save failed*. Silent, click-through, never steals focus; both can be turned off.

## Updates
REPLAYX tells you when a new version is out: a dot on **Settings**, and a pop-up with what's new and an **Update Now** button. It downloads with visible progress, checks the publisher's signature, installs and restarts; your clips, settings and playtime stay. It never interrupts a recording or a save. Choose **Manual**, **Notify me** (default) or **Auto update** in **Settings → Updates**.

## Light on your games
While hidden in the tray, REPLAYX draws nothing and checks its status only every 2 seconds. The once-a-second game check costs about 17 µs (≈0.002% of one CPU core), and work after capture (joining clips, checks, thumbnails) runs below normal priority. Controlled synthetic proxy runs measured 2.9–3.3% overhead at 1080p60. Real-game overhead remains unresolved; see [Performance](../development/PERFORMANCE.md).

## Private by design
No account, telemetry, analytics or uploads. Recordings, settings, playtime and microphone tests stay on your PC. See [Privacy](PRIVACY.md).
