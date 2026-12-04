use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

pub const DESKTOP_NODE_NAME: &str = "omamix.desktop";
pub const TARGET_OBJECT_KEY: &str = "target.object";
pub const SPA_STRING: &str = "Spa:String";
pub const CONFIRM_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Requested,
    Routed,
    Failed,
    Restoring,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteState {
    Moving,
    Routed,
    CouldNotMove,
    ReleasedLoopGuard,
    ReleasedStripRemoved,
}

impl RouteState {
    pub fn token(self) -> &'static str {
        match self {
            Self::Moving => "moving",
            Self::Routed => "routed",
            Self::CouldNotMove => "pinned",
            Self::ReleasedLoopGuard => "loop",
            Self::ReleasedStripRemoved => "removed",
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "moving" => Some(Self::Moving),
            "routed" => Some(Self::Routed),
            "pinned" => Some(Self::CouldNotMove),
            "loop" => Some(Self::ReleasedLoopGuard),
            "removed" => Some(Self::ReleasedStripRemoved),
            _ => None,
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Routed => 5,
            Self::Moving => 4,
            Self::CouldNotMove => 3,
            Self::ReleasedLoopGuard => 2,
            Self::ReleasedStripRemoved => 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PriorTarget {
    value: String,
    spa_type: String,
}

pub trait RouteIo {
    fn sink_id(&self) -> Option<u32>;
    fn ensure_sink(&mut self);
    fn drop_sink(&mut self);
    fn write_target(
        &mut self,
        subject: u32,
        value: Option<&str>,
        spa_type: &str,
        prior: Option<&str>,
    );
}

pub struct StreamIn {
    pub node: u32,
    pub strip_id: Option<u64>,
    pub flag: bool,
    pub live_tap: bool,
    pub loop_refused: bool,
}

pub struct DriveIn<'a> {
    pub now: Instant,
    pub streams: &'a [StreamIn],
    pub edges_from: &'a [u32],
    pub shutdown: bool,
}

#[derive(Clone, Debug)]
struct Track {
    phase: Phase,
    strip_id: Option<u64>,
    prior: Option<PriorTarget>,
    prior_set: bool,
    since: Option<Instant>,
    release: Option<RouteState>,
    wrote: bool,
    swept: bool,
    restore_sent: bool,
}

impl Track {
    fn idle() -> Self {
        Self {
            phase: Phase::Idle,
            strip_id: None,
            prior: None,
            prior_set: false,
            since: None,
            release: None,
            wrote: false,
            swept: false,
            restore_sent: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DesktopRoutes {
    tracks: BTreeMap<u32, Track>,
}

impl DesktopRoutes {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn note_prior(&mut self, subject: u32, value: Option<&str>, spa_type: &str) {
        if subject == 0 {
            return;
        }
        let track = self.tracks.entry(subject).or_insert_with(Track::idle);
        if track.wrote || track.prior_set {
            return;
        }
        track.prior_set = true;
        track.prior = value.map(|value| PriorTarget {
            value: value.to_string(),
            spa_type: spa_type.to_string(),
        });
    }

    pub fn phase(&self, node: u32) -> Phase {
        self.tracks
            .get(&node)
            .map(|track| track.phase)
            .unwrap_or(Phase::Idle)
    }

    pub fn subjects(&self) -> Vec<u32> {
        self.tracks.keys().copied().collect()
    }

    pub fn busy(&self) -> bool {
        self.tracks.values().any(|track| {
            matches!(
                track.phase,
                Phase::Requested | Phase::Routed | Phase::Failed | Phase::Restoring
            )
        })
    }

    pub fn statuses(&self) -> Vec<(u64, RouteState)> {
        let mut best: BTreeMap<u64, RouteState> = BTreeMap::new();
        for track in self.tracks.values() {
            let Some(strip) = track.strip_id else {
                continue;
            };
            let Some(state) = visible(track) else {
                continue;
            };
            match best.get(&strip) {
                Some(have) if have.rank() >= state.rank() => {}
                _ => {
                    best.insert(strip, state);
                }
            }
        }
        best.into_iter().collect()
    }

    pub fn drive(&mut self, io: &mut impl RouteIo, input: &DriveIn<'_>) {
        self.sweep(io);
        if input.shutdown {
            self.restore_shutdown(io, input);
            self.settle_sink(io, input, true);
            return;
        }
        let mut nodes = BTreeSet::new();
        for stream in input.streams {
            if stream.node != 0 {
                nodes.insert(stream.node);
            }
        }
        for id in input.edges_from {
            if *id != 0 {
                nodes.insert(*id);
            }
        }
        for id in self.tracks.keys().copied() {
            if id != 0 {
                nodes.insert(id);
            }
        }
        for node in nodes {
            self.step(io, input, node);
        }
        self.settle_sink(io, input, false);
    }

    fn sweep(&mut self, io: &mut impl RouteIo) {
        let hits: Vec<u32> = self
            .tracks
            .iter()
            .filter_map(|(id, track)| {
                if *id == 0 || track.swept || track.wrote {
                    return None;
                }
                track
                    .prior
                    .as_ref()
                    .filter(|prior| prior.value == DESKTOP_NODE_NAME)
                    .map(|_| *id)
            })
            .collect();
        for id in hits {
            if let Some(track) = self.tracks.get_mut(&id) {
                track.swept = true;
                track.prior = None;
                track.prior_set = true;
                track.wrote = false;
            }
            io.write_target(id, None, "", None);
        }
    }

    fn restore_shutdown(&mut self, io: &mut impl RouteIo, input: &DriveIn<'_>) {
        let mut nodes = BTreeSet::new();
        for id in self.tracks.keys().copied() {
            if id != 0 {
                nodes.insert(id);
            }
        }
        for id in input.edges_from {
            if *id != 0 {
                nodes.insert(*id);
            }
        }
        for node in nodes {
            let active = self.tracks.get(&node).is_some_and(|track| {
                track.wrote
                    || matches!(
                        track.phase,
                        Phase::Requested | Phase::Routed | Phase::Failed | Phase::Restoring
                    )
            }) || input.edges_from.contains(&node);
            if !active {
                continue;
            }
            self.begin_restore(io, node, input.now, None, Phase::Idle);
        }
    }

    fn step(&mut self, io: &mut impl RouteIo, input: &DriveIn<'_>, node: u32) {
        let stream = input
            .streams
            .iter()
            .find(|stream| stream.node == node)
            .map(|stream| StreamIn {
                node: stream.node,
                strip_id: stream.strip_id,
                flag: stream.flag,
                live_tap: stream.live_tap,
                loop_refused: stream.loop_refused,
            })
            .unwrap_or(StreamIn {
                node,
                strip_id: None,
                flag: false,
                live_tap: false,
                loop_refused: false,
            });
        let edge = input.edges_from.contains(&node);
        let phase = self.phase(node);
        let had_strip = self.tracks.get(&node).and_then(|track| track.strip_id);
        let open = matches!(phase, Phase::Requested | Phase::Routed);
        if open && had_strip.is_some() && stream.strip_id != had_strip {
            self.begin_restore(
                io,
                node,
                input.now,
                Some(RouteState::ReleasedStripRemoved),
                Phase::Restoring,
            );
            return;
        }
        if open && !stream.flag {
            self.begin_restore(io, node, input.now, None, Phase::Restoring);
            return;
        }
        if open && !stream.live_tap {
            let release = if stream.loop_refused {
                Some(RouteState::ReleasedLoopGuard)
            } else {
                None
            };
            self.begin_restore(io, node, input.now, release, Phase::Restoring);
            return;
        }
        if !stream.flag
            && let Some(track) = self.tracks.get_mut(&node)
            && track.phase != Phase::Restoring
        {
            track.release = None;
        }
        match self.phase(node) {
            Phase::Requested => {
                if edge {
                    if let Some(track) = self.tracks.get_mut(&node) {
                        track.phase = Phase::Routed;
                        track.release = None;
                    }
                } else if waited(self.tracks.get(&node), input.now) {
                    self.begin_restore(
                        io,
                        node,
                        input.now,
                        Some(RouteState::CouldNotMove),
                        Phase::Failed,
                    );
                }
            }
            Phase::Failed | Phase::Restoring => {
                if (!edge || waited(self.tracks.get(&node), input.now))
                    && let Some(track) = self.tracks.get_mut(&node)
                {
                    track.phase = Phase::Idle;
                    track.wrote = false;
                }
            }
            Phase::Routed | Phase::Idle => {
                let blocked = self.tracks.get(&node).and_then(|track| track.release)
                    == Some(RouteState::CouldNotMove);
                let sink_known = io.sink_id().is_some();
                if stream.flag
                    && stream.live_tap
                    && !stream.loop_refused
                    && stream.strip_id.is_some()
                    && sink_known
                    && !blocked
                    && self.phase(node) == Phase::Idle
                {
                    self.begin_request(io, node, stream.strip_id.unwrap_or(0), input.now);
                    if edge && let Some(track) = self.tracks.get_mut(&node) {
                        track.phase = Phase::Routed;
                    }
                } else if self.phase(node) == Phase::Idle && edge && !stream.live_tap {
                    let sent = self
                        .tracks
                        .get(&node)
                        .is_some_and(|track| track.restore_sent);
                    if !sent {
                        self.begin_restore(io, node, input.now, None, Phase::Restoring);
                    }
                }
            }
        }
    }

    fn begin_request(&mut self, io: &mut impl RouteIo, node: u32, strip_id: u64, now: Instant) {
        if node == 0 {
            return;
        }
        let prior = {
            let track = self.tracks.entry(node).or_insert_with(Track::idle);
            track.phase = Phase::Requested;
            track.strip_id = Some(strip_id);
            track.wrote = true;
            track.restore_sent = false;
            track.since = Some(now);
            track.release = None;
            track.prior.as_ref().map(|prior| prior.value.clone())
        };
        io.write_target(node, Some(DESKTOP_NODE_NAME), SPA_STRING, prior.as_deref());
    }

    fn begin_restore(
        &mut self,
        io: &mut impl RouteIo,
        node: u32,
        now: Instant,
        release: Option<RouteState>,
        phase: Phase,
    ) {
        if node == 0 {
            return;
        }
        let write = {
            let track = self.tracks.entry(node).or_insert_with(Track::idle);
            if let Some(release) = release {
                track.release = Some(release);
            } else {
                track.release = None;
            }
            track.phase = phase;
            track.wrote = false;
            track.since = Some(now);
            if track.restore_sent {
                None
            } else {
                track.restore_sent = true;
                Some(track.prior.clone())
            }
        };
        let Some(prior) = write else {
            return;
        };
        match prior {
            Some(prior) => io.write_target(
                node,
                Some(&prior.value),
                &prior.spa_type,
                Some(&prior.value),
            ),
            None => io.write_target(node, None, "", None),
        }
    }

    fn settle_sink(&mut self, io: &mut impl RouteIo, input: &DriveIn<'_>, shutdown: bool) {
        let want = !shutdown
            && input.streams.iter().any(|stream| {
                stream.node != 0
                    && stream.flag
                    && stream.live_tap
                    && !stream.loop_refused
                    && stream.strip_id.is_some()
            });
        let edges = input.edges_from.iter().any(|id| *id != 0);
        if want || self.busy() {
            if io.sink_id().is_none() {
                io.ensure_sink();
            }
        } else if !edges {
            io.drop_sink();
        }
    }
}

fn visible(track: &Track) -> Option<RouteState> {
    match track.phase {
        Phase::Requested => Some(RouteState::Moving),
        Phase::Routed => Some(RouteState::Routed),
        Phase::Failed => Some(RouteState::CouldNotMove),
        Phase::Restoring | Phase::Idle => match track.release {
            Some(
                RouteState::CouldNotMove
                | RouteState::ReleasedLoopGuard
                | RouteState::ReleasedStripRemoved,
            ) => track.release,
            _ => None,
        },
    }
}

fn waited(track: Option<&Track>, now: Instant) -> bool {
    track
        .and_then(|track| track.since)
        .is_some_and(|since| now.saturating_duration_since(since) >= CONFIRM_WAIT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::allow_stream_target_write;

    struct Mem {
        sink: Option<u32>,
        writes: Vec<(u32, Option<String>, String, Option<String>)>,
        ensured: u32,
        dropped: u32,
    }

    impl RouteIo for Mem {
        fn sink_id(&self) -> Option<u32> {
            self.sink
        }

        fn ensure_sink(&mut self) {
            self.ensured += 1;
        }

        fn drop_sink(&mut self) {
            self.dropped += 1;
        }

        fn write_target(
            &mut self,
            subject: u32,
            value: Option<&str>,
            spa_type: &str,
            prior: Option<&str>,
        ) {
            self.writes.push((
                subject,
                value.map(str::to_string),
                spa_type.to_string(),
                prior.map(str::to_string),
            ));
        }
    }

    fn mem() -> Mem {
        Mem {
            sink: None,
            writes: Vec::new(),
            ensured: 0,
            dropped: 0,
        }
    }

    fn stream(flag: bool, live: bool, refused: bool) -> StreamIn {
        StreamIn {
            node: 5,
            strip_id: Some(1),
            flag,
            live_tap: live,
            loop_refused: refused,
        }
    }

    fn drive(
        routes: &mut DesktopRoutes,
        io: &mut Mem,
        now: Instant,
        streams: &[StreamIn],
        edges: &[u32],
        shutdown: bool,
    ) {
        routes.drive(
            io,
            &DriveIn {
                now,
                streams,
                edges_from: edges,
                shutdown,
            },
        );
    }

    #[test]
    fn request_needs_a_live_tap_and_a_known_sink() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        let idle = [stream(true, false, false)];
        drive(&mut routes, &mut io, now, &idle, &[], false);
        assert!(io.writes.is_empty());
        assert_eq!(io.ensured, 0);
        let waiting = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &waiting, &[], false);
        assert!(io.writes.is_empty());
        assert_eq!(io.ensured, 1);
        io.sink = Some(9);
        drive(&mut routes, &mut io, now, &waiting, &[], false);
        assert_eq!(io.writes.len(), 1);
        assert_eq!(
            io.writes[0],
            (
                5,
                Some(DESKTOP_NODE_NAME.to_string()),
                SPA_STRING.to_string(),
                None
            )
        );
        assert_eq!(routes.phase(5), Phase::Requested);
        drive(&mut routes, &mut io, now, &waiting, &[], false);
        assert_eq!(io.writes.len(), 1);
    }

    #[test]
    fn edge_confirms_routed() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        io.sink = Some(9);
        let wanted = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &wanted, &[], false);
        drive(&mut routes, &mut io, now, &wanted, &[5], false);
        assert_eq!(routes.phase(5), Phase::Routed);
        assert_eq!(routes.statuses(), vec![(1, RouteState::Routed)]);
        assert_eq!(io.writes.len(), 1);
    }

