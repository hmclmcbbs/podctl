//! `RNNoise` speech denoising, loaded at runtime.
//!
//! `RNNoise` works on mono 48 kHz frames of 480 samples, which is exactly one
//! AAC-ELD access unit here, so no resampling is needed. If the library is
//! missing the microphone keeps working without denoising.

use std::ffi::{CStr, c_float, c_int, c_void};

type CreateFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type DestroyFn = unsafe extern "C" fn(*mut c_void);
type ProcessFn = unsafe extern "C" fn(*mut c_void, *mut c_float, *const c_float) -> c_int;

const FRAME: usize = 480;

pub struct Denoiser {
    lib: *mut c_void,
    state: *mut c_void,
    process: ProcessFn,
    destroy: DestroyFn,
}

// The state is only touched from the supervisor task.
unsafe impl Send for Denoiser {}

fn symbol(lib: *mut c_void, name: &CStr) -> Result<*mut c_void, String> {
    // SAFETY: dlsym on a handle from dlopen.
    let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if p.is_null() {
        Err(format!("librnnoise has no {}", name.to_string_lossy()))
    } else {
        Ok(p)
    }
}

impl Denoiser {
    pub fn load() -> Result<Self, String> {
        let name = c"librnnoise.so.0";
        // SAFETY: plain dlopen by soname.
        let lib = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return Err(
                "librnnoise not found (install rnnoise / noise-suppression-for-voice)".into(),
            );
        }
        let create: CreateFn = unsafe { std::mem::transmute(symbol(lib, c"rnnoise_create")?) };
        let process: ProcessFn =
            unsafe { std::mem::transmute(symbol(lib, c"rnnoise_process_frame")?) };
        let destroy: DestroyFn = unsafe { std::mem::transmute(symbol(lib, c"rnnoise_destroy")?) };
        // SAFETY: NULL selects the default model.
        let state = unsafe { create(std::ptr::null_mut()) };
        if state.is_null() {
            unsafe { libc::dlclose(lib) };
            return Err("rnnoise_create failed".into());
        }
        Ok(Self {
            lib,
            state,
            process,
            destroy,
        })
    }

    /// Denoise `pcm` in 480-sample frames, zero-padding the tail.
    pub fn process(&mut self, pcm: &[i16]) -> Vec<i16> {
        let mut out = Vec::with_capacity(pcm.len());
        let mut i = 0;
        let mut input = [0f32; FRAME];
        let mut output = [0f32; FRAME];
        while i < pcm.len() {
            let n = (pcm.len() - i).min(FRAME);
            for (k, slot) in input.iter_mut().enumerate().take(n) {
                *slot = f32::from(pcm[i + k]) / 32768.0;
            }
            for slot in input.iter_mut().skip(n) {
                *slot = 0.0;
            }
            // SAFETY: state from rnnoise_create; buffers are FRAME long.
            unsafe { (self.process)(self.state, output.as_mut_ptr(), input.as_ptr()) };
            for &sample in output.iter().take(n) {
                out.push((sample.clamp(-1.0, 1.0) * 32767.0) as i16);
            }
            i += n;
        }
        out
    }
}

impl Drop for Denoiser {
    fn drop(&mut self) {
        // SAFETY: state from rnnoise_create, freed once.
        unsafe {
            (self.destroy)(self.state);
            libc::dlclose(self.lib);
        }
    }
}
