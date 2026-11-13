//! AAC-ELD decoding through the system's libfdk-aac, loaded at runtime.
//!
//! We don't link against it: fdk-aac is non-free on some distros (Debian,
//! Fedora ship it separately or not at all), so the daemon has to build and run
//! without it. If the library is missing the mic feature reports itself
//! unavailable and everything else keeps working. Only a handful of functions
//! from the stable fdk-aac 2.x C API are used (see `aacdecoder_lib.h`).

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};

/// Sonames to try, most specific first. fdk-aac 2.x keeps soname .so.2; the
/// bare name covers distros that only ship the dev symlink.
const LIBRARY_NAMES: &[&CStr] = &[c"libfdk-aac.so.2", c"libfdk-aac.so"];

/// `TRANSPORT_TYPE::TT_MP4_RAW`: access units handed over one at a time with
/// no transport framing, configured out of band with the ASC.
const TT_MP4_RAW: c_int = 0;
const AAC_DEC_OK: c_int = 0;
/// Output buffer for one decoded frame, in samples. ELD frames are 480/512
/// samples per channel; this leaves room for stereo plus slack.
const DECODE_BUF_SAMPLES: usize = 4096;

/// The leading fields of fdk-aac's `CStreamInfo`. Only these three are read,
/// and they have been first in the struct since fdk-aac 0.1.
#[repr(C)]
struct StreamInfoHead {
    sample_rate: c_int,
    frame_size: c_int,
    num_channels: c_int,
}

type Handle = *mut c_void;
type OpenFn = unsafe extern "C" fn(transport: c_int, layers: c_uint) -> Handle;
type ConfigRawFn = unsafe extern "C" fn(Handle, *mut *mut u8, *const c_uint) -> c_int;
type FillFn = unsafe extern "C" fn(Handle, *mut *mut u8, *const c_uint, *mut c_uint) -> c_int;
type DecodeFrameFn = unsafe extern "C" fn(Handle, *mut i16, c_int, c_uint) -> c_int;
type GetStreamInfoFn = unsafe extern "C" fn(Handle) -> *const StreamInfoHead;
type CloseFn = unsafe extern "C" fn(Handle);

/// The resolved library: just its function pointers, so it's cheap to copy
/// into each decoder. Never unloaded: dlclose buys nothing for a daemon that
/// may reopen it on the next connect.
#[derive(Clone, Copy)]
pub struct Library {
    open: OpenFn,
    config_raw: ConfigRawFn,
    fill: FillFn,
    decode_frame: DecodeFrameFn,
    get_stream_info: GetStreamInfoFn,
    close: CloseFn,
}

fn dlerror() -> String {
    // SAFETY: dlerror returns a thread-local, NUL-terminated string or null.
    let msg = unsafe { libc::dlerror() };
    if msg.is_null() {
        "unknown error".into()
    } else {
        unsafe { CStr::from_ptr(msg) }
            .to_string_lossy()
            .into_owned()
    }
}

/// dlopen libfdk-aac by soname. The error says what to install.
fn open_library() -> Result<*mut c_void, String> {
    for name in LIBRARY_NAMES {
        // SAFETY: plain dlopen of a shared library by soname.
        let lib = unsafe {
            libc::dlopen(
                name.as_ptr().cast::<c_char>(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        if !lib.is_null() {
            return Ok(lib);
        }
    }
    Err(format!(
        "libfdk-aac not found ({}); install it to use the AirPods microphone (Arch: libfdk-aac, Debian: libfdk-aac2 from non-free)",
        dlerror()
    ))
}

/// Look up one symbol and cast it to its function pointer type.
///
/// SAFETY: the caller names a symbol whose C signature matches `F`.
unsafe fn symbol<F: Copy>(lib: *mut c_void, name: &CStr) -> Result<F, String> {
    let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if ptr.is_null() {
        return Err(format!(
            "libfdk-aac has no {}: {}",
            name.to_string_lossy(),
            dlerror()
        ));
    }
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&ptr) })
}

