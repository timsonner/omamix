#!/usr/bin/env bash
# UNVERIFIED. The pipewire CI job runs scripts/ci-smoke.sh only.
# This file is not invoked there.
set -euo pipefail
if [ -z "${BASH_VERSION:-}" ]; then
  echo "scripts/tap-rate-proof.sh needs bash" >&2
  exit 1
fi
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  echo "run scripts/tap-rate-proof.sh; do not source it" >&2
  return 1
fi
echo "UNVERIFIED: tap-rate-proof is not part of the pipewire CI job" >&2
if [ "${OMAMIX_TAP_PROOF:-}" != "1" ]; then
  echo "UNVERIFIED: set OMAMIX_TAP_PROOF=1 to attempt the private-daemon check" >&2
  exit 0
fi
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
for tool in cargo pipewire pw-dump pw-record pw-cat pw-link python3 pkg-config; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "tap-rate-proof: missing $tool" >&2
    exit 1
  fi
done
if ! pkg-config --atleast-version=1.2 libpipewire-0.3; then
  echo "tap-rate-proof: libpipewire >= 1.2 is required" >&2
  exit 1
fi
libdir=$(pkg-config --variable=libdir libpipewire-0.3 || true)
if [ -n "${libdir:-}" ]; then
  export LD_LIBRARY_PATH="${libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi
if [ -n "${OMAMIX_TAP_BIN:-}" ]; then
  BIN=$OMAMIX_TAP_BIN
else
  cargo build -p omamix --features pipewire
  BIN=$ROOT/target/debug/omamix
fi
RUNTIME=$(mktemp -d /tmp/omamix-tap-rate.XXXXXX)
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
playpid=
cleanup() {
  if [ -n "${playpid:-}" ]; then
    kill "$playpid" 2>/dev/null || true
    wait "$playpid" 2>/dev/null || true
  fi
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
old = "default.clock.allowed-rates = [ 48000 ]"
needle = "default.clock.rate = 48000"
if old not in text:
    if needle not in text:
        sys.exit("tap-rate-proof: clock rate line missing")
    text = text.replace(
        needle,
        needle + "\n    default.clock.allowed-rates = [ 48000 ]",
        1,
    )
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
  echo "tap-rate-proof: private socket was not created" >&2
  exit 1
fi
export PIPEWIRE_REMOTE=omamix-private-0
SCENE=$XDG_CONFIG_HOME/omamix/scene.toml
cat > "$SCENE" <<'EOF'
version = 1
name = "tap-rate"
setup_done = true

[master]
fader_db = 0.0
monitor_mix = false
limiter_enabled = true

[[strips]]
role = "other"
name = "player"
EOF
"$BIN" --headless --mix-mic --duration 20 --scene "$SCENE" &
ompid=$!
sleep 2

prove() {
  local rate=$1
  local label=$2
  python3 - "$RUNTIME/tone-$label.wav" "$rate" <<'PY'
import math, struct, sys, wave
path, rate = sys.argv[1], int(sys.argv[2])
seconds = 12
count = rate * seconds
with wave.open(path, "wb") as handle:
    handle.setnchannels(2)
    handle.setsampwidth(2)
    handle.setframerate(rate)
    frames = bytearray()
    for index in range(count):
        sample = int(round(math.sin(2.0 * math.pi * 1000.0 * index / rate) * 0.2 * 32767.0))
        frames += struct.pack("<hh", sample, sample)
    handle.writeframes(frames)
PY
  pw-cat --playback --rate "$rate" --channels 2 --format s16 "$RUNTIME/tone-$label.wav" &
  playpid=$!
  sleep 1
  player=$(pw-dump | python3 -c '
import json, sys
nodes = json.load(sys.stdin)
for node in nodes:
    if node.get("type") != "PipeWire:Interface:Node":
        continue
    props = node.get("info", {}).get("props", {})
    if props.get("application.process.binary") == "pw-cat" or props.get("application.name") == "pw-cat":
        if props.get("media.class") == "Stream/Output/Audio":
            print(node["id"])
            break
')
  engine=$(pw-dump | python3 -c '
import json, sys
nodes = json.load(sys.stdin)
for node in nodes:
    if node.get("type") != "PipeWire:Interface:Node":
        continue
    props = node.get("info", {}).get("props", {})
    if props.get("node.name") == "omamix.mix-engine":
        print(node["id"])
        break
')
  if [ -z "${player:-}" ] || [ -z "${engine:-}" ]; then
    echo "tap-rate-proof: player or engine missing" >&2
    exit 1
  fi
  pw-link "$player" "$engine" || true
  wav=$RUNTIME/mix-$label.wav
  pw-record --target omamix.mix-mic --rate 48000 --channels 2 --format s16 "$wav" &
  rec=$!
  sleep 10
  kill "$rec" 2>/dev/null || true
  wait "$rec" 2>/dev/null || true
  kill "$playpid" 2>/dev/null || true
  wait "$playpid" 2>/dev/null || true
  playpid=
  python3 - "$wav" "$label" <<'PY'
import math, struct, sys, wave
path, label = sys.argv[1], sys.argv[2]
with wave.open(path, "rb") as handle:
    rate = handle.getframerate()
    channels = handle.getnchannels()
    width = handle.getsampwidth()
    raw = handle.readframes(handle.getnframes())
count = len(raw) // (width * channels)
if count < rate * 8:
    sys.exit(f"tap-rate-proof: {label} recording is short")
samples = []
for index in range(count):
    off = index * width * channels
    if width == 2:
        value = struct.unpack_from("<h", raw, off)[0] / 32768.0
    else:
        value = struct.unpack_from("<f", raw, off)[0]
    samples.append(value)
body = samples[rate: rate * 9]
zeros = 0
run = 0
for sample in body:
    if abs(sample) < 1.0e-6:
        run += 1
        zeros = max(zeros, run)
    else:
        run = 0
if zeros > 2:
    sys.exit(f"tap-rate-proof: {label} zero run {zeros}")
window = body[: rate]
re = [0.0, 0.0]
im = [0.0, 0.0]
bins = [1000.0, 2000.0]
for freq, slot in zip(bins, range(2)):
    step = 2.0 * math.pi * freq / rate
    acc_r = 0.0
    acc_i = 0.0
    for index, sample in enumerate(window):
        acc_r += sample * math.cos(step * index)
        acc_i -= sample * math.sin(step * index)
    re[slot] = acc_r
    im[slot] = acc_i
fund = math.hypot(re[0], im[0])
harm = math.hypot(re[1], im[1])
if fund <= 0.0:
    sys.exit(f"tap-rate-proof: {label} no fundamental")
ratio = harm / fund
if ratio > 10 ** (-50.0 / 20.0):
    sys.exit(f"tap-rate-proof: {label} harmonic ratio {ratio}")
print(f"tap-rate-proof: {label} fundamental present, harmonic ratio {ratio:.6f}, zero run {zeros}")
PY
}

prove 44100 client44100
prove 48000 client48000
echo "UNVERIFIED: this run is outside CI" >&2
