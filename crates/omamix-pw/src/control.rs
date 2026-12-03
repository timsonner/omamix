use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use omamix_core::comp::CompUpdate;
use omamix_core::effect::MasterChain;
use omamix_core::eq::EqUpdate;
use omamix_core::graph::Scene;
use omamix_core::limit::LimitUpdate;
use omamix_core::params::StripParamUpdate;
use omamix_core::route::{self, ListedKind, ListedNode, ListedSink};
use omamix_core::{scene_from_toml, scene_to_toml};

use crate::rt::{CommandSender, EngineCommand};

const MAX_FRAME: usize = 1_048_576;
const SOCKET_NAME: &str = "omamix.sock";

pub struct ControlError {
    message: String,
}

impl ControlError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::fmt::Debug for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlError")
            .field("message", &self.message)
            .finish()
    }
}

impl std::error::Error for ControlError {}

pub fn socket_path_from(runtime_dir: Option<&std::ffi::OsStr>) -> Result<PathBuf, ControlError> {
    let Some(dir) = runtime_dir.filter(|value| !value.is_empty()) else {
        return Err(ControlError::new(
            "XDG_RUNTIME_DIR is unset, so there is no control socket",
        ));
    };
    Ok(PathBuf::from(dir).join(SOCKET_NAME))
}

pub fn default_socket_path() -> Result<PathBuf, ControlError> {
    socket_path_from(std::env::var_os("XDG_RUNTIME_DIR").as_deref())
}

pub struct Levels {
    pub catalog: Vec<ListedNode>,
    pub sinks: Vec<ListedSink>,
    pub default_source: Option<String>,
    pub catalog_ready: bool,
    pub published: bool,
    pub failure: Option<String>,
    pub master_peak: f32,
    pub master_rms: f32,
    pub strips: Vec<(u64, f32, f32)>,
    pub strip_gr: Vec<(u64, f32)>,
    pub master_gr: f32,
    pub sample_rate: u32,
    pub quantum: u32,
    pub strip_slots: Vec<(u64, u16)>,
    pub strip_muted: Vec<(u64, bool)>,
}

impl Levels {
    pub fn silent() -> Self {
        Self {
            catalog: Vec::new(),
            sinks: Vec::new(),
            default_source: None,
            catalog_ready: false,
            published: false,
            failure: None,
            master_peak: f32::NEG_INFINITY,
            master_rms: f32::NEG_INFINITY,
            strips: Vec::new(),
            strip_gr: Vec::new(),
            master_gr: 0.0,
            sample_rate: 0,
            quantum: 0,
            strip_slots: Vec::new(),
            strip_muted: Vec::new(),
        }
    }
}

impl Clone for Levels {
    fn clone(&self) -> Self {
        Self {
            catalog: self.catalog.clone(),
            sinks: self.sinks.clone(),
            default_source: self.default_source.clone(),
            catalog_ready: self.catalog_ready,
            published: self.published,
            failure: self.failure.clone(),
            master_peak: self.master_peak,
            master_rms: self.master_rms,
            strips: self.strips.clone(),
            strip_gr: self.strip_gr.clone(),
            master_gr: self.master_gr,
            sample_rate: self.sample_rate,
            quantum: self.quantum,
            strip_slots: self.strip_slots.clone(),
            strip_muted: self.strip_muted.clone(),
        }
    }
}

pub struct ControlState {
    scene: Mutex<Scene>,
    levels: Mutex<Levels>,
    commands: CommandSender,
}

impl ControlState {
    pub fn new(scene: Scene, commands: CommandSender) -> Arc<Self> {
        Arc::new(Self {
            scene: Mutex::new(scene),
            levels: Mutex::new(Levels::silent()),
            commands,
        })
    }

    pub fn scene(&self) -> Scene {
        lock(&self.scene).clone()
    }

    pub fn levels(&self) -> Levels {
        lock(&self.levels).clone()
    }

    pub fn publish(&self, scene: Scene, levels: Levels) {
        *lock(&self.scene) = scene;
        *lock(&self.levels) = levels;
    }

    pub fn submit(&self, command: EngineCommand) -> Result<(), ControlError> {
        if matches!(command, EngineCommand::Shutdown) {
            return Err(ControlError::new(
                "an attached client cannot stop the engine",
            ));
        }
        match &command {
            EngineCommand::ReplaceScene(scene) => {
                *lock(&self.scene) = (**scene).clone();
            }
            EngineCommand::SetMasterFaderDb(db) => {
                lock(&self.scene).master.set_fader_db(*db);
            }
            EngineCommand::SetMonitorMix(on) => {
                lock(&self.scene).master.monitor_mix = *on;
            }
            _ => {}
        }
        self.commands.submit(command);
        Ok(())
    }
}

