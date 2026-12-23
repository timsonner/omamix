# omamix

omamix is a PipeWire live mixer for Linux. It combines your microphone and per-app audio into one virtual microphone, Mix Mic, that recording, streaming, and call apps can use. Each strip has its own level, trim, pan, mute, and effects, and the master bus adds EQ, compression, and a true-peak limiter.

![omamix mixer with Mic, Music, Browser, and Discord strips, LUFS, scope, and spectrum](docs/screenshots/omamix-master-spectrum.png)

![omamix Mic and Music strips with Effects expanded and master panel](docs/screenshots/omamix-strip-effects.png)

## Install

Requirements: Rust 1.95 or newer, PipeWire with libpipewire 1.2 or newer, and a display.

Arch Linux, from the [`PKGBUILD`](PKGBUILD) in this repo (package `omamix-git`):

```sh
git clone https://github.com/timsonner/omamix.git
cd omamix
makepkg -si
```

Build from source, Arch build packages:

```sh
sudo pacman -S rustup clang pkgconf pipewire libpipewire wayland libxkbcommon libxkbcommon-x11 mesa
```

Build from source, Debian/Ubuntu build packages (libpipewire 1.2 or newer; Ubuntu 24.04 ships 1.0.5, which is too old):

```sh
sudo apt install clang libclang-dev pkg-config libpipewire-0.3-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-0 libegl1 libgl1-mesa-dev
```

Build and install the binary:

```sh
cargo build -p omamix --features pipewire --release
install -Dm755 target/release/omamix ~/.local/bin/omamix
install -Dm755 target/release/omactl ~/.local/bin/omactl
```

## Quick start

1. Run `omamix` to open the mixer.
2. Use the Source menu and Add strip to add your microphone and the apps you want in the mix.
3. Set levels with the strip faders, and use M to mute a strip.
4. In your recording, streaming, or call app, pick Mix Mic as the microphone.
5. Hover over any control to see what it does.

Keep Mix Mic running without the window:

```sh
systemctl --user enable --now omamix.service
omamix --attach
```

Mute the mic from a key binding or the terminal with `omactl toggle-mute`. Do not run the plain `omamix` window and `omamix.service` at the same time, because each publishes its own Mix Mic.

## Learn more

- [docs/SPEC.md](docs/SPEC.md): product spec
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): UI toolkit, PipeWire approach, example host snapshot
- [docs/TESTING.md](docs/TESTING.md): v1 definition of done
- [docs/AUDIO-BASELINE.md](docs/AUDIO-BASELINE.md): read-only measurement from one example laptop (devices and levels are not defaults)

## License

MIT. See [LICENSE](LICENSE).