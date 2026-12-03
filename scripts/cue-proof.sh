#!/usr/bin/env bash
set -euo pipefail
if [ -z "${BASH_VERSION:-}" ]; then
  echo "scripts/cue-proof.sh needs bash" >&2
  exit 1
fi
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  echo "execute scripts/cue-proof.sh; do not source it" >&2
  return 1
fi
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
for tool in cargo pipewire pw-dump python3 pkg-config; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "cue-proof: missing $tool" >&2
    exit 1
  fi
done
if ! pkg-config --atleast-version=1.2 libpipewire-0.3; then
  found=$(pkg-config --modversion libpipewire-0.3 2>/dev/null || echo "not found")
  echo "cue-proof: libpipewire >= 1.2 is required (found $found)" >&2
  exit 1
fi
libdir=$(pkg-config --variable=libdir libpipewire-0.3 || true)
if [ -n "${libdir:-}" ]; then
  export LD_LIBRARY_PATH="${libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi
if [ -n "${OMAMIX_CUE_BIN:-}" ]; then
  BIN=$OMAMIX_CUE_BIN
else
  echo "cue-proof: building omamix with --features pipewire" >&2
  cargo build -p omamix --features pipewire
  BIN=$ROOT/target/debug/omamix
fi
if [ ! -x "$BIN" ]; then
  echo "cue-proof: binary is missing: $BIN" >&2
  exit 1
