//! The FFmpeg library calls the OBS-style output engine makes (test build only), each held by a
//! small guard that frees it. Everything else in that engine is plain Rust.
use anyhow::{Result, bail};
pub use ffmpeg_sys_next as sys;
use std::{
    ffi::{CStr, CString},
    ptr,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
};

pub fn error(code: i32) -> String {
    let mut text = [0 as std::ffi::c_char; 256];
    unsafe {
        sys::av_strerror(code, text.as_mut_ptr(), text.len());
        CStr::from_ptr(text.as_ptr()).to_string_lossy().into_owned()
    }
}
pub fn check(code: i32, what: &str) -> Result<i32> {
    if code < 0 {
        bail!("{what}: {}", error(code));
    }
    Ok(code)
}
pub fn again(code: i32) -> bool {
    code == sys::AVERROR(libc::EAGAIN)
}
/// Errors only on the console, as the classic engine runs FFmpeg (-loglevel error).
pub fn quiet() {
    unsafe { sys::av_log_set_level(sys::AV_LOG_ERROR as i32) };
}
pub fn rational(num: i32, den: i32) -> sys::AVRational {
    sys::AVRational { num, den }
}
pub fn rescale(value: i64, from: sys::AVRational, to: sys::AVRational) -> i64 {
    unsafe { sys::av_rescale_q(value, from, to) }
}
fn c(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap()
}

/// Options for an open call; whatever the call didn't use is left in it.
pub struct Dict(pub *mut sys::AVDictionary);
impl Dict {
    pub fn new(pairs: &[(String, String)]) -> Self {
        let mut dict = Self(ptr::null_mut());
        for (key, value) in pairs {
            dict.set(key, value);
        }
        dict
    }
    pub fn set(&mut self, key: &str, value: &str) {
        unsafe { sys::av_dict_set(&mut self.0, c(key).as_ptr(), c(value).as_ptr(), 0) };
    }
    /// The keys nothing took, for the log (a misspelt or unsupported option).
    pub fn unused(&self) -> Vec<String> {
        let mut keys = Vec::new();
        let mut entry: *const sys::AVDictionaryEntry = ptr::null();
        unsafe {
            loop {
                entry = sys::av_dict_iterate(self.0, entry);
                if entry.is_null() {
                    break;
                }
                keys.push(CStr::from_ptr((*entry).key).to_string_lossy().into_owned());
            }
        }
        keys
    }
}
impl Drop for Dict {
    fn drop(&mut self) {
        unsafe { sys::av_dict_free(&mut self.0) };
    }
}

pub struct Codec(pub *mut sys::AVCodecContext);
unsafe impl Send for Codec {}
impl Codec {
    pub fn encoder(name: &str) -> Result<(Self, *const sys::AVCodec)> {
        let codec = unsafe { sys::avcodec_find_encoder_by_name(c(name).as_ptr()) };
        if codec.is_null() {
            bail!("This FFmpeg has no {name} encoder");
        }
        let context = unsafe { sys::avcodec_alloc_context3(codec) };
        if context.is_null() {
            bail!("Out of memory opening {name}");
        }
        Ok((Self(context), codec))
    }
}
impl Drop for Codec {
    fn drop(&mut self) {
        unsafe { sys::avcodec_free_context(&mut self.0) };
    }
}

pub struct Frame(pub *mut sys::AVFrame);
unsafe impl Send for Frame {}
impl Frame {
    pub fn new() -> Self {
        Self(unsafe { sys::av_frame_alloc() })
    }
}
impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { sys::av_frame_free(&mut self.0) };
    }
}

pub struct Packet(pub *mut sys::AVPacket);
unsafe impl Send for Packet {}
impl Packet {
    pub fn new() -> Self {
        Self(unsafe { sys::av_packet_alloc() })
    }
    pub fn data(&self) -> &[u8] {
        unsafe {
            let p = &*self.0;
            if p.data.is_null() { &[] } else { std::slice::from_raw_parts(p.data, p.size as usize) }
        }
    }
}
impl Drop for Packet {
    fn drop(&mut self) {
        unsafe { sys::av_packet_free(&mut self.0) };
    }
}

