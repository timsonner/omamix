use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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
const IO_TIMEOUT: Duration = Duration::from_millis(200);
const SHUTDOWN_BOUND: Duration = Duration::from_millis(500);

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
    live: Arc<Mutex<Option<UnixStream>>>,
    lock_file: fs::File,
}

impl ControlServer {
    pub fn bind(path: &Path, state: Arc<ControlState>) -> Result<Self, ControlError> {
        let lock_file = lock_socket(path)?;
        prepare_socket_path(path)?;
        let listener = bind_socket(path)?;
        listener
            .set_nonblocking(true)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let live = Arc::new(Mutex::new(None));
        let live_flag = Arc::clone(&live);
        let thread = match thread::Builder::new()
            .name("omamix-ctl".into())
            .spawn(move || accept_loop(listener, state, stop_flag, live_flag))
        {
            Ok(thread) => thread,
            Err(err) => {
                remove_socket_file(path);
                return Err(ControlError::new(format!("control socket: {err}")));
            }
        };
        Ok(Self {
            stop,
            thread: Some(thread),
            path: path.to_path_buf(),
            live,
            lock_file,
        })
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(stream) = lock(&self.live).take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Ok(stream) = UnixStream::connect(&self.path) {
            drop(stream);
        }
        if let Some(thread) = self.thread.take() {
            let started = Instant::now();
            while !thread.is_finished() && started.elapsed() < SHUTDOWN_BOUND {
                thread::sleep(Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
        remove_socket_file(&self.path);
        let _held = &self.lock_file;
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
        read_client_frame(&mut self.stream)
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

fn accept_loop(
    listener: UnixListener,
    state: Arc<ControlState>,
    stop: Arc<AtomicBool>,
    live: Arc<Mutex<Option<UnixStream>>>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if !accept_peer(&stream) {
                    eprintln!("omamix: control client refused");
                    continue;
                }
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                if let Ok(cloned) = stream.try_clone() {
                    *lock(&live) = Some(cloned);
                }
                eprintln!("omamix: control client attached");
                serve_client(stream, &state, &stop);
                *lock(&live) = None;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn accept_peer(stream: &UnixStream) -> bool {
    let peer = rustix::net::sockopt::socket_peercred(stream)
        .ok()
        .map(|cred| cred.uid);
    peer_uid_allowed(peer)
}

fn peer_uid_allowed(peer: Option<rustix::process::Uid>) -> bool {
    match peer {
        Some(uid) => uid == rustix::process::geteuid(),
        None => false,
    }
}

fn serve_client(mut stream: UnixStream, state: &ControlState, stop: &AtomicBool) {
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let frame = match read_frame(&mut stream, stop) {
            Ok(frame) => frame,
            Err(err) if err.kind() == io::ErrorKind::TimedOut => continue,
            Err(err)
                if err.kind() == io::ErrorKind::Interrupted && !stop.load(Ordering::Relaxed) =>
            {
                continue;
            }
            Err(_) => break,
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let reply = dispatch(&frame, state);
        if stop.load(Ordering::Relaxed) {
            break;
        }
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
    let _private = UmaskGuard::private();
    let listener = UnixListener::bind(path)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    let mode = match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o777,
        Err(err) => {
            remove_socket_file(path);
            return Err(ControlError::new(format!("control socket: {err}")));
        }
    };
    if mode != 0o600 {
        remove_socket_file(path);
        return Err(ControlError::new(format!(
            "control socket mode is {mode:o}, wanted 600"
        )));
    }
    Ok(listener)
}

fn lock_socket(path: &Path) -> Result<fs::File, ControlError> {
    let lock_path = socket_lock_path(path);
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    }
    let _private = UmaskGuard::private();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    let mut permissions = file
        .metadata()
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?
        .permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(&lock_path, permissions)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    Ok(file)
}

fn socket_lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .unwrap_or(std::ffi::OsStr::new(SOCKET_NAME))
        .to_os_string();
    name.push(".lock");
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

struct UmaskGuard(rustix::fs::Mode);

impl UmaskGuard {
    fn private() -> Self {
        Self(rustix::process::umask(rustix::fs::Mode::from_raw_mode(
            0o177,
        )))
    }

    fn clear() -> Self {
        Self(rustix::process::umask(rustix::fs::Mode::from_raw_mode(0)))
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        let _ = rustix::process::umask(self.0);
    }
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

fn read_client_frame(stream: &mut UnixStream) -> io::Result<String> {
    static STOP: AtomicBool = AtomicBool::new(false);
    read_frame(stream, &STOP)
}

fn read_frame(stream: &mut UnixStream, stop: &AtomicBool) -> io::Result<String> {
    let mut len_buf = [0u8; 4];
    read_exact(stream, &mut len_buf, stop)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame is too large",
        ));
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        read_exact(stream, &mut buf, stop)?;
    }
    String::from_utf8(buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "control frame is not utf-8"))
}

fn read_exact(stream: &mut UnixStream, buf: &mut [u8], stop: &AtomicBool) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "control socket stopping",
            ));
        }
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
    let missing = dir.join("missing.sock");
    match ControlClient::connect(&missing) {
        Err(err) => assert!(err.to_string().contains("no engine is listening")),
        Ok(_) => panic!("missing socket should fail"),
    }
    exercise_commands(&path, &queue, &state);
    exercise_levels(&path, &queue, &state, before);
    drop(server);
    exercise_stale_socket(&path, state);
    exercise_socket_mode(&dir);
    exercise_one_listener(&dir);
    exercise_shutdown_bound(&dir);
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

