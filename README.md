# omamix

omamix is a PipeWire live mixer (version 0.1.0) for combining a capture device and per-app playback into one virtual microphone, Mix Mic, that other programs can record. The window loads the saved scene, edits strips, and, when built with `--features pipewire`, publishes Mix Mic until it closes. A window built without that feature keeps the null engine and says so. A build with `--features pipewire`, run as `omamix --headless --mix-mic`, publishes Mix Mic (`media.class` `Audio/Source/Virtual`, `node.name` `omamix.mix-mic`, `priority.session` 1) and removes it on exit. If that name is the default source, including a choice already stored at startup, omamix leaves the node published and does not attach it as a strip. If the default source cannot be read, Mix Mic is not published.

The omamix window is built with [egui](https://github.com/emilk/egui) (through eframe), the Rust immediate-mode GUI toolkit.

omamix targets any Linux workstation with PipeWire and working sound drivers. It does not assume a particular microphone, interface, or laptop. The hostnames, devices, and levels in [docs/AUDIO-BASELINE.md](docs/AUDIO-BASELINE.md) come from one example machine and are not defaults.

## Processing defaults

- Strip trim and fader start at 0 dB, pan at center, mute and solo off, strip enabled. The master fader starts at 0 dB. Listen level starts at 0 dB and is separate from the master fader. A 10 ms one-pole ramps later steps so they do not click.
- Each strip and the master publish block peak and RMS in dBFS. A sine at -20 dBFS reads -20 peak and about -23 RMS. Silence stays at -inf. Each strip and the master have a clip light that blinks at or above -0.1 dBFS, stays lit after a clip, and clears on click.
- The high-pass and the 10-band graphic EQ default to flat (every band at 0 dB, high-pass off). The bands are peaking sections, not shelves.
- The compressor on each strip and on the master defaults to bypass. Its generic settings are threshold -18 dB, ratio 4:1, attack 10 ms, release 100 ms, hard knee, makeup 0 dB. Gain reduction is published per strip and for the master.
- Noise reduction on each strip defaults to off (`nr_enabled` false, `nr_mix` 1.0). A scene file that omits those keys stays off. The stage is the pure-Rust RNNoise port (`nnnoiseless`), with that crate's built-in weights. No system library and no model file are required. It runs before the high-pass. An enabled strip adds 960 samples at 48 kHz (20 ms; other rates use the ceiling of that ratio) and Mix Mic reports that delay on top of the limiter. While any strip has noise reduction active, every other strip is delayed by the same 960 samples at 48 kHz (other rates use the ceiling of that ratio), engaging and releasing over 15 ms, so strips stay time aligned on Mix Mic and Mix Minus. With no noise reduction active, nothing is delayed. Playback strips have the same switch and start off.
- The master fader is applied before the master limiter. Raising the master above 0 dB compresses into the -1 dBTP ceiling instead of clipping. Mix Mic and Mix Minus both follow that order. Mix Minus keeps its own limiter. The optional test tone stays after the limiter and is scaled by the master fader, so the published mix level follows that fader.
- Listen has a separate level, `listen_trim_db`, default 0 dB, range -24 to +12 dB. It changes only the monitor. Mix Mic and Mix Minus are unchanged. The scene key is optional.
- Listen is how you hear the mix. A strip can be left out of Listen. That strip stays in Mix Mic and in recordings. There is still one monitor stream, not a per-strip headphone send. An old scene that still has `monitor_headphones` loads, and that flag does nothing and is not written back. A scene that omits `listen_exclude` loads it as false, and false is not written back. Record the mix from Mix Mic only. If a recorder also captures the Listen output, the mix is in the file twice and sounds phasey. omamix warns and does not change the recorder's links.
- Record writes the post-limiter master to a 32-bit float stereo WAV file. The Master panel has a Record button. The file goes in `$XDG_MUSIC_DIR/omamix` when that variable is an absolute path, otherwise `$HOME/Recordings/omamix`. The name is `omamix-YYYYMMDD-HHMMSS.wav` in UTC. Recording is not stored in the scene, and opening the app does not start it.
- The master limiter defaults to on: ceiling -1 dBTP, lookahead 5 ms (range 0 to 20 ms, where 0 ms is a clipper). Reported latency is the delay actually applied, in samples at the graph rate: 221 at 44.1 kHz, 240 at 48 kHz, and 480 at 96 kHz for that 5 ms default. A 0 ms request stays a clipper (0 samples) when the scaled cap is at least 1, and is stored as 5 ms when the cap is 0 (the cap is 27 at 48 kHz and 256 frames, and 0 at 48 kHz and 1 frame). ProcessLatency and port Latency publish the chain delay plus any noise reduction delay. With noise reduction off, that is this limiter count. While any strip has noise reduction on, they add 960 samples at 48 kHz, and the ceiling of that ratio at other rates. They follow rate, quantum, lookahead, chain, and noise-reduction changes. Mix Mic capture ports report that same published count: the adapter sets `monitor.passthrough`, and the link copies the filter output latency onto those ports. The adapter adds no further samples when its dsp rate matches the graph. A line `lookahead <ms>` on stdin sets the lookahead. A line `bypass limiter` chain-bypasses the limiter. With noise reduction off, the reported delay becomes 0. While any strip has noise reduction on, the reported delay stays the noise reduction delay. `bypass limiter off` clears that bypass. [`scripts/true-peak-proof.sh`](scripts/true-peak-proof.sh) checks the ceiling with ffmpeg.
- The master compressor and limiter are an ordered chain, compressor then limiter. The chain keeps the limiter last. A gain block can be inserted and is not in the default. Chain bypass is unity. The chain sum is the limiter delay unless that block is bypassed, and published latency adds the noise reduction delay (960 samples at 48 kHz) while any strip has noise reduction on. `scene.toml` stores `[[master.chain]]`. A file without that key loads this default. An unknown kind is skipped with a warning.
- Voice ducking defaults off. `scene.toml` may set `[ducking]` with `enabled`, `threshold_db`, `depth_db`, `attack_ms`, `release_ms`, `hold_ms`, and an optional `sidechain` role (`default` or `device:NODE`). A file without that table loads enabled false and the generic numbers: threshold -24 dB, depth 10 dB, attack 10 ms, release 200 ms, hold 250 ms. Those numbers are not a measured speech level. While ducking is on, strips other than the sidechain dip by the depth after the attack when the sidechain input is above the threshold, stay there for the hold, then return across the release. A strip can set `duck_exclude = true`. Ducking adds no samples. Reported Mix Mic latency adds 20 ms at 48 kHz while any strip has noise reduction on. While that delay is active, strips with noise reduction off are delayed by the same amount, so they stay time aligned. With no noise reduction active, nothing is delayed.

These rules have unit tests that do not connect to PipeWire.

## Prerequisites

- Rust **1.95** or newer. [`rust-toolchain.toml`](rust-toolchain.toml) selects the 1.95 channel, and `rust-version` is 1.95 because eframe 0.36 requires it. Edition 2024 itself needs 1.85.
- A display for the GUI build. On X11 the process loads `libxkbcommon-x11.so.0` before the window opens. It also loads Wayland, libxkbcommon, and EGL (`libEGL.so.1`). The headless build does not need a display or those libraries.
- For `--features pipewire`: `pkg-config`, clang, libclang, and **libpipewire >= 1.2** (`pkg-config --atleast-version=1.2 libpipewire-0.3`). pipewire-rs 0.10 with feature `v1_2_0` fails on libspa 1.0.x. [`crates/omamix-pw/build.rs`](crates/omamix-pw/build.rs) runs that check. Ubuntu 24.04 apt ships `libpipewire-0.3-dev` 1.0.5, which is too old. `cargo test --workspace` leaves the feature off, so it needs neither the library nor a running daemon.

Arch, GUI build:

```sh
sudo pacman -S rustup clang pkgconf pipewire libpipewire wayland libxkbcommon libxkbcommon-x11 mesa
```

Arch, headless build:

```sh
sudo pacman -S rustup clang pkgconf pipewire libpipewire
```

Debian/Ubuntu, GUI build (install `libpipewire-0.3-dev` only when that package is >= 1.2):

```sh
sudo apt install clang libclang-dev pkg-config libwayland-dev libxkbcommon-dev libxkbcommon-x11-0 libegl1 libgl1-mesa-dev
```

Debian/Ubuntu, headless build (same libpipewire rule):

```sh
sudo apt install clang libclang-dev pkg-config libpipewire-0.3-dev
```

## Build, test, and run

From the repo root. [`.github/workflows/ci.yml`](.github/workflows/ci.yml) runs `cargo test --workspace`, fmt, clippy, `bash scripts/check-agnostic.sh`, and on pull requests a whitespace diff check against the base branch. Locally you can mirror that and open the window on PipeWire:

```sh
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
bash scripts/check-agnostic.sh
cargo run -p omamix --features pipewire
```

Omitting `--features pipewire` (`cargo run -p omamix`) runs the null engine for UI and dev work and does not publish Mix Mic.

The `gui` feature is the default, so a normal build still links the window. A server build turns it off and links no eframe, egui, winit, or Wayland crates.

| Build | Command | System packages |
| --- | --- | --- |
| GUI (default) | `cargo build -p omamix` | Wayland, libxkbcommon, and EGL/Mesa. Add the PipeWire packages below when you also pass `--features pipewire`. |
| Headless | `cargo build -p omamix --no-default-features --features pipewire` | pkg-config, clang, libclang, and libpipewire >= 1.2. No Wayland, libxkbcommon, or Mesa dev packages. |

`cargo build -p omamix --features pipewire` keeps the default `gui` feature. That is the build the Arch package runs. `cargo build -p omamix --no-default-features` is the same headless binary with no PipeWire client, for a machine whose libpipewire is older than 1.2.

`cargo run -p omamix` opens the window. That build has no PipeWire client, so the window says the null engine is in use and Mix Mic is not published. `cargo run -p omamix --features pipewire` opens the same window on the PipeWire engine and publishes Mix Mic until the window closes. A binary built without `gui` has no window: running it with no arguments prints an error and exits. `--help` exits before any window:

```sh
cargo run -p omamix -- --help
```

With libpipewire >= 1.2:

```sh
cargo test -p omamix-pw --features pipewire
cargo test -p omamix --features pipewire
cargo build -p omamix --features pipewire
cargo run -p omamix --features pipewire -- --headless --mix-mic
```

Those feature tests build a local `pw_properties` object. They do not connect to a daemon. [`scripts/prove.sh`](scripts/prove.sh) is the private-socket check (execute it; do not source it). It builds with `--features pipewire --offline`, so fetch dependencies first, and it needs PipeWire, WirePlumber, pipewire-pulse, `pw-record`, and `parecord`:

```sh
bash scripts/prove.sh
```

The Arch package is `omamix-git` ([`PKGBUILD`](PKGBUILD)). `build` runs `cargo build --frozen --release -p omamix --features pipewire` and `package` installs `/usr/bin/omamix`, a desktop entry, and a user systemd unit. Its `source` is the unpinned public GitHub repo.

## Install and autostart

On a machine where the package (or an equivalent install) placed `omamix` on `PATH` and installed `omamix.service` under `/usr/lib/systemd/user`, enable the headless Mix Mic engine at login:

```sh
systemctl --user enable --now omamix.service
```

The service runs `/usr/bin/omamix --headless --mix-mic`, which loads the saved scene from the XDG config path when no `--strips` are given. Disable and stop it with:

```sh
systemctl --user disable --now omamix.service
```

Do not run the GUI (`omamix` with no `--headless` and no `--attach`) and this service together. Each PipeWire build publishes its own client and a virtual source named `omamix.mix-mic`. Two processes give two such sources, which makes recorders and default-source handling ambiguous. Use the service for always-on Mix Mic. To edit that running engine, start `omamix --attach`. Attach does not publish a second Mix Mic. If nothing is listening, attach prints an error and exits without publishing Mix Mic. Quit the attached window and the service's Mix Mic stays up. `omamix` with no flags still starts its own engine, which is the two Mix Mic case when the service is also up.

The service listens on `$XDG_RUNTIME_DIR/omamix.sock` (mode 0600) while Mix Mic is up. The window does not connect to that socket unless `--attach` is set. Listening does not change the mix. The unit file stays `ExecStart=/usr/bin/omamix --headless --mix-mic`.

Mute the mic from the window header or from `omactl`. The header button sits next to the engine line. It follows the one `DefaultSource` strip, or the one capture strip when there is no default strip. If several capture strips are in the scene and none is the unique default, the button is disabled and the header says to pick the mic strip's M. The per-strip M and S buttons stay. `omactl` is a second binary. It builds without the pipewire feature and it does not open a PipeWire client. It only talks to the socket the headless service already opened:

```sh
omactl status
omactl mute
omactl unmute
omactl toggle-mute
omactl toggle-mute --strip voice
```

`status` prints whether that strip is muted, plus its id and role (`DefaultSource` or `CaptureDevice`) and its scene name. `--strip` takes that id or that scene name when the mic strip is not unique. A missing socket prints an error and exits non-zero. It does not start an engine and it does not publish Mix Mic. `omamix toggle-mute` is the same toggle. The header and `omactl` set the strip mute flag. They do not write a source volume, a source mute, or any `default.*` metadata key.

This is a sample Hyprland bind. omamix does not install it and does not edit your binds. Add it yourself if you want Super+M to toggle the mic:

```
bind = SUPER, M, exec, omactl toggle-mute
```

`omactl presets` lists the saved preset names, one per line. `omactl preset` prints the running scene name. `omactl load-preset NAME` loads that file preset from the service's scenes directory into the running headless service. A name with spaces is one argument. The loaded scene becomes the live `scene.toml` through the existing autosave. An attached window switches to that preset and drops any edit that raced the load. An attached window from an older build should be restarted after updating. The built-in loudness starts in the window list are not files, and `omactl load-preset` does not load them. This writes no default source, sink, or volume.

```sh
omactl presets
omactl preset
omactl load-preset Stream
omactl load-preset "Late night"
```

This is a sample Hyprland bind. omamix does not install it and does not edit your binds:

```
bind = SUPER SHIFT, 1, exec, omactl load-preset Stream
```

This is a sample Waybar custom module. omamix does not install it and does not edit your Waybar config:

```json
"custom/omamix-scene": {
  "exec": "omactl preset",
  "interval": 5
}
```

## Usage

```text
omamix [--list]
       [--attach]
       [--headless] [--mix-mic] [--duration SECS] [--monitor-mix] [--tone]
       [--strips other] [--strips default]
       [--strips device:NODE] [--strips app:NAME:BINARY]
       [--save-scene] [--scene PATH] [--scene-name NAME]
```

`--list` prints capture devices (`Audio/Source`, `Audio/Source/Virtual`, `Audio/Duplex`) and playback streams (`Stream/Output/Audio`) and does not open a window. Omamix's own nodes are left out. Each line is tab-separated: kind, `node.name`, `node.description`, and for an app `application.name` and `application.process.binary`. The last field is a `--strips` value (`device:NODE` or `app:NAME:BINARY`).

`--attach` opens the window on the headless engine already listening at `$XDG_RUNTIME_DIR/omamix.sock`. It does not publish Mix Mic. Fader and scene edits go to that engine. If the socket is missing, omamix prints an error and exits without a Mix Mic of its own. Closing the window leaves the service's Mix Mic up. A build without the `gui` feature rejects `--attach` the same way: no audio client, non-zero exit.

`--headless` does not open a window. A binary built without the `gui` feature is headless only, and starting it without `--headless` prints an error. On a build without `--features pipewire` it exits and opens no audio client. `--mix-mic`, `--strips`, `--monitor-mix`, `--tone`, `--duration`, `--save-scene`, `--scene`, and `--scene-name` require `--headless`. `--duration 2` stops the process after two seconds. `--tone` writes a 440 Hz sine on Mix Mic for a recorder aimed at that node. `--monitor-mix` also publishes the monitor playback stream. `--strips` may be repeated. `default` uses the metadata name `default.audio.source`, or `default.configured.audio.source` when that name is absent. `device:` is a capture `node.name`. `app:NAME:BINARY` is `application.name` and `application.process.binary`. A headless start attaches the current default capture device to a strip when the scene has none, unless that device is Mix Mic. The window opens with exactly the strips in the live `scene.toml` and does not add a default source strip on startup or when you load a preset. You can still add Default source from the Source menu and Add strip. That default strip follows a later change of the default source, and it is not moved onto Mix Mic. If the default source is or becomes Mix Mic, omamix stays running and leaves Mix Mic published. A `device:` strip is linked as well. One capture port is copied to both sides. FL and FR are used when both exist. Otherwise the first two ports in port id order are used, and further channels are not summed. Mix Mic is never linked into the engine. `OMAMIX_DISABLE_AUTO_ATTACH=1` skips the headless automatic strip. If no default name is stored, or a `device:` name passed on the command line is not a capture node in the graph, omamix prints an error and exits 2.

`--save-scene` writes that command's scene before the audio client starts. The file is `$XDG_CONFIG_HOME/omamix/scene.toml`. When `XDG_CONFIG_HOME` is unset or empty, the file is `$HOME/.config/omamix/scene.toml`. `--scene PATH` uses that path for both the write and the load. User presets you save from the window are files under `$XDG_CONFIG_HOME/omamix/scenes/NAME.toml`, or `$HOME/.config/omamix/scenes/NAME.toml` when `XDG_CONFIG_HOME` is unset (typically `~/.config/omamix/scenes/`). The preset list shows each file's `NAME` (the filename without `.toml`), which is what Load preset opens. Names with spaces are allowed. Names containing `/`, `\`, or `..` are rejected. Nothing is written there until you save a preset from the window. `--scene-name NAME` loads that preset at a headless start instead of the live `scene.toml`. A missing preset prints an error and exits before the audio client starts. It does not remove or change `scene.toml`. `omactl load-preset NAME` switches a running service to a saved preset (see the omactl section). A headless start with no `--strips` and no `--scene-name` loads the live file when it is present. Strips are stored by role (`default`, `device:NODE_NAME`, `app:NAME:BINARY`, `other`), plus fader, trim, mute, and the EQ, compressor, limiter, and master-chain settings the scene already holds. PipeWire node ids are not stored. The write is a temp file in the same directory followed by a rename. The format is TOML via `serde` and `toml`, which are already in the workspace lockfile. An unreadable or invalid file prints a warning and the process starts from the CLI scene, which is empty when `--strips` was omitted. A saved `device:` name that is not a capture node on this machine becomes the default source and prints a warning.

The preset list also ends with two built-in loudness starts: Stream start -14 LUFS for YouTube, Twitch, and Kick, and Voice start -16 LUFS for podcasts and voice. Load preset on one changes only the master compressor (threshold -18 dB, ratio 3:1, knee 6 dB, attack 10 ms, release 150 ms, makeup +4 dB or +2 dB), turns the master limiter on at -1 dBTP with 5 ms lookahead, and turns LUFS on. A ceiling already stricter than -1 dBTP stays. Strips, faders, trims, EQ, and routing stay as they are. These are starting points. Integrated loudness depends on your input level and on how dynamic your speech or music is, so watch the `I` reading and set strip levels and the master fader by ear. The values are not checked against a broadcast meter. Built-ins are not files and do not appear in `--scene`.

```sh
cargo run -p omamix --features pipewire -- --list
cargo run -p omamix --features pipewire -- --headless --mix-mic --duration 2
cargo run -p omamix --features pipewire -- --headless --mix-mic --strips default --duration 2
cargo run -p omamix --features pipewire -- --headless --mix-mic --tone --duration 2 --monitor-mix --strips other
```

In the window, hover over any control to see what it does. A fader still accepts a drag or arrow keys (0.5 dB, Shift fine, PageUp/PageDown coarse). Double-click or Home sets 0 dB. Ctrl-click or the dB readout types a value. The scroll wheel does not change levels. Strip Trim and Level start at 0 dB, Pan at center (both channels stay at gain 1), with mute and solo off. The master Level fader starts at 0 dB. Listen volume starts at 0 dB and is separate from the master fader.

Each strip has an Effects section, collapsed until you open it. It holds a noise reduction switch and Amount (off, `nr_mix` 1.0), the 10-band graphic EQ (31.5 Hz through 16 kHz, +/-12 dB), a high-pass switch and cutoff, and the compressor (enable, threshold, ratio, attack, release, Makeup gain). Amount and the compressor sliders stay visible while those switches are off, and the stored values stay. The section also shows that strip's gain reduction. The master section has the same EQ, with a switch for the whole EQ and a Flat button that puts every band back at 0 dB and turns the high-pass off. The high-pass cutoff stays on screen and is greyed while High-pass is off. Below it, the master chain is an ordered list. Each block has a Bypass checkbox and Up and Down buttons when that block can move. The limiter stays last. The line under the list is the chain's reported latency in milliseconds. The master compressor uses the same controls, and the master gain reduction is shown under them. The limiter row is labeled Limiter, with ceiling, lookahead, Reset ceiling, and Reset lookahead. Moving a control turns the whole EQ on. Turning the EQ off keeps the stored bands and publishes a flat curve. Every edit goes through the same command path as the faders, marks the scene dirty, and is written by the existing autosave. A scene file that has no EQ, compressor, or chain keys loads flat and bypassed, with the default chain (compressor, then limiter).

The master panel starts with LUFS, Scope, and Spectrum switches, next to the Master label, and a Mix Minus for calls checkbox in that same row. LUFS, Scope, and Spectrum default off. With all three off, the window does not add loudness, waveform, or spectrum readings. Turning LUFS on draws momentary, short-term, integrated loudness, and sample peak under the master meters. Reset integrated clears the integrated reading. Turning LUFS off and on clears it too. While LUFS is off, the reader is not fed. Turning Scope on draws the master waveform and a waveform on each strip. Turning Spectrum on draws a 32-band FFT bar plot under the master scope (or on its own when Scope is off). It runs in the window on the same master scope samples and does not change the mix. An attached window uses the same switches and the same widgets. The headless service measures them only while an attached client has asked, and a client that never asks still receives the previous levels reply. The master section also has a Ducking switch, a Triggered by menu (Auto, the default source, or a capture strip), and the threshold, depth, attack, release, and hold fields. Those fields stay on screen while Ducking is off, and the stored values stay. Each strip has a Don't duck checkbox (`duck_exclude`). It stays on screen while Ducking is off and only changes the mix while Ducking is on. Those edits autosave with the rest of the scene. The strip row also has a pan slider (center is both channels at unity), a Route to omamix checkbox on application strips, and a route label. There is no headphone checkbox. Listen is how you hear the mix. A strip whose peer rate differs from the mix shows that rate. The header and the master panel count null tap cycles, short cycles, non-finite samples, quantum changes, and the last quantum. If one app records both Mix Mic and the Listen output, the header and the panel name that app and say to capture only Mix Mic. The checkbox sends that app through the mix at the strip fader, EQ, and compressor. The monitor checkbox is labeled Listen. Directly under it, a Listen on menu picks the sink, then Listen volume is a fader from -24 dB to +12 dB. It defaults to 0 dB, ignores the scroll wheel, and is stored as `listen_trim_db`. The header shows xruns and listen underruns, overruns, and fill. The master panel does not repeat those counters. A Listen rate fault stays in the Listen group, where the sink is chosen. The scene key is still `monitor_mix`. Listen stays off until you turn it on. While it is on, the panel shows the sink you are listening on, and it can warn about hardware mic monitoring, speaker feedback, or a Bluetooth hands-free profile. When the live `scene.toml` is missing, the window opens a first-run setup before the mixer. An existing scene file skips it, and an attached window does not run it against a service that already has a scene. The setup lists capture nodes and playback sinks with a short role and the node description. The role comes from PipeWire properties (`device.form-factor`, `device.id`, `device.bus`, and the BlueZ profile), not from a product name. A single headphone-like or combo sink starts selected. Several of those, or only speakers, or unknown properties, leave Listen unselected. The same combo, speaker, and Bluetooth hands-free hints as the mixer appear when that output is selected. Three checkboxes start off: turn Listen on for the chosen output (this stores `monitor_mix` and `monitor_sink`, and `default` still locks the sink the same way), add other desktop audio, and enable the microphone high-pass at 80 Hz. Confirm writes `scene.toml` through the usual save and applies that scene through the usual replace. Skip, or closing the window, keeps today's start: the automatic default capture, Listen off, and no new scene file. A later save stores `setup_done = true`. A file that omits that key is already done, so an older scene does not open the setup again. Mix Minus for calls starts off (`publish_mix_minus` false). A scene file that omits the key stays off. Turning it on publishes a second virtual source, `node.name` `omamix.mix-minus`, description Mix Minus, `media.class` `Audio/Source/Virtual`. Turning it off drops that node. Each strip has a Leave out of Mix Minus checkbox (`mix_minus_exclude`, default false, and a missing key loads false). It stays on screen while Mix Minus for calls is off and only changes the second bus while that switch is on. While Mix Minus for calls is on, the panel says: Point the call app at Mix Minus, not Mix Mic. omamix does not change the call app's microphone and does not write a default source. The call path also uses Route to omamix on that app's strip and Listen on the mix, so the far end is heard only in Listen. Mix Minus is the mix of audible strips that are not excluded, with the same master fader and its own limiter at the same published settings as the master limiter. It does not share limiter state with Mix Mic, and it does not include the master EQ, the master compressor, or the test tone. While the checkbox is off, that second bus and that second limiter do not run, and Mix Mic stays on today's path. Own-engine close and service stop drop Mix Minus with the rest of the owned graph. Closing an attached window does not. Reported Mix Mic latency is unchanged. Mix Minus port latency, when the node is published, is the limiter delay plus noise reduction only when an included strip has noise reduction on (960 samples at 48 kHz, and the ceiling of that ratio at other rates). An excluded strip's noise reduction does not add to that count. The header shows how many outside clients are listening to Mix Mic. The window header has a preset name field, Save preset, a preset list, Load preset, and Refresh presets. Above the strips, Refresh sources rescans devices and apps, and a Source menu picks what Add strip will add. After the first catalog snapshot, when a new app starts playing and no strip, auto-route rule, or prior dismiss covers it, a banner offers Add strip, Add and route, or Dismiss. Nothing is added silently. Saving writes a named file under the scenes directory and leaves the live autosave path unchanged. Loading applies the preset through the same replace path as fader edits and marks the live `scene.toml` dirty so autosave catches up.

## Auto-route rules

An application strip has an Always route this app checkbox. Ticking it stores a rule for that app's `application.name` and `application.process.binary`. When the app plays and the scene has no strip for it, the window adds the strip. `route_to_omamix` defaults to true, so the stream moves into omamix the same way as Route to omamix. A strip you already added is not changed. If you remove a strip while that app is still playing, it stays gone until the app stops and starts again. Unticking the checkbox removes that exact rule. Broader rules, a custom strip name, and route off are edited in the scene file. Rules travel with the scene, so a preset with none has none. The window applies them, including `--attach`. A headless service with no window open does not. `omactl auto-route list` prints the rules and does not write them, because the window owns the scene and would overwrite a socket edit.

```toml
[[auto_route]]
binary = "firefox"
strip_name = "browser"

[[auto_route]]
application_name = "Music Player"
binary = "player-bin"
route_to_omamix = false
```

## Layout

```text
crates/omamix-core/   scene, dB math, fader, meters, DSP (no PipeWire)
crates/omamix-pw/     audio engine; PipeWire filter and headless loop behind the feature
crates/omamix/        binary; eframe window behind the gui feature (default on)
docs/                 spec, architecture, testing, audio baseline
scripts/prove.sh      private PipeWire procedure
scripts/rate-matrix.sh  Mix Mic at 44100, 48000, and 96000 and quanta 32, 64, 256, and 1024
scripts/true-peak-proof.sh  limiter ceiling check
scripts/listen-quality-proof.sh  headless Listen check; skips unless OMAMIX_LISTEN_PROOF=1, not in CI
scripts/check-agnostic.sh   CI guard against machine-specific names in code
PKGBUILD              Arch package omamix-git
```

- [docs/SPEC.md](docs/SPEC.md): product spec
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): UI toolkit, PipeWire approach, example host snapshot
- [docs/TESTING.md](docs/TESTING.md): v1 definition of done
- [docs/AUDIO-BASELINE.md](docs/AUDIO-BASELINE.md): read-only measurement from one example laptop (devices and levels are not defaults)

## License

MIT. See [LICENSE](LICENSE).
