# omamix: PipeWire live mixer with a virtual mic

Requested by Tim, 2026-10-11 ~1:08 AM MT, via Kit. Owner: Coda (Software Dev). Language: Rust (Tim's pick).
**Platform:** any Linux workstation with PipeWire (plus WirePlumber or another session manager where needed) and working capture/playback. **Example dev host (not a product requirement):** XPS15-OMARCHY (Arch-based Omarchy, Hyprland/Wayland, PipeWire + WirePlumber, pipewire-pulse). Local UI and graph checks may still run on that laptop.

The working name pw-mixer is **omamix**.

## Problem

Tim records screen videos and streams (YouTube, X, Rumble browser studio) with his voice over desktop music (an mpv OST player, browser tabs, Strudel in the browser). He needs one app where he can: pick sources, set levels, process them, see what the sound looks like, and get ONE mixed virtual mic that any app (browser studio, OBS, Omarchy's gpu-screen-recorder) can pick as its input. Existing tools split this across Easy Effects, pavucontrol/wiremix, qpwgraph, and OBS; Tim tried a pactl-loopback script chain and rejected it as too fiddly.

## What we learned (hard requirements fall out of these)

- **Mic level is per machine, not a default.** Gain differs from one system to another. omamix does not assume a level and does not bake one in. Each input fader starts at 0 dB, and the user sets it. MEASURED by Tim on XPS15-OMARCHY, 2026-10-11 (live mic test attended by Tim; exact command not recorded). Example from one machine only, not a default or target gain. Speech peaked at −14.4 dBFS with no clipping (see [AUDIO-BASELINE.md](AUDIO-BASELINE.md)). No code uses it as a gain. Per-channel input trim (±24 dB) is there when a scene needs it. The cubic-to-dB conversion itself is specified: a PipeWire slider at 40% is about −24 dB (`linear = cubic³`).
- UNVERIFIED: **Tim reported**, on XPS15-OMARCHY, that headphone volume is a hardware knob on that machine's interface, so what he hears is not what's recorded. ALSA on that adapter exposes PCM playback only (no headphone element), which is consistent with that report. The knob position was not read. Another system may have no such device. The app must show true output meters and offer a "hear the final mix" monitor.
- UNVERIFIED: **Tim reported** that gpu-screen-recorder's `default_input` captured silence when the default source was a pactl module-remap-source virtual mic, and that it worked when that source was named explicitly. This session did not re-test that. The virtual mic must be a real PipeWire Audio/Source/Virtual node (media.class Audio/Source/Virtual, owned by the app), and must be tested as the system default source with gpu-screen-recorder, Chromium/Firefox getUserMedia, and OBS.
- PipeWire volume sliders are cubic (40% is about −24 dB). Show dB everywhere, not just percent.
- Tim hates mouse-wheel-over-slider changing volume by accident. The scroll wheel never changes a fader or slider value; it scrolls the panel. Faders use drag, arrow keys, or a typed readout.
- Apps appear/disappear as they start and stop playing; routing must persist per app (by application.name / binary) and re-attach automatically.

## v1 scope (must have)

1. Channel strips. Add a source as a strip: any capture device (mic) or any playback app/stream (captured per app, not whole-desktop). Optional "all other desktop audio" strip, which attaches each remaining playback stream on its own and never monitors the sink. Streams that already have a strip, and every node omamix owns, stay out of that strip so they are not mixed twice. A leftover node named `omamix.headphone.<id>` is still owned and stays out.
2. Per strip: fader in dB, mute, solo, peak + RMS meter, pan, input gain (±24 dB).
3. Per strip effects (in this order, each toggleable): noise reduction (mic), high-pass, 10-band graphic EQ, compressor, limiter.
4. Master bus: EQ, then the master fader, then an ordered effect chain whose default is the compressor and then the limiter. The fader is ahead of the limiter, including on Mix Minus (that bus keeps its own limiter and applies the same fader before it), so a master above 0 dB compresses into the ceiling instead of clipping. Listen trim (`master.listen_trim_db`, default 0 dB, range -24 to +12) is applied only on the monitor after the listen ring and does not change Mix Mic or Mix Minus. The chain keeps the limiter last; a gain block may sit ahead of them and is not in the default; chain bypass is unity and reports 0; reported latency is the sum of the blocks and equals the applied delay; `master.chain` in the scene is optional, and an unknown kind is skipped with a warning. The limiter defaults ON, ceiling −1 dBTP, lookahead 5 ms, range 0 to 20 ms; 0 ms is a clipper on the master and is stored as 5 ms when the scaled 0 ms cap is 0; that cap is 27 at 48 kHz and 256 frames and reaches 0 only on a tiny quantum; the demotion is logged and is not restored when the quantum grows; ProcessLatency is the applied master delay in samples at the current graph rate (221, 240, and 480 at 44.1 kHz, 48 kHz, and 96 kHz for the 5 ms default; 0 when the 0 ms clipper is running or the limiter block is chain-bypassed), and ProcessLatency also adds the noise reduction delay (882, 960, and 1920 at 44.1, 48, and 96 kHz) while any strip has noise reduction on, so a bypassed limiter then leaves that delay rather than 0, with ns 0, and it is updated when the rate, quantum, lookahead, or chain changes; output port Latency is the upstream rate plus that delay; input port Latency is the delay alone; Mix Mic capture ports report that same end-to-end delay (the chain count plus any adapter delay; the adapter adds 0 at a matching dsp rate) because `monitor.passthrough` copies the filter output latency across the link, and the capture ports follow the same rate, quantum, lookahead, and chain changes. Loudness meter (momentary, short-term, and integrated LUFS) plus peak, off unless `master.show_lufs` is set, a scope off unless `master.show_scope` is set, and a master FFT spectrum off unless `master.show_spectrum` is set. None of these displays changes the mix.
5. Output: the master appears as a virtual mic ("Mix Mic") usable as the default source. Listen is how you hear the mix. Each strip can be left out of Listen (`listen_exclude`, default false, omitted from the scene when false). That strip stays in Mix Mic and in recordings. Soloing an excluded strip silences Listen. There is still one monitor stream, not a per-strip headphone send. An old scene may still set `monitor_headphones`; the key loads, does nothing, and is not written back.
6. Visuals: live waveform/oscilloscope per strip and for master when scope is on, plus an optional master FFT spectrum.
7. Presets: save/load a full scene (sources, levels, effects), e.g. "Voice + OST", "Strudel live". User presets are TOML files under `$XDG_CONFIG_HOME/omamix/scenes/` or `$HOME/.config/omamix/scenes/` (often `~/.config/omamix/scenes/`). The list uses each file's basename without `.toml`. The window restores the live `scene.toml` on launch and does not auto-add a default capture strip on startup or when loading a preset; headless mode may still add one when the scene has no capture strip. Auto re-attach apps when they start playing. The window may also offer a banner to add a newly appeared app as a strip (separate from auto-route rules).
8. Clean teardown: quitting removes every node/link it created; nothing left behind in PipeWire, no changes to the user's default sink/source unless he opts in.

The Master panel Record button writes the post-limiter mix to a 32-bit float stereo WAV file (format tag 3) at the live sample rate. The folder is `$XDG_MUSIC_DIR/omamix` when that variable is set, non-empty, and absolute, otherwise `$HOME/Recordings/omamix`. The name is `omamix-YYYYMMDD-HHMMSS.wav` in UTC. Nothing is created until Record is pressed. The scene does not store recording state. A recording started in the service keeps going if the window closes. Stopping it, or shutting the service down, finishes the file.

Auto-route rules sit with item 7. A scene can name an app by `application.process.binary`, `application.name`, and/or `node.name`. Comparison is the whole string, ignoring case. When that app is playing and the scene has no application strip for it, the window adds the strip and, unless the rule says otherwise, routes it into omamix. A strip that is already there is not changed. The rules are `[[auto_route]]` tables on that scene, so a preset without them has none. An older scene file loads with no rules. A headless service with no window open does not apply them.

## Later (v2+)

- Ducking (music dips when voice is present).
- FLAC, file rolling past the WAV size cap, and a recordings browser.
- Hotkeys / CLI (`omamix scene "Voice + OST"`), tray or Omarchy bar widget.
- Per-track recording for post.

## Tech direction

Decided in [ARCHITECTURE.md](ARCHITECTURE.md): Rust, egui/eframe, pipewire-rs with an in-process DSP chain. Mix Mic is an app-owned `Audio/Source/Virtual` adapter. The mix itself is one `pw_filter` (`omamix.mix-engine`) whose outputs feed that adapter. DSP stages sit behind a trait. Noise reduction is the pure-Rust RNNoise port, off unless a strip enables it. Optional LV2 comes later. PipeWire filter-chain / a full LV2 host is not the v1 engine.

Package: plain cargo build for dev. The Arch package is `omamix-git` (`PKGBUILD` in the repo): unpinned Origin git source, `cargo fetch --locked`, `cargo build --frozen --release -p omamix --features pipewire`, and an install of `/usr/bin/omamix`. Arch repository packages only, no AUR dependency. Runtime depends are `pipewire`, `libpipewire`, `glibc`, `wayland`, `libxkbcommon`, and `mesa`. `pipewire` is the daemon. `readelf` NEEDED does not list it.

## Definition of done for v1

- On any machine: add a capture device, a music player, and a browser tab as strips; set each input's level; master limiter on. XPS15-OMARCHY is only an example of one such setup.
- Pick the virtual mic in (a) Chromium getUserMedia (webrtc mic test page), (b) Firefox getUserMedia, (c) Omarchy screen recording via gpu-screen-recorder with the virtual mic as default source, (d) OBS. All four capture voice + music at the set balance, no silence, no doubling.
- Meters match what's measured in the recorded file (ffmpeg ebur128) within ~1 dB.
- Quit leaves PipeWire as it was (pw-dump diff clean).
- Gates per Tim's rules: reviewers + Smoke QA on the same head SHA before any merge link goes to Tim.

## Machine / dev setup

- Cloud agents can write and unit-test the code anywhere. Real PipeWire graph checks need a machine with a live session (any Linux host; one example is Tim's XPS15-OMARCHY).
- Cursor My Machines (optional): Tim may clone the repo on a physical dev laptop and run `agent worker start --name xps15-omarchy` in that folder (add `--computer` if the agent should drive the desktop for UI checks). That worker name is an example, not a requirement.
- Do NOT touch a user's audio defaults, Easy Effects config, or desktop binds without asking. No sudo without the machine owner (floating-terminal password prompt).
- Note: Kit retired a previous script approach; an old copy may exist on a dev machine for reference only, outside this repo.
