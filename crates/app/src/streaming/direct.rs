//! Destinations for the OBS-style engine (test build). Each platform and file gets the encoded
//! packets from inside Rosorah and writes them with its own muxer, without an FFmpeg program per
//! destination. A network destination that can't keep up drops frames the way OBS does: once more
//! than 700 ms of video is waiting it drops the least important frames, past 900 ms every frame
//! but keyframes, then sends nothing until the next frame as important as the ones it dropped.
//! Audio and keyframes are never dropped.
use super::{Location, Phase, Setup, State, Target};
use crate::ff;
use anyhow::{Result, ensure};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// How much a frame matters to the frames after it (H.264's nal_ref_idc, as OBS reads it).
pub const PRIORITY_HIGH: u8 = 2;
pub const PRIORITY_HIGHEST: u8 = 3;
const DROP_LOW: Duration = Duration::from_millis(700);
const DROP_ALL: Duration = Duration::from_millis(900);
/// Queued bytes after which a destination is too far behind to catch up and reconnects.
const MAX_QUEUE: usize = 64 * 1024 * 1024;
const IO_TIMEOUT: &str = "5000000";

/// One encoded packet; `stream` 0 is the video and 1.. the audio tracks, in encoder order.
pub struct Encoded {
    pub stream: usize,
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    /// `dts` in microseconds, for queue times.
    pub dts_us: i64,
    pub key: bool,
    pub priority: u8,
    pub data: Arc<[u8]>,
}
pub type Packet = Arc<Encoded>;

