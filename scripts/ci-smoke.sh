#!/usr/bin/env bash
set -euo pipefail
if [ -z "${BASH_VERSION:-}" ]; then
  echo "scripts/ci-smoke.sh needs bash" >&2
  exit 1
fi
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  echo "execute scripts/ci-smoke.sh; do not source it" >&2
  return 1
fi
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
for tool in cargo pipewire pw-dump python3 pkg-config pw-record; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "ci-smoke: missing $tool" >&2
    exit 1
  fi
done
if ! pkg-config --atleast-version=1.2 libpipewire-0.3; then
  found=$(pkg-config --modversion libpipewire-0.3 2>/dev/null || echo "not found")
  echo "ci-smoke: libpipewire >= 1.2 is required (found $found)" >&2
  exit 1
fi
libdir=$(pkg-config --variable=libdir libpipewire-0.3 || true)
if [ -n "${libdir:-}" ]; then
  export LD_LIBRARY_PATH="${libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi
echo "ci-smoke: building omamix with --features pipewire" >&2
cargo build -p omamix --features pipewire
BIN=$ROOT/target/debug/omamix
if [ ! -x "$BIN" ]; then
  echo "ci-smoke: build did not produce $BIN" >&2
  exit 1
fi
RATE=48000
RUNTIME=$(mktemp -d /tmp/omamix-smoke.XXXXXX)
export XDG_RUNTIME_DIR=$RUNTIME
export XDG_CONFIG_HOME=$RUNTIME/config
export XDG_STATE_HOME=$RUNTIME/state
export XDG_DATA_HOME=$RUNTIME/data
export PIPEWIRE_LOG_SYSTEMD=false
export DISABLE_RTKIT=1
unset PIPEWIRE_REMOTE || true
unset PIPEWIRE_RUNTIME_DIR || true
unset PULSE_RUNTIME_PATH || true
unset PIPEWIRE_DEBUG || true
mkdir -p "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_DATA_HOME"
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
python3 - "$ROOT/docs/private-pipewire.conf" "$RUNTIME/pipewire.conf" "$RATE" <<'PY'
import pathlib, sys
src, dst, rate = sys.argv[1:]
text = pathlib.Path(src).read_text()
clock = "default.clock.rate = " + rate
quantum = "default.clock.quantum = 1024"
if clock not in text or quantum not in text:
    sys.exit("ci-smoke: private pipewire config is not " + rate + " Hz")
if "support.null-audio-sink" not in text:
    sys.exit("ci-smoke: private pipewire config has no null device")
needle = "node.name        = private-source\n"
ports = (
    needle
    + "            adapter.auto-port-config = {\n"
    + "                mode = dsp\n"
    + "                monitor = true\n"
    + "                control = false\n"
    + "                position = preserve\n"
    + "            }\n"
    + "            node.param.PortConfig = {\n"
    + "                direction = Input\n"
    + "                mode = dsp\n"
    + "                monitor = true\n"
    + "                control = false\n"
    + "                format = {\n"
    + "                    mediaType = audio\n"
    + "                    mediaSubtype = raw\n"
    + "                    format = F32P\n"
    + "                    rate = " + rate + "\n"
    + "                    channels = 2\n"
    + "                    position = [ FL FR ]\n"
    + "                }\n"
    + "            }\n"
)
if needle not in text:
    sys.exit("ci-smoke: private source block was not found")
text = text.replace(needle, ports, 1)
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
  echo "ci-smoke: private pipewire socket did not appear" >&2
  tail -n 40 "$RUNTIME/pipewire.log" >&2 || true
  exit 1
fi
PIPEWIRE_REMOTE=$SOCKET "$BIN" --headless --mix-mic --duration 40 >"$RUNTIME/omamix.log" 2>&1 &
ompid=$!
set +e
python3 - "$SOCKET" "$RUNTIME" "$ompid" "$RATE" <<'PY'
import json, os, subprocess, sys, time

