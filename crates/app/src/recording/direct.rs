//! The OBS-style output engine (test build). The classic engine hands each finished frame to an
//! FFmpeg program through a pipe, which encodes it and feeds one more FFmpeg program per
//! destination. Here, as in OBS, Rosorah encodes inside itself with the FFmpeg libraries and gives
//! the packets straight to each destination's muxer (`streaming::direct`). The encoder and its
//! settings are the ones the classic engine would choose, so the two engines compare fairly.
use super::*;
use crate::ff::{self, sys};
use crate::streaming::direct::{Encoded, Outputs, h264_priority};
use std::{ptr, sync::LazyLock};

/// Encoding times and counts for the stats panel; reset at each start.
#[derive(Default)]
pub struct Stats {
    pub frames: AtomicU64,
    /// The last second's average time to encode one frame (including handing it to the encoder).
    pub encode_us: AtomicU64,
    pub engine: Mutex<String>,
    pub targets: Mutex<Vec<(String, Arc<crate::streaming::direct::TargetStats>)>>,
}
pub static STATS: LazyLock<Stats> = LazyLock::new(Stats::default);

struct VideoEncoder {
    codec: ff::Codec,
    /// Frames on the graphics card the encoder takes (VA-API, Direct3D 11), uploaded to each time.
    frames: Option<ff::BufferRef>,
    _device: Option<ff::BufferRef>,
    packet: ff::Packet,
    width: i32,
    height: i32,
    /// Software encoders other than x264 take planar 4:2:0 instead of NV12.
    planar: bool,
    keyframe_every: Option<i64>,
    /// Pictures arrive as RGBA (canvas sizes the graphics card can't convert) and are converted here.
    rgba: bool,
}
/// A finished picture: bytes in main memory, or (zero-copy) an encoder surface on the graphics card.
#[derive(Clone)]
enum Input {
    Bytes(Arc<Vec<u8>>),
    #[cfg(target_os = "linux")]
    Surface(Arc<renderer::SurfaceFrame>),
}
impl Input {
    fn of(picture: renderer::Picture) -> Self {
        #[cfg(target_os = "linux")]
        if let Some(surface) = picture.surface {
            return Self::Surface(surface);
        }
        Self::Bytes(picture.data)
    }
}
unsafe extern "C" fn release_picture(opaque: *mut std::ffi::c_void, _: *mut u8) {
    drop(unsafe { Box::from_raw(opaque as *mut Arc<Vec<u8>>) });
}
impl VideoEncoder {
    /// `surfaces`: the pool the renderer draws into (zero-copy); otherwise frames are uploaded.
    fn open(library: &encoding::Library, canvas: &Canvas, surfaces: Option<&ff::BufferRef>) -> Result<Self> {
        let (codec, av) = ff::Codec::encoder(&library.video)?;
        let (mut frames, mut device) = (None, None);
        unsafe {
            let c = &mut *codec.0;
            c.width = canvas.width as i32;
            c.height = canvas.height as i32;
            c.time_base = ff::rational(1, canvas.fps as i32);
            c.framerate = ff::rational(canvas.fps as i32, 1);
            c.sample_aspect_ratio = ff::rational(1, 1);
            c.pix_fmt = sys::AVPixelFormat::AV_PIX_FMT_NV12;
            // BT.709 video range, as the graphics card converts.
            c.color_range = sys::AVColorRange::AVCOL_RANGE_MPEG;
            c.colorspace = sys::AVColorSpace::AVCOL_SPC_BT709;
            c.color_primaries = sys::AVColorPrimaries::AVCOL_PRI_BT709;
            c.color_trc = sys::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            // Headers once, for FLV and Matroska.
            c.flags |= sys::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            if let Some(q) = library.quality {
                c.flags |= sys::AV_CODEC_FLAG_QSCALE as i32;
                c.global_quality = q * sys::FF_QP2LAMBDA;
            }
            if let Some(pool) = surfaces {
                c.pix_fmt = sys::AVPixelFormat::AV_PIX_FMT_VAAPI;
                c.hw_frames_ctx = sys::av_buffer_ref(pool.0);
            } else if let Some((kind, path, options)) = &library.device {
                let name = std::ffi::CString::new(*kind).unwrap();
                let kind = sys::av_hwdevice_find_type_by_name(name.as_ptr());
                let path = path.as_deref().map(|p| std::ffi::CString::new(p).unwrap());
                let options = ff::Dict::new(options);
                let mut handle = ptr::null_mut();
                ff::check(sys::av_hwdevice_ctx_create(&mut handle, kind, path.as_ref().map_or(ptr::null(), |p| p.as_ptr()), options.0, 0), "Open the encoder's graphics card")?;
                let device_ref = ff::BufferRef(handle);
                let pool = ff::BufferRef(sys::av_hwframe_ctx_alloc(device_ref.0));
                let f = &mut *((*pool.0).data as *mut sys::AVHWFramesContext);
                f.format = if *name == *c"vaapi" { sys::AVPixelFormat::AV_PIX_FMT_VAAPI } else { sys::AVPixelFormat::AV_PIX_FMT_D3D11 };
                f.sw_format = sys::AVPixelFormat::AV_PIX_FMT_NV12;
                f.width = c.width;
                f.height = c.height;
                ff::check(sys::av_hwframe_ctx_init(pool.0), "Set up the encoder's frames")?;
                c.pix_fmt = f.format;
                c.hw_frames_ctx = sys::av_buffer_ref(pool.0);
                frames = Some(pool);
                device = Some(device_ref);
            }
        }
        let planar = !library.hardware && library.video != "libx264";
        if planar {
            unsafe { (*codec.0).pix_fmt = sys::AVPixelFormat::AV_PIX_FMT_YUV420P };
        }
        let mut options = ff::Dict::new(&library.options);
        ff::check(unsafe { sys::avcodec_open2(codec.0, av, &mut options.0) }, &format!("Open {}", library.video))?;
        let unused = options.unused();
        if !unused.is_empty() {
            crate::capture_log::event(format!("OBS-style engine: {} ignored {}", library.video, unused.join(", ")));
        }
        Ok(Self {
            codec,
            frames,
            _device: device,
            packet: ff::Packet::new(),
            width: canvas.width as i32,
            height: canvas.height as i32,
            planar,
            keyframe_every: library.force_keyframes.then_some(canvas.fps as i64 * 2),
            rgba: false,
        })
    }
    fn picture(&self, picture: &Arc<Vec<u8>>) -> Result<ff::Frame> {
        let frame = ff::Frame::new();
        let (w, h) = (self.width as usize, self.height as usize);
        let converted;
        let nv12 = if self.rgba {
            converted = Arc::new(rgba_to_nv12(picture, w, h));
            &converted
        } else {
            picture
        };
        unsafe {
            let f = &mut *frame.0;
            f.width = self.width;
            f.height = self.height;
            if self.planar {
                f.format = sys::AVPixelFormat::AV_PIX_FMT_YUV420P as i32;
                ff::check(sys::av_frame_get_buffer(frame.0, 0), "Out of memory for a frame")?;
                for y in 0..h {
                    ptr::copy_nonoverlapping(nv12.as_ptr().add(y * w), f.data[0].add(y * f.linesize[0] as usize), w);
                }
                let chroma = &nv12[w * h..];
                for y in 0..h / 2 {
                    let (u, v) = (f.data[1].add(y * f.linesize[1] as usize), f.data[2].add(y * f.linesize[2] as usize));
                    for x in 0..w / 2 {
                        *u.add(x) = chroma[y * w + x * 2];
                        *v.add(x) = chroma[y * w + x * 2 + 1];
                    }
                }
            } else {
                // The renderer's picture as it is, kept alive by the frame (no copy).
                f.format = sys::AVPixelFormat::AV_PIX_FMT_NV12 as i32;
                let keep = Box::into_raw(Box::new(nv12.clone()));
                f.buf[0] = sys::av_buffer_create(nv12.as_ptr() as *mut u8, nv12.len(), Some(release_picture), keep as *mut _, sys::AV_BUFFER_FLAG_READONLY);
                if f.buf[0].is_null() {
                    drop(Box::from_raw(keep));
                    bail!("Out of memory for a frame");
                }
                f.data[0] = nv12.as_ptr() as *mut u8;
                f.data[1] = nv12.as_ptr().add(w * h) as *mut u8;
                f.linesize[0] = w as i32;
                f.linesize[1] = w as i32;
            }
            f.color_range = sys::AVColorRange::AVCOL_RANGE_MPEG;
            f.colorspace = sys::AVColorSpace::AVCOL_SPC_BT709;
            f.color_primaries = sys::AVColorPrimaries::AVCOL_PRI_BT709;
            f.color_trc = sys::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
        }
        let Some(pool) = &self.frames else { return Ok(frame) };
        let uploaded = ff::Frame::new();
        unsafe {
            ff::check(sys::av_hwframe_get_buffer(pool.0, uploaded.0, 0), "Get a graphics card frame")?;
            ff::check(sys::av_hwframe_transfer_data(uploaded.0, frame.0, 0), "Upload a frame")?;
            ff::check(sys::av_frame_copy_props(uploaded.0, frame.0), "Copy frame details")?;
        }
        Ok(uploaded)
    }
    fn encode(&mut self, picture: Option<(&Input, i64)>, outputs: &Outputs) -> Result<()> {
        let frame = match picture {
            Some((input, index)) => {
                let frame = match input {
                    Input::Bytes(nv12) => self.picture(nv12)?,
                    // Another reference to the surface; it goes back to the pool once the encoder is done.
                    #[cfg(target_os = "linux")]
                    Input::Surface(surface) => {
                        let held = surface.0.downcast_ref::<super::vaapi::Held>().context("Not an encoder surface")?;
                        let frame = ff::Frame(unsafe { sys::av_frame_clone((held.0).0) });
                        ensure!(!frame.0.is_null(), "Out of memory for a frame");
                        frame
                    }
                };
                unsafe {
                    (*frame.0).pts = index;
                    if self.keyframe_every.is_some_and(|n| index % n == 0) {
                        (*frame.0).pict_type = sys::AVPictureType::AV_PICTURE_TYPE_I;
                    }
                }
                Some(frame)
            }
            None => None,
        };
        ff::check(unsafe { sys::avcodec_send_frame(self.codec.0, frame.as_ref().map_or(ptr::null(), |f| f.0)) }, "Encode video")?;
        drain(&self.codec, &self.packet, 0, outputs, true)
    }
}

