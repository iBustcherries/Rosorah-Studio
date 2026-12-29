//! Encoder selection uses real, cancellable encodes with the live recording
//! command, format and dimensions. An advertised encoder alone is not usable
//! hardware: the driver, device access and codec profile must work as well.
#[cfg(unix)]
use std::os::{fd::AsRawFd, unix::process::CommandExt};
use anyhow::{Context, Result, bail, ensure};
use auroracast_core::{Canvas, RecordingEncoder};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Acceleration {
    Software,
    Vaapi { device: PathBuf, low_power: bool },
    Nvenc,
    /// NVENC fed through Direct3D 11 instead of CUDA, so FFmpeg opens no CUDA context on the
    /// graphics card a game is using.
    #[cfg(windows)]
    NvencD3d11,
    #[cfg(windows)]
    Amf,
    /// Intel Quick Sync. Offered on Windows only (Linux reaches Intel through VA-API), but built
    /// everywhere so its arguments are checked.
    #[cfg_attr(not(windows), allow(dead_code))]
    Qsv,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Codecs {
    video: &'static str,
    audio: &'static str,
    acceleration: Acceleration,
    stream_kbps: Option<u32>,
}
impl Codecs {
    pub(super) fn software(video: &'static str, audio: &'static str) -> Self {
        Self {
            video,
            audio,
            acceleration: Acceleration::Software,
            stream_kbps: None,
        }
    }
    pub(super) fn hardware(&self) -> bool {
        self.acceleration != Acceleration::Software
    }
    pub(super) fn label(&self) -> String {
        let video = match self.video {
            "mpeg4" => "MPEG-4",
            "libvpx" => "VP8",
            _ => "H.264",
        };
        let backend = match &self.acceleration {
            Acceleration::Software => "Software".into(),
            Acceleration::Nvenc => "Hardware · NVIDIA NVENC".into(),
            #[cfg(windows)]
            Acceleration::NvencD3d11 => "Hardware · NVIDIA NVENC (Direct3D 11)".into(),
            #[cfg(windows)]
            Acceleration::Amf => "Hardware · AMD AMF".into(),
            Acceleration::Qsv => "Hardware · Intel Quick Sync".into(),
            Acceleration::Vaapi { device, low_power } => {
                let node = device.file_name().unwrap_or_default().to_string_lossy();
                let vendor = std::fs::read_to_string(
                    Path::new("/sys/class/drm")
                        .join(node.as_ref())
                        .join("device/vendor"),
                )
                .unwrap_or_default();
                let vendor = match vendor.trim() {
                    "0x1002" => "AMD ",
                    "0x8086" => "Intel ",
                    _ => "",
                };
                format!(
                    "Hardware · {vendor}VAAPI ({node}{})",
                    if *low_power { ", low power" } else { "" }
                )
            }
        };
        format!(
            "{backend} · {video} + {}",
            if self.audio == "aac" { "AAC" } else { "FLAC" }
        )
    }
    fn device_args(&self, cmd: &mut Command) {
        if let Acceleration::Vaapi { device, .. } = &self.acceleration {
            cmd.arg("-vaapi_device").arg(device);
        }
        // The NVIDIA card, even when another one comes first; without one the check fails and
        // NVENC through CUDA is tried next.
        #[cfg(windows)]
        if self.acceleration == Acceleration::NvencD3d11 {
            cmd.args(["-init_hw_device", "d3d11va=rosorah:,vendor_id=0x10de", "-filter_hw_device", "rosorah"]);
        }
    }
    /// NVENC for streaming: constant bitrate, low latency.
    fn nvenc_stream(&self, cmd: &mut Command) {
        cmd.args(self.nvenc_input()).args(["-preset", "p4", "-tune", "ll", "-rc", "cbr", "-rc-lookahead", "0", "-zerolatency", "1"]);
    }
    /// NVENC for recording: constant quality, a keyframe every two seconds.
    fn nvenc_record(&self, cmd: &mut Command, fps: u32) {
        cmd.args(self.nvenc_input())
            .args(["-preset", "p1", "-tune", "ll", "-rc", "constqp", "-qp", "23", "-bf", "0", "-rc-lookahead", "0", "-zerolatency", "1", "-g"])
            .arg((fps * 2).to_string());
    }
    /// How NVENC gets its frames: uploaded with Direct3D 11 by FFmpeg, or as plain NV12 that
    /// FFmpeg hands to NVENC through CUDA.
    fn nvenc_input(&self) -> [&'static str; 2] {
        #[cfg(windows)]
        if self.acceleration == Acceleration::NvencD3d11 {
            return ["-vf", "format=nv12,hwupload"];
        }
        ["-pix_fmt", "nv12"]
    }
    fn video_args(&self, cmd: &mut Command, fps: u32) {
        cmd.args(["-c:v", self.video, "-threads:v", "2"]);
        if let Some(kbps) = self.stream_kbps {
            let bitrate = format!("{kbps}k");
            cmd.args([
                "-b:v",
                &bitrate,
                "-minrate",
                &bitrate,
                "-maxrate",
                &bitrate,
                "-bufsize",
                &format!("{}k", kbps * 2),
                "-g",
                &(fps * 2).to_string(),
                "-bf",
                "0",
                "-profile:v",
                "high",
            ]);
            match &self.acceleration {
                Acceleration::Vaapi { low_power, .. } => {
                    cmd.args([
                        "-vf",
                        "format=nv12,hwupload",
                        "-pix_fmt",
                        "vaapi",
                        "-rc_mode",
                        "CBR",
                    ]);
                    if *low_power {
                        cmd.args(["-low_power", "1"]);
                    }
                }
                #[cfg(windows)]
                Acceleration::NvencD3d11 => self.nvenc_stream(cmd),
                Acceleration::Nvenc => self.nvenc_stream(cmd),
                #[cfg(windows)]
                // AMF's low latency mode ignores -g and makes only the first frame a keyframe;
                // Twitch and Kick never show a stream without one every 2 s (YouTube does).
                Acceleration::Amf => { cmd.args(["-pix_fmt","nv12","-usage","lowlatency","-quality","balanced","-rc","cbr","-forced_idr","1","-force_key_frames","expr:gte(t,n_forced*2)"]); }
                // Constant bitrate (the maximum equals the target); every keyframe is an IDR frame.
                Acceleration::Qsv => {
                    cmd.args(["-pix_fmt", "nv12", "-preset", "veryfast", "-async_depth", "1"]);
                }
                Acceleration::Software => {
                    cmd.args([
                        "-pix_fmt",
                        "nv12",
                        "-preset",
                        "veryfast",
                        "-tune",
                        "zerolatency",
                        "-sc_threshold",
                        "0",
                        "-x264-params",
                        "nal-hrd=cbr:force-cfr=1",
                    ]);
                }
            }
            cmd.args([
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
            ]);
            return;
        }
        match &self.acceleration {
            Acceleration::Vaapi { low_power, .. } => {
                cmd.args([
                    "-vf",
                    "format=nv12,hwupload",
                    "-pix_fmt",
                    "vaapi",
                    "-rc_mode",
                    "CQP",
                    "-qp",
                    "23",
                    "-bf",
                    "0",
                    "-g",
                ])
                .arg((fps * 2).to_string());
                if *low_power {
                    cmd.args(["-low_power", "1"]);
                }
            }
            #[cfg(windows)]
            Acceleration::NvencD3d11 => self.nvenc_record(cmd, fps),
            Acceleration::Nvenc => self.nvenc_record(cmd, fps),
            #[cfg(windows)]
            Acceleration::Amf => {
                // -g alone gives one keyframe per file in low latency mode (see the stream arguments).
                cmd.args(["-pix_fmt","nv12","-usage","lowlatency","-quality","balanced","-rc","cqp","-qp_i","23","-qp_p","23","-bf","0","-forced_idr","1","-force_key_frames","expr:gte(t,n_forced*2)","-g"]).arg((fps*2).to_string());
            }
            // -q:v picks constant QP.
            Acceleration::Qsv => {
                cmd.args(["-pix_fmt", "nv12", "-preset", "veryfast", "-q:v", "23", "-bf", "0", "-async_depth", "1", "-g"])
                    .arg((fps * 2).to_string());
            }
            Acceleration::Software => {
                // x264 takes NV12 as it is; the other software encoders want planar 4:2:0.
                cmd.args(["-pix_fmt", if self.video == "libx264" { "nv12" } else { "yuv420p" }]);
                match self.video {
                    "libx264" => {
                        cmd.args(["-preset", "ultrafast", "-tune", "zerolatency", "-crf", "23"]);
                    }
                    "libvpx" => {
                        cmd.args([
                            "-deadline",
                            "realtime",
                            "-cpu-used",
                            "8",
                            "-lag-in-frames",
                            "0",
                            "-b:v",
                            "6M",
                        ]);
                    }
                    _ => {
                        cmd.args(["-q:v", "4", "-bf", "0"]);
                    }
                }
            }
        }
    }
}

/// The chosen encoder as the OBS-style engine opens it with the FFmpeg libraries: the same encoder
/// and the same settings the classic engine gives the FFmpeg program, so the two compare fairly.
#[cfg(feature = "test-build")]
pub(super) struct Library {
    pub video: String,
    /// Encoder options, as the FFmpeg program would pass them to the encoder.
    pub options: Vec<(String, String)>,
    /// `-q:v`: constant quality through the generic quality setting.
    pub quality: Option<i32>,
    /// A keyframe forced every two seconds (AMF's low latency mode ignores the GOP size).
    pub force_keyframes: bool,
    /// Hardware the frames are uploaded to first: FFmpeg's device type, device and its options.
    pub device: Option<(&'static str, Option<String>, Vec<(String, String)>)>,
    pub audio: &'static str,
    pub audio_options: Vec<(String, String)>,
    pub hardware: bool,
}
#[cfg(feature = "test-build")]
impl Codecs {
    pub(super) fn library(&self, fps: u32) -> Library {
        let mut cmd = Command::new("ffmpeg");
        self.video_args(&mut cmd, fps);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let mut library = Library {
            video: self.video.into(),
            options: Vec::new(),
            quality: None,
            force_keyframes: false,
            device: match &self.acceleration {
                Acceleration::Vaapi { device, .. } => Some(("vaapi", Some(device.to_string_lossy().into_owned()), Vec::new())),
                #[cfg(windows)]
                Acceleration::NvencD3d11 => Some(("d3d11va", None, vec![("vendor_id".into(), "0x10de".into())])),
                _ => None,
            },
            audio: self.audio,
            audio_options: Vec::new(),
            hardware: self.hardware(),
        };
        for pair in args.chunks(2) {
            let [key, value] = pair else { continue };
            let key = key.trim_start_matches('-');
            let key = key.strip_suffix(":v").unwrap_or(key);
            match key {
                "c" => library.video = value.clone(),
                // The engine hands over NV12 frames (or hardware frames) itself.
                "vf" | "pix_fmt" => {}
                "force_key_frames" => library.force_keyframes = true,
                "q" => library.quality = value.parse().ok(),
                _ => library.options.push((key.into(), value.clone())),
            }
        }
        // As the classic engine's output arguments set them.
        if self.stream_kbps.is_some() {
            library.audio_options.push(("b".into(), "160k".into()));
        } else if self.audio == "aac" {
            library.audio_options.push(("b".into(), "192k".into()));
        }
        if self.audio != "aac" {
            library.audio_options.push(("compression_level".into(), "1".into()));
        }
        library
    }
}

#[derive(Debug)]
pub(super) struct Selection {
    pub codecs: Codecs,
    pub details: String,
    /// Something to fix for a better encoder (an outdated driver); empty when there's nothing.
    pub warning: String,
}
/// When a graphics card's encoder failed only because its driver is too old, what to do about it.
/// FFmpeg says so for NVENC; AMF gives no such message for H.264.
fn driver_advice(codecs: &Codecs, error: &str) -> Option<String> {
    if codecs.video != "h264_nvenc"
        || !(error.contains("required nvenc API version") || error.contains("minimum required Nvidia driver"))
    {
        return None;
    }
    let needed = error
        .split("minimum required Nvidia driver for nvenc is ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .map_or(String::new(), |v| format!(" (it needs {v} or newer)"));
    Some(format!("Your NVIDIA driver is too old for its video encoder{needed}. Update it from nvidia.com or the NVIDIA app, then start again."))
}
fn has_encoder(text: &str, name: &str) -> bool {
    text.lines()
        .any(|line| line.split_whitespace().nth(1) == Some(name))
}
fn render_nodes(directory: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name();
            name.to_str()?
                .strip_prefix("renderD")?
                .parse::<u32>()
                .ok()?;
            Some(entry.path())
        })
        .collect();
    paths.sort_by_key(|p| {
        p.file_name().unwrap().to_string_lossy()[7..]
            .parse::<u32>()
            .unwrap()
    });
    paths.truncate(8);
    paths
}

const NVIDIA: u32 = 0x10de;
const AMD: u32 = 0x1002;
const INTEL: u32 = 0x8086;
/// A graphics card as Vulkan lists it: enough to tell which hardware encoder to try first.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Gpu {
    vendor: u32,
    device: u32,
    name: String,
    discrete: bool,
}
impl Gpu {
    /// Encoders from before GTX 10 and Radeon RX 400 look worse than x264 at stream bitrates.
    fn older_encoder(&self) -> bool {
        let name = self.name.to_ascii_uppercase();
        let any = |marks: &[&str]| marks.iter().any(|m| name.contains(m));
        match self.vendor {
            NVIDIA => any(&["GTX 9", "GTX 7", "GTX 6", "GTX TITAN", "GT 6", "GT 7", "QUADRO K", "QUADRO M"]),
            AMD => any(&["RADEON HD", "R7 ", "R9 "]),
            _ => false,
        }
    }
    /// Higher is tried first. H.264 from NVIDIA looks best, then Intel, then AMD; a card of its
    /// own beats graphics built into the processor.
    fn score(&self) -> i32 {
        if self.older_encoder() {
            return -1;
        }
        let vendor = match self.vendor {
            NVIDIA => 3,
            INTEL => 2,
            _ => 1,
        };
        2 + vendor * 2 + i32::from(self.discrete)
    }
}
/// The graphics cards on this PC, listed once.
fn gpus() -> &'static [Gpu] {
    static GPUS: std::sync::OnceLock<Vec<Gpu>> = std::sync::OnceLock::new();
    GPUS.get_or_init(|| {
        use eframe::wgpu;
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends: wgpu::Backends::VULKAN, ..Default::default() });
        instance
            .enumerate_adapters(wgpu::Backends::VULKAN)
            .into_iter()
            .map(|a| a.get_info())
            .filter(|i| matches!(i.device_type, wgpu::DeviceType::DiscreteGpu | wgpu::DeviceType::IntegratedGpu))
            .map(|i| Gpu { vendor: i.vendor, device: i.device, name: i.name, discrete: i.device_type == wgpu::DeviceType::DiscreteGpu })
            .collect()
    })
}
/// A VA-API render node's PCI vendor and device ids.
fn node_ids(node: &Path) -> Option<(u32, u32)> {
    let read = |file: &str| {
        let path = Path::new("/sys/class/drm").join(node.file_name()?).join("device").join(file);
        u32::from_str_radix(std::fs::read_to_string(path).ok()?.trim().trim_start_matches("0x"), 16).ok()
    };
    Some((read("vendor")?, read("device")?))
}
/// Which order to try encoders in: hardware by its card's score, software at 0. A hardware
/// encoder whose card isn't known scores 1, so without card details the list order stands.
fn rank(codecs: &Codecs, gpus: &[Gpu]) -> (i32, Option<String>) {
    let best = |vendor: u32| gpus.iter().filter(|g| g.vendor == vendor).max_by_key(|g| g.score());
    let gpu = match &codecs.acceleration {
        Acceleration::Software => return (0, None),
        Acceleration::Nvenc => best(NVIDIA),
        #[cfg(windows)]
        Acceleration::NvencD3d11 => best(NVIDIA),
        #[cfg(windows)]
        Acceleration::Amf => best(AMD),
        Acceleration::Qsv => best(INTEL),
        Acceleration::Vaapi { device, .. } => node_ids(device).and_then(|(vendor, id)| gpus.iter().find(|g| g.vendor == vendor && g.device == id)),
    };
    gpu.map_or((1, None), |g| (g.score(), Some(g.name.clone())))
}
fn choose(
    text: &str,
    devices: &[PathBuf],
    gpus: &[Gpu],
    mode: RecordingEncoder,
    mut check: impl FnMut(&Codecs) -> Result<()>,
    cancelled: impl Fn() -> bool,
    mut report: impl FnMut(&str),
) -> Result<Selection> {
    let audio = ["aac", "flac"]
        .into_iter()
        .find(|n| has_encoder(text, n))
        .context("FFmpeg needs an AAC or FLAC audio encoder")?;
    let mut candidates = Vec::new();
    let mut details = Vec::new();
    if mode == RecordingEncoder::Auto {
        if has_encoder(text, "h264_vaapi") {
            if devices.is_empty() {
                details.push("VAAPI: no DRM render devices found in /dev/dri.".into());
            }
            for device in devices {
                // Some Intel drivers expose only the low-power encode entrypoint.
                for low_power in [false, true] {
                    candidates.push(Codecs {
                        stream_kbps: None,
                        video: "h264_vaapi",
                        audio,
                        acceleration: Acceleration::Vaapi {
                            device: device.clone(),
                            low_power,
                        },
                    });
                }
            }
        } else {
            details.push("FFmpeg does not include h264_vaapi.".into());
        }
        #[cfg(windows)]
        if has_encoder(text, "h264_amf") {
            candidates.push(Codecs { stream_kbps:None, video:"h264_amf", audio, acceleration:Acceleration::Amf });
        }
        #[cfg(windows)]
        if has_encoder(text, "h264_qsv") {
            candidates.push(Codecs { stream_kbps: None, video: "h264_qsv", audio, acceleration: Acceleration::Qsv });
        }
        if has_encoder(text, "h264_nvenc") {
            // `ROSORAH_NVENC=cuda` skips Direct3D 11, for comparing the two.
            #[cfg(windows)]
            if !std::env::var("ROSORAH_NVENC").is_ok_and(|v| v.eq_ignore_ascii_case("cuda")) {
                candidates.push(Codecs { stream_kbps: None, video: "h264_nvenc", audio, acceleration: Acceleration::NvencD3d11 });
            }
            candidates.push(Codecs {
                stream_kbps: None,
                video: "h264_nvenc",
                audio,
                acceleration: Acceleration::Nvenc,
            });
        } else {
            details.push("FFmpeg does not include h264_nvenc.".into());
        }
    } else {
        details.push("Software encoding selected in Settings.".into());
    }
    for name in ["libx264", "mpeg4", "libvpx"] {
        if has_encoder(text, name) {
            candidates.push(Codecs::software(name, audio));
        }
    }
    // Best card first; a stable sort keeps the list order between equals.
    candidates.sort_by_key(|c| -rank(c, gpus).0);
    let mut older = false;
    for c in &candidates {
        if let (..0, Some(name)) = rank(c, gpus) {
            older = true;
            details.push(format!("{}: {name} has an older encoder, so software is tried first.", c.label()));
        }
    }
    let mut advice = None;
    for codecs in candidates {
        ensure!(!cancelled(), "Recording cancelled before it started");
        report(&format!("Checking {}…", codecs.label()));
        let result = check(&codecs);
        ensure!(!cancelled(), "Recording cancelled before it started");
        match result {
            Ok(()) => {
                let label = if older && !codecs.hardware() {
                    "Software looks better than this graphics card's encoder."
                } else if mode == RecordingEncoder::Auto && !codecs.hardware() {
                    "Hardware encoding unavailable; using software."
                } else {
                    "Encoder check passed."
                };
                details.insert(0, format!("{}\n{label}", codecs.label()));
                let warning = advice.map_or(String::new(), |a| format!("{a} Using {} until then.", codecs.label()));
                if !warning.is_empty() {
                    details.insert(0, warning.clone());
                }
                return Ok(Selection {
                    codecs,
                    details: details.join("\n"),
                    warning,
                });
            }
            Err(e) => {
                let error = format!("{e:#}");
                advice = advice.or_else(|| driver_advice(&codecs, &error));
                details.push(format!("{}: {}", codecs.label(), error.chars().take(1800).collect::<String>()));
            }
        }
    }
    bail!(
        "No working recording encoder found.\n{}{}",
        advice.map_or(String::new(), |a| format!("{a}\n")),
        details.join("\n")
    )
}
pub(super) fn select(
    canvas: &Canvas,
    mode: RecordingEncoder,
    cancelled: impl Fn() -> bool,
    report: impl FnMut(&str),
) -> Result<Selection> {
    let output = crate::audio::command("ffmpeg", &["-hide_banner", "-encoders"])
        .context("Recording needs FFmpeg. On Fedora, install ffmpeg-free, then try again")?;
    let hardware_deadline = Instant::now() + Duration::from_secs(10);
    choose(
        &String::from_utf8_lossy(&output),
        &render_nodes(Path::new("/dev/dri")),
        gpus(),
        mode,
        |codec| {
            let mut deadline = Instant::now() + Duration::from_secs(3);
            if codec.hardware() {
                deadline = deadline.min(hardware_deadline);
            }
            probe(canvas, codec, deadline, &cancelled)
        },
        &cancelled,
        report,
    )
}