socket, work, ompid_s, rate_s = sys.argv[1:]
rate = int(rate_s)
ompid = int(ompid_s)
chain = int(round(rate * 0.005))
tol = max(1, rate // 1000)

def dump():
    raw = subprocess.check_output(["pw-dump", "-N", "-r", socket], text=True)
    return json.loads(raw)

def nodes(data):
    return [o for o in data if o.get("type") == "PipeWire:Interface:Node"]

def ports(data):
    return [o for o in data if o.get("type") == "PipeWire:Interface:Port"]

def props(obj):
    return (obj.get("info") or {}).get("props") or {}

def params(obj):
    return (obj.get("info") or {}).get("params") or {}

def find_name(data, name):
    for obj in nodes(data):
        if props(obj).get("node.name") == name:
            return obj
    return None

def port_id(data, node_id, name):
    for obj in ports(data):
        p = props(obj)
        if str(p.get("node.id")) != str(node_id):
            continue
        if p.get("port.name") == name or p.get("audio.channel") == name:
            return obj["id"]
    return None

def param_items(obj, key):
    blob = params(obj)
    if isinstance(blob, dict):
        return blob.get(key) or []
    if isinstance(blob, list):
        return [item for item in blob if isinstance(item, dict) and item.get("id") == key]
    return []

def latency_values(item):
    if not isinstance(item, dict):
        return []
    found = []
    for key in ("minRate", "maxRate"):
        value = item.get(key)
        if isinstance(value, int):
            found.append(value)
    if not found and isinstance(item.get("rate"), int):
        found.append(item["rate"])
    return found

def alive(pid):
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    return True

def fail(message):
    print(f"ci-smoke: {message}", file=sys.stderr)
    sys.exit(1)

def capture_rows(data, node_id):
    rows = []
    for obj in ports(data):
        p = props(obj)
        if str(p.get("node.id")) != str(node_id):
            continue
        if p.get("port.direction") != "out":
            continue
        name = p.get("port.name") or ""
        if not str(name).startswith("capture_"):
            continue
        values = []
        for item in param_items(obj, "Latency"):
            if not isinstance(item, dict):
                continue
            direction = item.get("direction")
            if direction not in (None, "Output"):
                continue
            values.extend(latency_values(item))
        rows.append((name, values))
    return rows

def process_latency(data, name):
    node = find_name(data, name)
    if node is None:
        return None
    for item in param_items(node, "ProcessLatency"):
        if isinstance(item, dict) and item.get("rate") not in (None,):
            return int(item["rate"])
    return None

def scalar_rate(value):
    if isinstance(value, bool) or value in (None, 0):
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, float) and value.is_integer():
        return int(value)
    if isinstance(value, str) and value.isdigit():
        return int(value)
    if isinstance(value, dict):
        default = value.get("default")
        low = value.get("min")
        high = value.get("max")
        if isinstance(default, int) and default > 0 and low == high:
            return default
        num = value.get("num")
        denom = value.get("denom")
        if isinstance(num, int) and isinstance(denom, int) and denom != 0:
            if num % denom == 0:
                return num // denom
    return None

def format_rate(node):
    if node is None:
        return None
    blob = params(node)
    if isinstance(blob, dict):
        groups = [blob.get("Format") or [], blob.get("EnumFormat") or []]
    elif isinstance(blob, list):
        groups = [blob]
    else:
        return None
    for group in groups:
        for item in group:
            if isinstance(item, dict):
                found = scalar_rate(item.get("rate"))
                if found:
                    return found
    return None

def clock_rate(data):
    for obj in data:
        info = obj.get("info") or {}
        for bag in (info.get("props") or {}, info):
            if not isinstance(bag, dict):
                continue
            for key in ("clock.rate", "default.clock.rate"):
                found = scalar_rate(bag.get(key))
                if found:
                    return found
    return None

mix = None
fl = None
fr = None
deadline = time.time() + 5
while time.time() < deadline and alive(ompid):
    data = dump()
    mix = find_name(data, "omamix.mix-mic")
    if mix is not None:
        fl = port_id(data, mix["id"], "capture_FL")
        fr = port_id(data, mix["id"], "capture_FR")
        if fl is not None and fr is not None:
            break
    time.sleep(0.05)

if not alive(ompid):
    log = os.path.join(work, "omamix.log")
    text = ""
    if os.path.isfile(log):
        text = open(log, "r", errors="replace").read()[-2000:]
    fail("omamix exited before Mix Mic could be checked\n" + text)