    #[test]
    fn timeout_fails_then_restores() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        io.sink = Some(9);
        routes.note_prior(5, Some("-1"), "Spa:Id");
        let wanted = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &wanted, &[], false);
        let later = now + CONFIRM_WAIT;
        drive(&mut routes, &mut io, later, &wanted, &[], false);
        assert_eq!(routes.phase(5), Phase::Failed);
        assert_eq!(
            io.writes[1],
            (
                5,
                Some("-1".to_string()),
                "Spa:Id".to_string(),
                Some("-1".to_string())
            )
        );
        drive(&mut routes, &mut io, later, &wanted, &[], false);
        assert_eq!(routes.phase(5), Phase::Idle);
        assert_eq!(routes.statuses(), vec![(1, RouteState::CouldNotMove)]);
        assert_eq!(io.writes.len(), 2);
        drive(&mut routes, &mut io, later, &wanted, &[], false);
        assert_eq!(io.writes.len(), 2);
    }

    #[test]
    fn flag_off_restores_recorded_prior() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        io.sink = Some(9);
        routes.note_prior(5, Some("-1"), "Spa:Id");
        let on = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &on, &[5], false);
        assert_eq!(routes.phase(5), Phase::Routed);
        let off = [stream(false, true, false)];
        drive(&mut routes, &mut io, now, &off, &[5], false);
        assert_eq!(
            io.writes.last().cloned(),
            Some((
                5,
                Some("-1".to_string()),
                "Spa:Id".to_string(),
                Some("-1".to_string())
            ))
        );
        assert!(routes.statuses().is_empty());
        let count = io.writes.len();
        drive(&mut routes, &mut io, now, &off, &[], false);
        assert_eq!(io.writes.len(), count);
    }

    #[test]
    fn restore_deletes_when_no_prior_was_recorded() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        io.sink = Some(9);
        let on = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &on, &[5], false);
        let off = [stream(false, true, false)];
        drive(&mut routes, &mut io, now, &off, &[5], false);
        assert_eq!(
            io.writes.last().cloned(),
            Some((5, None, String::new(), None))
        );
    }

    #[test]
    fn strip_removed_restores() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        io.sink = Some(9);
        let on = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &on, &[5], false);
        let gone = [StreamIn {
            node: 5,
            strip_id: None,
            flag: false,
            live_tap: true,
            loop_refused: false,
        }];
        drive(&mut routes, &mut io, now, &gone, &[5], false);
        assert_eq!(
            routes.statuses(),
            vec![(1, RouteState::ReleasedStripRemoved)]
        );
        assert!(io.writes.len() >= 2);
    }

    #[test]
    fn tap_drop_by_loop_guard_restores() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        io.sink = Some(9);
        let on = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &on, &[5], false);
        let dropped = [stream(true, false, true)];
        drive(&mut routes, &mut io, now, &dropped, &[5], false);
        assert_eq!(routes.statuses(), vec![(1, RouteState::ReleasedLoopGuard)]);
        assert_eq!(
            io.writes.last().cloned(),
            Some((5, None, String::new(), None))
        );
    }

    #[test]
    fn tap_drop_without_loop_guard_restores() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        io.sink = Some(9);
        routes.note_prior(5, Some("speakers"), "Spa:String");
        let on = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &on, &[5], false);
        let dropped = [stream(true, false, false)];
        drive(&mut routes, &mut io, now, &dropped, &[5], false);
        assert_eq!(
            io.writes.last().cloned(),
            Some((
                5,
                Some("speakers".to_string()),
                SPA_STRING.to_string(),
                Some("speakers".to_string())
            ))
        );
    }

    #[test]
    fn shutdown_restores_and_leaves_nothing_routed() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        io.sink = Some(9);
        routes.note_prior(5, Some("-1"), "Spa:Id");
        let on = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &on, &[5], false);
        drive(&mut routes, &mut io, now, &on, &[5], true);
        assert!(!routes.busy());
        assert_eq!(routes.phase(5), Phase::Idle);
        assert!(routes.statuses().is_empty());
        assert_eq!(
            io.writes.last().cloned(),
            Some((
                5,
                Some("-1".to_string()),
                "Spa:Id".to_string(),
                Some("-1".to_string())
            ))
        );
        let count = io.writes.len();
        drive(&mut routes, &mut io, now, &on, &[], true);
        assert_eq!(io.writes.len(), count);
    }

    #[test]
    fn orphan_edge_restores() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        drive(&mut routes, &mut io, now, &[], &[7], false);
        assert_eq!(io.writes, vec![(7, None, String::new(), None)]);
        drive(&mut routes, &mut io, now, &[], &[7], false);
        assert_eq!(io.writes.len(), 1);
    }

    #[test]
    fn startup_sweep_clears_a_desktop_target_before_any_route_write() {
        let now = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        io.sink = Some(9);
        routes.note_prior(8, Some(DESKTOP_NODE_NAME), SPA_STRING);
        let other = [stream(true, true, false)];
        drive(&mut routes, &mut io, now, &other, &[], false);
        assert!(
            io.writes
                .iter()
                .any(|write| write.0 == 8 && write.1.is_none())
        );
        assert!(
            !io.writes
                .iter()
                .any(|write| write.0 == 8 && write.1.as_deref() == Some(DESKTOP_NODE_NAME))
        );
    }

    #[test]
    fn seeded_sequences_only_emit_legal_targets_and_shutdown_clears() {
        let mut rng = 0xc0ffee_u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let start = Instant::now();
        let mut routes = DesktopRoutes::new();
        let mut io = mem();
        let mut flag = [false; 8];
        let mut live = [false; 8];
        let mut refused = [false; 8];
        let mut edge = [false; 8];
        for step in 0..200 {
            let pick = (next() as usize) % 8;
            match next() % 7 {
                0 => flag[pick] = !flag[pick],
                1 => live[pick] = !live[pick],
                2 => refused[pick] = !refused[pick],
                3 => edge[pick] = !edge[pick],
                4 => io.sink = if io.sink.is_some() { None } else { Some(3) },
                5 => routes.note_prior(pick as u32, Some("-1"), "Spa:Id"),
                _ => routes.note_prior(0, Some(DESKTOP_NODE_NAME), SPA_STRING),
            }
            let streams: Vec<StreamIn> = (0..8)
                .map(|index| StreamIn {
                    node: index as u32,
                    strip_id: Some((index as u64) + 1),
                    flag: flag[index],
                    live_tap: live[index],
                    loop_refused: refused[index],
                })
                .collect();
            let edges: Vec<u32> = (0..8)
                .filter(|index| edge[*index])
                .map(|index| index as u32)
                .collect();
            let before = io.writes.len();
            drive(
                &mut routes,
                &mut io,
                start + Duration::from_millis(step * 50),
                &streams,
                &edges,
                false,
            );
            for write in &io.writes[before..] {
                let value = write.1.as_deref();
                let prior = write.3.as_deref();
                allow_stream_target_write(write.0, TARGET_OBJECT_KEY, value, prior)
                    .unwrap_or_else(|_| panic!("illegal write {write:?}"));
                assert_ne!(write.0, 0);
            }
        }
        let streams: Vec<StreamIn> = (0..8)
            .map(|index| StreamIn {
                node: index as u32,
                strip_id: Some((index as u64) + 1),
                flag: flag[index],
                live_tap: live[index],
                loop_refused: refused[index],
            })
            .collect();
        let edges: Vec<u32> = (0..8)
            .filter(|index| edge[*index])
            .map(|index| index as u32)
            .collect();
        drive(
            &mut routes,
            &mut io,
            start + Duration::from_secs(30),
            &streams,
            &edges,
            true,
        );
        assert!(!routes.busy());
        for node in 0..8 {
            assert_eq!(routes.phase(node), Phase::Idle);
        }
        assert!(routes.statuses().is_empty());
    }
}
