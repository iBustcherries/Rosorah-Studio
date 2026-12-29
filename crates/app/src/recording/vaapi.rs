//! VA-API encoder surfaces the renderer draws into (Linux, OBS-style engine). As in OBS, the
//! encoder owns the picture memory and the finished frame is drawn straight into it, so it never
//! leaves the graphics card. Unlike OBS, which imports the driver's tiled surfaces as images, the
//! surfaces here are linear (plain rows), so the renderer can write them as a buffer: its
//! graphics device is the same wgpu device as everywhere else, without image-modifier support.
use crate::ff::{self, sys};
use anyhow::{Result, bail, ensure};
use std::{
    ffi::c_void,
    os::fd::{FromRawFd, OwnedFd},
};

const VA_SURFACE_ATTRIB_DRM_FORMAT_MODIFIERS: i32 = 9;
const VA_SURFACE_ATTRIB_SETTABLE: u32 = 2;
const VA_GENERIC_VALUE_POINTER: i32 = 3;
const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2: u32 = 0x4000_0000;
const VA_EXPORT_SURFACE_READ_WRITE: u32 = 3;
const VA_EXPORT_SURFACE_COMPOSED_LAYERS: u32 = 8;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

#[repr(C)]
struct GenericValue {
    kind: i32,
    value: *mut c_void,
}
#[repr(C)]
struct SurfaceAttrib {
    kind: i32,
    flags: u32,
    value: GenericValue,
}
#[repr(C)]
struct ModifierList {
    count: u32,
    modifiers: *mut u64,
}
#[repr(C)]
#[derive(Default)]
struct Object {
    fd: i32,
    size: u32,
    modifier: u64,
}
#[repr(C)]
#[derive(Default)]
struct Layer {
    drm_format: u32,
    planes: u32,
    object: [u32; 4],
    offset: [u32; 4],
    pitch: [u32; 4],
}
#[repr(C)]
#[derive(Default)]
struct PrimeDescriptor {
    fourcc: u32,
    width: u32,
    height: u32,
    objects_used: u32,
    objects: [Object; 4],
    layers_used: u32,
    layers: [Layer; 4],
}
#[repr(C)]
struct VaapiDevice {
    display: *mut c_void,
    quirks: u32,
}
#[repr(C)]
struct VaapiFrames {
    attributes: *mut SurfaceAttrib,
    attributes_used: i32,
    surfaces: *mut u32,
    surfaces_used: i32,
}
#[link(name = "va")]
unsafe extern "C" {
    fn vaExportSurfaceHandle(display: *mut c_void, surface: u32, memory: u32, flags: u32, descriptor: *mut c_void) -> i32;
    #[cfg(test)]
    fn vaSyncSurface(display: *mut c_void, surface: u32) -> i32;
}

/// One encoder surface as the renderer sees it: one dma-buf holding the luma rows, then the
/// interleaved chroma rows, both `pitch` bytes apart.
pub struct Layout {
    pub fd: OwnedFd,
    pub size: u64,
    pub pitch: u32,
    pub chroma_offset: u32,
}