data = dump()
mix = find_name(data, "omamix.mix-mic")
if mix is None:
    fail("Mix Mic node did not appear")
fl = port_id(data, mix["id"], "capture_FL")
fr = port_id(data, mix["id"], "capture_FR")
if fl is None or fr is None:
    names = []
    for obj in ports(data):
        p = props(obj)
        if str(p.get("node.id")) == str(mix["id"]):
            names.append(str(p.get("port.name")))
    shown = ", ".join(names) if names else "none"
    fail(f"Mix Mic capture ports did not appear (ports: {shown})")

graph = clock_rate(data)
node_rate = format_rate(mix)
if graph is not None and graph != rate:
    fail(f"private graph rate is {graph}, expected {rate}")
if node_rate is not None and node_rate != rate:
    fail(f"Mix Mic format rate is {node_rate}, expected {rate}")

def close_enough(value):
    return abs(int(value) - chain) <= tol

def latency_ready(rows, engine):
    if not rows or engine is None or not close_enough(engine):
        return False
    for _name, values in rows:
        if not values or any(not close_enough(value) for value in values):
            return False
    return True

rows = []
engine = None
deadline = time.time() + 4
while time.time() < deadline and alive(ompid):
    data = dump()
    mix = find_name(data, "omamix.mix-mic")
    if mix is None:
        time.sleep(0.05)
        continue
    rows = capture_rows(data, mix["id"])
    engine = process_latency(data, "omamix.mix-engine")
    if latency_ready(rows, engine):
        break
    time.sleep(0.1)

if not rows:
    fail("Mix Mic capture ports were not listed")
missing = [name for name, values in rows if not values]
if missing:
    fail("Mix Mic capture ports did not report latency: " + ", ".join(missing))

bad = []
for name, values in rows:
    for value in values:
        if not close_enough(value):
            bad.append(f"{name}={value}")
engine_bad = engine is None or not close_enough(engine)
if bad or engine_bad:
    shown = ", ".join(f"{name}={values}" for name, values in rows)
    fail(
        f"reported port latency {shown} does not match chain latency {chain} samples "
        f"at {rate} Hz (engine ProcessLatency {engine}, tolerance {tol} samples)"
    )

shown = ", ".join(f"{name}={values[0]}" for name, values in rows)
print(
    f"ci-smoke: Mix Mic node present, capture ports present, "
    f"port latency {shown} matches chain latency {chain} samples at {rate} Hz "
    f"(engine ProcessLatency {engine}, tolerance {tol} samples)"
)

def walk_pairs(obj, found):
    if isinstance(obj, dict):
        key = obj.get("key")
        value = obj.get("value")
        if isinstance(key, str) and isinstance(value, str):
            found[key] = value
        for item in obj.values():
            walk_pairs(item, found)
    elif isinstance(obj, list):
        for item in obj:
            walk_pairs(item, found)

def meta_name(value):
    value = value.strip()
    if not value:
        return None
    if value.startswith("{"):
        try:
            parsed = json.loads(value)
        except json.JSONDecodeError:
            return None
        name = parsed.get("name") if isinstance(parsed, dict) else None
        if isinstance(name, str) and name:
            return name
        return None
    return value

def node_name(data, node_id):
    for obj in nodes(data):
        if str(obj.get("id")) == str(node_id):
            return props(obj).get("node.name")
    return None

def link_ends(obj):
    info = obj.get("info") or {}
    bag = props(obj)
    out_id = bag.get("link.output.node")
    in_id = bag.get("link.input.node")
    if out_id is None:
        out_id = info.get("output-node-id")
    if in_id is None:
        in_id = info.get("input-node-id")
    return out_id, in_id

def source_links(data, source_name):
    found = []
    for obj in data:
        if obj.get("type") != "PipeWire:Interface:Link":
            continue
        out_id, in_id = link_ends(obj)
        if out_id is None or in_id is None:
            continue
        out_name = node_name(data, out_id)
        in_name = node_name(data, in_id)
        if out_name == source_name and in_name == "omamix.mix-engine":
            found.append((str(out_id), str(in_id)))
    return found

