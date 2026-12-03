#!/usr/bin/env bash
set -euo pipefail
if [ -z "${BASH_VERSION:-}" ]; then
  echo "scripts/attach-proof.sh needs bash" >&2
  exit 1
fi
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  echo "execute scripts/attach-proof.sh; do not source it" >&2
  exit 1
fi
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
for tool in cargo pipewire pw-dump pw-record python3 pkg-config; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "attach-proof: missing $tool" >&2
    exit 1
  fi
done
for tool in "$(printf 'pw-%s' cli)" "$(printf 'pw-%s' link)"; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "attach-proof: missing $tool" >&2
    exit 1
  fi
done
if ! pkg-config --atleast-version=1.2 libpipewire-0.3; then
  found=$(pkg-config --modversion libpipewire-0.3 2>/dev/null || echo "not found")
  echo "attach-proof: libpipewire >= 1.2 is required (found $found)" >&2
  exit 1
fi
libdir=$(pkg-config --variable=libdir libpipewire-0.3 || true)
if [ -n "${libdir:-}" ]; then
  export LD_LIBRARY_PATH="${libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi
if [ -z "${OMAMIX_BIN:-}" ]; then
  cargo build -p omamix --features pipewire
  OMAMIX_BIN=$ROOT/target/debug/omamix
fi
if [ ! -x "$OMAMIX_BIN" ]; then
  echo "attach-proof: missing binary $OMAMIX_BIN" >&2
  exit 1