pub struct ControlServer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    path: PathBuf,
}

impl ControlServer {
    pub fn bind(path: &Path, state: Arc<ControlState>) -> Result<Self, ControlError> {
        prepare_socket_path(path)?;
        let listener = bind_socket(path)?;
        listener
            .set_nonblocking(true)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("omamix-ctl".into())
            .spawn(move || accept_loop(listener, state, stop_flag))
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        Ok(Self {
            stop,
            thread: Some(thread),
            path: path.to_path_buf(),
        })
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(stream) = UnixStream::connect(&self.path) {
            drop(stream);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        remove_socket_file(&self.path);
    }
}

pub struct ControlClient {
    stream: UnixStream,
}

impl ControlClient {
    pub fn connect(path: &Path) -> Result<Self, ControlError> {
        let stream = UnixStream::connect(path).map_err(|_| {
            ControlError::new(format!(
                "no engine is listening at {}. Start the headless service, or run omamix without --attach",
                path.display()
            ))
        })?;
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        stream
            .set_write_timeout(Some(Duration::from_millis(500)))
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        Ok(Self { stream })
    }

    pub fn hello(&mut self) -> Result<Scene, ControlError> {
        let reply = self.roundtrip("hello")?;
        let Some(body) = reply.strip_prefix("hello\n") else {
            return Err(unexpected(&reply));
        };
        scene_from_toml(body).map_err(|err| ControlError::new(err.to_string()))
    }

    pub fn levels(&mut self) -> Result<Levels, ControlError> {
        let reply = self.roundtrip("levels")?;
        let Some(body) = reply.strip_prefix("levels\n") else {
            return Err(unexpected(&reply));
        };
        decode_levels(body)
    }

    pub fn submit(&mut self, command: EngineCommand) -> Result<(), ControlError> {
        if matches!(command, EngineCommand::Shutdown) {
            return Err(ControlError::new(
                "an attached client cannot stop the engine",
            ));
        }
        let body = encode_command(&command)?;
        let reply = self.roundtrip(&format!("command\n{body}"))?;
        expect_ok(&reply)
    }

    fn roundtrip(&mut self, frame: &str) -> Result<String, ControlError> {
        write_frame(&mut self.stream, frame)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        read_frame(&mut self.stream)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))
    }
}

pub struct ControlSession {
    client: Arc<Mutex<ControlClient>>,
    levels: Arc<Mutex<Levels>>,
    failure: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ControlSession {
    pub fn start(client: ControlClient) -> Self {
        let client = Arc::new(Mutex::new(client));
        let levels = Arc::new(Mutex::new(Levels::silent()));
        let failure = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let client_thread = Arc::clone(&client);
        let levels_thread = Arc::clone(&levels);
        let failure_thread = Arc::clone(&failure);
        let stop_thread = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("omamix-attach".into())
            .spawn(move || poll_levels(client_thread, levels_thread, failure_thread, stop_thread))
            .ok();
        Self {
            client,
            levels,
            failure,
            stop,
            thread,
        }
    }

    pub fn submit(&self, command: EngineCommand) -> Result<(), ControlError> {
        let result = lock(&self.client).submit(command);
        if let Err(err) = &result {
            *lock(&self.failure) = Some(err.to_string());
        }
        result
    }

    pub fn levels(&self) -> Levels {
        lock(&self.levels).clone()
    }

    pub fn failure(&self) -> Option<String> {
        lock(&self.failure).clone()
    }

    pub fn disconnect(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ControlSession {
    fn drop(&mut self) {
        self.disconnect();
    }
}

fn poll_levels(
    client: Arc<Mutex<ControlClient>>,
    levels: Arc<Mutex<Levels>>,
    failure: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        let read = lock(&client).levels();
        match read {
            Ok(next) => *lock(&levels) = next,
            Err(err) => {
                *lock(&failure) = Some(err.to_string());
                break;
            }
        }
        for _ in 0..6 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

fn accept_loop(listener: UnixListener, state: Arc<ControlState>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                eprintln!("omamix: control client attached");
                serve_client(stream, &state, &stop);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn serve_client(mut stream: UnixStream, state: &ControlState, stop: &AtomicBool) {
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let frame = match read_frame(&mut stream) {
            Ok(frame) => frame,
            Err(err) if err.kind() == io::ErrorKind::TimedOut => continue,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let reply = dispatch(&frame, state);
        if write_frame(&mut stream, &reply).is_err() {
            break;
        }
    }
}

fn dispatch(frame: &str, state: &ControlState) -> String {
    if frame == "hello" {
        return match scene_to_toml(&state.scene()) {
            Ok(text) => format!("hello\n{text}"),
            Err(err) => format!("err\n{err}"),
        };
    }
    if frame == "levels" {
        return format!("levels\n{}", encode_levels(&state.levels()));
    }
    if let Some(body) = frame.strip_prefix("command\n") {
        return match decode_command(body) {
            Ok(command) => match state.submit(command) {
                Ok(()) => "ok".to_string(),
                Err(err) => format!("err\n{err}"),
            },
            Err(err) => format!("err\n{err}"),
        };
    }
    "err\nunknown control request".to_string()
}

fn prepare_socket_path(path: &Path) -> Result<(), ControlError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            if UnixStream::connect(path).is_ok() {
                return Err(ControlError::new(format!(
                    "an engine is already listening at {}",
                    path.display()
                )));
            }
            remove_socket_file(path);
            Ok(())
        }
        Ok(_) => Err(ControlError::new(format!(
            "refusing to replace {}",
            path.display()
        ))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ControlError::new(format!("control socket: {err}"))),
    }
}

fn bind_socket(path: &Path) -> Result<UnixListener, ControlError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    }
    let listener = UnixListener::bind(path)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    let mut permissions = fs::metadata(path)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?
        .permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(path, permissions)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    let mode = fs::metadata(path)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?
        .permissions()
        .mode()
        & 0o777;
    if mode != 0o600 {
        remove_socket_file(path);
        return Err(ControlError::new(format!(
            "control socket mode is {mode:o}, wanted 600"
        )));
    }
    Ok(listener)
}