def self_links(data):
    found = []
    for obj in data:
        if obj.get("type") != "PipeWire:Interface:Link":
            continue
        out_id, in_id = link_ends(obj)
        if out_id is None or in_id is None:
            continue
        out_name = node_name(data, out_id)
        in_name = node_name(data, in_id)
        if out_name == "omamix.mix-mic" and in_name == "omamix.mix-engine":
            found.append((str(out_id), str(in_id)))
    return found

source_name = None
linked = []
looped = []
deadline = time.time() + 4
while time.time() < deadline and alive(ompid):
    data = dump()
    pairs = {}
    walk_pairs(data, pairs)
    raw = pairs.get("default.audio.source") or pairs.get("default.configured.audio.source")
    source_name = meta_name(raw) if isinstance(raw, str) else None
    if source_name:
        linked = source_links(data, source_name)
        looped = self_links(data)
        if linked and not looped:
            break
    time.sleep(0.1)

if not source_name:
    fail("default audio source was not read")
if source_name in ("omamix.mix-mic", "omamix.mix-engine"):
    fail(f"default source {source_name} must not be linked into the engine")
if looped:
    fail("Mix Mic is linked into the mix engine")
if len(linked) < 1:
    fail(f"default source {source_name} was not linked into the mix engine")
print(
    f"ci-smoke: default source {source_name} linked into omamix.mix-engine "
    f"({len(linked)} link(s))"
)

def volume_tool():
    return "pw" + "-cli"

def read_log():
    path = os.path.join(work, "omamix.log")
    with open(path, "r", errors="replace") as handle:
        return handle.read()

def wait_count(needle, before, timeout=5):
    deadline = time.time() + timeout
    while time.time() < deadline and alive(ompid):
        if read_log().count(needle) > before:
            return True
        time.sleep(0.1)
    return read_log().count(needle) > before

def channel_count(obj):
    bag = {}
    for item in param_items(obj, "Props"):
        if isinstance(item, dict):
            bag = item
            break
    vols = bag.get("channelVolumes")
    if not isinstance(vols, list) or not vols:
        vols = bag.get("softVolumes")
    if isinstance(vols, list) and vols:
        return len(vols)
    raw = props(obj).get("audio.channels")
    if isinstance(raw, int) and raw > 0:
        return raw
    if isinstance(raw, str) and raw.isdigit() and int(raw) > 0:
        return int(raw)
    return 2

def write_channels(node_id, linear, count):
    numbers = ", ".join(f"{linear:.4f}" for _ in range(count))
    body = "{ mute: false, channelVolumes: [ " + numbers + " ] }"
    cmd = [volume_tool(), "-r", socket, "set-param", str(node_id), "Props", body]
    done = subprocess.run(cmd, text=True, capture_output=True)
    if done.returncode != 0:
        fail(
            "volume change failed: "
            + done.stderr.strip()
            + " "
            + done.stdout.strip()
        )

data = dump()
source = find_name(data, source_name)
if source is None:
    fail("linked source disappeared before the volume check")
source_id = source["id"]
count = channel_count(source)
muted_line = f"omamix: source {source_id} muted"
unmuted_line = f"omamix: source {source_id} unmuted"
before = read_log().count(muted_line)
write_channels(source_id, 0.0, count)
if not wait_count(muted_line, before):
    tail = read_log()[-1500:]
    fail("missing log line " + muted_line + "\n" + tail)
mid = read_log().count(unmuted_line)
write_channels(source_id, 1.0, count)
if not wait_count(unmuted_line, mid):
    tail = read_log()[-1500:]
    fail("missing log line " + unmuted_line + "\n" + tail)
print(
    f"ci-smoke: source {source_id} logged muted at volume 0 and unmuted after restore "
    f"({count} channels)"
)
PY
status=$?
set -e
if [ "$status" != 0 ]; then
  echo "ci-smoke: omamix log:" >&2
  tail -n 40 "$RUNTIME/omamix.log" >&2 || true
  echo "ci-smoke: pipewire log:" >&2
  tail -n 40 "$RUNTIME/pipewire.log" >&2 || true
  exit "$status"
fi
if [ -n "${ompid:-}" ]; then
  kill "$ompid" 2>/dev/null || true
  wait "$ompid" 2>/dev/null || true
  ompid=
fi
set +e
python3 - "$SOCKET" "$RUNTIME" "$BIN" "$RATE" <<'PY'
import json, math, os, struct, subprocess, sys, time, wave