/// RGBA (gamma-encoded) to NV12 in BT.709 video range, as the graphics card's shader does it.
fn rgba_to_nv12(rgba: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0; w * h * 3 / 2];
    let px = |x: usize, y: usize| {
        let i = (y * w + x) * 4;
        [rgba[i] as f32 / 255., rgba[i + 1] as f32 / 255., rgba[i + 2] as f32 / 255.]
    };
    let byte = |v: f32| v.round().clamp(0., 255.) as u8;
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = px(x, y);
            out[y * w + x] = byte(16. + 219. * (0.2126 * r + 0.7152 * g + 0.0722 * b));
        }
    }
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let mut sum = [0f32; 3];
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let c = px((x + dx).min(w - 1), (y + dy).min(h - 1));
                (0..3).for_each(|i| sum[i] += c[i] / 4.);
            }
            let [r, g, b] = sum;
            let at = w * h + (y / 2) * w + x;
            out[at] = byte(128. + 224. * (-0.1146 * r - 0.3854 * g + 0.5 * b));
            out[at + 1] = byte(128. + 224. * (0.5 * r - 0.4542 * g - 0.0458 * b));
        }
    }
    out
}

/// Hands every packet the encoder has ready to the destinations.
fn drain(codec: &ff::Codec, packet: &ff::Packet, stream: usize, outputs: &Outputs, video: bool) -> Result<()> {
    loop {
        let code = unsafe { sys::avcodec_receive_packet(codec.0, packet.0) };
        if ff::again(code) || code == sys::AVERROR_EOF {
            return Ok(());
        }
        ff::check(code, "Encode")?;
        let (pts, dts, duration, key) = unsafe {
            let p = &*packet.0;
            (p.pts, p.dts, p.duration, p.flags & sys::AV_PKT_FLAG_KEY != 0)
        };
        let data: Arc<[u8]> = packet.data().into();
        let time_base = unsafe { (*codec.0).time_base };
        outputs.push(Encoded {
            stream,
            pts,
            dts,
            duration,
            dts_us: ff::rescale(dts, time_base, ff::rational(1, 1_000_000)),
            key: key || !video,
            priority: if video { h264_priority(&data, key) } else { crate::streaming::direct::PRIORITY_HIGHEST },
            data,
        });
        unsafe { sys::av_packet_unref(packet.0) };
    }
}