fn exercise_socket_mode(dir: &Path) {
    let ours = rustix::process::geteuid();
    assert!(peer_uid_allowed(Some(ours)));
    assert!(!peer_uid_allowed(Some(rustix::process::Uid::from_raw(
        ours.as_raw().wrapping_add(1)
    ))));
    assert!(!peer_uid_allowed(None));
    if ours.is_root() {
        assert!(!peer_uid_allowed(Some(rustix::process::Uid::from_raw(1))));
    } else {
        assert!(!peer_uid_allowed(Some(rustix::process::Uid::ROOT)));
    }
    let path = dir.join("mode.sock");
    let wide = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let watch_path = path.clone();
    let watch_wide = Arc::clone(&wide);
    let watch_stop = Arc::clone(&stop);
    let watcher = thread::spawn(move || {
        while !watch_stop.load(Ordering::Relaxed) {
            if let Ok(meta) = fs::symlink_metadata(&watch_path)
                && meta.permissions().mode() & 0o777 & !0o600 != 0
            {
                watch_wide.store(true, Ordering::Relaxed);
            }
        }
    });
    let _umask = UmaskGuard::clear();
    for index in 0..8 {
        let state = ControlState::new(
            Scene::empty("mode"),
            crate::rt::CommandQueue::new().sender(),
        );
        let server = ControlServer::bind(&path, state).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{index}");
        let lock_mode = fs::metadata(socket_lock_path(&path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600);
        if index == 0 {
            let mut client = ControlClient::connect(&path).unwrap();
            assert_eq!(client.hello().unwrap().name, "mode");
        }
        drop(server);
    }
    let now = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0));
    assert_eq!(now.as_raw_mode(), 0);
    stop.store(true, Ordering::Relaxed);
    watcher.join().unwrap();
    assert!(!wide.load(Ordering::Relaxed));
}