/// A pool of linear NV12 surfaces the encoder takes, made through FFmpeg so it hands them back
/// as ordinary frames.
pub struct Surfaces {
    pub device: ff::BufferRef,
    pub frames: ff::BufferRef,
    // The pool reads these each time it makes a surface.
    _modifier: Box<u64>,
    _list: Box<ModifierList>,
    _attribute: Box<SurfaceAttrib>,
}
unsafe impl Send for Surfaces {}
unsafe impl Sync for Surfaces {}
impl Surfaces {
    pub fn new(device_path: &str, width: u32, height: u32) -> Result<Self> {
        let path = std::ffi::CString::new(device_path)?;
        let mut handle = std::ptr::null_mut();
        ff::check(unsafe { sys::av_hwdevice_ctx_create(&mut handle, sys::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, path.as_ptr(), std::ptr::null_mut(), 0) }, "Open the encoder's graphics card")?;
        let device = ff::BufferRef(handle);
        let mut modifier = Box::new(DRM_FORMAT_MOD_LINEAR);
        let mut list = Box::new(ModifierList { count: 1, modifiers: &mut *modifier });
        let mut attribute = Box::new(SurfaceAttrib {
            kind: VA_SURFACE_ATTRIB_DRM_FORMAT_MODIFIERS,
            flags: VA_SURFACE_ATTRIB_SETTABLE,
            value: GenericValue { kind: VA_GENERIC_VALUE_POINTER, value: &mut *list as *mut ModifierList as *mut c_void },
        });
        let frames = ff::BufferRef(unsafe { sys::av_hwframe_ctx_alloc(device.0) });
        unsafe {
            let f = &mut *((*frames.0).data as *mut sys::AVHWFramesContext);
            f.format = sys::AVPixelFormat::AV_PIX_FMT_VAAPI;
            f.sw_format = sys::AVPixelFormat::AV_PIX_FMT_NV12;
            f.width = width as i32;
            f.height = height as i32;
            let va = &mut *(f.hwctx as *mut VaapiFrames);
            va.attributes = &mut *attribute;
            va.attributes_used = 1;
            ff::check(sys::av_hwframe_ctx_init(frames.0), "Set up linear encoder surfaces")?;
        }
        Ok(Self { device, frames, _modifier: modifier, _list: list, _attribute: attribute })
    }
    fn display(&self) -> *mut c_void {
        unsafe { (*((*((*self.device.0).data as *mut sys::AVHWDeviceContext)).hwctx as *mut VaapiDevice)).display }
    }
    /// A free surface, as a frame for the encoder, and its id.
    pub fn take(&self) -> Result<(ff::Frame, u32)> {
        let frame = ff::Frame::new();
        ff::check(unsafe { sys::av_hwframe_get_buffer(self.frames.0, frame.0, 0) }, "Get an encoder surface")?;
        let surface = unsafe { (*frame.0).data[3] as usize as u32 };
        Ok((frame, surface))
    }
    /// The surface's memory, for drawing into.
    pub fn export(&self, surface: u32) -> Result<Layout> {
        let mut d = PrimeDescriptor::default();
        let status = unsafe { vaExportSurfaceHandle(self.display(), surface, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2, VA_EXPORT_SURFACE_READ_WRITE | VA_EXPORT_SURFACE_COMPOSED_LAYERS, &mut d as *mut PrimeDescriptor as *mut c_void) };
        if status != 0 {
            bail!("The graphics driver couldn't share an encoder surface (VA status {status})");
        }
        // Every descriptor it returned is ours to close.
        let fds: Vec<OwnedFd> = d.objects[..d.objects_used as usize].iter().map(|o| unsafe { OwnedFd::from_raw_fd(o.fd) }).collect();
        let layer = &d.layers[0];
        ensure!(d.objects_used == 1 && d.layers_used == 1 && layer.planes == 2, "Encoder surfaces aren't laid out as one NV12 buffer");
        ensure!(d.objects[0].modifier == DRM_FORMAT_MOD_LINEAR, "The graphics driver didn't make linear encoder surfaces (modifier {:#x})", d.objects[0].modifier);
        ensure!(layer.pitch[0] == layer.pitch[1] && layer.offset[0] == 0 && layer.pitch[0] % 4 == 0 && layer.offset[1] % 4 == 0, "Unexpected encoder surface layout");
        Ok(Layout { fd: fds.into_iter().next().unwrap(), size: d.objects[0].size as u64, pitch: layer.pitch[0], chroma_offset: layer.offset[1] })
    }
    /// Waits until the encoder has finished with what it was given (for tests).
    #[cfg(test)]
    pub fn sync(&self, surface: u32) {
        unsafe { vaSyncSurface(self.display(), surface) };
    }
}