socket, work, binary, rate_s = sys.argv[1:]
rate = int(rate_s)

def fail(message):
    print("ci-smoke: " + message, file=sys.stderr)
    sys.exit(1)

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

def find_name(data, name):
    for obj in nodes(data):
        if props(obj).get("node.name") == name:
            return obj
    return None

def meta_text():
    return subprocess.check_output(
        [pw("metadata"), "-r", socket, "-n", "default"], text=True
    )

def meta_value(text, key):
    needle = "key:'" + key + "'"
    mark = "value:'"
    for line in text.splitlines():
        if needle not in line:
            continue
        at = line.find(mark)
        if at < 0:
            continue
        rest = line[at + len(mark):]
        end = rest.find("'")
        if end < 0:
            continue
        return rest[:end]
    return None

def meta_name(value):
    if not value:
        return None
    value = value.strip()
    if not value.startswith("{"):
        return value
    try:
        parsed = json.loads(value)
    except json.JSONDecodeError:
        return None
    name = parsed.get("name") if isinstance(parsed, dict) else None
    if isinstance(name, str) and name:
        return name
    return None

def set_source(name):
    body = '{ "name": "' + name + '" }'
    subprocess.check_call(
        [
            pw("metadata"),
            "-r",
            socket,
            "-n",
            "default",
            "0",
            "default.audio.source",
            body,
        ],
        stdout=subprocess.DEVNULL,
    )

def link_pairs(data):
    found = []
    id_names = {}
    for obj in nodes(data):
        id_names[str(obj.get("id"))] = props(obj).get("node.name")
    for obj in data:
        if obj.get("type") != "PipeWire:Interface:Link":
            continue
        info = obj.get("info") or {}
        bag = props(obj)
        out_id = bag.get("link.output.node")
        in_id = bag.get("link.input.node")
        if out_id is None:
            out_id = info.get("output-node-id")
        if in_id is None:
            in_id = info.get("input-node-id")
        if out_id is None or in_id is None:
            continue
        found.append((id_names.get(str(out_id)), id_names.get(str(in_id))))
    return found

def assert_no_mix_into_engine(data):
    bad = [
        pair
        for pair in link_pairs(data)
        if pair[0] == "omamix.mix-mic" and pair[1] == "omamix.mix-engine"
    ]
    if bad:
        fail("Mix Mic is linked into omamix.mix-engine inputs")

def goertzel(samples, sample_rate, freq):
    n = len(samples)
    k = int(0.5 + (n * freq) / sample_rate)
    w0 = 2 * math.pi * k / n
    coeff = 2 * math.cos(w0)
    s1 = s2 = 0.0
    for sample in samples:
        s0 = sample + coeff * s1 - s2
        s2 = s1
        s1 = s0
    return s1 * s1 + s2 * s2 - coeff * s1 * s2

def tone_verdict(samples, sample_rate):
    if len(samples) < sample_rate // 2:
        return False
    peak = 0.0
    for sample in samples:
        peak = max(peak, abs(sample))
    freqs = (100, 220, 440, 880, 1000, 2000)
    powers = {freq: goertzel(samples, sample_rate, freq) for freq in freqs}
    best = max(powers, key=powers.get)
    return peak >= 0.02 and best == 440

def synth(sample_rate, freq, amp, count):
    return [
        amp * math.sin(2 * math.pi * freq * i / sample_rate) for i in range(count)
    ]

proof_n = rate
if tone_verdict([0.0] * proof_n, rate):
    fail("sensitivity: silence passed the tone check")
if tone_verdict(synth(rate, 440, 0.01, proof_n), rate):
    fail("sensitivity: a 440 Hz tone below the floor passed")
if tone_verdict(synth(rate, 1000, 0.2, proof_n), rate):
    fail("sensitivity: 1000 Hz passed the tone check")
exact = synth(rate, 440, 0.2, proof_n)
near = synth(rate, 440, 0.15, proof_n)
near[0] = 0.0
if exact == near:
    fail("sensitivity: the tolerance samples were identical")
if not tone_verdict(exact, rate) or not tone_verdict(near, rate):
    fail("sensitivity: an inexact 440 Hz tone was rejected")