fn remove_socket_file(path: &Path) {
    if fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_socket())
        .unwrap_or(false)
    {
        let _ = fs::remove_file(path);
    }
}

fn write_frame(stream: &mut UnixStream, payload: &str) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame is too large",
        ));
    }
    let len = (payload.len() as u32).to_le_bytes();
    stream.write_all(&len)?;
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn read_frame(stream: &mut UnixStream) -> io::Result<String> {
    let mut len_buf = [0u8; 4];
    read_exact(stream, &mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame is too large",
        ));
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        read_exact(stream, &mut buf)?;
    }
    String::from_utf8(buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "control frame is not utf-8"))
}

fn read_exact(stream: &mut UnixStream, buf: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "control socket closed",
                ));
            }
            Ok(count) => filled += count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn unexpected(reply: &str) -> ControlError {
    if let Some(message) = reply.strip_prefix("err\n") {
        ControlError::new(message.to_string())
    } else {
        ControlError::new(format!("control socket: {reply}"))
    }
}

fn expect_ok(reply: &str) -> Result<(), ControlError> {
    if reply == "ok" {
        Ok(())
    } else {
        Err(unexpected(reply))
    }
}

fn encode_command(command: &EngineCommand) -> Result<String, ControlError> {
    Ok(match command {
        EngineCommand::Shutdown => "shutdown".to_string(),
        EngineCommand::SetMasterFaderDb(db) => format!("master-fader\n{}", hex_f32(*db)),
        EngineCommand::SetMonitorMix(on) => format!("monitor\n{}", flag(*on)),
        EngineCommand::SetStripParam { slot, update } => {
            format!("strip-param\n{slot}\n{}", encode_strip_param(update))
        }
        EngineCommand::SetStripEq { slot, update } => {
            format!("strip-eq\n{slot}\n{}", encode_eq(update))
        }
        EngineCommand::SetMasterEq(update) => format!("master-eq\n{}", encode_eq(update)),
        EngineCommand::SetStripComp { slot, update } => {
            format!("strip-comp\n{slot}\n{}", encode_comp(update))
        }
        EngineCommand::SetMasterComp(update) => format!("master-comp\n{}", encode_comp(update)),
        EngineCommand::SetMasterLimit(update) => format!("master-limit\n{}", encode_limit(update)),
        EngineCommand::SetMasterChain(chain) => {
            format!("master-chain\n{}", chain_toml(chain)?)
        }
        EngineCommand::ReplaceScene(scene) => {
            let text = scene_to_toml(scene).map_err(|err| ControlError::new(err.to_string()))?;
            format!("replace\n{text}")
        }
    })
}

fn chain_toml(chain: &MasterChain) -> Result<String, ControlError> {
    let mut scene = Scene::empty("chain");
    scene.master.chain = *chain;
    scene_to_toml(&scene).map_err(|err| ControlError::new(err.to_string()))
}