/// A surface with a finished picture, as the renderer hands it back.
pub struct Held(pub ff::Frame);
// Nothing writes the frame after it's handed over; the encoder only reads it.
unsafe impl Sync for Held {}
impl super::renderer::SurfaceSource for Surfaces {
    fn take(&self) -> Result<(u32, super::renderer::SurfaceFrame)> {
        let (frame, surface) = Surfaces::take(self)?;
        Ok((surface, super::renderer::SurfaceFrame(Box::new(Held(frame)))))
    }
    fn export(&self, surface: u32) -> Result<(OwnedFd, u64, u32, u32)> {
        let layout = Surfaces::export(self, surface)?;
        Ok((layout.fd, layout.size, layout.pitch, layout.chroma_offset))
    }
}
/// The PCI vendor and device ids of a render node such as /dev/dri/renderD128.
pub fn node_ids(path: &str) -> Option<(u32, u32)> {
    let node = std::path::Path::new(path).file_name()?;
    let read = |what: &str| {
        let text = std::fs::read_to_string(std::path::Path::new("/sys/class/drm").join(node).join("device").join(what)).ok()?;
        u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
    };
    Some((read("vendor")?, read("device")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Linear surfaces from the driver, written through their dma-buf like the renderer will,
    /// encoded by the hardware encoder and decoded back to the same picture.
    #[test]
    #[ignore = "Needs a VA-API graphics card at /dev/dri/renderD128"]
    fn linear_surfaces_are_shared_written_and_encoded() -> Result<()> {
        let (w, h) = (1920u32, 1080u32);
        let surfaces = Surfaces::new("/dev/dri/renderD128", w, h)?;
        let (frame, surface) = surfaces.take()?;
        let layout = surfaces.export(surface)?;
        println!("pitch {} chroma at {} size {}", layout.pitch, layout.chroma_offset, layout.size);
        // Grey luma with a white square, neutral chroma, written through the shared memory.
        unsafe {
            use std::os::fd::AsRawFd;
            let map = libc::mmap(std::ptr::null_mut(), layout.size as usize, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, layout.fd.as_raw_fd(), 0);
            ensure!(map != libc::MAP_FAILED, "Couldn't map the surface");
            let bytes = std::slice::from_raw_parts_mut(map as *mut u8, layout.size as usize);
            for y in 0..h as usize {
                for x in 0..w as usize {
                    bytes[y * layout.pitch as usize + x] = if (800..1100).contains(&x) && (400..700).contains(&y) { 235 } else { 100 };
                }
            }
            for y in 0..h as usize / 2 {
                bytes[layout.chroma_offset as usize + y * layout.pitch as usize..][..w as usize].fill(128);
            }
            libc::munmap(map, layout.size as usize);
        }
        let (codec, av) = ff::Codec::encoder("h264_vaapi")?;
        unsafe {
            let c = &mut *codec.0;
            (c.width, c.height) = (w as i32, h as i32);
            c.time_base = ff::rational(1, 60);
            c.pix_fmt = sys::AVPixelFormat::AV_PIX_FMT_VAAPI;
            c.hw_frames_ctx = sys::av_buffer_ref(surfaces.frames.0);
            ff::check(sys::avcodec_open2(codec.0, av, std::ptr::null_mut()), "Open h264_vaapi")?;
            (*frame.0).pts = 0;
            ff::check(sys::avcodec_send_frame(codec.0, frame.0), "Encode")?;
            ff::check(sys::avcodec_send_frame(codec.0, std::ptr::null()), "Flush")?;
        }
        surfaces.sync(surface);
        let packet = ff::Packet::new();
        let mut stream = Vec::new();
        while unsafe { sys::avcodec_receive_packet(codec.0, packet.0) } >= 0 {
            stream.extend_from_slice(packet.data());
            unsafe { sys::av_packet_unref(packet.0) };
        }
        ensure!(!stream.is_empty(), "No packet");
        let dir = std::env::temp_dir().join(format!("rosorah-vaapi-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("frame.h264"), &stream)?;
        let out = std::process::Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(dir.join("frame.h264")).args(["-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"]).output()?;
        let gray = out.stdout;
        ensure!(gray.len() == (w * h) as usize, "Decoded {} bytes", gray.len());
        let at = |x: usize, y: usize| gray[y * w as usize + x] as i32;
        // Decoded to full-range grey: video-range 100 is 98, 235 is white.
        let full = |v: i32| (v - 16) * 255 / 219;
        println!("background {} square {}", at(100, 100), at(950, 550));
        assert!((at(100, 100) - full(100)).abs() < 4 && (at(950, 550) - full(235)).abs() < 4, "the encoded picture isn't what was written");
        Ok(())
    }
}