pub(super) fn select_stream(
    canvas: &Canvas,
    mode: RecordingEncoder,
    kbps: u32,
    cancelled: impl Fn() -> bool,
    report: impl FnMut(&str),
) -> Result<Selection> {
    let output = crate::audio::command("ffmpeg", &["-hide_banner", "-encoders"])
        .context("Streaming needs FFmpeg with H.264 and AAC encoders")?;
    let text = String::from_utf8_lossy(&output);
    ensure!(
        has_encoder(&text, "aac"),
        "Streaming requires an AAC encoder in FFmpeg"
    );
    let compatible = text
        .lines()
        .filter(|line| {
            matches!(
                line.split_whitespace().nth(1),
                Some("aac" | "h264_vaapi" | "h264_nvenc" | "h264_amf" | "h264_qsv" | "libx264")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let hardware_deadline = Instant::now() + Duration::from_secs(10);
    let mut selection = choose(
        &compatible,
        &render_nodes(Path::new("/dev/dri")),
        gpus(),
        mode,
        |codec| {
            let mut codec = codec.clone();
            codec.stream_kbps = Some(kbps);
            let mut deadline = Instant::now() + Duration::from_secs(4);
            if codec.hardware() {
                deadline = deadline.min(hardware_deadline);
            }
            probe(canvas, &codec, deadline, &cancelled)
        },
        &cancelled,
        report,
    )?;
    selection.codecs.stream_kbps = Some(kbps);
    Ok(selection)
}
pub(super) fn launch_stream(
    canvas: &Canvas,
    codec: &Codecs,
    titles: &[String],
    nv12: bool,
) -> Result<(Encoder, InputWriter, InputWriter)> {
    ensure!(
        codec.stream_kbps.is_some(),
        "Streaming encoder was not checked"
    );
    launch_target_tracks(canvas, codec, Target::Stream, titles, nv12)
}

#[cfg(unix)]
pub(super) type InputWriter = std::io::PipeWriter;
#[cfg(windows)]
pub(super) type InputWriter = rosorah_windows::pipe::Writer;
pub(super) struct Encoder(pub Child, #[cfg(windows)] std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for Encoder {
    fn drop(&mut self) {
        #[cfg(windows)] self.1.store(true,std::sync::atomic::Ordering::Relaxed);
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
enum Target<'a> {
    File(&'a Path),
    Probe,
    Stream,
    /// Plain frames to a virtual camera device (no encoding; audio is read and dropped).
    Camera(&'a str),
}
/// Sends the canvas to the Linux virtual camera (a v4l2loopback device).
pub(super) fn launch_camera(canvas: &Canvas, device: &str, nv12: bool) -> Result<(Encoder, InputWriter, InputWriter)> {
    launch_target_tracks(canvas, &Codecs::software("rawvideo", "pcm_f32le"), Target::Camera(device), &[String::new()], nv12)
}
#[cfg(test)]
pub(super) fn launch(
    canvas: &Canvas,
    codec: &Codecs,
    path: &Path,
) -> Result<(Encoder, InputWriter, InputWriter)> {
    ensure!(
        !path.exists(),
        "Recording already exists: {}",
        path.display()
    );
    launch_target(canvas, codec, Target::File(path))
}
pub(super) fn launch_tracks(
    canvas: &Canvas,
    codec: &Codecs,
    path: &Path,
    titles: &[String],
    nv12: bool,
) -> Result<(Encoder, InputWriter, InputWriter)> {
    ensure!(!path.exists(), "Recording already exists");
    launch_target_tracks(canvas, codec, Target::File(path), titles, nv12)
}
fn launch_target(
    canvas: &Canvas,
    codec: &Codecs,
    target: Target<'_>,
) -> Result<(Encoder, InputWriter, InputWriter)> {
    launch_target_tracks(canvas, codec, target, &[String::new()], false)
}
/// `titles`: one per audio track the encoder writes, in order (each arrives as two channels).
fn launch_target_tracks(
    canvas: &Canvas,
    codec: &Codecs,
    target: Target<'_>,
    titles: &[String],
    nv12: bool,
) -> Result<(Encoder, InputWriter, InputWriter)> {
    let tracks = titles.len();
    ensure!((1..=6).contains(&tracks), "Invalid recording track count");
    #[cfg(unix)] let (video_read, video_write) = std::io::pipe()?;
    #[cfg(unix)] let (audio_read, audio_write) = std::io::pipe()?;
    #[cfg(unix)] let audio_fd = audio_read.as_raw_fd();
    #[cfg(unix)] let (video_input,audio_input)=(String::from("pipe:0"),format!("pipe:{audio_fd}"));
    #[cfg(windows)] let cancel=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(windows)] let mut video_write=InputWriter::new(cancel.clone())?;
    #[cfg(windows)] let mut audio_write=InputWriter::new(cancel.clone())?;
    #[cfg(windows)] let (video_input,audio_input)=(video_write.name().to_owned(),audio_write.name().to_owned());
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-filter_threads",
        "1",
    ]);
    codec.device_args(&mut cmd);
    if nv12 {
        // Say what the graphics card produced (BT.709, video range). Untagged, a bt709 output tag makes
        // FFmpeg add a colour conversion after hwupload, which VA-API can't link ("Impossible to convert").
        cmd.args(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv"]);
    }
    cmd.args([
        "-thread_queue_size",
        "4",
        "-probesize",
        "32",
        "-analyzeduration",
        "1",
        "-f",
        "rawvideo",
        "-pixel_format",
        // NV12 when the graphics card converted the frames (3/8 the size, nothing left for FFmpeg to convert).
        if nv12 { "nv12" } else { "rgba" },
        "-video_size",
    ])
    .arg(format!("{}x{}", canvas.width, canvas.height))
    .args([
        "-framerate",
        &canvas.fps.to_string(),
        "-i",
        &video_input,
        "-thread_queue_size",
        "32",
        "-probesize",
        "32",
        "-analyzeduration",
        "1",
        "-f",
        "f32le",
        "-ar",
        "48000",
        "-ac",
        &(tracks * 2).to_string(),
        "-i",
    ])
    .arg(&audio_input);
    let camera = matches!(target, Target::Camera(_));
    if camera {
        // Video to the camera as plain YUV; the audio input is still read (so it never blocks) and dropped.
        let Target::Camera(device) = &target else { unreachable!() };
        // (Linux only: the Windows camera gets frames from Rosorah directly, without FFmpeg.)
        cmd.args(["-map", "0:v:0", "-vf", "format=yuv420p", "-f", "v4l2"]).arg(device);
        cmd.args(["-map", "1:a:0", "-f", "null", "-"]).stderr(Stdio::piped()).stdout(Stdio::null());
        #[cfg(unix)]
        cmd.stdin(Stdio::from(video_read.try_clone()?));
    } else if tracks == 1 {
        cmd.args(["-map", "0:v:0", "-map", "1:a:0"]);
    } else {
        let split = format!(
            "[1:a]asplit={tracks}{};",
            (0..tracks).map(|t| format!("[in{t}]")).collect::<String>()
        );
        let pans = (0..tracks)
            .map(|t| format!("[in{t}]pan=stereo|c0=c{}|c1=c{}[a{t}]", t * 2, t * 2 + 1))
            .collect::<Vec<_>>()
            .join(";");
        cmd.args([
            "-filter_complex_threads",
            "1",
            "-filter_complex",
            &(split + &pans),
            "-map",
            "0:v:0",
        ]);
        for t in 0..tracks {
            cmd.args([
                "-map",
                &format!("[a{t}]"),
                &format!("-metadata:s:a:{t}"),
                &format!("title={}", titles[t]),
            ]);
        }
    }
    if !camera {
    codec.video_args(&mut cmd, canvas.fps);
    cmd.args([
        "-c:a",
        codec.audio,
        "-threads:a",
        "1",
        "-metadata",
        "title=Rosorah Studio recording",
    ])
    .args(["-metadata:s:a:0", &format!("title={}", if titles[0].is_empty() { "Track 1 mix" } else { &titles[0] })])
    .stderr(Stdio::piped());
    #[cfg(unix)] cmd.stdin(Stdio::from(video_read));
    #[cfg(windows)] cmd.stdin(Stdio::null());
    if codec.stream_kbps.is_some() {
        cmd.args([
            "-f",
            "flv",
            "-flvflags",
            "no_duration_filesize",
            "-flush_packets",
            "1",
            "-b:a",
            "160k",
        ]);
    } else {
        cmd.args(["-f", "matroska", "-cluster_time_limit", "1000", "-flush_packets", "1"]);
    }
    if codec.stream_kbps.is_none() && codec.audio == "aac" {
        cmd.args(["-b:a", "192k"]);
    } else if codec.audio != "aac" {
        cmd.args(["-compression_level", "1"]);
    }
    match target {
        Target::Stream => {
            cmd.arg("pipe:1").stdout(Stdio::piped());
        }
        Target::File(path) => {
            cmd.arg("-n").arg(path).stdout(Stdio::null());
        }
        Target::Probe => {
            // Exercise the exact input/filter/encoder/muxer path without a file.
            cmd.args(["-progress", "pipe:1", "-y", if cfg!(windows) { "NUL" } else { "/dev/null" }])
                .stdout(Stdio::piped());
        }
        Target::Camera(_) => {}
    }
    }
    // Only the audio read end crosses exec. fcntl is async-signal-safe; no fd
    // number is guessed or overwritten, and all writer ends remain CLOEXEC.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(audio_fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Above normal priority, so a game starting up can't take the processor from a software encoder.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0000_8000);
    let child = cmd.spawn().context("Start FFmpeg")?;
    #[cfg(unix)] drop(audio_read);
    #[cfg(windows)] { video_write.set_peer(child.id()); audio_write.set_peer(child.id()); }
    // The encoder's graphics card work (uploads, NVENC) waits for a game's frames, not the other
    // way round. It makes no difference while nothing else uses the card.
    #[cfg(windows)]
    if rosorah_windows::gpu_priority::enabled() {
        let _ = rosorah_windows::gpu_priority::set(std::os::windows::io::AsRawHandle::as_raw_handle(&child), true);
    }
    #[cfg(unix)] let encoder=Encoder(child);
    #[cfg(windows)] let encoder=Encoder(child,cancel);
    Ok((encoder, video_write, audio_write))
}
fn drain(mut pipe: impl Read, limit: usize) -> Vec<u8> {
    let mut out = VecDeque::new();
    let mut bytes = [0; 4096];
    while let Ok(n) = pipe.read(&mut bytes) {
        if n == 0 {
            break;
        }
        out.extend(&bytes[..n]);
        while out.len() > limit {
            out.pop_front();
        }
    }
    out.into_iter().collect()
}
fn probe(
    canvas: &Canvas,
    codec: &Codecs,
    deadline: Instant,
    cancelled: impl Fn() -> bool,
) -> Result<()> {
    ensure!(!cancelled(), "Recording cancelled before it started");
    ensure!(
        Instant::now() < deadline,
        "GPU detection time limit reached"
    );
    let (mut child, mut video, mut audio) = launch_target(canvas, codec, Target::Probe)?;
    let stdout = child.0.stdout.take().unwrap();
    let stderr = child.0.stderr.take().unwrap();
    let progress = thread::spawn(move || drain(stdout, 16_384));
    let errors = thread::spawn(move || drain(stderr, 16_384));
    let pixels = canvas.width as usize * canvas.height as usize;
    let audio_frames = 4 * 48_000 / canvas.fps as usize;
    let video = thread::spawn(move || -> std::io::Result<()> {
        let rgba = [32, 96, 160, 255].repeat(pixels);
        for _ in 0..4 {
            video.write_all(&rgba)?;
        }
        Ok(())
    });
    let audio = thread::spawn(move || audio.write_all(&vec![0; audio_frames * 2 * 4]));
    let outcome = (|| -> Result<_> {
        loop {
            ensure!(!cancelled(), "Recording cancelled before it started");
            ensure!(Instant::now() < deadline, "Encoder check timed out");
            if let Some(status) = child.0.try_wait()? {
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(5));
        }
    })();
    // Close read ends even on cancellation/timeouts, unblocking every writer.
    // Drain threads continue reading until EOF and retain only bounded tails.
    drop(child);
    let video = video
        .join()
        .map_err(|_| anyhow::anyhow!("Encoder check video writer failed"));
    let audio = audio
        .join()
        .map_err(|_| anyhow::anyhow!("Encoder check audio writer failed"));
    let progress = progress.join().unwrap_or_default();
    let errors = errors.join().unwrap_or_default();
    let status = outcome?;
    ensure!(
        status.success() && errors.is_empty(),
        "FFmpeg encoder check failed ({status}): {}",
        String::from_utf8_lossy(&errors)
    );
    video??;
    audio??;
    let progress = String::from_utf8_lossy(&progress);
    ensure!(
        progress.lines().any(|line| line
            .strip_prefix("frame=")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .is_some_and(|n| n >= 4))
            && progress.lines().any(|line| line == "progress=end"),
        "Encoder check produced no completed video"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const ENCODERS: &str = " V..... h264_vaapi VAAPI\n V..... h264_nvenc NVENC\n V..... libx264 H264\n V..... mpeg4 MPEG4\n V..... libvpx VP8\n A..... aac AAC\n A..... flac FLAC\n";
    #[test]
    fn broken_first_gpu_does_not_hide_second_gpu() {
        let paths = [
            PathBuf::from("/dev/dri/renderD128"),
            PathBuf::from("/dev/dri/renderD129"),
        ];
        let mut tried = Vec::new();
        let selection = choose(
            ENCODERS,
            &paths,
            &[],
            RecordingEncoder::Auto,
            |c| {
                tried.push(c.clone());
                match &c.acceleration {
                    Acceleration::Vaapi {
                        device,
                        low_power: false,
                    } if device == &paths[1] => Ok(()),
                    _ => bail!("driver unavailable"),
                }
            },
            || false,
            |_| {},
        )
        .unwrap();
        assert!(selection.codecs.hardware());
        assert_eq!(tried.len(), 3);
        assert!(selection.details.contains("driver unavailable"));
    }
    #[test]
    fn unavailable_hardware_falls_back_and_explicit_software_skips_it() {
        let selection = choose(
            ENCODERS,
            &[],
            &[],
            RecordingEncoder::Auto,
            |c| {
                if c.hardware() {
                    bail!("driver missing");
                }
                Ok(())
            },
            || false,
            |_| {},
        )
        .unwrap();
        assert_eq!(selection.codecs, Codecs::software("libx264", "aac"));
        assert!(selection.details.contains("Hardware encoding unavailable"));
        assert!(selection.details.contains("driver missing"));
        choose(
            ENCODERS,
            &["/dev/dri/renderD128".into()],
            &[],
            RecordingEncoder::Software,
            |c| {
                assert!(!c.hardware());
                Ok(())
            },
            || false,
            |_| {},
        )
        .unwrap();
    }
    #[test]
    fn restricted_builds_and_hardware_only_builds_can_record() {
        let chosen = choose(
            " V..... libvpx VP8\n A..... flac FLAC\n",
            &[],
            &[],
            RecordingEncoder::Auto,
            |_| Ok(()),
            || false,
            |_| {},
        )
        .unwrap();
        assert_eq!(chosen.codecs, Codecs::software("libvpx", "flac"));
        let chosen = choose(
            " V..... h264_nvenc NVENC\n A..... aac AAC\n",
            &[],
            &[],
            RecordingEncoder::Auto,
            |_| Ok(()),
            || false,
            |_| {},
        )
        .unwrap();
        assert!(chosen.codecs.hardware());
        assert!(
            choose(
                " V..... libvpx VP8",
                &[],
                &[],
                RecordingEncoder::Auto,
                |_| Ok(()),
                || false,
                |_| {}
            )
            .is_err()
        );
    }
    fn gpu(vendor: u32, name: &str, discrete: bool) -> Gpu {
        Gpu { vendor, device: 1, name: name.into(), discrete }
    }
    #[test]
    fn cards_rank_by_encoder_quality_then_their_own_card() {
        let rtx = gpu(NVIDIA, "NVIDIA GeForce RTX 5060 Ti", true);
        let arc = gpu(INTEL, "Intel(R) Arc(tm) A750 Graphics", true);
        let uhd = gpu(INTEL, "Intel(R) UHD Graphics 770", false);
        let rx = gpu(AMD, "AMD Radeon RX 7800 XT", true);
        let apu = gpu(AMD, "AMD Radeon Graphics", false);
        let scores: Vec<_> = [&rtx, &arc, &uhd, &rx, &apu].iter().map(|g| g.score()).collect();
        assert!(scores.windows(2).all(|w| w[0] > w[1]), "{scores:?}");
        assert!(apu.score() > 1, "a known card beats an unknown one");
        for old in [gpu(NVIDIA, "NVIDIA GeForce GTX 970", true), gpu(AMD, "AMD Radeon R9 390", true)] {
            assert!(old.older_encoder() && old.score() < 0, "{}", old.name);
        }
        assert!(!gpu(NVIDIA, "NVIDIA GeForce GTX 1080", true).older_encoder());
    }
    #[test]
    fn older_graphics_card_encoders_are_tried_after_software() {
        let mut tried = Vec::new();
        let selection = choose(
            ENCODERS,
            &[],
            &[gpu(NVIDIA, "NVIDIA GeForce GTX 970", true)],
            RecordingEncoder::Auto,
            |c| {
                tried.push(c.clone());
                Ok(())
            },
            || false,
            |_| {},
        )
        .unwrap();
        assert_eq!(selection.codecs, Codecs::software("libx264", "aac"));
        assert!(selection.details.contains("Software looks better"));
        assert!(selection.details.contains("GTX 970 has an older encoder"));
        assert_eq!(tried.len(), 1);
        // A current card keeps NVENC first.
        let selection = choose(ENCODERS, &[], &[gpu(NVIDIA, "NVIDIA GeForce RTX 5060 Ti", true)], RecordingEncoder::Auto, |_| Ok(()), || false, |_| {}).unwrap();
        assert_eq!(selection.codecs.video, "h264_nvenc");
    }
    #[test]
    fn outdated_nvidia_driver_is_named_when_software_takes_over() {
        let selection = choose(
            ENCODERS,
            &[],
            &[gpu(NVIDIA, "NVIDIA GeForce RTX 3060", true)],
            RecordingEncoder::Auto,
            |c| match c.video {
                "h264_nvenc" => bail!("FFmpeg encoder check failed (exit code: 1): [h264_nvenc @ 0x1] Driver does not support the required nvenc API version. Required: 13.0 Found: 12.1\n[h264_nvenc @ 0x1] The minimum required Nvidia driver for nvenc is 570.0 or newer"),
                _ => Ok(()),
            },
            || false,
            |_| {},
        )
        .unwrap();
        assert_eq!(selection.codecs, Codecs::software("libx264", "aac"));
        assert_eq!(selection.warning, "Your NVIDIA driver is too old for its video encoder (it needs 570.0 or newer). Update it from nvidia.com or the NVIDIA app, then start again. Using Software · H.264 + AAC until then.");
        assert!(selection.details.starts_with("Your NVIDIA driver is too old"));
        // Other failures (no NVIDIA card, say) aren't the driver's age.
        let selection = choose(ENCODERS, &[], &[], RecordingEncoder::Auto, |c| if c.hardware() { bail!("Cannot load libnvidia-encode.so.1") } else { Ok(()) }, || false, |_| {}).unwrap();
        assert!(selection.warning.is_empty());
    }
    #[test]
    fn quick_sync_streams_at_constant_bitrate_and_records_at_constant_quality() {
        let qsv = Codecs { stream_kbps: Some(6000), video: "h264_qsv", audio: "aac", acceleration: Acceleration::Qsv };
        let args = |c: &Codecs| {
            let mut cmd = Command::new("ffmpeg");
            c.video_args(&mut cmd, 60);
            cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
        };
        let stream = args(&qsv);
        assert!(stream.contains("-b:v 6000k -minrate 6000k -maxrate 6000k") && stream.contains("-g 120") && stream.contains("-preset veryfast"), "{stream}");
        let record = args(&Codecs { stream_kbps: None, ..qsv });
        assert!(record.contains("-q:v 23") && record.contains("-g 120") && !record.contains("-b:v"), "{record}");
        assert_eq!(rank(&Codecs::software("libx264", "aac"), &[]).0, 0);
    }
    #[test]
    fn cancel_stops_selection_without_trying_another_encoder() {
        let cancelled = std::cell::Cell::new(false);
        let mut calls = 0;
        let result = choose(
            ENCODERS,
            &[],
            &[],
            RecordingEncoder::Auto,
            |_| {
                calls += 1;
                cancelled.set(true);
                bail!("cancelled")
            },
            || cancelled.get(),
            |_| {},
        );
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(calls, 1);
    }
    #[test]
    #[ignore = "Requires FFmpeg; checks real encode failure and software recovery"]
    fn real_probe_rejects_missing_gpu_and_recovers_with_software() -> Result<()> {
        let canvas = Canvas {
            width: 160,
            height: 90,
            fps: 30,
            ..auroracast_core::Project::default().canvases[0].clone()
        };
        let output = crate::audio::command("ffmpeg", &["-hide_banner", "-encoders"])?;
        // Force the known-missing VAAPI device even on a developer NVIDIA PC.
        let advertised = String::from_utf8_lossy(&output)
            .lines()
            .filter(|line| line.split_whitespace().nth(1) != Some("h264_nvenc"))
            .collect::<Vec<_>>()
            .join("\n");
        let selection = choose(
            &advertised,
            &["/dev/rosorah-missing-render-device".into()],
            &[],
            RecordingEncoder::Auto,
            |c| {
                probe(&canvas, c, Instant::now() + Duration::from_secs(3), || {
                    false
                })
            },
            || false,
            |_| {},
        )?;
        assert!(!selection.codecs.hardware());
        assert!(selection.details.contains("FFmpeg encoder check failed"));
        println!("{}", selection.details);
        for codec in [
            Codecs::software("mpeg4", "aac"),
            Codecs::software("libvpx", "flac"),
        ] {
            if has_encoder(&advertised, codec.video) && has_encoder(&advertised, codec.audio) {
                probe(
                    &canvas,
                    &codec,
                    Instant::now() + Duration::from_secs(3),
                    || false,
                )?;
            }
        }
        Ok(())
    }
    #[test]
    #[ignore = "Requires FFmpeg; checks active child timeout cleanup"]
    fn probe_timeout_does_not_leave_blocked_writers() {
        let canvas = Canvas {
            width: 1920,
            height: 1080,
            fps: 30,
            ..auroracast_core::Project::default().canvases[0].clone()
        };
        let start = Instant::now();
        let result = probe(
            &canvas,
            &Codecs::software("mpeg4", "aac"),
            start + Duration::from_millis(1),
            || false,
        );
        assert!(result.is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}

#[cfg(test)]
mod multitrack_tests {
    use super::*;
    #[test]
    fn six_stereo_tracks_remain_separate_in_mkv() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("rosorah-six-tracks-{}.mkv", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let c = Canvas {
            id: 1,
            name: "test".into(),
            width: 64,
            height: 64,
            fps: 10,
            scene: 1,
        };
        let (mut encoder, mut video, mut audio) =
            launch_tracks(&c, &Codecs::software("mpeg4", "flac"), &path, &(1..=6).map(|n| format!("Track {n}")).collect::<Vec<_>>(), false)?;
        let v = thread::spawn(move || video.write_all(&vec![128; 64 * 64 * 4 * 10]));
        let a = thread::spawn(move || {
            let mut bytes = Vec::with_capacity(48000 * 12 * 4);
            for _ in 0..48000 {
                for t in 0..6 {
                    for value in [0.05 * (t + 1) as f32, -0.05 * (t + 1) as f32] {
                        bytes.extend_from_slice(&value.to_le_bytes());
                    }
                }
            }
            audio.write_all(&bytes)
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(s) = encoder.0.try_wait()? {
                ensure!(s.success(), "Multitrack encoder failed");
                break;
            }
            ensure!(Instant::now() < deadline, "Multitrack encoder stalled");
            thread::sleep(Duration::from_millis(10));
        }
        v.join().unwrap()?;
        a.join().unwrap()?;
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&path)
            .output()?;
        let j: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
        assert_eq!(j["streams"].as_array().unwrap().len(), 7);
        for t in 0..6 {
            let out = Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&path)
                .args(["-map", &format!("0:a:{t}"), "-f", "f32le", "pipe:1"])
                .output()?;
            ensure!(out.status.success(), "Decode track");
            assert_eq!(out.stdout.len(), 48000 * 2 * 4);
            let left = f32::from_le_bytes(out.stdout[..4].try_into().unwrap());
            let right = f32::from_le_bytes(out.stdout[4..8].try_into().unwrap());
            assert!((left - 0.05 * (t + 1) as f32).abs() < 0.00001);
            assert!((right + 0.05 * (t + 1) as f32).abs() < 0.00001);
        }
        std::fs::remove_file(path)?;
        Ok(())
    }
}