fn encode_strip_param(update: &StripParamUpdate) -> String {
    match update {
        StripParamUpdate::TrimDb(db) => format!("trim\n{}", hex_f32(*db)),
        StripParamUpdate::FaderDb(db) => format!("fader\n{}", hex_f32(*db)),
        StripParamUpdate::Pan(pan) => format!("pan\n{}", hex_f32(*pan)),
        StripParamUpdate::Mute(on) => format!("mute\n{}", flag(*on)),
        StripParamUpdate::Solo(on) => format!("solo\n{}", flag(*on)),
        StripParamUpdate::Enabled(on) => format!("enabled\n{}", flag(*on)),
    }
}

fn encode_eq(update: &EqUpdate) -> String {
    match update {
        EqUpdate::Band { index, gain_db } => format!("band\n{index}\n{}", hex_f32(*gain_db)),
        EqUpdate::HighPassEnabled(on) => format!("hpf\n{}", flag(*on)),
        EqUpdate::HighPassHz(hz) => format!("hpf-hz\n{}", hex_f32(*hz)),
        EqUpdate::Reset => "reset".to_string(),
    }
}

fn encode_comp(update: &CompUpdate) -> String {
    match update {
        CompUpdate::Enabled(on) => format!("enabled\n{}", flag(*on)),
        CompUpdate::ThresholdDb(db) => format!("threshold\n{}", hex_f32(*db)),
        CompUpdate::Ratio(ratio) => format!("ratio\n{}", hex_f32(*ratio)),
        CompUpdate::AttackMs(ms) => format!("attack\n{}", hex_f32(*ms)),
        CompUpdate::ReleaseMs(ms) => format!("release\n{}", hex_f32(*ms)),
        CompUpdate::KneeDb(db) => format!("knee\n{}", hex_f32(*db)),
        CompUpdate::MakeupDb(db) => format!("makeup\n{}", hex_f32(*db)),
        CompUpdate::Reset => "reset".to_string(),
    }
}

fn encode_limit(update: &LimitUpdate) -> String {
    match update {
        LimitUpdate::Enabled(on) => format!("enabled\n{}", flag(*on)),
        LimitUpdate::CeilingDb(db) => format!("ceiling\n{}", hex_f32(*db)),
        LimitUpdate::LookaheadMs(ms) => format!("lookahead\n{}", hex_f32(*ms)),
        LimitUpdate::Reset => "reset".to_string(),
    }
}

fn decode_command(body: &str) -> Result<EngineCommand, ControlError> {
    let (verb, rest) = split_verb(body);
    match verb {
        "shutdown" => Ok(EngineCommand::Shutdown),
        "master-fader" => Ok(EngineCommand::SetMasterFaderDb(parse_f32(first_line(
            rest,
        )?)?)),
        "monitor" => Ok(EngineCommand::SetMonitorMix(parse_flag(first_line(rest)?)?)),
        "strip-param" => {
            let mut lines = LineReader::new(rest);
            let slot = parse_slot(lines.next()?)?;
            let update = decode_strip_param(lines.next()?, lines.rest())?;
            Ok(EngineCommand::SetStripParam { slot, update })
        }
        "strip-eq" => {
            let mut lines = LineReader::new(rest);
            let slot = parse_slot(lines.next()?)?;
            let update = decode_eq(lines.next()?, lines.rest())?;
            Ok(EngineCommand::SetStripEq { slot, update })
        }
        "master-eq" => {
            let mut lines = LineReader::new(rest);
            Ok(EngineCommand::SetMasterEq(decode_eq(
                lines.next()?,
                lines.rest(),
            )?))
        }
        "strip-comp" => {
            let mut lines = LineReader::new(rest);
            let slot = parse_slot(lines.next()?)?;
            let update = decode_comp(lines.next()?, lines.rest())?;
            Ok(EngineCommand::SetStripComp { slot, update })
        }
        "master-comp" => {
            let mut lines = LineReader::new(rest);
            Ok(EngineCommand::SetMasterComp(decode_comp(
                lines.next()?,
                lines.rest(),
            )?))
        }
        "master-limit" => {
            let mut lines = LineReader::new(rest);
            Ok(EngineCommand::SetMasterLimit(decode_limit(
                lines.next()?,
                lines.rest(),
            )?))
        }
        "master-chain" => {
            let scene = scene_from_toml(rest).map_err(|err| ControlError::new(err.to_string()))?;
            Ok(EngineCommand::SetMasterChain(Box::new(scene.master.chain)))
        }
        "replace" => {
            let scene = scene_from_toml(rest).map_err(|err| ControlError::new(err.to_string()))?;
            Ok(EngineCommand::ReplaceScene(Box::new(scene)))
        }
        other => Err(ControlError::new(format!(
            "unknown control command {other}"
        ))),
    }
}