/// A buffer reference (a hardware device or frame pool).
pub struct BufferRef(pub *mut sys::AVBufferRef);
unsafe impl Send for BufferRef {}
impl Drop for BufferRef {
    fn drop(&mut self) {
        unsafe { sys::av_buffer_unref(&mut self.0) };
    }
}

/// One encoded stream's settings as muxers need them, copied out of its encoder once it's open.
pub struct Params {
    pub params: *mut sys::AVCodecParameters,
    pub time_base: sys::AVRational,
    pub title: String,
}
unsafe impl Send for Params {}
unsafe impl Sync for Params {}
impl Params {
    pub fn of(codec: &Codec, title: String) -> Result<Self> {
        let params = unsafe { sys::avcodec_parameters_alloc() };
        check(unsafe { sys::avcodec_parameters_from_context(params, codec.0) }, "Copy encoder settings")?;
        Ok(Self { params, time_base: unsafe { (*codec.0).time_base }, title })
    }
}
impl Drop for Params {
    fn drop(&mut self) {
        unsafe { sys::avcodec_parameters_free(&mut self.params) };
    }
}

/// A muxer writing to a file, a stream address or (with `memory`) a callback.
pub struct Muxer {
    pub context: *mut sys::AVFormatContext,
    /// Set to make a blocked network write give up at once.
    stop: Box<Arc<AtomicBool>>,
    memory: Option<Box<Box<dyn FnMut(&[u8]) + Send>>>,
    header: bool,
}
unsafe impl Send for Muxer {}
unsafe extern "C" fn interrupted(opaque: *mut std::ffi::c_void) -> i32 {
    unsafe { (*(opaque as *const Arc<AtomicBool>)).load(Ordering::Relaxed) as i32 }
}
// FFmpeg 7 made the bytes `const`; earlier versions (Ubuntu 24.04's 6.1) declare them mutable. The
// callback only reads them, so it's handed over as whichever pointer type these headers declare.
unsafe extern "C" fn write_memory(opaque: *mut std::ffi::c_void, data: *const u8, size: i32) -> i32 {
    unsafe {
        let sink = &mut *(opaque as *mut Box<dyn FnMut(&[u8]) + Send>);
        sink(std::slice::from_raw_parts(data, size as usize));
    }
    size
}
impl Muxer {
    /// `format` is FFmpeg's muxer name (flv, matroska); `url` a path or rtmp(s):// address.
    pub fn open(format: &str, url: &str, io_options: &[(String, String)], stop: Arc<AtomicBool>) -> Result<Self> {
        let mut context = ptr::null_mut();
        check(unsafe { sys::avformat_alloc_output_context2(&mut context, ptr::null(), c(format).as_ptr(), c(url).as_ptr()) }, "Create the output")?;
        let muxer = Self { context, stop: Box::new(stop), memory: None, header: false };
        unsafe {
            (*context).interrupt_callback = sys::AVIOInterruptCB { callback: Some(interrupted), opaque: &*muxer.stop as *const Arc<AtomicBool> as *mut _ };
            (*context).flush_packets = 1;
            let mut options = Dict::new(io_options);
            check(sys::avio_open2(&mut (*context).pb, c(url).as_ptr(), sys::AVIO_FLAG_WRITE, &(*context).interrupt_callback, &mut options.0), "Connect")?;
        }
        Ok(muxer)
    }
    /// A muxer whose bytes go to `sink` as they're written.
    pub fn memory(format: &str, sink: Box<dyn FnMut(&[u8]) + Send>) -> Result<Self> {
        let mut context = ptr::null_mut();
        check(unsafe { sys::avformat_alloc_output_context2(&mut context, ptr::null(), c(format).as_ptr(), ptr::null()) }, "Create the output")?;
        let mut memory = Box::new(sink);
        unsafe {
            const SIZE: usize = 64 * 1024;
            let buffer = sys::av_malloc(SIZE) as *mut u8;
            let io = sys::avio_alloc_context(buffer, SIZE as i32, 1, &mut *memory as *mut Box<dyn FnMut(&[u8]) + Send> as *mut _, None, Some(std::mem::transmute(write_memory as unsafe extern "C" fn(*mut std::ffi::c_void, *const u8, i32) -> i32)), None);
            if io.is_null() {
                sys::avformat_free_context(context);
                bail!("Out of memory for the replay buffer");
            }
            (*context).pb = io;
            (*context).flags |= sys::AVFMT_FLAG_CUSTOM_IO as i32;
            (*context).flush_packets = 1;
        }
        Ok(Self { context, stop: Box::new(Arc::default()), memory: Some(memory), header: false })
    }
    /// Adds a stream copying `params`; returns its index.
    pub fn add(&mut self, params: &Params) -> Result<usize> {
        unsafe {
            let stream = sys::avformat_new_stream(self.context, ptr::null());
            if stream.is_null() {
                bail!("Out of memory adding a stream");
            }
            check(sys::avcodec_parameters_copy((*stream).codecpar, params.params), "Copy stream settings")?;
            (*(*stream).codecpar).codec_tag = 0;
            (*stream).time_base = params.time_base;
            if !params.title.is_empty() {
                sys::av_dict_set(&mut (*stream).metadata, c("title").as_ptr(), c(&params.title).as_ptr(), 0);
            }
            Ok((*stream).index as usize)
        }
    }
    pub fn set_metadata(&mut self, key: &str, value: &str) {
        unsafe { sys::av_dict_set(&mut (*self.context).metadata, c(key).as_ptr(), c(value).as_ptr(), 0) };
    }
    pub fn start(&mut self, options: &[(String, String)]) -> Result<()> {
        let mut options = Dict::new(options);
        check(unsafe { sys::avformat_write_header(self.context, &mut options.0) }, "Start the output")?;
        self.header = true;
        Ok(())
    }
    pub fn time_base(&self, stream: usize) -> sys::AVRational {
        unsafe { (**(*self.context).streams.add(stream)).time_base }
    }
    /// Writes one packet (timestamps in the muxer stream's time base).
    pub fn write(&mut self, stream: usize, data: &[u8], pts: i64, dts: i64, duration: i64, key: bool) -> Result<()> {
        let packet = Packet::new();
        unsafe {
            check(sys::av_new_packet(packet.0, data.len() as i32), "Out of memory for a packet")?;
            ptr::copy_nonoverlapping(data.as_ptr(), (*packet.0).data, data.len());
            let p = &mut *packet.0;
            p.stream_index = stream as i32;
            p.pts = pts;
            p.dts = dts;
            p.duration = duration;
            if key {
                p.flags |= sys::AV_PKT_FLAG_KEY;
            }
            check(sys::av_interleaved_write_frame(self.context, packet.0), "Send")?;
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<()> {
        let header = std::mem::replace(&mut self.header, false);
        if header {
            check(unsafe { sys::av_write_trailer(self.context) }, "Finish the output")?;
        }
        Ok(())
    }
}
impl Drop for Muxer {
    fn drop(&mut self) {
        unsafe {
            if self.memory.is_some() {
                if !(*self.context).pb.is_null() {
                    sys::av_freep(&mut (*(*self.context).pb).buffer as *mut *mut u8 as *mut std::ffi::c_void);
                }
                sys::avio_context_free(&mut (*self.context).pb);
            } else if !(*self.context).pb.is_null() {
                sys::avio_closep(&mut (*self.context).pb);
            }
            sys::avformat_free_context(self.context);
        }
    }
}