/// The priority OBS gives an H.264 packet: the highest nal_ref_idc of its NAL units. A frame that
/// isn't a keyframe is kept below keyframes, so some encoder that marks every reference frame as
/// most important can still have its P-frames dropped (OBS can't drop them then).
pub fn h264_priority(data: &[u8], key: bool) -> u8 {
    let mut priority = 0;
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            priority = priority.max(data[i + 3] >> 5 & 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    if key { PRIORITY_HIGHEST } else { priority.min(PRIORITY_HIGH) }
}

#[derive(Default)]
struct Queue {
    packets: VecDeque<Packet>,
    bytes: usize,
    /// While dropping: frames below this are dropped as they arrive.
    min_priority: u8,
    last_video_us: i64,
    closed: bool,
    inactive: bool,
    overflow: bool,
}
impl Queue {
    /// OBS's add_video_packet and check_to_drop_frames.
    fn push(&mut self, packet: Packet, stats: &TargetStats) {
        if self.inactive {
            return;
        }
        if packet.stream == 0 {
            self.check_drop(DROP_LOW, PRIORITY_HIGH, stats);
            self.check_drop(DROP_ALL, PRIORITY_HIGHEST, stats);
            if packet.priority < self.min_priority {
                stats.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            self.min_priority = 0;
            self.last_video_us = packet.dts_us;
        }
        self.bytes += packet.data.len();
        self.packets.push_back(packet);
        if self.bytes > MAX_QUEUE {
            self.restart();
            self.overflow = true;
        }
        stats.buffered_ms.store(self.buffered().as_millis() as u64, Ordering::Relaxed);
    }
    /// How much video is waiting: from the first frame that could be dropped to the newest.
    fn buffered(&self) -> Duration {
        self.packets
            .iter()
            .find(|p| p.stream == 0 && !p.key)
            .map_or(Duration::ZERO, |first| Duration::from_micros((self.last_video_us - first.dts_us).max(0) as u64))
    }
    fn check_drop(&mut self, threshold: Duration, priority: u8, stats: &TargetStats) {
        if self.packets.len() < 5 || self.buffered() <= threshold {
            return;
        }
        let before = self.packets.len();
        self.packets.retain(|p| p.stream != 0 || p.priority >= priority);
        let dropped = before - self.packets.len();
        self.bytes = self.packets.iter().map(|p| p.data.len()).sum();
        self.min_priority = self.min_priority.max(priority);
        stats.dropped.fetch_add(dropped as u64, Ordering::Relaxed);
    }
    fn pop(&mut self) -> Option<Packet> {
        let packet = self.packets.pop_front()?;
        self.bytes -= packet.data.len();
        Some(packet)
    }
    fn restart(&mut self) {
        self.packets.clear();
        self.bytes = 0;
        self.min_priority = 0;
        self.overflow = false;
    }
}

/// What the stats panel shows for each destination.
#[derive(Default)]
pub struct TargetStats {
    pub dropped: AtomicU64,
    pub buffered_ms: AtomicU64,
    pub sent_bytes: AtomicU64,
}

pub struct Outputs {
    targets: Vec<(Vec<usize>, Arc<Mutex<Queue>>, Arc<TargetStats>)>,
    workers: Vec<JoinHandle<()>>,
    replay: Option<(std::sync::mpsc::Sender<Option<Packet>>, JoinHandle<()>)>,
    state: Arc<State>,
    pub stats: Vec<(String, Arc<TargetStats>)>,
}
impl Outputs {
    pub fn start(setup: &Setup, streams: Arc<Vec<ff::Params>>) -> Self {
        Self::start_targets(&setup.targets, setup.state.clone(), setup.replay, streams)
    }
    /// A recording on its own: one file with every track.
    pub fn start_file(path: &Path, state: Arc<State>, streams: Arc<Vec<ff::Params>>) -> Self {
        let target = Target {
            name: "Recording".into(),
            destination: Location::File(path.to_owned()),
            secret: String::new(),
            track: 0,
            default_track: true,
            vod: false,
            audio: (0..streams.len() - 1).collect(),
        };
        Self::start_targets(&[target], state, false, streams)
    }
    fn start_targets(targets: &[Target], state: Arc<State>, replay: bool, streams: Arc<Vec<ff::Params>>) -> Self {
        let mut outputs = Self { targets: Vec::new(), workers: Vec::new(), replay: None, stats: Vec::new(), state: state.clone() };
        for (index, target) in targets.iter().cloned().enumerate() {
            let queue = Arc::new(Mutex::new(Queue::default()));
            let stats = Arc::new(TargetStats::default());
            let mut wanted = vec![0];
            wanted.extend(if target.audio.is_empty() { vec![1] } else { target.audio.iter().map(|t| t + 1).collect() });
            outputs.targets.push((wanted, queue.clone(), stats.clone()));
            outputs.stats.push((target.name.clone(), stats.clone()));
            let (state, streams) = (state.clone(), streams.clone());
            outputs.workers.push(thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_target(&target, index, &queue, &state, &streams, &stats)));
                if result.is_err() {
                    set(&state, index, Phase::Failed, "Output worker stopped unexpectedly");
                }
                let mut q = queue.lock().unwrap();
                q.inactive = true;
                q.restart();
            }));
        }
        if replay {
            let (tx, rx) = std::sync::mpsc::channel::<Option<Packet>>();
            let streams = streams.clone();
            let worker = thread::spawn(move || {
                if let Err(e) = run_replay(rx, &streams) {
                    crate::capture_log::event(format!("Replay buffer stopped: {e:#}"));
                }
            });
            outputs.replay = Some((tx, worker));
        }
        outputs
    }
    #[cfg(test)]
    pub fn start_targets_for_test(state: Arc<State>, streams: Arc<Vec<ff::Params>>) -> Self {
        Self::start_targets(&[], state, false, streams)
    }
    pub fn push(&self, packet: Encoded) {
        let packet = Arc::new(packet);
        for (wanted, queue, stats) in &self.targets {
            if wanted.contains(&packet.stream) {
                queue.lock().unwrap().push(packet.clone(), stats);
            }
        }
        if let Some((tx, _)) = &self.replay {
            let _ = tx.send(Some(packet));
        }
    }
    /// Waits for every destination to send what it has (files) or stop (network).
    pub fn finish(mut self) {
        for (_, queue, _) in &self.targets {
            queue.lock().unwrap().closed = true;
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        if let Some((tx, worker)) = self.replay.take() {
            let _ = tx.send(None);
            let _ = worker.join();
        }
    }
}
impl Drop for Outputs {
    fn drop(&mut self) {
        self.state.stop();
        for (_, queue, _) in &self.targets {
            queue.lock().unwrap().closed = true;
        }
    }
}