fn decode_strip_param(kind: &str, rest: &str) -> Result<StripParamUpdate, ControlError> {
    let value = first_line(rest)?;
    match kind {
        "trim" => Ok(StripParamUpdate::TrimDb(parse_f32(value)?)),
        "fader" => Ok(StripParamUpdate::FaderDb(parse_f32(value)?)),
        "pan" => Ok(StripParamUpdate::Pan(parse_f32(value)?)),
        "mute" => Ok(StripParamUpdate::Mute(parse_flag(value)?)),
        "solo" => Ok(StripParamUpdate::Solo(parse_flag(value)?)),
        "enabled" => Ok(StripParamUpdate::Enabled(parse_flag(value)?)),
        other => Err(ControlError::new(format!("unknown strip param {other}"))),
    }
}

fn decode_eq(kind: &str, rest: &str) -> Result<EqUpdate, ControlError> {
    match kind {
        "band" => {
            let mut lines = LineReader::new(rest);
            let index = parse_u8(lines.next()?)?;
            let gain_db = parse_f32(lines.next()?)?;
            Ok(EqUpdate::Band { index, gain_db })
        }
        "hpf" => Ok(EqUpdate::HighPassEnabled(parse_flag(first_line(rest)?)?)),
        "hpf-hz" => Ok(EqUpdate::HighPassHz(parse_f32(first_line(rest)?)?)),
        "reset" => Ok(EqUpdate::Reset),
        other => Err(ControlError::new(format!("unknown eq command {other}"))),
    }
}

fn decode_comp(kind: &str, rest: &str) -> Result<CompUpdate, ControlError> {
    if kind == "reset" {
        return Ok(CompUpdate::Reset);
    }
    let value = first_line(rest)?;
    match kind {
        "enabled" => Ok(CompUpdate::Enabled(parse_flag(value)?)),
        "threshold" => Ok(CompUpdate::ThresholdDb(parse_f32(value)?)),
        "ratio" => Ok(CompUpdate::Ratio(parse_f32(value)?)),
        "attack" => Ok(CompUpdate::AttackMs(parse_f32(value)?)),
        "release" => Ok(CompUpdate::ReleaseMs(parse_f32(value)?)),
        "knee" => Ok(CompUpdate::KneeDb(parse_f32(value)?)),
        "makeup" => Ok(CompUpdate::MakeupDb(parse_f32(value)?)),
        other => Err(ControlError::new(format!("unknown comp command {other}"))),
    }
}

fn decode_limit(kind: &str, rest: &str) -> Result<LimitUpdate, ControlError> {
    if kind == "reset" {
        return Ok(LimitUpdate::Reset);
    }
    let value = first_line(rest)?;
    match kind {
        "enabled" => Ok(LimitUpdate::Enabled(parse_flag(value)?)),
        "ceiling" => Ok(LimitUpdate::CeilingDb(parse_f32(value)?)),
        "lookahead" => Ok(LimitUpdate::LookaheadMs(parse_f32(value)?)),
        other => Err(ControlError::new(format!("unknown limit command {other}"))),
    }
}

struct LineReader<'a> {
    rest: &'a str,
}

impl<'a> LineReader<'a> {
    fn new(rest: &'a str) -> Self {
        Self { rest }
    }

    fn next(&mut self) -> Result<&'a str, ControlError> {
        if self.rest.is_empty() {
            return Err(ControlError::new("control command ended early"));
        }
        if let Some((line, tail)) = self.rest.split_once('\n') {
            self.rest = tail;
            Ok(line)
        } else {
            let line = self.rest;
            self.rest = "";
            Ok(line)
        }
    }

    fn rest(&self) -> &'a str {
        self.rest
    }
}

fn split_verb(body: &str) -> (&str, &str) {
    body.split_once('\n').unwrap_or((body, ""))
}

fn first_line(text: &str) -> Result<&str, ControlError> {
    LineReader::new(text).next()
}

fn parse_slot(text: &str) -> Result<u16, ControlError> {
    text.parse()
        .map_err(|_| ControlError::new(format!("bad slot {text}")))
}

fn parse_u8(text: &str) -> Result<u8, ControlError> {
    text.parse()
        .map_err(|_| ControlError::new(format!("bad index {text}")))
}

fn parse_f32(text: &str) -> Result<f32, ControlError> {
    let bits = u32::from_str_radix(text.trim(), 16)
        .map_err(|_| ControlError::new(format!("bad float {text}")))?;
    Ok(f32::from_bits(bits))
}

fn parse_flag(text: &str) -> Result<bool, ControlError> {
    match text.trim() {
        "1" => Ok(true),
        "0" => Ok(false),
        other => Err(ControlError::new(format!("bad flag {other}"))),
    }
}

