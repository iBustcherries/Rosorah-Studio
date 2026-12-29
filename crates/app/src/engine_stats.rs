//! Numbers for comparing the output engines (test build): processor time taken by Rosorah and its
//! FFmpeg programs (the classic engine's encoder and relays run there), and, while live, a line a
//! second in a CSV file under the settings folder's logs, so runs can be compared afterwards.
use std::{
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};

/// Processor time (seconds) of this process and every FFmpeg program it started.
#[cfg(target_os = "linux")]
fn cpu_seconds() -> Option<f64> {
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let me = std::process::id();
    let mut total = 0.;
    let mut parents = std::collections::HashMap::new();
    let mut times = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|p| p.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
        // "pid (name) state ppid ... utime stime" — the name may hold spaces, so split after it.
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else { continue };
        let name = &stat[open + 1..close];
        let fields: Vec<&str> = stat[close + 2..].split(' ').collect();
        let (Some(ppid), Some(user), Some(system)) = (fields.get(1).and_then(|f| f.parse::<u32>().ok()), fields.get(11).and_then(|f| f.parse::<f64>().ok()), fields.get(12).and_then(|f| f.parse::<f64>().ok())) else { continue };
        parents.insert(pid, ppid);
        times.push((pid, name.starts_with("ffmpeg"), (user + system) / ticks));
    }
    let descends = |mut pid: u32| {
        while let Some(&parent) = parents.get(&pid) {
            if parent == me {
                return true;
            }
            if parent <= 1 {
                return false;
            }
            pid = parent;
        }
        false
    };
    for (pid, ffmpeg, seconds) in times {
        if pid == me || (ffmpeg && descends(pid)) {
            total += seconds;
        }
    }
    Some(total)
}
#[cfg(windows)]
fn cpu_seconds() -> Option<f64> {
    use windows::Win32::{
        Foundation::{CloseHandle, FILETIME},
        System::{
            Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS},
            Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };
    let me = std::process::id();
    let seconds = |pid: u32| unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut a, mut b, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let ok = GetProcessTimes(process, &mut a, &mut b, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(process);
        let time = |t: FILETIME| ((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) as f64 / 1e7;
        ok.then(|| time(kernel) + time(user))
    };
    let mut total = seconds(me)?;
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut processes = Vec::new();
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let name = String::from_utf16_lossy(&entry.szExeFile[..entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len())]);
                processes.push((entry.th32ProcessID, entry.th32ParentProcessID, name.to_ascii_lowercase().starts_with("ffmpeg")));
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        // FFmpeg programs started by Rosorah (directly; the classic engine starts them itself).
        for (pid, parent, ffmpeg) in processes {
            if ffmpeg && parent == me {
                total += seconds(pid).unwrap_or(0.);
            }
        }
    }
    Some(total)
}
#[cfg(not(any(target_os = "linux", windows)))]
fn cpu_seconds() -> Option<f64> {
    None
}

/// One second of measurements.
#[derive(Clone, Default)]
pub struct Sample {
    /// Rosorah plus its FFmpeg programs, in percent of one processor core.
    pub cpu: Option<f32>,
    /// Per destination (OBS-style engine): name, frames dropped so far, backlog, kilobits a second.
    pub destinations: Vec<(String, u64, u64, u64)>,
}
pub struct Meter {
    last: Option<(Instant, f64)>,
    sent: std::collections::HashMap<String, u64>,
    pub sample: Sample,
    log: Option<(PathBuf, std::fs::File)>,
    next: Instant,
}
impl Default for Meter {
    fn default() -> Self {
        Self { last: None, sent: Default::default(), sample: Sample::default(), log: None, next: Instant::now() }
    }
}
impl Meter {
    /// Takes a new sample once a second; `live` is what's running and how it's doing (engine,
    /// render ms, missed frames, discarded queued frames, encoder backlog ms), logged while live.
    pub fn tick(&mut self, gpu: Option<u32>, live: Option<(String, f32, u64, u64, u64)>) {
        if Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + Duration::from_secs(1);
        let now = (Instant::now(), cpu_seconds().unwrap_or(f64::NAN));
        self.sample.cpu = self.last.and_then(|(at, seconds)| {
            let cpu = ((now.1 - seconds) / now.0.duration_since(at).as_secs_f64() * 100.) as f32;
            cpu.is_finite().then_some(cpu.max(0.))
        });
        self.last = Some(now);
        self.sample.destinations.clear();
        for (name, stats) in crate::recording::direct::STATS.targets.lock().unwrap().iter() {
            use std::sync::atomic::Ordering::Relaxed;
            let sent = stats.sent_bytes.load(Relaxed);
            let before = self.sent.insert(name.clone(), sent).unwrap_or(sent);
            self.sample.destinations.push((name.clone(), stats.dropped.load(Relaxed), stats.buffered_ms.load(Relaxed), sent.saturating_sub(before) * 8 / 1000));
        }
        let Some((engine, render, missed, discarded, backlog)) = live else {
            self.log = None;
            crate::recording::direct::STATS.targets.lock().unwrap().clear();
            self.sent.clear();
            return;
        };
        if self.log.is_none() {
            let folder = crate::identity::config_dir().join("logs");
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let path = folder.join(format!("engine-{stamp}.csv"));
            if std::fs::create_dir_all(&folder).is_ok()
                && let Ok(mut file) = std::fs::File::create(&path)
            {
                let _ = writeln!(file, "seconds,engine,cpu_percent,gpu_percent,render_ms,missed_frames,discarded_frames,encoder_backlog_ms,encode_ms,dropped_frames,send_backlog_ms,kbps");
                self.log = Some((path, file));
            }
        }
        let encode = if engine.starts_with("OBS-style") { format!("{:.2}", crate::recording::direct::STATS.encode_us.load(std::sync::atomic::Ordering::Relaxed) as f32 / 1000.) } else { String::new() };
        let (dropped, buffered, kbps) = self.sample.destinations.iter().fold((0, 0, 0), |(d, b, k), t| (d + t.1, b.max(t.2), k.max(t.3)));
        if let Some((_, file)) = &mut self.log {
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let cpu = self.sample.cpu.map_or(String::new(), |c| format!("{c:.1}"));
            let gpu = gpu.map_or(String::new(), |g| g.to_string());
            let _ = writeln!(file, "{stamp},\"{}\",{cpu},{gpu},{render:.1},{missed},{discarded},{backlog},{encode},{dropped},{buffered},{kbps}", engine.replace('"', "'"));
        }
    }
    pub fn log_path(&self) -> Option<&std::path::Path> {
        self.log.as_ref().map(|(path, _)| path.as_path())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "linux")]
    fn counts_this_process_and_its_ffmpeg_programs() {
        let before = super::cpu_seconds().unwrap();
        // About a second of FFmpeg work, started from here as the classic engine does.
        let mut ffmpeg = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=60", "-t", "30", "-c:v", "libx264", "-preset", "medium", "-f", "null", "-"])
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let during = super::cpu_seconds().unwrap();
        let _ = ffmpeg.kill();
        let _ = ffmpeg.wait();
        assert!(during - before > 0.5, "FFmpeg's time wasn't counted: {before} → {during}");
    }
}