fi
RATE=48000
RUNTIME=$(mktemp -d /tmp/omamix-attach.XXXXXX)
export XDG_RUNTIME_DIR=$RUNTIME
export XDG_CONFIG_HOME=$RUNTIME/config
export XDG_STATE_HOME=$RUNTIME/state
export XDG_DATA_HOME=$RUNTIME/data
export HOME=$RUNTIME/home
export PIPEWIRE_LOG_SYSTEMD=false
export DISABLE_RTKIT=1
unset PIPEWIRE_REMOTE || true
unset PIPEWIRE_RUNTIME_DIR || true
unset PULSE_RUNTIME_PATH || true
unset PIPEWIRE_DEBUG || true
mkdir -p "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_DATA_HOME" "$HOME"
SOCKET=$RUNTIME/omamix-private-0
CTL=$RUNTIME/omamix.sock
pwpid=
ompid=
guipid=
cleanup() {
  if [ -n "${guipid:-}" ]; then
    kill "$guipid" 2>/dev/null || true
    wait "$guipid" 2>/dev/null || true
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
python3 - "$ROOT/docs/private-pipewire.conf" "$RUNTIME/pipewire.conf" "$RATE" <<'PY'
import pathlib, sys
src, dst, rate = sys.argv[1:]
text = pathlib.Path(src).read_text()
clock = "default.clock.rate = " + rate
quantum = "default.clock.quantum = 1024"
if clock not in text or quantum not in text:
    sys.exit("attach-proof: private pipewire config is not " + rate + " Hz")
if "support.null-audio-sink" not in text:
    sys.exit("attach-proof: private pipewire config has no null device")
pathlib.Path(dst).write_text(text)
PY
pipewire -c "$RUNTIME/pipewire.conf" >"$RUNTIME/pipewire.log" 2>&1 &
pwpid=$!
ready=0
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30; do
  if [ -S "$SOCKET" ]; then
    ready=1
    break
  fi
  if ! kill -0 "$pwpid" 2>/dev/null; then
    break
  fi
  sleep 0.1
done
if [ "$ready" != 1 ]; then
  echo "attach-proof: private pipewire socket did not appear" >&2
  tail -n 40 "$RUNTIME/pipewire.log" >&2 || true
  exit 1
fi
set +e
PIPEWIRE_REMOTE=$SOCKET "$OMAMIX_BIN" --attach >"$RUNTIME/attach-miss.log" 2>&1
miss=$?
set -e
if [ "$miss" = 0 ]; then
  echo "attach-proof: --attach exited 0 with no engine listening" >&2
  exit 1
fi
python3 - "$SOCKET" "$RUNTIME/attach-miss.log" <<'PY'
import json, subprocess, sys
socket, log = sys.argv[1:]
raw = subprocess.check_output(["pw-dump", "-N", "-r", socket], text=True)
data = json.loads(raw)
mix = 0
for obj in data:
    if obj.get("type") != "PipeWire:Interface:Node":
        continue
    props = (obj.get("info") or {}).get("props") or {}
    if props.get("node.name") == "omamix.mix-mic":
        mix += 1
if mix != 0:
    sys.exit("attach-proof: failed --attach published Mix Mic")
text = open(log, encoding="utf-8", errors="replace").read()
if "No Mix Mic was published" not in text and "no engine is listening" not in text:
    sys.exit("attach-proof: failed --attach did not explain itself\n" + text)
print("attach-proof: missing engine rejected", file=sys.stderr)
PY
PIPEWIRE_REMOTE=$SOCKET "$OMAMIX_BIN" --headless --mix-mic --tone --duration 45 >"$RUNTIME/omamix.log" 2>&1 &
ompid=$!
ready=0
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39 40; do
  if [ -S "$CTL" ] && grep -q "Mix Mic node id" "$RUNTIME/omamix.log" 2>/dev/null; then
    ready=1
    break
  fi
  if ! kill -0 "$ompid" 2>/dev/null; then
    break
  fi
  sleep 0.1
done
if [ "$ready" != 1 ]; then
  echo "attach-proof: headless engine did not listen" >&2
  cat "$RUNTIME/omamix.log" >&2 || true
  exit 1
fi
mode=$(stat -c %a "$CTL")
if [ "$mode" != 600 ]; then
  echo "attach-proof: socket mode is $mode, wanted 600" >&2
  exit 1
fi
python3 - "$SOCKET" "$CTL" "$RUNTIME" "$ompid" "$RATE" <<'PY'
import json, math, os, struct, subprocess, sys, time, wave

socket, ctl, work, ompid_s, rate_s = sys.argv[1:]
rate = int(rate_s)
ompid = int(ompid_s)

def fail(message):
    sys.exit("attach-proof: " + message)

def pw(name):
    return "pw-" + name

def dump():
    raw = subprocess.check_output([pw("dump"), "-N", "-r", socket], text=True)
    return json.loads(raw)

def nodes(data):
    return [obj for obj in data if obj.get("type") == "PipeWire:Interface:Node"]

def ports(data):
    return [obj for obj in data if obj.get("type") == "PipeWire:Interface:Port"]

def props(obj):
    return (obj.get("info") or {}).get("props") or {}

def mix_count(data):
    count = 0
    for obj in nodes(data):
        if props(obj).get("node.name") == "omamix.mix-mic":
            count += 1
    return count

def alive():
    try:
        os.kill(ompid, 0)
    except OSError:
        return False
    return True

def send(sock, payload):
    data = payload.encode()
    sock.sendall(struct.pack("<I", len(data)) + data)

def recv(sock):
    header = b""
    while len(header) < 4:
        chunk = sock.recv(4 - len(header))
        if not chunk:
            fail("control socket closed")
        header += chunk
    length = struct.unpack("<I", header)[0]
    body = b""
    while len(body) < length:
        chunk = sock.recv(length - len(body))
        if not chunk:
            fail("control socket closed")
        body += chunk
    return body.decode()

def f32_of(text):
    return struct.unpack("<f", int(text, 16).to_bytes(4, "little"))[0]

def db_of(linear):
    if linear <= 0:
        return -120.0
    return 20.0 * math.log10(linear)

def accepts(drop):
    return 4.5 <= drop <= 7.5

if accepts(0.0) or accepts(12.0) or accepts(-6.0) or not accepts(6.0):
    fail("level check is not sensitive")

before_target = db_of(0.2)
after_target = db_of(0.2 * (10 ** (-6.0 / 20.0)))

import socket as pysock
client = pysock.socket(pysock.AF_UNIX, pysock.SOCK_STREAM)
client.connect(ctl)

def levels():
    send(client, "levels")
    reply = recv(client)
    if not reply.startswith("levels\n"):
        fail("levels reply: " + reply[:200])
    peak = None
    for line in reply.split("\n"):
        if line.startswith("master_peak="):
            peak = f32_of(line.split("=", 1)[1])
    if peak is None:
        fail("levels had no master peak")
    return peak

def near(value, target):
    return abs(value - target) <= 1.5

deadline = time.time() + 5
before = None
while time.time() < deadline:
    if not alive():
        fail("headless exited before the level was read")
    if mix_count(dump()) != 1:
        fail("expected one Mix Mic before the edit, saw " + str(mix_count(dump())))
    peak = levels()
    if math.isfinite(peak) and near(peak, before_target):
        before = peak
        break
    time.sleep(0.05)
if before is None:
    fail("mix level did not settle near the tone")

scene = "\n".join([
    "version = 1",
    'name = "attached"',
    "",
    "[master]",
    "fader_db = -6.0",
    "",
    "[[strips]]",
    'role = "default"',
    'name = "voice"',
    "id = 1",
    "fader_db = -3.0",
    "",
])
send(client, "command\nreplace\n" + scene)
reply = recv(client)
if reply != "ok":
    fail("replace failed: " + reply[:300])

after = None
deadline = time.time() + 5
while time.time() < deadline:
    if not alive():
        fail("headless exited after the fader edit")
    peak = levels()
    if math.isfinite(peak) and near(peak, after_target):
        after = peak
        break
    time.sleep(0.05)
if after is None:
    fail("mix level did not follow the master fader")
drop = before - after
if not accepts(drop):
    fail(f"drop {drop:.2f} dB is outside 4.5 to 7.5 (before {before:.2f}, after {after:.2f})")
if mix_count(dump()) != 1:
    fail("Mix Mic count changed after the edit")

send(client, "hello")
hello = recv(client)
if "fader_db = -6.0" not in hello or 'name = "voice"' not in hello or "fader_db = -3.0" not in hello:
    fail("hello did not show the edited scene")

def port_id(data, node_id, name):
    for obj in ports(data):
        bag = props(obj)
        if str(bag.get("node.id")) != str(node_id):
            continue
        if bag.get("port.name") == name or bag.get("audio.channel") == name:
            return obj["id"]
    return None

def record(path):
    before_ids = {obj["id"] for obj in nodes(dump())}
    rec = subprocess.Popen(
        [pw("record"), "--target", "0", "-R", socket, "--rate", str(rate), "--channels", "2", "--format", "s16", path],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        node_id = None
        deadline = time.time() + 5
        while time.time() < deadline:
            for obj in nodes(dump()):
                if obj["id"] not in before_ids:
                    node_id = obj["id"]
                    break
            if node_id is not None:
                break
            time.sleep(0.05)
        if node_id is None:
            fail("recorder node did not appear")
        body = json.dumps({
            "direction": "Input",
            "mode": "dsp",
            "monitor": False,
            "control": False,
            "format": {
                "mediaType": "audio",
                "mediaSubtype": "raw",
                "format": "S16",
                "rate": rate,
                "channels": 2,
                "position": ["FL", "FR"],
            },
        })
        subprocess.run(
            [pw("cli"), "-r", socket, "set-param", str(node_id), "PortConfig", body],
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        in_fl = None
        deadline = time.time() + 5
        while time.time() < deadline:
            data = dump()
            in_fl = port_id(data, node_id, "input_FL") or port_id(data, node_id, "FL")
            if in_fl is None:
                for obj in ports(data):
                    bag = props(obj)
                    if str(bag.get("node.id")) == str(node_id) and bag.get("port.direction") == "in":
                        in_fl = obj["id"]
                        break
            if in_fl is not None:
                break
            time.sleep(0.05)
        if in_fl is None:
            fail("recorder input port did not appear")
        data = dump()
        mix = None
        for obj in nodes(data):
            if props(obj).get("node.name") == "omamix.mix-mic":
                mix = obj["id"]
                break
        if mix is None:
            fail("Mix Mic disappeared before the recording link")
        out_fl = port_id(data, mix, "capture_FL")
        out_fr = port_id(data, mix, "capture_FR")
        in_fr = port_id(data, node_id, "input_FR") or port_id(data, node_id, "FR")
        if in_fr is None:
            for obj in ports(data):
                bag = props(obj)
                if str(bag.get("node.id")) == str(node_id) and bag.get("port.direction") == "in" and obj["id"] != in_fl:
                    in_fr = obj["id"]
                    break
        if out_fl is None or out_fr is None or in_fr is None:
            fail("Mix Mic capture ports are missing")
        for src, dst in ((out_fl, in_fl), (out_fr, in_fr)):
            linked = subprocess.run(
                [pw("link"), "-r", socket, str(src), str(dst)],
                text=True,
                capture_output=True,
            )
            text = ((linked.stderr or "") + (linked.stdout or "")).lower()
            if linked.returncode != 0 and "exists" not in text:
                fail("recorder link failed")
        time.sleep(0.8)
    finally:
        if rec.poll() is None:
            rec.terminate()
            try:
                rec.wait(timeout=3)
            except subprocess.TimeoutExpired:
                rec.kill()

def rms_db(path):
    with wave.open(path) as handle:
        frames = handle.getnframes()
        raw = handle.readframes(frames)
        width = handle.getsampwidth()
    if width != 2 or len(raw) < 4:
        fail("recording was not 16-bit")
    count = len(raw) // 2
    samples = struct.unpack("<" + str(count) + "h", raw)
    start = count // 4
    acc = 0.0
    used = 0
    for sample in samples[start:]:
        value = sample / 32768.0
        acc += value * value
        used += 1
    if used == 0 or acc <= 0:
        return -120.0
    return 10.0 * math.log10(acc / used)

wav = os.path.join(work, "after.wav")
record(wav)
heard = rms_db(wav)
if not near(heard, after_target - 3.0) and not near(heard, after_target):
    fail(f"recorded mix {heard:.2f} dB is not the edited level (meter {after:.2f})")
print(f"MEASURED attach drop_db {drop:.2f} before {before:.2f} after {after:.2f} heard {heard:.2f}")
client.close()
time.sleep(0.3)
if not alive():
    fail("headless exited when the client disconnected")
if mix_count(dump()) != 1:
    fail("Mix Mic count changed when the client disconnected")
PY
attached=$(grep -c "control client attached" "$RUNTIME/omamix.log" || true)
PIPEWIRE_REMOTE=$SOCKET "$OMAMIX_BIN" --attach >"$RUNTIME/attach-gui.log" 2>&1 &
guipid=$!
saw=0
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30; do
  now=$(grep -c "control client attached" "$RUNTIME/omamix.log" || true)
  if [ "$now" -gt "$attached" ]; then
    saw=1
    break
  fi
  if ! kill -0 "$guipid" 2>/dev/null; then
    break
  fi
  sleep 0.1
done
if [ "$saw" != 1 ]; then
  echo "attach-proof: omamix --attach did not connect" >&2
  cat "$RUNTIME/attach-gui.log" >&2 || true
  exit 1
fi
kill "$guipid" 2>/dev/null || true
wait "$guipid" 2>/dev/null || true
guipid=
if ! kill -0 "$ompid" 2>/dev/null; then
  echo "attach-proof: quitting the window stopped the service" >&2
  exit 1
fi
python3 - "$SOCKET" <<'PY'
import json, subprocess, sys
socket = sys.argv[1]
raw = subprocess.check_output(["pw-dump", "-N", "-r", socket], text=True)
data = json.loads(raw)
count = 0
for obj in data:
    if obj.get("type") != "PipeWire:Interface:Node":
        continue
    props = (obj.get("info") or {}).get("props") or {}
    if props.get("node.name") == "omamix.mix-mic":
        count += 1
if count != 1:
    sys.exit("attach-proof: Mix Mic count after the window quit is " + str(count))
print("attach-proof: window quit left one Mix Mic")
PY
kill "$ompid" 2>/dev/null || true
wait "$ompid" 2>/dev/null || true
ompid=
python3 - "$SOCKET" <<'PY'
import json, subprocess, sys, time
socket = sys.argv[1]
for _ in range(30):
    raw = subprocess.check_output(["pw-dump", "-N", "-r", socket], text=True)
    data = json.loads(raw)
    count = 0
    for obj in data:
        if obj.get("type") != "PipeWire:Interface:Node":
            continue
        props = (obj.get("info") or {}).get("props") or {}
        if props.get("node.name") == "omamix.mix-mic":
            count += 1
    if count == 0:
        print("attach-proof: Mix Mic removed with the service")
        sys.exit(0)
    time.sleep(0.1)
sys.exit("attach-proof: Mix Mic stayed after the service exited")
PY
echo "attach-proof: passed"