fn hex_f32(value: f32) -> String {
    format!("{:08x}", value.to_bits())
}

fn flag(on: bool) -> &'static str {
    if on { "1" } else { "0" }
}

fn encode_levels(levels: &Levels) -> String {
    let mut lines = Vec::new();
    lines.push(format!("published={}", flag(levels.published)));
    lines.push(format!("ready={}", flag(levels.catalog_ready)));
    lines.push(format!(
        "failure={}",
        levels
            .failure
            .as_deref()
            .unwrap_or("")
            .replace(['\n', '\r'], " ")
    ));
    lines.push(format!("master_peak={}", hex_f32(levels.master_peak)));
    lines.push(format!("master_rms={}", hex_f32(levels.master_rms)));
    lines.push(format!("master_gr={}", hex_f32(levels.master_gr)));
    lines.push(format!("rate={}", levels.sample_rate));
    lines.push(format!("quantum={}", levels.quantum));
    lines.push(format!(
        "default={}",
        levels
            .default_source
            .as_deref()
            .unwrap_or("")
            .replace(['\n', '\r', '\t'], " ")
    ));
    for (id, peak, rms) in &levels.strips {
        lines.push(format!(
            "strip\t{id}\t{}\t{}",
            hex_f32(*peak),
            hex_f32(*rms)
        ));
    }
    for (id, gr) in &levels.strip_gr {
        lines.push(format!("gr\t{id}\t{}", hex_f32(*gr)));
    }
    for (id, slot) in &levels.strip_slots {
        lines.push(format!("slot\t{id}\t{slot}"));
    }
    for (id, muted) in &levels.strip_muted {
        lines.push(format!("muted\t{id}\t{}", flag(*muted)));
    }
    for node in &levels.catalog {
        lines.push(format!("node\t{}", route::format_listed_node(node)));
    }
    for sink in &levels.sinks {
        lines.push(format!(
            "sink\t{}\t{}",
            one_line(&sink.node_name),
            one_line(&sink.description)
        ));
    }
    lines.join("\n")
}

fn one_line(value: &str) -> String {
    value.replace(['\n', '\r', '\t'], " ")
}