struct AudioEncoder {
    codec: ff::Codec,
    packet: ff::Packet,
    format: sys::AVSampleFormat,
    frame_size: usize,
    /// Stereo samples waiting for a whole frame.
    pending: Vec<f32>,
    next: i64,
    stream: usize,
}
impl AudioEncoder {
    fn open(library: &encoding::Library, stream: usize) -> Result<Self> {
        let (codec, av) = ff::Codec::encoder(library.audio)?;
        let format = unsafe {
            let c = &mut *codec.0;
            c.sample_rate = RATE as i32;
            c.time_base = ff::rational(1, RATE as i32);
            sys::av_channel_layout_default(&mut c.ch_layout, 2);
            c.flags |= sys::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            let mut formats: *const std::ffi::c_void = ptr::null();
            let mut count = 0;
            sys::avcodec_get_supported_config(codec.0, av, sys::AVCodecConfig::AV_CODEC_CONFIG_SAMPLE_FORMAT, 0, &mut formats, &mut count);
            let formats = if formats.is_null() { &[][..] } else { std::slice::from_raw_parts(formats as *const sys::AVSampleFormat, count as usize) };
            use sys::AVSampleFormat::*;
            let format = [AV_SAMPLE_FMT_FLTP, AV_SAMPLE_FMT_FLT, AV_SAMPLE_FMT_S16, AV_SAMPLE_FMT_S32]
                .into_iter()
                .find(|f| formats.is_empty() || formats.contains(f))
                .context("The audio encoder takes no sample format Rosorah makes")?;
            c.sample_fmt = format;
            format
        };
        let mut options = ff::Dict::new(&library.audio_options);
        ff::check(unsafe { sys::avcodec_open2(codec.0, av, &mut options.0) }, &format!("Open {}", library.audio))?;
        let frame_size = unsafe {
            let size = (*codec.0).frame_size;
            if size <= 0 || (*av).capabilities & sys::AV_CODEC_CAP_VARIABLE_FRAME_SIZE as i32 != 0 { 1024 } else { size as usize }
        };
        Ok(Self { codec, packet: ff::Packet::new(), format, frame_size, pending: Vec::new(), next: 0, stream })
    }
    /// Takes stereo interleaved samples; `None` flushes.
    fn encode(&mut self, samples: Option<&[f32]>, outputs: &Outputs) -> Result<()> {
        if let Some(samples) = samples {
            self.pending.extend_from_slice(samples);
        }
        let last = samples.is_none();
        while self.pending.len() >= self.frame_size * 2 || (last && !self.pending.is_empty()) {
            let count = (self.pending.len() / 2).min(self.frame_size);
            let block: Vec<f32> = self.pending.drain(..count * 2).collect();
            let frame = ff::Frame::new();
            unsafe {
                let f = &mut *frame.0;
                f.nb_samples = count as i32;
                f.format = self.format as i32;
                f.sample_rate = RATE as i32;
                sys::av_channel_layout_default(&mut f.ch_layout, 2);
                ff::check(sys::av_frame_get_buffer(frame.0, 0), "Out of memory for audio")?;
                use sys::AVSampleFormat::*;
                for (i, pair) in block.chunks_exact(2).enumerate() {
                    match self.format {
                        AV_SAMPLE_FMT_FLTP => {
                            *(f.data[0] as *mut f32).add(i) = pair[0];
                            *(f.data[1] as *mut f32).add(i) = pair[1];
                        }
                        AV_SAMPLE_FMT_FLT => {
                            *(f.data[0] as *mut f32).add(i * 2) = pair[0];
                            *(f.data[0] as *mut f32).add(i * 2 + 1) = pair[1];
                        }
                        AV_SAMPLE_FMT_S16 => {
                            *(f.data[0] as *mut i16).add(i * 2) = (pair[0].clamp(-1., 1.) * 32767.) as i16;
                            *(f.data[0] as *mut i16).add(i * 2 + 1) = (pair[1].clamp(-1., 1.) * 32767.) as i16;
                        }
                        _ => {
                            *(f.data[0] as *mut i32).add(i * 2) = (pair[0].clamp(-1., 1.) as f64 * 2147483647.) as i32;
                            *(f.data[0] as *mut i32).add(i * 2 + 1) = (pair[1].clamp(-1., 1.) as f64 * 2147483647.) as i32;
                        }
                    }
                }
                f.pts = self.next;
            }
            self.next += count as i64;
            ff::check(unsafe { sys::avcodec_send_frame(self.codec.0, frame.0) }, "Encode audio")?;
            drain(&self.codec, &self.packet, self.stream, outputs, false)?;
        }
        if last {
            ff::check(unsafe { sys::avcodec_send_frame(self.codec.0, ptr::null()) }, "Finish audio")?;
            drain(&self.codec, &self.packet, self.stream, outputs, false)?;
        }
        Ok(())
    }
}