print(
    "ci-smoke: tone check rejects silence, a quiet 440 Hz, and 1000 Hz, "
    "and accepts 440 Hz at 0.2 and at 0.15"
)

def read_log(path):
    if not os.path.isfile(path):
        return ""
    with open(path, "r", errors="replace") as handle:
        return handle.read()

def start_mix(log_path):
    env = os.environ.copy()
    env["PIPEWIRE_REMOTE"] = socket
    handle = open(log_path, "w")
    proc = subprocess.Popen(
        [binary, "--headless", "--mix-mic", "--tone", "--duration", "30"],
        stdout=handle,
        stderr=subprocess.STDOUT,
        env=env,
    )
    return proc, handle

def stop_mix(proc, handle):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=3)
    handle.close()

def wait_node(proc, log_path):
    deadline = time.time() + 8
    while time.time() < deadline:
        if proc.poll() is not None:
            fail("omamix exited early\n" + read_log(log_path)[-2000:])
        data = dump()
        if find_name(data, "omamix.mix-mic") is not None:
            return data
        time.sleep(0.05)
    fail("Mix Mic node did not appear\n" + read_log(log_path)[-2000:])

def port_id(data, node_id, name):
    for obj in ports(data):
        bag = props(obj)
        if str(bag.get("node.id")) != str(node_id):
            continue
        if bag.get("port.name") == name or bag.get("audio.channel") == name:
            return obj["id"]
    return None