fn decode_levels(body: &str) -> Result<Levels, ControlError> {
    let mut levels = Levels::silent();
    for line in body.split('\n') {
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("published=") {
            levels.published = parse_flag(rest)?;
        } else if let Some(rest) = line.strip_prefix("ready=") {
            levels.catalog_ready = parse_flag(rest)?;
        } else if let Some(rest) = line.strip_prefix("failure=") {
            if !rest.is_empty() {
                levels.failure = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("master_peak=") {
            levels.master_peak = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("master_rms=") {
            levels.master_rms = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("master_gr=") {
            levels.master_gr = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("rate=") {
            levels.sample_rate = parse_u32(rest)?;
        } else if let Some(rest) = line.strip_prefix("quantum=") {
            levels.quantum = parse_u32(rest)?;
        } else if let Some(rest) = line.strip_prefix("default=") {
            if !rest.is_empty() {
                levels.default_source = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("strip\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let peak = parse_f32(parts.next().unwrap_or(""))?;
            let rms = parse_f32(parts.next().unwrap_or(""))?;
            levels.strips.push((id, peak, rms));
        } else if let Some(rest) = line.strip_prefix("gr\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let gr = parse_f32(parts.next().unwrap_or(""))?;
            levels.strip_gr.push((id, gr));
        } else if let Some(rest) = line.strip_prefix("slot\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let slot = parse_slot(parts.next().unwrap_or(""))?;
            levels.strip_slots.push((id, slot));
        } else if let Some(rest) = line.strip_prefix("muted\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let muted = parse_flag(parts.next().unwrap_or(""))?;
            levels.strip_muted.push((id, muted));
        } else if let Some(rest) = line.strip_prefix("node\t") {
            let Some(node) = route::parse_listed_line(rest) else {
                return Err(ControlError::new(format!("bad catalog line {rest}")));
            };
            levels.catalog.push(node);
        } else if let Some(rest) = line.strip_prefix("sink\t") {
            let Some((name, description)) = rest.split_once('\t') else {
                return Err(ControlError::new(format!("bad sink line {rest}")));
            };
            levels.sinks.push(ListedSink {
                node_name: name.to_string(),
                description: description.to_string(),
            });
        } else {
            return Err(ControlError::new(format!("bad levels line {line}")));
        }
    }
    Ok(levels)
}

fn parse_u32(text: &str) -> Result<u32, ControlError> {
    text.parse()
        .map_err(|_| ControlError::new(format!("bad number {text}")))
}

fn parse_u64(text: &str) -> Result<u64, ControlError> {
    text.parse()
        .map_err(|_| ControlError::new(format!("bad number {text}")))
}

pub fn level_drop_is_master_fader(drop_db: f32) -> bool {
    (4.5..=7.5).contains(&drop_db)
}

pub fn exercise_control_protocol() {
    let before = assert_tone_drop();
    let dir = std::env::temp_dir().join(format!(
        "omamix-ctl-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = DirGuard(dir.clone());
    let path = dir.join(SOCKET_NAME);
    assert_eq!(socket_path_from(Some(dir.as_os_str())).unwrap(), path);
    let queue = crate::rt::CommandQueue::new();
    let state = ControlState::new(Scene::empty("service"), queue.sender());
    let server = ControlServer::bind(&path, Arc::clone(&state)).unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    match ControlServer::bind(&path, Arc::clone(&state)) {
        Err(err) => assert!(err.to_string().contains("already listening")),
        Ok(_) => panic!("second bind should fail"),
    }
    let missing = dir.join("missing.sock");
    match ControlClient::connect(&missing) {
        Err(err) => assert!(err.to_string().contains("no engine is listening")),
        Ok(_) => panic!("missing socket should fail"),
    }
    exercise_commands(&path, &queue, &state);
    exercise_levels(&path, &queue, &state, before);
    drop(server);
    exercise_stale_socket(&path, state);
    drop(guard);
}

fn assert_tone_drop() -> f32 {
    assert!(socket_path_from(None).is_err());
    assert!(socket_path_from(Some(std::ffi::OsStr::new(""))).is_err());
    let before = omamix_core::linear_to_db(0.2);
    let after = omamix_core::linear_to_db(0.2 * omamix_core::db_to_linear(-6.0));
    let drop_db = before - after;
    assert!((drop_db - 6.0).abs() < 0.05, "{drop_db}");
    assert!(level_drop_is_master_fader(drop_db));
    assert!(!level_drop_is_master_fader(0.0));
    assert!(!level_drop_is_master_fader(12.0));
    assert!(!level_drop_is_master_fader(-6.0));
    before
}

fn exercise_commands(path: &Path, queue: &crate::rt::CommandQueue, state: &ControlState) {
    let mut client = ControlClient::connect(path).unwrap();
    let scene = client.hello().unwrap();
    assert_eq!(scene.name, "service");
    assert!(client.submit(EngineCommand::Shutdown).is_err());
    assert!(queue.try_recv().is_none());
    let probe = client.roundtrip("command\nshutdown").unwrap();
    assert!(probe.starts_with("err\n"));
    assert!(probe.contains("cannot stop"));
    assert!(queue.try_recv().is_none());
    client
        .submit(EngineCommand::SetMasterFaderDb(-6.0))
        .unwrap();
    match queue.try_recv() {
        Some(EngineCommand::SetMasterFaderDb(db)) => assert!((db - (-6.0)).abs() < 1.0e-6),
        other => panic!("master fader was {other:?}"),
    }
    assert!((state.scene().master.fader_db() - (-6.0)).abs() < 1.0e-6);
    exercise_param_commands(&mut client, queue);
    exercise_scene_replace(&mut client, queue);
}

fn exercise_param_commands(client: &mut ControlClient, queue: &crate::rt::CommandQueue) {
    client.submit(EngineCommand::SetMonitorMix(true)).unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMonitorMix(true))
    ));
    client
        .submit(EngineCommand::SetStripParam {
            slot: 2,
            update: StripParamUpdate::FaderDb(-3.0),
        })
        .unwrap();
    match queue.try_recv() {
        Some(EngineCommand::SetStripParam { slot, update }) => {
            assert_eq!(slot, 2);
            assert_eq!(update, StripParamUpdate::FaderDb(-3.0));
        }
        other => panic!("strip param was {other:?}"),
    }
    client
        .submit(EngineCommand::SetStripEq {
            slot: 1,
            update: EqUpdate::Band {
                index: 3,
                gain_db: 2.5,
            },
        })
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetStripEq { slot: 1, .. })
    ));
    client
        .submit(EngineCommand::SetMasterEq(EqUpdate::Reset))
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMasterEq(EqUpdate::Reset))
    ));
    client
        .submit(EngineCommand::SetStripComp {
            slot: 1,
            update: CompUpdate::Enabled(true),
        })
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetStripComp { slot: 1, .. })
    ));
    client
        .submit(EngineCommand::SetMasterComp(CompUpdate::ThresholdDb(-24.0)))
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMasterComp(_))
    ));
    client
        .submit(EngineCommand::SetMasterLimit(LimitUpdate::LookaheadMs(8.0)))
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMasterLimit(_))
    ));
    let mut chain = MasterChain::standard();
    assert!(chain.set_bypass(0, true));
    client
        .submit(EngineCommand::SetMasterChain(Box::new(chain)))
        .unwrap();
    match queue.try_recv() {
        Some(EngineCommand::SetMasterChain(got)) => {
            assert!(got.blocks()[0].bypassed());
        }
        other => panic!("chain was {other:?}"),
    }
}

