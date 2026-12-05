#!/usr/bin/env bash
# UNVERIFIED. The pipewire CI job runs scripts/ci-smoke.sh only.
# This file is not invoked there, and it was not run for this change.
set -euo pipefail
if [ -z "${BASH_VERSION:-}" ]; then
  echo "scripts/listen-quality-proof.sh needs bash" >&2
  exit 1
fi
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  echo "run scripts/listen-quality-proof.sh; do not source it" >&2
  return 1
fi
echo "UNVERIFIED: listen-quality-proof is not part of the pipewire CI job" >&2
if [ "${OMAMIX_LISTEN_PROOF:-}" != "1" ]; then
  echo "UNVERIFIED: set OMAMIX_LISTEN_PROOF=1 to attempt the private-daemon check" >&2
  exit 0
fi
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
for tool in cargo pipewire pw-dump pw-record python3 pkg-config; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "listen-quality-proof: missing $tool" >&2
    exit 1
  fi
done
if ! pkg-config --atleast-version=1.2 libpipewire-0.3; then
  echo "listen-quality-proof: libpipewire >= 1.2 is required" >&2
  exit 1
fi
libdir=$(pkg-config --variable=libdir libpipewire-0.3 || true)
if [ -n "${libdir:-}" ]; then
  export LD_LIBRARY_PATH="${libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi
if [ -n "${OMAMIX_LISTEN_BIN:-}" ]; then
  BIN=$OMAMIX_LISTEN_BIN
else
  cargo build -p omamix --features pipewire
  BIN=$ROOT/target/debug/omamix
fi
RUNTIME=$(mktemp -d /tmp/omamix-listen.XXXXXX)
export XDG_RUNTIME_DIR=$RUNTIME
export XDG_CONFIG_HOME=$RUNTIME/config
export XDG_STATE_HOME=$RUNTIME/state
export XDG_DATA_HOME=$RUNTIME/data
export PIPEWIRE_LOG_SYSTEMD=false
export DISABLE_RTKIT=1
export OMAMIX_DISABLE_AUTO_ATTACH=1
unset PIPEWIRE_REMOTE || true
unset PIPEWIRE_RUNTIME_DIR || true
unset PULSE_RUNTIME_PATH || true
mkdir -p "$XDG_CONFIG_HOME/omamix" "$XDG_STATE_HOME" "$XDG_DATA_HOME"
SOCKET=$RUNTIME/omamix-private-0
pwpid=
ompid=
cleanup() {
  if [ -n "${ompid:-}" ]; then
    kill "$ompid" 2>/dev/null || true
    wait "$ompid" 2>/dev/null || true
  fi
  if [ -n "${pwpid:-}" ]; then
    kill "$pwpid" 2>/dev/null || true
    wait "$pwpid" 2>/dev/null || true
  fi
  rm -rf "$RUNTIME"
}
trap cleanup EXIT
python3 - "$ROOT/docs/private-pipewire.conf" "$RUNTIME/pipewire.conf" <<'PY'
import pathlib, sys
src, dst = sys.argv[1:]
text = pathlib.Path(src).read_text()
extra = """
    { factory = adapter
        args = {
            factory.name     = support.null-audio-sink
            node.name        = listen-driver-a
            node.description = "Listen driver A"
            media.class      = Audio/Sink
            audio.position   = [ FL FR ]
            node.force-quantum = 512
            object.linger    = true
        }
    }
    { factory = adapter
        args = {
            factory.name     = support.null-audio-sink
            node.name        = listen-driver-b
            node.description = "Listen driver B"
            media.class      = Audio/Sink
            audio.position   = [ FL FR ]
            node.force-quantum = 1024
            object.linger    = true
        }
    }
"""
needle = "context.objects = ["
at = text.find(needle)
if at < 0:
    sys.exit("listen-quality-proof: private config has no object list")
insert = at + len(needle)
text = text[:insert] + extra + text[insert:]
pathlib.Path(dst).write_text(text)
PY
pipewire -c "$RUNTIME/pipewire.conf" &
pwpid=$!
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  if [ -S "$SOCKET" ]; then
    break
  fi
  sleep 0.25
done
if [ ! -S "$SOCKET" ]; then
  echo "listen-quality-proof: private socket was not created" >&2
  exit 1
fi
export PIPEWIRE_REMOTE=omamix-private-0
SCENE=$XDG_CONFIG_HOME/omamix/scene.toml
cat > "$SCENE" <<'EOF'
version = 1
name = "listen-proof"
setup_done = true

[master]
fader_db = 0.0
listen_trim_db = 0.0
monitor_mix = true
monitor_sink = "private-sink"
limiter_enabled = true

[[strips]]
role = "other"
name = "tone"
EOF
"$BIN" --headless --mix-mic --tone --duration 12 --scene "$SCENE" &
ompid=$!
sleep 2
WAV=$RUNTIME/listen.wav
pw-record --target private-sink "$WAV" &
rec=$!
sleep 10
kill "$rec" 2>/dev/null || true
wait "$rec" 2>/dev/null || true
python3 - "$WAV" <<'PY'
import math, struct, sys, wave
path = sys.argv[1]
with wave.open(path, "rb") as handle:
    rate = handle.getframerate()
    channels = handle.getnchannels()
    width = handle.getsampwidth()
    frames = handle.readframes(handle.getnframes())
if width != 2 or channels < 1 or rate < 8000:
    sys.exit("listen-quality-proof: unexpected wav")
count = len(frames) // (width * channels)
if count < rate:
    sys.exit("listen-quality-proof: recording is shorter than one second")
samples = []
for index in range(count):
    off = index * width * channels
    value = struct.unpack_from("<h", frames, off)[0] / 32768.0
    samples.append(value)
body = samples[rate // 5 :]
energy = sum(sample * sample for sample in body) / len(body)
rms = math.sqrt(energy)
expect = 0.2 / math.sqrt(2.0)
if rms <= 0.0:
    sys.exit("listen-quality-proof: silence")
db = 20.0 * math.log10(rms / expect)
if abs(db) > 1.0:
    sys.exit(f"listen-quality-proof: rms {db:.2f} dB")
jumps = 0
for left, right in zip(body, body[1:]):
    if abs(right - left) > 0.5:
        jumps += 1
if jumps > len(body) // 1000:
    sys.exit(f"listen-quality-proof: discontinuities {jumps}")
print("listen-quality-proof: rms ok, jumps", jumps)
PY
echo "UNVERIFIED: this run is outside CI" >&2