fn exercise_one_listener(dir: &Path) {
    let foreign_path = dir.join("foreign.sock");
    let foreign = UnixListener::bind(&foreign_path).unwrap();
    let foreign_state = ControlState::new(
        Scene::empty("foreign"),
        crate::rt::CommandQueue::new().sender(),
    );
    match ControlServer::bind(&foreign_path, foreign_state) {
        Err(err) => assert!(err.to_string().contains("already listening")),
        Ok(_) => panic!("a live socket should be refused"),
    }
    drop(foreign);
    let _ = fs::remove_file(&foreign_path);
    let path = dir.join("dual.sock");
    let stale = UnixListener::bind(&path).unwrap();
    drop(stale);
    let state = ControlState::new(
        Scene::empty("dual"),
        crate::rt::CommandQueue::new().sender(),
    );
    let path_a = path.clone();
    let state_a = Arc::clone(&state);
    let first = thread::spawn(move || ControlServer::bind(&path_a, state_a));
    let path_b = path.clone();
    let state_b = Arc::clone(&state);
    let second = thread::spawn(move || ControlServer::bind(&path_b, state_b));
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let finished = usize::from(first.is_finished()) + usize::from(second.is_finished());
        if finished >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    thread::sleep(Duration::from_millis(100));
    let finished = usize::from(first.is_finished()) + usize::from(second.is_finished());
    assert_eq!(finished, 1);
    let (ready, waiting) = if first.is_finished() {
        (first, second)
    } else {
        (second, first)
    };
    let server = ready.join().unwrap().unwrap();
    let mut client = ControlClient::connect(&path).unwrap();
    assert_eq!(client.hello().unwrap().name, "dual");
    drop(client);
    let late_path = path.clone();
    let late_state = Arc::clone(&state);
    let late = thread::spawn(move || ControlServer::bind(&late_path, late_state));
    thread::sleep(Duration::from_millis(200));
    assert!(!late.is_finished());
    assert!(!waiting.is_finished());
    drop(server);
    release_starters(&path, [waiting, late]);
}

fn release_starters(path: &Path, starters: [JoinHandle<Result<ControlServer, ControlError>>; 2]) {
    let [first, second] = starters;
    let mut pending = [Some(first), Some(second)];
    let mut saw = 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while pending.iter().any(|slot| slot.is_some()) {
        if Instant::now() > deadline {
            panic!("a starter stayed blocked after the lock was released");
        }
        for slot in &mut pending {
            let Some(handle) = slot.take_if(|handle| handle.is_finished()) else {
                continue;
            };
            let next = handle.join().unwrap().unwrap();
            let mut client = ControlClient::connect(path).unwrap();
            assert_eq!(client.hello().unwrap().name, "dual");
            drop(client);
            drop(next);
            saw += 1;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(saw, 2);
}

fn exercise_shutdown_bound(dir: &Path) {
    exercise_unread_shutdown(dir);
    exercise_dribble_shutdown(dir);
}

fn exercise_unread_shutdown(dir: &Path) {
    let path = dir.join("hang.sock");
    let state = ControlState::new(
        Scene::empty("hang"),
        crate::rt::CommandQueue::new().sender(),
    );
    let server = ControlServer::bind(&path, state).unwrap();
    let stream = UnixStream::connect(&path).unwrap();
    let worker = thread::spawn(move || pump_until_error(stream));
    thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    drop(server);
    let elapsed = started.elapsed();
    let _ = worker.join();
    assert!(
        elapsed < Duration::from_millis(1000),
        "shutdown waited {elapsed:?}"
    );
}

fn pump_until_error(mut stream: UnixStream) {
    let payload = b"hello";
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(payload);
    loop {
        if stream.write_all(&frame).is_err() {
            break;
        }
    }
}

fn exercise_dribble_shutdown(dir: &Path) {
    let path = dir.join("dribble.sock");
    let state = ControlState::new(
        Scene::empty("dribble"),
        crate::rt::CommandQueue::new().sender(),
    );
    let server = ControlServer::bind(&path, state).unwrap();
    let stream = UnixStream::connect(&path).unwrap();
    let worker = thread::spawn(move || {
        let mut stream = stream;
        let mut piece = 1u32.to_le_bytes().to_vec();
        piece.push(b'h');
        loop {
            if stream.write_all(&piece).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    });
    thread::sleep(Duration::from_millis(120));
    let started = Instant::now();
    drop(server);
    let elapsed = started.elapsed();
    let _ = worker.join();
    assert!(
        elapsed < Duration::from_millis(1000),
        "dribble shutdown waited {elapsed:?}"
    );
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