fn exercise_scene_replace(client: &mut ControlClient, queue: &crate::rt::CommandQueue) {
    let mut edited = Scene::empty("attached");
    edited.master.set_fader_db(-6.0);
    edited.strips.push(omamix_core::Strip::new(
        1,
        "voice",
        omamix_core::route::SourceKind::DefaultSource,
    ));
    edited.strips[0].fader_db = -3.0;
    client
        .submit(EngineCommand::ReplaceScene(Box::new(edited)))
        .unwrap();
    match queue.try_recv() {
        Some(EngineCommand::ReplaceScene(got)) => {
            assert!((got.master.fader_db() - (-6.0)).abs() < 1.0e-4);
            assert!((got.strips[0].fader_db - (-3.0)).abs() < 1.0e-4);
            assert_eq!(got.strips[0].name, "voice");
        }
        other => panic!("replace was {other:?}"),
    }
    let again = client.hello().unwrap();
    assert!((again.master.fader_db() - (-6.0)).abs() < 1.0e-4);
    assert!((again.strips[0].fader_db - (-3.0)).abs() < 1.0e-4);
}

fn exercise_levels(
    path: &Path,
    queue: &crate::rt::CommandQueue,
    state: &ControlState,
    before: f32,
) {
    let mut client = ControlClient::connect(path).unwrap();
    let again = client.hello().unwrap();
    let sample = sample_levels(before);
    state.publish(again, sample);
    let got = client.levels().unwrap();
    assert!(got.published);
    assert!(got.catalog_ready);
    assert!((got.master_peak - before).abs() < 1.0e-4);
    assert!((got.master_rms - (before - 3.0)).abs() < 1.0e-4);
    assert_eq!(got.sample_rate, 48_000);
    assert_eq!(got.quantum, 1024);
    assert_eq!(got.default_source.as_deref(), Some("private-source"));
    assert_eq!(got.strips, vec![(1, -20.0, -23.0)]);
    assert_eq!(got.strip_slots, vec![(1, 4)]);
    assert_eq!(got.catalog.len(), 1);
    assert_eq!(got.catalog[0].node_name, "node-a");
    assert_eq!(got.sinks[0].node_name, "sink-a");
    assert_eq!(got.failure.as_deref(), Some("none yet"));
    drop(client);
    let session_client = ControlClient::connect(path).unwrap();
    let mut session = ControlSession::start(session_client);
    let mut saw = false;
    for _ in 0..40 {
        if (session.levels().master_peak - before).abs() < 1.0e-3 {
            saw = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(saw, "attached session did not see the mix level");
    session
        .submit(EngineCommand::SetMasterFaderDb(-6.0))
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMasterFaderDb(_))
    ));
    session.disconnect();
    assert!(queue.try_recv().is_none());
}

fn sample_levels(before: f32) -> Levels {
    let mut sample = Levels::silent();
    sample.published = true;
    sample.catalog_ready = true;
    sample.master_peak = before;
    sample.master_rms = before - 3.0;
    sample.master_gr = -1.5;
    sample.sample_rate = 48_000;
    sample.quantum = 1024;
    sample.default_source = Some("private-source".to_string());
    sample.strips.push((1, -20.0, -23.0));
    sample.strip_gr.push((1, -2.0));
    sample.strip_slots.push((1, 4));
    sample.strip_muted.push((1, false));
    sample.catalog.push(ListedNode {
        kind: ListedKind::Device,
        node_name: "node-a".to_string(),
        description: "A node".to_string(),
        application_name: String::new(),
        binary: String::new(),
    });
    sample.sinks.push(ListedSink {
        node_name: "sink-a".to_string(),
        description: "A sink".to_string(),
    });
    sample.failure = Some("none yet".to_string());
    sample
}

fn exercise_stale_socket(path: &Path, state: Arc<ControlState>) {
    let stale = UnixListener::bind(path).unwrap();
    drop(stale);
    let recovered = ControlServer::bind(path, state).unwrap();
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(recovered);
    assert!(fs::symlink_metadata(path).is_err());
}

struct DirGuard(PathBuf);

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