/// The classic video writer's clock, encoding each frame instead of writing it to a pipe.
/// Pictures waiting for their turn, by output time (the classic engine's video queue, which holds
/// encoder surfaces as well as pictures in memory here).
type Pictures = Arc<Mutex<VecDeque<(Duration, Input)>>>;
fn video_encoder(s: Arc<Shared>, mut encoder: VideoEncoder, outputs: Arc<Outputs>, pictures: Pictures, first: Input) -> Result<()> {
    let mut index = 0;
    let mut last = first;
    let (mut spent, mut counted, mut since) = (Duration::ZERO, 0u32, Instant::now());
    loop {
        if s.video_limit().is_some_and(|n| index >= n) {
            break;
        }
        let at = time_of(index, s.fps as u64);
        if !s.wait_for(at) {
            break;
        }
        if s.video_limit().is_some_and(|n| index >= n) {
            break;
        }
        {
            let mut queue = pictures.lock().unwrap();
            while queue.front().is_some_and(|(when, _)| *when <= at) {
                last = queue.pop_front().unwrap().1;
            }
        }
        let started = Instant::now();
        encoder.encode(Some((&last, index as i64)), &outputs)?;
        spent += started.elapsed();
        counted += 1;
        if since.elapsed() >= Duration::from_secs(1) {
            STATS.encode_us.store((spent / counted).as_micros() as u64, Ordering::Relaxed);
            (spent, counted, since) = (Duration::ZERO, 0, Instant::now());
        }
        index += 1;
        STATS.frames.store(index, Ordering::Relaxed);
        s.video_progress.store(index, Ordering::Relaxed);
    }
    encoder.encode(None, &outputs)
}
/// The classic audio writer's clock, one encoder per track.
fn audio_encoder(s: Arc<Shared>, mut encoders: Vec<AudioEncoder>, outputs: Arc<Outputs>) -> Result<()> {
    let mut index = 0;
    loop {
        let frames = s.audio_limit().map_or(BLOCK, |n| (n.saturating_sub(index)).min(BLOCK));
        if frames == 0 || !s.wait_for(time_of(index + frames, RATE)) {
            break;
        }
        let frames = s.audio_limit().map_or(frames, |n| (n.saturating_sub(index)).min(frames));
        if frames == 0 {
            break;
        }
        let pcm = s.audio.lock().unwrap().read_channels(index, frames, s.audio_channels);
        for (track, encoder) in encoders.iter_mut().enumerate() {
            let stereo: Vec<f32> = pcm.chunks_exact(s.audio_channels).flat_map(|f| [f[track * 2], f[track * 2 + 1]]).collect();
            encoder.encode(Some(&stereo), &outputs)?;
        }
        index += frames;
        s.audio_progress.store(index, Ordering::Relaxed);
    }
    for encoder in &mut encoders {
        encoder.encode(None, &outputs)?;
    }
    Ok(())
}