impl Library {
    /// Find and load libfdk-aac. The error says what to install.
    pub fn load() -> Result<Self, String> {
        let lib = open_library()?;
        // SAFETY: every signature below is copied from aacdecoder_lib.h (fdk-aac 2.x).
        unsafe {
            Ok(Self {
                open: symbol(lib, c"aacDecoder_Open")?,
                config_raw: symbol(lib, c"aacDecoder_ConfigRaw")?,
                fill: symbol(lib, c"aacDecoder_Fill")?,
                decode_frame: symbol(lib, c"aacDecoder_DecodeFrame")?,
                get_stream_info: symbol(lib, c"aacDecoder_GetStreamInfo")?,
                close: symbol(lib, c"aacDecoder_Close")?,
            })
        }
    }

    /// Open a decoder for raw access units described by `asc`.
    pub fn decoder(&self, asc: &[u8]) -> Result<Decoder, String> {
        // SAFETY: open takes plain integers; a null handle means failure.
        let handle = unsafe { (self.open)(TT_MP4_RAW, 1) };
        if handle.is_null() {
            return Err("aacDecoder_Open failed".into());
        }
        let decoder = Decoder {
            lib: *self,
            handle,
            pcm: vec![0; DECODE_BUF_SAMPLES],
        };
        let mut conf = asc.to_vec();
        let mut conf_ptr = conf.as_mut_ptr();
        let conf_len = conf.len() as c_uint;
        // SAFETY: one config buffer, valid for the duration of the call.
        let err = unsafe { (self.config_raw)(handle, &raw mut conf_ptr, &raw const conf_len) };
        if err != AAC_DEC_OK {
            return Err(format!(
                "decoder rejected the AAC-ELD config (fdk error 0x{err:04X})"
            ));
        }
        Ok(decoder)
    }
}

/// One open AAC decoder. Closed on drop.
pub struct Decoder {
    lib: Library,
    handle: Handle,
    pcm: Vec<i16>,
}

// SAFETY: an fdk decoder instance has no thread affinity; it is only ever
// used by the one task that owns it.
unsafe impl Send for Decoder {}

impl Decoder {
    /// Decode one access unit to mono 16-bit PCM. If the stream turns out to
    /// have more than one channel, the first is kept, since the source is mono.
    pub fn decode(&mut self, au: &[u8]) -> Result<&[i16], String> {
        let mut input = au.to_vec();
        let mut input_ptr = input.as_mut_ptr();
        let input_len = input.len() as c_uint;
        let mut bytes_valid = input_len;
        // SAFETY: buffers outlive the calls; sizes are what we allocated.
        unsafe {
            let err = (self.lib.fill)(
                self.handle,
                &raw mut input_ptr,
                &raw const input_len,
                &raw mut bytes_valid,
            );
            if err != AAC_DEC_OK {
                return Err(format!("fill failed (fdk error 0x{err:04X})"));
            }
            let err = (self.lib.decode_frame)(
                self.handle,
                self.pcm.as_mut_ptr(),
                self.pcm.len() as c_int,
                0,
            );
            if err != AAC_DEC_OK {
                return Err(format!("decode failed (fdk error 0x{err:04X})"));
            }
            let info = (self.lib.get_stream_info)(self.handle);
            if info.is_null() {
                return Err("decoder returned no stream info".into());
            }
            let frame = (*info).frame_size.max(0) as usize;
            let channels = (*info).num_channels.max(1) as usize;
            let total = (frame * channels).min(self.pcm.len());
            if channels > 1 {
                // Keep channel 0 of the interleaved frame, packed at the front.
                for i in 0..frame.min(total / channels) {
                    self.pcm[i] = self.pcm[i * channels];
                }
            }
            Ok(&self.pcm[..frame.min(total)])
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: handle came from aacDecoder_Open and is closed exactly once.
        unsafe { (self.lib.close)(self.handle) }
    }
}