fn set(state: &State, index: usize, phase: Phase, detail: impl Into<String>) {
    let mut views = state.destinations.lock().unwrap();
    views[index].phase = phase;
    views[index].detail = detail.into();
}

/// The classic relay's reconnect loop, with an in-process connection.
fn run_target(target: &Target, index: usize, queue: &Mutex<Queue>, state: &Arc<State>, streams: &[ff::Params], stats: &TargetStats) {
    let network = matches!(target.destination, Location::Network(_));
    let mut attempt = 0u32;
    loop {
        let ended = {
            let q = queue.lock().unwrap();
            q.closed && q.packets.is_empty()
        };
        if (network && state.stopping.load(Ordering::Relaxed)) || ended {
            break;
        }
        attempt += 1;
        state.destinations.lock().unwrap()[index].attempts = attempt;
        set(state, index, if attempt == 1 { Phase::Connecting } else { Phase::Reconnecting }, "Waiting for a video keyframe");
        let first = loop {
            let mut q = queue.lock().unwrap();
            if network && state.stopping.load(Ordering::Relaxed) {
                break None;
            }
            if q.overflow {
                q.restart();
            }
            if let Some(packet) = q.pop() {
                if packet.stream == 0 && packet.key {
                    break Some(packet);
                }
            } else if q.closed {
                break None;
            }
            drop(q);
            thread::sleep(Duration::from_millis(3));
        };
        let Some(first) = first else { break };
        let connected_at = Instant::now();
        let result = connection(target, index, queue, state, streams, stats, first);
        if connected_at.elapsed() > Duration::from_secs(30) {
            attempt = 1;
        }
        match result {
            Ok(()) => {
                set(state, index, Phase::Stopped, if network { "Stream stopped" } else { "Recording saved" });
                return;
            }
            Err(e) if !network => {
                set(state, index, Phase::Failed, format!("{e:#}; any partial file has been kept"));
                return;
            }
            Err(e) => {
                if state.stopping.load(Ordering::Relaxed) || queue.lock().unwrap().closed {
                    break;
                }
                let seconds = (1u64 << attempt.min(4)).min(15);
                set(state, index, Phase::Reconnecting, format!("{} · retry in {seconds}s", target.redact(&format!("{e:#}"))));
                let deadline = Instant::now() + Duration::from_secs(seconds);
                while Instant::now() < deadline {
                    if state.stopping.load(Ordering::Relaxed) || queue.lock().unwrap().closed || state.retry_now.lock().unwrap().remove(&index) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                queue.lock().unwrap().restart();
            }
        }
    }
    set(state, index, Phase::Stopped, if network { "Stream stopped" } else { "No recording frames received" });
}

fn connection(target: &Target, index: usize, queue: &Mutex<Queue>, state: &Arc<State>, streams: &[ff::Params], stats: &TargetStats, first: Packet) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let network = matches!(target.destination, Location::Network(_));
    // A stalled server ends a network call with an error after IO_TIMEOUT; stopping the stream
    // interrupts it at once, the handshake included.
    let watchdog = Watchdog::start(network.then(|| (stop.clone(), state.clone())));
    let result = send(target, index, queue, state, streams, stats, first, stop);
    drop(watchdog);
    if network && state.stopping.load(Ordering::Relaxed) {
        return Ok(());
    }
    result
}
struct Watchdog(Option<(Arc<AtomicBool>, JoinHandle<()>)>);
impl Watchdog {
    fn start(watch: Option<(Arc<AtomicBool>, Arc<State>)>) -> Self {
        Self(watch.map(|(stop, state)| {
            let done = Arc::new(AtomicBool::new(false));
            let finished = done.clone();
            let handle = thread::spawn(move || {
                while !finished.load(Ordering::Relaxed) {
                    if state.stopping.load(Ordering::Relaxed) {
                        stop.store(true, Ordering::Relaxed);
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });
            (done, handle)
        }))
    }
}
impl Drop for Watchdog {
    fn drop(&mut self) {
        if let Some((done, handle)) = self.0.take() {
            done.store(true, Ordering::Relaxed);
            let _ = handle.join();
        }
    }
}
#[allow(clippy::too_many_arguments)]
fn send(target: &Target, index: usize, queue: &Mutex<Queue>, state: &Arc<State>, streams: &[ff::Params], stats: &TargetStats, first: Packet, stop: Arc<AtomicBool>) -> Result<()> {
    let (mut muxer, network) = match &target.destination {
        Location::Network(url) => {
            let mut io = vec![("rw_timeout".to_string(), IO_TIMEOUT.to_string())];
            if url.starts_with("rtmps://") {
                io.push(("tls_verify".into(), "1".into()));
            }
            (ff::Muxer::open("flv", url, &io, stop.clone())?, true)
        }
        Location::File(path) => {
            ensure!(!path.exists(), "{} already exists", path.display());
            let mut muxer = ff::Muxer::open("matroska", &path.to_string_lossy(), &[], stop.clone())?;
            muxer.set_metadata("title", "Rosorah Studio recording");
            (muxer, false)
        }
    };
    // Encoder stream → this output's stream.
    let mut map = vec![None; streams.len()];
    map[0] = Some(muxer.add(&streams[0])?);
    let audio: Vec<usize> = if target.audio.is_empty() { vec![0] } else { target.audio.clone() };
    for track in audio {
        if let Some(params) = streams.get(track + 1) {
            map[track + 1] = Some(muxer.add(params)?);
        }
    }
    muxer.start(&if network {
        vec![("flvflags".into(), "no_duration_filesize".into())]
    } else {
        vec![("cluster_time_limit".into(), "1000".into())]
    })?;
    let us = ff::rational(1, 1_000_000);
    let base_us = first.dts_us;
    let mut next = Some(first);
    let mut eof_at = None;
    let mut sent = 0u64;
    let result = (|| -> Result<()> {
        loop {
            if network && state.stopping.load(Ordering::Relaxed) {
                break;
            }
            let packet = if next.is_some() {
                next.take()
            } else {
                let mut q = queue.lock().unwrap();
                ensure!(!q.overflow, "Output fell behind; discarded its buffered video");
                if q.closed {
                    let at = eof_at.get_or_insert_with(Instant::now);
                    ensure!(at.elapsed() < Duration::from_secs(6), "Output did not drain in time");
                    if q.packets.is_empty() {
                        break;
                    }
                }
                q.pop()
            };
            let Some(packet) = packet else {
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            // After a reconnect the output starts at a keyframe with its clock at zero.
            if packet.dts_us < base_us {
                continue;
            }
            let Some(stream) = map[packet.stream] else { continue };
            let from = streams[packet.stream].time_base;
            let to = muxer.time_base(stream);
            let base = ff::rescale(base_us, us, from);
            muxer.write(
                stream,
                &packet.data,
                ff::rescale(packet.pts - base, from, to),
                ff::rescale(packet.dts - base, from, to),
                ff::rescale(packet.duration, from, to),
                packet.key,
            )?;
            sent += packet.data.len() as u64;
            stats.sent_bytes.fetch_add(packet.data.len() as u64, Ordering::Relaxed);
            if packet.stream == 0 {
                let mut views = state.destinations.lock().unwrap();
                views[index].phase = Phase::Sending;
                views[index].detail.clear();
                views[index].elapsed = Duration::from_micros((packet.dts_us - base_us).max(0) as u64);
            }
        }
        Ok(())
    })();
    let finished = if result.is_ok() { muxer.finish() } else { Ok(()) };
    if network && state.stopping.load(Ordering::Relaxed) {
        return Ok(());
    }
    result?;
    finished?;
    ensure!(sent > 0, "No encoded video reached the output");
    if let Location::File(path) = &target.destination {
        ensure!(path.metadata().is_ok_and(|m| m.len() > 512), "Recording was not saved");
    }
    Ok(())
}

/// The replay buffer keeps FLV tags, as the classic engine makes them: the packets go through an
/// FLV muxer in memory and its bytes into the same buffer.
fn run_replay(rx: std::sync::mpsc::Receiver<Option<Packet>>, streams: &[ff::Params]) -> Result<()> {
    let pending = Arc::new(Mutex::new((Vec::new(), false)));
    let sink = pending.clone();
    let mut muxer = ff::Muxer::memory("flv", Box::new(move |bytes| sink.lock().unwrap().0.extend_from_slice(bytes)))?;
    for params in streams {
        muxer.add(params)?;
    }
    muxer.start(&[("flvflags".into(), "no_duration_filesize".into())])?;
    let mut base = None;
    while let Ok(Some(packet)) = rx.recv() {
        let base_us = *base.get_or_insert(packet.dts_us);
        if packet.dts_us < base_us {
            continue;
        }
        let from = streams[packet.stream].time_base;
        let to = muxer.time_base(packet.stream);
        let offset = ff::rescale(base_us, ff::rational(1, 1_000_000), from);
        muxer.write(packet.stream, &packet.data, ff::rescale(packet.pts - offset, from, to), ff::rescale(packet.dts - offset, from, to), ff::rescale(packet.duration, from, to), packet.key)?;
        let mut pending = pending.lock().unwrap();
        let (bytes, started) = &mut *pending;
        super::relay::replay_ingest(bytes, started)?;
    }
    muxer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(stream: usize, ms: i64, key: bool, priority: u8) -> Packet {
        Arc::new(Encoded { stream, pts: ms, dts: ms, duration: 1, dts_us: ms * 1000, key, priority, data: vec![0; 100].into() })
    }
    fn video(queue: &Queue) -> Vec<i64> {
        queue.packets.iter().filter(|p| p.stream == 0).map(|p| p.dts_us / 1000).collect()
    }
    #[test]
    fn priority_follows_nal_ref_idc_and_keyframes_rank_highest() {
        // An IDR slice (ref_idc 3), a reference P slice (ref_idc 2) and a disposable one (0).
        assert_eq!(h264_priority(&[0, 0, 0, 1, 0x65, 9], true), PRIORITY_HIGHEST);
        assert_eq!(h264_priority(&[0, 0, 1, 0x41, 9], false), PRIORITY_HIGH);
        assert_eq!(h264_priority(&[0, 0, 1, 0x01, 9], false), 0);
        // A P-frame an encoder marks as important as a keyframe can still be dropped.
        assert_eq!(h264_priority(&[0, 0, 1, 0x61, 9], false), PRIORITY_HIGH);
    }
    #[test]
    fn a_backed_up_queue_drops_p_frames_then_waits_for_a_keyframe_and_keeps_audio() {
        let (mut q, stats) = (Queue::default(), TargetStats::default());
        q.push(packet(0, 0, true, PRIORITY_HIGHEST), &stats);
        for ms in (16..=880).step_by(16) {
            q.push(packet(0, ms, false, PRIORITY_HIGH), &stats);
            q.push(packet(1, ms, true, PRIORITY_HIGHEST), &stats);
        }
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 0, "nothing dropped under 900 ms");
        // As in OBS, the wait is measured before the new frame counts: 1000 ms is queued, and the
        // next frame finds more than 900 ms waiting. Every P-frame goes; the keyframe and audio stay.
        q.push(packet(0, 1000, false, PRIORITY_HIGH), &stats);
        q.push(packet(0, 1016, false, PRIORITY_HIGH), &stats);
        assert_eq!(video(&q), [0]);
        assert_eq!(q.packets.iter().filter(|p| p.stream == 1).count(), 55);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 57);
        // Until the next keyframe, newer P-frames would show a broken picture, so they go too.
        q.push(packet(0, 1032, false, PRIORITY_HIGH), &stats);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 58);
        q.push(packet(0, 2000, true, PRIORITY_HIGHEST), &stats);
        q.push(packet(0, 2016, false, PRIORITY_HIGH), &stats);
        assert_eq!(video(&q), [0, 2000, 2016]);
    }
    #[test]
    fn disposable_frames_go_first_at_700_ms() {
        let (mut q, stats) = (Queue::default(), TargetStats::default());
        q.push(packet(0, 0, true, PRIORITY_HIGHEST), &stats);
        for ms in (16..=720).step_by(16) {
            q.push(packet(0, ms, false, if ms % 32 == 0 { PRIORITY_HIGH } else { 0 }), &stats);
        }
        q.push(packet(0, 736, false, PRIORITY_HIGH), &stats);
        assert!(q.packets.iter().all(|p| p.priority >= PRIORITY_HIGH), "only disposable frames dropped");
        assert!(video(&q).len() > 20);
    }
}