/// Linear VA-API surfaces for the renderer to draw into, when the encoder is VA-API on the card
/// the renderer uses and the driver shares them. `ROSORAH_ZERO_COPY=0` turns it off to compare.
#[cfg(target_os = "linux")]
fn zero_copy(library: &encoding::Library, canvas: &Canvas, format: renderer::Format) -> Option<Arc<super::vaapi::Surfaces>> {
    let Some(("vaapi", Some(node), _)) = &library.device else { return None };
    if std::env::var("ROSORAH_ZERO_COPY").is_ok_and(|v| v == "0") || !matches!(format, renderer::Format::Nv12(_)) {
        return None;
    }
    let renderer = pollster::block_on(auroracast_gpu::Compositor::default_adapter_ids());
    if renderer.is_none() || renderer != super::vaapi::node_ids(node) {
        crate::capture_log::event("OBS-style engine: the encoder is on another graphics card than the renderer; uploading frames");
        return None;
    }
    let attempt = || -> Result<Arc<super::vaapi::Surfaces>> {
        let surfaces = super::vaapi::Surfaces::new(node, canvas.width, canvas.height)?;
        // One surface shared up front, so a driver that can't is found before the stream starts.
        let (_frame, id) = surfaces.take()?;
        surfaces.export(id)?;
        Ok(Arc::new(surfaces))
    };
    attempt().inspect_err(|e| crate::capture_log::event(format!("OBS-style engine: no zero-copy ({e:#}); uploading frames"))).ok()
}