fi
RATE=48000
RUNTIME=$(mktemp -d /tmp/omamix-cue.XXXXXX)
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
unset PIPEWIRE_DEBUG || true
mkdir -p "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_DATA_HOME"
SOCKET=$RUNTIME/omamix-private-0
pwpid=
cleanup() {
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
    sys.exit("cue-proof: private pipewire config is not " + rate + " Hz")
if "support.null-audio-sink" not in text:
    sys.exit("cue-proof: private pipewire config has no null device")

def port_block(name):
    return (
        name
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

source = "node.name        = private-source\n"
sink = "node.name        = private-sink\n"
if source not in text or sink not in text:
    sys.exit("cue-proof: private source or sink block was not found")
text = text.replace(source, port_block(source), 1)
text = text.replace(sink, port_block(sink), 1)
music = (
    "    { factory = adapter\n"
    "        args = {\n"
    "            factory.name     = support.null-audio-sink\n"
    "            node.name        = private-music\n"
    "            node.description = \"Private Music\"\n"
    "            media.class      = Audio/Source/Virtual\n"
    "            audio.position   = [ FL FR ]\n"
    "            priority.session = 2000\n"
    "            priority.driver  = 1000\n"
    "            object.linger    = true\n"
    + port_block("")
    + "        }\n"
    "    }\n"
)
marker = "    { factory = metadata\n"
if marker not in text:
    sys.exit("cue-proof: metadata block was not found")
text = text.replace(marker, music + marker, 1)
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
  echo "cue-proof: private pipewire socket did not appear" >&2
  tail -n 40 "$RUNTIME/pipewire.log" >&2 || true
  exit 1
fi
set +e
python3 - "$SOCKET" "$RUNTIME" "$BIN" "$RATE" <<'PY'
import json, math, os, struct, subprocess, sys, time, wave

socket, work, binary, rate_s = sys.argv[1:]
rate = int(rate_s)
quantum = 1024

def pw(name):
    return "pw-" + name

def fail(message):
    print("cue-proof: " + message, file=sys.stderr)
    sys.exit(1)

for name in ("cat", "record", "link"):
    if subprocess.call(["bash", "-lc", "command -v " + pw(name)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) != 0:
        fail("missing " + pw(name))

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

def port_id(data, node_id, name):
    for obj in ports(data):
        bag = props(obj)
        if str(bag.get("node.id")) != str(node_id):
            continue
        if bag.get("port.name") == name or bag.get("audio.channel") == name:
            return obj["id"]
    return None

def output_ports(data, node_id):
    found = []
    for obj in ports(data):
        bag = props(obj)
        if str(bag.get("node.id")) != str(node_id):
            continue
        if bag.get("port.direction") == "out":
            found.append(obj)
    return found

def input_ports(data, node_id):
    found = []
    for obj in ports(data):
        bag = props(obj)
        if str(bag.get("node.id")) != str(node_id):
            continue
        if bag.get("port.direction") == "in":
            found.append(obj)
    return found

def link_pairs(data):
    id_names = {}
    for obj in nodes(data):
        id_names[str(obj.get("id"))] = props(obj).get("node.name")
    found = []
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

def read_log(path):
    if not os.path.isfile(path):
        return ""
    with open(path, "r", errors="replace") as handle:
        return handle.read()

def start_mix(args, log_path):
    env = os.environ.copy()
    env["PIPEWIRE_REMOTE"] = socket
    env["OMAMIX_DISABLE_AUTO_ATTACH"] = "1"
    handle = open(log_path, "w")
    proc = subprocess.Popen(
        [binary, "--headless", "--mix-mic", "--duration", "40", "--scene", args[0]] + args[1:],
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

def wait_node(proc, log_path, name):
    deadline = time.time() + 8
    while time.time() < deadline:
        if proc.poll() is not None:
            fail(name + " run exited early\n" + read_log(log_path)[-2000:])
        data = dump()
        node = find_name(data, name)
        if node is not None:
            return data, node
        time.sleep(0.05)
    fail(name + " did not appear\n" + read_log(log_path)[-2000:])

def wait_outputs(proc, log_path, name):
    deadline = time.time() + 4
    while time.time() < deadline:
        if proc.poll() is not None:
            fail(name + " exited before its ports appeared\n" + read_log(log_path)[-2000:])
        data = dump()
        node = find_name(data, name)
        if node is not None and output_ports(data, node["id"]):
            return data, node
        time.sleep(0.1)
    data = dump()
    node = find_name(data, name)
    if node is None:
        fail(name + " disappeared before its ports appeared")
    return data, node

def owned_outputs(data, node):
    bag = props(node)
    owned = bag.get("omamix.owned")
    if str(owned).lower() != "true":
        keys = sorted(str(key) for key in bag)
        fail(str(bag.get("node.name", "?")) + " is not marked owned (" + str(owned) + ") keys=" + ",".join(keys))
    outs = output_ports(data, node["id"])
    if len(outs) < 1:
        counts = {}
        for obj in ports(data):
            nid = str(props(obj).get("node.id"))
            counts[nid] = counts.get(nid, 0) + 1
        seen = []
        for obj in nodes(data):
            seen.append(
                str(obj.get("id"))
                + " "
                + str(props(obj).get("node.name"))
                + " ports="
                + str(counts.get(str(obj.get("id")), 0))
                + " class="
                + str(props(obj).get("media.class"))
            )
        info = node.get("info") or {}
        fail(
            str(bag.get("node.name", "?"))
            + " has no output port state="
            + str(info.get("state"))
            + " error="
            + str(info.get("error"))
            + "; "
            + " | ".join(seen)
        )
    return outs

def assert_not_into_mix(data):
    bad = []
    for src, dst in link_pairs(data):
        if src in ("omamix.monitor",) or (src or "").startswith("omamix.headphone."):
            if dst in ("omamix.mix-engine", "omamix.mix-mic"):
                bad.append((src, dst))
    if bad:
        fail("cue stream feeds Mix Mic: " + str(bad))

def linked_to(data, src, dst):
    return any(pair == (src, dst) for pair in link_pairs(data))

def write_scene(path, body):
    with open(path, "w") as handle:
        handle.write(body)
        if not body.endswith("\n"):
            handle.write("\n")

def goertzel(samples, sample_rate, freq):
    n = len(samples)
    if n < 8:
        return 0.0
    k = int(0.5 + (n * freq) / sample_rate)
    w0 = 2 * math.pi * k / n
    coeff = 2 * math.cos(w0)
    s1 = s2 = 0.0
    for sample in samples:
        s0 = sample + coeff * s1 - s2
        s2 = s1
        s1 = s0
    return s1 * s1 + s2 * s2 - coeff * s1 * s2

def tone_present(samples, sample_rate, freq):
    if len(samples) < sample_rate // 2:
        return False
    peak = 0.0
    for sample in samples:
        peak = max(peak, abs(sample))
    if peak < 0.02:
        return False
    freqs = (100, 220, 440, 880, 1000, 2000)
    powers = {item: goertzel(samples, sample_rate, item) for item in freqs}
    return powers[freq] == max(powers.values()) and powers[freq] > 0.0

def tone_absent(samples, sample_rate, freq):
    if len(samples) < sample_rate // 4:
        return False
    freqs = (100, 220, 440, 880, 1000, 2000)
    powers = {item: goertzel(samples, sample_rate, item) for item in freqs}
    return powers[freq] * 8.0 < max(powers.values())

def tone_audible(samples, sample_rate, freq, reference):
    if len(samples) < sample_rate // 2:
        return False
    peak = 0.0
    for sample in samples:
        peak = max(peak, abs(sample))
    if peak < 0.02:
        return False
    return goertzel(samples, sample_rate, freq) > reference * 0.05

def synth(sample_rate, freq, amp, count):
    return [amp * math.sin(2 * math.pi * freq * i / sample_rate) for i in range(count)]

proof_n = rate
if tone_present([0.0] * proof_n, rate, 440):
    fail("sensitivity: silence passed the 440 Hz check")
if tone_present(synth(rate, 440, 0.01, proof_n), rate, 440):
    fail("sensitivity: a quiet 440 Hz tone passed")
if tone_present(synth(rate, 1000, 0.2, proof_n), rate, 440):
    fail("sensitivity: 1000 Hz passed the 440 Hz check")
if not tone_present(synth(rate, 440, 0.2, proof_n), rate, 440):
    fail("sensitivity: 440 Hz at 0.2 was rejected")
if not tone_present(synth(rate, 880, 0.2, proof_n), rate, 880):
    fail("sensitivity: 880 Hz at 0.2 was rejected")
mixed = [a + b for a, b in zip(synth(rate, 440, 0.2, proof_n), synth(rate, 880, 0.05, proof_n))]
if tone_absent(mixed, rate, 440):
    fail("sensitivity: a strong 440 Hz was treated as absent")
quiet_other = [a + b for a, b in zip(synth(rate, 880, 0.2, proof_n), synth(rate, 440, 0.01, proof_n))]
if not tone_absent(quiet_other, rate, 440):
    fail("sensitivity: a buried 440 Hz was not treated as absent")
reference_440 = goertzel(synth(rate, 440, 0.2, proof_n), rate, 440)
if tone_audible([0.0] * proof_n, rate, 440, reference_440):
    fail("sensitivity: silence passed the audible check")
if tone_audible(synth(rate, 440, 0.01, proof_n), rate, 440, reference_440):
    fail("sensitivity: a quiet 440 Hz passed the audible check")
if tone_audible(synth(rate, 1000, 0.2, proof_n), rate, 440, reference_440):
    fail("sensitivity: 1000 Hz passed the 440 Hz audible check")
both = [a + b for a, b in zip(synth(rate, 440, 0.2, proof_n), synth(rate, 880, 0.2, proof_n))]
if not tone_audible(both, rate, 440, reference_440) or not tone_audible(both, rate, 880, reference_440):
    fail("sensitivity: a two-tone mix was rejected")
print("cue-proof: tone check rejects silence, a quiet 440 Hz, and 1000 Hz")

def write_wav(path, freq, amp, seconds):
    count = rate * seconds
    with wave.open(path, "wb") as handle:
        handle.setnchannels(2)
        handle.setsampwidth(2)
        handle.setframerate(rate)
        frames = bytearray()
        for i in range(count):
            sample = int(max(-1.0, min(1.0, amp * math.sin(2 * math.pi * freq * i / rate))) * 32767)
            frames += struct.pack("<hh", sample, sample)
        handle.writeframes(frames)

def connect_ports(src, dst):
    result = subprocess.run(
        [pw("link"), "-r", socket, str(src), str(dst)],
        text=True,
        capture_output=True,
    )
    if result.returncode != 0:
        text = (result.stderr or "") + (result.stdout or "")
        if "exists" not in text.lower():
            fail("port connection failed: " + text.strip())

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
    verb = "set" + "-" + "param"
    subprocess.run(
        [pw("cli"), "-r", socket, verb, str(node_id), "PortConfig", body],
        check=False,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

def play_into(wav, target_name):
    before = {obj["id"] for obj in nodes(dump())}
    env = os.environ.copy()
    env["PIPEWIRE_PROPS"] = (
        "{ adapter.auto-port-config = { mode = dsp monitor = false control = false position = preserve } }"
    )
    proc = subprocess.Popen(
        [pw("cat"), "-p", "--target", "0", "-R", socket, wav],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    node_id = None
    deadline = time.time() + 5
    while time.time() < deadline:
        if proc.poll() is not None:
            fail("playback of " + wav + " exited before its node appeared")
        for obj in nodes(dump()):
            if obj["id"] not in before:
                node_id = obj["id"]
                break
        if node_id is not None:
            break
        time.sleep(0.05)
    if node_id is None:
        fail("playback node did not appear for " + target_name)
    outs = []
    ins = []
    deadline = time.time() + 4
    while time.time() < deadline:
        data = dump()
        target = find_name(data, target_name)
        if target is None:
            fail(target_name + " is missing")
        outs = output_ports(data, node_id)
        ins = input_ports(data, target["id"])
        if outs and ins:
            break
        time.sleep(0.05)
    if not outs or not ins:
        fail("playback or " + target_name + " has no ports")
    connect_ports(outs[0]["id"], ins[0]["id"])
    if len(outs) > 1 and len(ins) > 1:
        connect_ports(outs[1]["id"], ins[1]["id"])
    return proc

def record_from(node_name, wav, seconds):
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
    node_id = None
    try:
        deadline = time.time() + 5
        while time.time() < deadline:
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
        deadline = time.time() + 5
        while time.time() < deadline:
            data = dump()
            ins = input_ports(data, node_id)
            if ins:
                in_fl = ins[0]["id"]
                in_fr = ins[1]["id"] if len(ins) > 1 else None
                break
            time.sleep(0.05)
        if in_fl is None:
            fail("recorder input port did not appear")
        data = dump()
        src = find_name(data, node_name)
        if src is None:
            fail(node_name + " disappeared before recording")
        outs = output_ports(data, src["id"])
        if not outs:
            fail(node_name + " has no output to record")
        connect_ports(outs[0]["id"], in_fl)
        if in_fr is not None and len(outs) > 1:
            connect_ports(outs[1]["id"], in_fr)
        time.sleep(seconds)
    finally:
        if rec.poll() is None:
            rec.terminate()
            try:
                rec.wait(timeout=3)
            except subprocess.TimeoutExpired:
                rec.kill()
                rec.wait(timeout=3)
    if not os.path.isfile(wav) or os.path.getsize(wav) <= 44:
        fail("recording " + wav + " is missing or header-only")
    return read_wav(wav)

def read_wav(path):
    with wave.open(path, "rb") as handle:
        frames = handle.getnframes()
        sample_rate = handle.getframerate()
        raw = handle.readframes(frames)
    count = len(raw) // 2
    unpacked = struct.unpack("<" + str(count) + "h", raw)
    if handle_channels(path) == 2:
        left = [unpacked[i] / 32768.0 for i in range(0, len(unpacked), 2)]
    else:
        left = [sample / 32768.0 for sample in unpacked]
    return sample_rate, left

def handle_channels(path):
    with wave.open(path, "rb") as handle:
        return handle.getnchannels()

def sine_lag(a, b, sample_rate, freq):
    period = max(8, int(sample_rate / freq))
    window = min(len(a), len(b), sample_rate)
    if window < period * 2:
        return None
    best = 0
    best_score = None
    step = max(1, period // 32)
    for lag in range(-period, period + 1, step):
        score = 0.0
        used = 0
        for i in range(period, window - period):
            j = i + lag
            if 0 <= j < window:
                score += a[i] * b[j]
                used += 1
        if used == 0:
            continue
        score /= used
        if best_score is None or score > best_score:
            best_score = score
            best = lag
    return best

empty = os.path.join(work, "empty.toml")
chosen = os.path.join(work, "chosen.toml")
phones = os.path.join(work, "phones.toml")
write_scene(
    empty,
    "\n".join([
        "version = 1",
        "name = \"cue\"",
        "[master]",
        "monitor_mix = true",
        "monitor_sink = \"\"",
        "[[strips]]",
        "role = \"device:private-source\"",
        "name = \"mic\"",
        "",
    ]),
)
write_scene(
    chosen,
    "\n".join([
        "version = 1",
        "name = \"cue\"",
        "[master]",
        "monitor_mix = true",
        "monitor_sink = \"" + "default" + "\"",
        "[[strips]]",
        "role = \"device:private-source\"",
        "name = \"mic\"",
        "",
    ]),
)
write_scene(
    phones,
    "\n".join([
        "version = 1",
        "name = \"cue\"",
        "[master]",
        "monitor_mix = false",
        "monitor_sink = \"" + "default" + "\"",
        "[[strips]]",
        "role = \"device:private-source\"",
        "name = \"mic\"",
        "monitor_headphones = false",
        "[[strips]]",
        "role = \"device:private-music\"",
        "name = \"music\"",
        "monitor_headphones = true",
        "",
    ]),
)

log = os.path.join(work, "empty.log")
proc, handle = start_mix([empty, "--monitor-mix"], log)
try:
    data, node = wait_node(proc, log, "omamix.monitor")
    data, node = wait_outputs(proc, log, "omamix.monitor")
    owned_outputs(data, node)
    if linked_to(data, "omamix.monitor", "private-sink"):
        fail("empty monitor sink still linked the monitor")
    assert_not_into_mix(data)
    print("cue-proof: empty sink leaves omamix.monitor up and unlinked")
finally:
    stop_mix(proc, handle)

log = os.path.join(work, "chosen.log")
proc, handle = start_mix([chosen, "--monitor-mix", "--tone"], log)
try:
    data, node = wait_node(proc, log, "omamix.monitor")
    data, node = wait_outputs(proc, log, "omamix.monitor")
    owned_outputs(data, node)
    deadline = time.time() + 6
    while time.time() < deadline:
        data = dump()
        if linked_to(data, "omamix.monitor", "private-sink"):
            break
        if proc.poll() is not None:
            fail("monitor run exited before the sink link\n" + read_log(log)[-2000:])
        time.sleep(0.1)
    else:
        fail("monitor_sink default did not link omamix.monitor to private-sink")
    assert_not_into_mix(data)
    print("cue-proof: monitor_sink default links omamix.monitor to private-sink")
    sink_rate, sink_samples = record_from("private-sink", os.path.join(work, "monitor.wav"), 1.2)
    mic_rate, mic_samples = record_from("omamix.mix-mic", os.path.join(work, "mixmic-tone.wav"), 1.2)
    if not tone_present(sink_samples, sink_rate, 440) or not tone_present(mic_samples, mic_rate, 440):
        fail("monitor or Mix Mic is missing the 440 Hz tone")
    lag = sine_lag(mic_samples, sink_samples, rate, 440)
    if lag is None:
        print("MEASURED cue skew: unavailable quantum " + str(quantum))
    else:
        print(
            "MEASURED cue skew: sine lag "
            + str(lag)
            + " samples within one period; graph quantum "
            + str(quantum)
            + "; a pure sine cannot resolve a full quantum"
        )
finally:
    stop_mix(proc, handle)

write_wav(os.path.join(work, "mic.wav"), 440, 0.4, 20)
write_wav(os.path.join(work, "music.wav"), 880, 0.4, 20)
mic_play = None
music_play = None
log = os.path.join(work, "phones.log")
proc, handle = start_mix([phones], log)
try:
    data, node = wait_node(proc, log, "omamix.headphone.2")
    data, node = wait_outputs(proc, log, "omamix.headphone.2")
    owned_outputs(data, node)
    if find_name(data, "omamix.monitor") is not None:
        fail("headphone scene published a monitor stream")
    deadline = time.time() + 6
    while time.time() < deadline:
        data = dump()
        if linked_to(data, "omamix.headphone.2", "private-sink"):
            break
        if proc.poll() is not None:
            fail("headphone run exited before the sink link\n" + read_log(log)[-2000:])
        time.sleep(0.1)
    else:
        fail("headphone send did not link to private-sink")
    assert_not_into_mix(data)
    mic_play = play_into(os.path.join(work, "mic.wav"), "private-source")
    music_play = play_into(os.path.join(work, "music.wav"), "private-music")
    time.sleep(0.6)
    phone_rate, phone_samples = record_from("private-sink", os.path.join(work, "phones.wav"), 1.4)
    mix_rate, mix_samples = record_from("omamix.mix-mic", os.path.join(work, "mixmic-both.wav"), 1.4)
    if not tone_present(phone_samples, phone_rate, 880):
        fail("headphone path is missing the music tone")
    if not tone_absent(phone_samples, phone_rate, 440):
        fail("headphone path contains the mic tone")
    reference_440 = goertzel(synth(mix_rate, 440, 0.2, mix_rate), mix_rate, 440)
    reference_880 = goertzel(synth(mix_rate, 880, 0.2, mix_rate), mix_rate, 880)
    if not tone_audible(mix_samples, mix_rate, 440, reference_440):
        fail("Mix Mic is missing the mic tone, so the headphone check is vacuous")
    if not tone_audible(mix_samples, mix_rate, 880, reference_880):
        fail("Mix Mic is missing the music tone")
    print("cue-proof: headphone path has the music tone and not the mic tone")
finally:
    stop_mix(proc, handle)
    for play in (mic_play, music_play):
        if play is not None and play.poll() is None:
            play.terminate()
            try:
                play.wait(timeout=2)
            except subprocess.TimeoutExpired:
                play.kill()

print("cue-proof: pass")
PY
status=$?
set -e
if [ "$status" != 0 ]; then
  echo "cue-proof: pipewire log:" >&2
  tail -n 40 "$RUNTIME/pipewire.log" >&2 || true
  echo "cue-proof: client logs:" >&2
  for log in "$RUNTIME"/*.log; do
    echo "---- $log" >&2
    tail -n 30 "$log" >&2 || true
  done
  exit "$status"
fi