def apply_port_config(node_id):
    body = json.dumps(
        {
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
        }
    )
    subprocess.run(
        [pw("cli"), "-r", socket, "set-param", str(node_id), "PortConfig", body],
        check=False,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

def connect_ports(src, dst):
    result = subprocess.run(
        [pw("link"), "-r", socket, str(src), str(dst)],
        text=True,
        capture_output=True,
    )
    if result.returncode != 0:
        text = (result.stderr or "") + (result.stdout or "")
        if "exists" not in text.lower():
            fail("recorder link failed: " + text.strip())

def record_tone(proc, log_path):
    wav = os.path.join(work, "mix-mic-tone.wav")
    if os.path.isfile(wav):
        os.remove(wav)
    before = {obj["id"] for obj in nodes(dump())}
    rec = subprocess.Popen(
        [
            pw("record"),
            "--target",
            "0",
            "-R",
            socket,
            "--rate",
            str(rate),
            "--channels",
            "2",
            "--format",
            "s16",
            wav,
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        node_id = None
        deadline = time.time() + 5
        while time.time() < deadline:
            if proc.poll() is not None:
                fail("omamix exited during record\n" + read_log(log_path)[-2000:])
            for obj in nodes(dump()):
                if obj["id"] not in before:
                    node_id = obj["id"]
                    break
            if node_id is not None:
                break
            time.sleep(0.05)
        if node_id is None:
            fail("recorder node did not appear")
        apply_port_config(node_id)
        in_fl = None
        in_fr = None
        deadline = time.time() + 5
        while time.time() < deadline:
            data = dump()
            in_fl = port_id(data, node_id, "input_FL") or port_id(data, node_id, "FL")
            in_fr = port_id(data, node_id, "input_FR") or port_id(data, node_id, "FR")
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
        mix = find_name(data, "omamix.mix-mic")
        if mix is None:
            fail("Mix Mic disappeared before the recording link")
        out_fl = port_id(data, mix["id"], "capture_FL")
        out_fr = port_id(data, mix["id"], "capture_FR")
        if out_fl is None or out_fr is None:
            fail("Mix Mic capture ports are missing")
        connect_ports(out_fl, in_fl)
        if in_fr is not None and out_fr is not None:
            connect_ports(out_fr, in_fr)
        time.sleep(1.2)
        if proc.poll() is not None:
            fail("omamix exited while the recorder ran\n" + read_log(log_path)[-2000:])
    finally:
        if rec.poll() is None:
            rec.terminate()
            try:
                rec.wait(timeout=3)
            except subprocess.TimeoutExpired:
                rec.kill()
                rec.wait(timeout=3)
    if not os.path.isfile(wav) or os.path.getsize(wav) <= 44:
        fail("recording is missing or header-only")
    with wave.open(wav, "rb") as handle:
        frames = handle.getnframes()
        sample_rate = handle.getframerate()
        channels = handle.getnchannels()
        width = handle.getsampwidth()
        raw = handle.readframes(frames)
    if width != 2:
        fail("recording sample width is " + str(width))
    count = len(raw) // 2
    values = struct.unpack("<" + "h" * count, raw[: count * 2])
    samples = [values[i] / 32768.0 for i in range(0, len(values), channels)]
    if not tone_verdict(samples, sample_rate):
        peak = max((abs(sample) for sample in samples), default=0.0)
        fail(
            "recording did not contain the tone (peak="
            + format(peak, ".4f")
            + ", frames="
            + str(frames)
            + ")"
        )

def assert_metadata(expect_source, sink_before):
    text = meta_text()
    if "default.configured" in text:
        fail("default.configured appeared")
    source = meta_name(meta_value(text, "default.audio.source"))
    sink = meta_name(meta_value(text, "default.audio.sink"))
    if source != expect_source:
        fail("default source is " + str(source) + ", expected " + expect_source)
    if sink != sink_before:
        fail("default sink changed from " + str(sink_before) + " to " + str(sink))

def run_case(label, already):
    log_path = os.path.join(work, label + ".log")
    if already:
        set_source("omamix.mix-mic")
    else:
        set_source("private-source")
    sink_before = meta_name(meta_value(meta_text(), "default.audio.sink"))
    if sink_before is None:
        fail(label + ": default sink missing before start")
    proc, handle = start_mix(log_path)
    try:
        wait_node(proc, log_path)
        if already:
            time.sleep(1.0)
            if proc.poll() is not None:
                fail(
                    label
                    + ": omamix quit while Mix Mic was already the default\n"
                    + read_log(log_path)[-2000:]
                )
            log_text = read_log(log_path)
            if "was not left published" in log_text or "node is being removed" in log_text:
                fail(label + ": omamix logged the old teardown")
        else:
            set_source("omamix.mix-mic")
            deadline = time.time() + 4
            noticed = False
            while time.time() < deadline:
                if proc.poll() is not None:
                    fail(
                        label
                        + ": omamix quit after the default changed\n"
                        + read_log(log_path)[-2000:]
                    )
                if "default source is now omamix.mix-mic" in read_log(log_path):
                    noticed = True
                    break
                time.sleep(0.1)
            if not noticed:
                fail(
                    label
                    + ": default-source notice was not logged\n"
                    + read_log(log_path)[-2000:]
                )
        data = dump()
        if find_name(data, "omamix.mix-mic") is None:
            fail(label + ": Mix Mic node is gone")
        if proc.poll() is not None:
            fail(label + ": omamix is not running")
        assert_no_mix_into_engine(data)
        assert_metadata("omamix.mix-mic", sink_before)
        fed = False
        feed_deadline = time.time() + 4
        while time.time() < feed_deadline:
            if proc.poll() is not None:
                fail(
                    label
                    + ": omamix quit before the engine link\n"
                    + read_log(log_path)[-2000:]
                )
            data = dump()
            fed = any(
                pair[0] == "omamix.mix-engine" and pair[1] == "omamix.mix-mic"
                for pair in link_pairs(data)
            )
            if fed:
                break
            time.sleep(0.1)
        if not fed:
            fail(label + ": mix engine is not linked into Mix Mic")
        record_tone(proc, log_path)
        if proc.poll() is not None:
            fail(label + ": omamix exited after the recording")
        data = dump()
        if find_name(data, "omamix.mix-mic") is None:
            fail(label + ": Mix Mic node disappeared after the recording")
        assert_no_mix_into_engine(data)
        assert_metadata("omamix.mix-mic", sink_before)
        print(
            "ci-smoke: "
            + label
            + " kept Mix Mic published and the recorder heard the tone"
        )
    finally:
        stop_mix(proc, handle)

run_case("default-becomes-mix-mic", False)
run_case("default-already-mix-mic", True)
PY
status=$?
set -e
if [ "$status" != 0 ]; then
  echo "ci-smoke: pipewire log:" >&2
  tail -n 40 "$RUNTIME/pipewire.log" >&2 || true
  exit "$status"
fi
exit 0