pub(super) fn run(s: &Arc<Shared>, project: Arc<Mutex<(u64, Project)>>, canvas: Canvas, frames: FrameReader, output: &Output) -> Result<()> {
    let path = output.path();
    let mode = project.lock().unwrap().1.preferences.recording_encoder;
    let cancelled = || s.end.lock().unwrap().is_some();
    let report = |status: &str| s.view.lock().unwrap().encoder = status.into();
    let selection = match output {
        Output::Recording(_) => select(&canvas, mode, cancelled, report),
        Output::Streaming(setup) => encoding::select_stream(&canvas, mode, setup.bitrate, cancelled, report),
        _ => unreachable!("The OBS-style engine makes recordings and streams only"),
    }?;
    let library = selection.codecs.library(canvas.fps);
    let mut label = format!("OBS-style · {}", selection.codecs.label());
    {
        let mut view = s.view.lock().unwrap();
        view.details = format!("{} (encoded inside Rosorah)", selection.details);
        view.warning = selection.warning.clone();
    }
    crate::capture_log::event(format!("OBS-style engine encoder: {}", selection.details));
    ensure!(s.end.lock().unwrap().is_none(), "Recording cancelled before it started");
    let format = renderer::Format::for_encoder(&canvas);
    let initial = project.lock().unwrap().1.clone();
    selected_project(&initial, &canvas)?;
    // Zero-copy: the renderer draws into the encoder's own surfaces (VA-API on the same card).
    #[cfg(target_os = "linux")]
    let surfaces = zero_copy(&library, &canvas, format);
    #[cfg(not(target_os = "linux"))]
    let surfaces: Option<()> = None;
    let subscription = match (&surfaces, format) {
        #[cfg(target_os = "linux")]
        (Some(pool), renderer::Format::Nv12(picture)) => renderer::Subscription::into_surfaces(&initial, frames, &canvas, picture, canvas.fps, pool.clone()),
        _ => renderer::Subscription::new(&initial, frames, &canvas, format, canvas.fps),
    };
    let first = Input::of(subscription.first(Duration::from_secs(20))?);
    if s.end.lock().unwrap().is_some() {
        bail!("Recording cancelled before it started");
    }
    ff::quiet();
    #[cfg(target_os = "linux")]
    let mut video = VideoEncoder::open(&library, &canvas, surfaces.as_ref().map(|s| &s.frames))?;
    #[cfg(not(target_os = "linux"))]
    let mut video = VideoEncoder::open(&library, &canvas, None)?;
    video.rgba = matches!(format, renderer::Format::Rgba);
    if surfaces.is_some() {
        label = label.replacen("OBS-style", "OBS-style · zero-copy", 1);
    }
    crate::capture_log::event(format!("{label}{}", if surfaces.is_some() { "" } else { " (frames uploaded to the encoder)" }));
    #[cfg(test)]
    eprintln!("engine: {label}");
    let audio = (0..s.track_map.len()).map(|t| AudioEncoder::open(&library, t + 1)).collect::<Result<Vec<_>>>()?;
    let mut streams = vec![ff::Params::of(&video.codec, String::new())?];
    for (t, encoder) in audio.iter().enumerate() {
        let title = if t == 0 && s.track_titles[0].is_empty() { "Track 1 mix".into() } else { s.track_titles[t].clone() };
        streams.push(ff::Params::of(&encoder.codec, title)?);
    }
    let streams = Arc::new(streams);
    let file_state = Arc::new(crate::streaming::State {
        destinations: Mutex::new(vec![crate::streaming::DestinationView { name: "Recording".into(), phase: crate::streaming::Phase::Preparing, attempts: 0, elapsed: Duration::ZERO, detail: String::new(), path: Some(path.clone()) }]),
        stopping: AtomicBool::new(false),
        retry_now: Mutex::default(),
    });
    let outputs = Arc::new(match output {
        Output::Recording(path) => Outputs::start_file(path, file_state.clone(), streams),
        Output::Streaming(setup) => Outputs::start(setup, streams),
        _ => unreachable!(),
    });
    STATS.frames.store(0, Ordering::Relaxed);
    STATS.encode_us.store(0, Ordering::Relaxed);
    *STATS.engine.lock().unwrap() = label.clone();
    *STATS.targets.lock().unwrap() = outputs.stats.clone();
    let start = Instant::now();
    *s.clock.lock().unwrap() = Some(start);
    {
        let mut view = s.view.lock().unwrap();
        view.phase = Phase::Recording;
        view.encoder = label.clone();
    }
    let (sv, sa, ov, oa) = (s.clone(), s.clone(), outputs.clone(), outputs.clone());
    let waiting: Pictures = Arc::default();
    let queued = waiting.clone();
    let video = writer(s.clone(), move || video_encoder(sv, video, ov, queued, first));
    let audio = writer(s.clone(), move || audio_encoder(sa, audio, oa));
    let mut last_picture: Option<Instant> = None;
    let mut worst_behind: Option<Duration> = None;
    let kind = if matches!(output, Output::Streaming(_)) { "Stream" } else { "Recording" };
    let period = Duration::from_secs(1) / canvas.fps;
    while !(video.is_finished() && audio.is_finished()) {
        if s.end.lock().unwrap().is_none() {
            match subscription.take(Duration::ZERO) {
                Ok(pictures) => {
                    for picture in pictures {
                        let at = picture.at.saturating_duration_since(start) + period / 2;
                        if let Some(last) = last_picture
                            && picture.at.saturating_duration_since(last) > period * 3 / 2
                        {
                            s.missed_frames.fetch_add((picture.at - last).as_nanos() as u64 / period.as_nanos() as u64 - 1, Ordering::Relaxed);
                        }
                        last_picture = Some(picture.at);
                        s.render_ns.store(picture.render.as_nanos() as u64, Ordering::Relaxed);
                        let mut queue = waiting.lock().unwrap();
                        queue.push_back((time_of(units(at, canvas.fps as u64), canvas.fps as u64), Input::of(picture)));
                        while queue.len() > s.video_capacity {
                            queue.pop_front();
                            s.queue_drops.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                Err(e) => s.fail(format!("{e:#}")),
            }
            let behind = start.elapsed().saturating_sub(time_of(s.video_progress.load(Ordering::Relaxed), canvas.fps as u64));
            if behind > BEHIND_NOTE {
                if worst_behind.is_none() {
                    crate::capture_log::event(format!("{kind} encoder ({label}) fell behind; catching up"));
                }
                worst_behind = worst_behind.max(Some(behind));
            } else if let Some(worst) = worst_behind
                && behind < LEAD * 4
            {
                crate::capture_log::event(format!("{kind} encoder caught up (was {} s behind)", worst.as_secs()));
                worst_behind = None;
            }
            if behind > MAX_BEHIND {
                s.fail(format!("Encoder fell {} s behind and didn't catch up. Lower the canvas resolution or FPS", behind.as_secs()));
            }
            if let Some(failed) = file_state.view().into_iter().find(|d| d.phase == crate::streaming::Phase::Failed) {
                s.fail(failed.detail);
            }
        }
        thread::sleep(Duration::from_millis(3));
    }
    let results = [video.join(), audio.join()];
    let outputs = Arc::into_inner(outputs).context("Encoder threads still hold the outputs")?;
    outputs.finish();
    if let Some(e) = s.error.lock().unwrap().clone() {
        bail!("{e}{}", if path.as_os_str().is_empty() { String::new() } else { format!("\nFile: {}", path.display()) });
    }
    for result in results {
        if result.is_err() {
            bail!("The encoder stopped unexpectedly");
        }
    }
    if let Output::Recording(path) = output {
        if let Some(failed) = file_state.view().into_iter().find(|d| d.phase == crate::streaming::Phase::Failed) {
            bail!("{}", failed.detail);
        }
        ensure!(path.metadata().is_ok_and(|m| m.len() > 512), "Encoder did not save a recording");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Encodes 1080p60 frames in-process with the encoder Auto picks for streaming, and reports
    /// how long each frame took to hand over and encode.
    #[test]
    #[ignore = "Needs FFmpeg and, for a hardware result, a graphics card encoder"]
    fn auto_streaming_encoder_encodes_1080p60_in_process() -> Result<()> {
        let canvas = Canvas { id: 1, name: String::new(), width: 1920, height: 1080, fps: 60, scene: 1 };
        let selection = encoding::select_stream(&canvas, auroracast_core::RecordingEncoder::Auto, 6000, || false, |_| {})?;
        let library = selection.codecs.library(canvas.fps);
        ff::quiet();
        let mut encoder = VideoEncoder::open(&library, &canvas, None)?;
        let streams = Arc::new(vec![ff::Params::of(&encoder.codec, String::new())?]);
        let state = Arc::new(crate::streaming::State { destinations: Mutex::new(Vec::new()), stopping: AtomicBool::new(false), retry_now: Mutex::default() });
        let outputs = Outputs::start_targets_for_test(state, streams);
        let mut picture = vec![16u8; 1920 * 1080 * 3 / 2];
        let started = Instant::now();
        for index in 0..300 {
            picture[(index * 7919) % (1920 * 1080)] = (index % 200) as u8 + 30;
            encoder.encode(Some((&Input::Bytes(Arc::new(picture.clone())), index as i64)), &outputs)?;
        }
        encoder.encode(None, &outputs)?;
        let per_frame = started.elapsed() / 300;
        println!("{} · {:.2} ms per frame", selection.codecs.label(), per_frame.as_secs_f64() * 1000.);
        assert!(per_frame < Duration::from_millis(16), "1080p60 needs under 16.7 ms a frame");
        Ok(())
    }
}

#[cfg(test)]
mod benchmark {
    use super::*;
    /// The same 1080p60 recording on whichever engine ROSORAH_OUTPUT_ENGINE picks: how much
    /// processor time it takes (FFmpeg programs included), how busy the graphics card is, and
    /// whether any frames were missed. Run each engine in turn in a release build.
    #[test]
    #[ignore = "Benchmark: needs FFmpeg, Vulkan and a hardware encoder; takes ROSORAH_BENCH_SECONDS (30)"]
    fn record_1080p60_and_measure() -> Result<()> {
        let seconds: u64 = std::env::var("ROSORAH_BENCH_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(30);
        let mut project = Project::default();
        project.sources[0].kind = auroracast_core::SourceKind::ScreenCapture;
        project.scenes[0].layers.retain(|l| l.source == 1);
        (project.canvases[0].width, project.canvases[0].height, project.canvases[0].fps) = (1920, 1080, 60);
        let mut engine = rosorah_capture::Engine::default();
        let (tx, rx) = std::sync::mpsc::channel();
        struct Feed(std::sync::mpsc::Sender<rosorah_capture::Producer>);
        impl rosorah_capture::Backend for Feed {
            fn run(self: Box<Self>, p: rosorah_capture::Producer, mut stop: tokio::sync::watch::Receiver<bool>, _: rosorah_capture::Options) -> Result<()> {
                self.0.send(p)?;
                while !*stop.borrow_and_update() {
                    thread::sleep(Duration::from_millis(2));
                }
                Ok(())
            }
        }
        engine.start(1, Box::new(Feed(tx)), rosorah_capture::Options::default())?;
        let source = rx.recv_timeout(Duration::from_secs(2))?;
        // A small picture the canvas stretches over the whole frame, new every frame: the whole
        // picture changes each frame without the test itself costing much.
        let picture = |n: u64| -> Vec<u8> { (0..64 * 36).flat_map(|i: u64| [((i * 7 + n * 3) % 255) as u8, ((i * 3 + n) % 255) as u8, ((n * 5) % 255) as u8, 255]).collect() };
        source.publish(rosorah_capture::Frame { shared: None, width: 64, height: 36, rgba: picture(0) })?;
        let folder = std::env::temp_dir().join(format!("rosorah-bench-{}", std::process::id()));
        let usage = |who| unsafe {
            let mut u: libc::rusage = std::mem::zeroed();
            libc::getrusage(who, &mut u);
            u.ru_utime.tv_sec as f64 + u.ru_utime.tv_usec as f64 / 1e6 + u.ru_stime.tv_sec as f64 + u.ru_stime.tv_usec as f64 / 1e6
        };
        let busy_files: Vec<_> = std::fs::read_dir("/sys/class/drm")?.flatten().map(|e| e.path().join("device/gpu_busy_percent")).filter(|p| p.exists()).collect();
        let recording = Recording::start(&project, 0, engine.reader(), &folder)?;
        while recording.shared.origin().is_none() {
            assert!(recording.view().result.is_none(), "{:?}", recording.view().result);
            thread::sleep(Duration::from_millis(5));
        }
        let (cpu_before, start) = (usage(libc::RUSAGE_SELF), Instant::now());
        let (mut busy, mut samples, mut n) = (0f64, 0u32, 0u64);
        let mut next_sample = Instant::now();
        while start.elapsed() < Duration::from_secs(seconds) {
            n += 1;
            source.publish(rosorah_capture::Frame { shared: None, width: 64, height: 36, rgba: picture(n) })?;
            let _ = engine.drain();
            if Instant::now() >= next_sample {
                next_sample += Duration::from_millis(100);
                for file in &busy_files {
                    busy += std::fs::read_to_string(file).ok().and_then(|t| t.trim().parse::<f64>().ok()).unwrap_or(0.);
                }
                samples += 1;
            }
            thread::sleep(Duration::from_micros(16_667));
        }
        let wall = start.elapsed().as_secs_f64();
        let view = recording.view();
        recording.stop();
        let path = loop {
            if let Some(result) = recording.view().result {
                break result.map_err(|e| anyhow::anyhow!(e))?;
            }
            thread::sleep(Duration::from_millis(5));
        };
        // Children (the classic engine's FFmpeg programs) count once they've exited.
        let cpu = usage(libc::RUSAGE_SELF) - cpu_before + usage(libc::RUSAGE_CHILDREN);
        engine.stop(1);
        let frames = std::process::Command::new("ffprobe").args(["-v", "error", "-count_packets", "-select_streams", "v:0", "-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"]).arg(&path).output()?;
        println!(
            "BENCH {} | {:.0} s | CPU {:.1}% of one core | GPU busy {:.1}% | {} frames recorded, {} missed, {} dropped in queue | {}",
            view.encoder,
            wall,
            cpu / wall * 100.,
            busy / samples.max(1) as f64 / busy_files.len().max(1) as f64,
            String::from_utf8_lossy(&frames.stdout).trim(),
            view.missed_frames,
            view.queue_drops,
            path.display()
        );
        let _ = std::fs::remove_dir_all(&folder);
        Ok(())
    }
}
