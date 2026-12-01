//! Native PulseAudio simple API backend (libpulse-simple, dlopen).
//!
//! This uses the maintained PulseAudio simple API, which is natively supported
//! by PipeWire-Pulse. It is not a libpipewire stream API backend and not an
//! ALSA-routed workaround; it is a native PulseAudio client backend compatible
//! with PipeWire's PulseAudio compatibility layer.
//!
//! Runtime-loaded via dlopen so the crate compiles offline without libpulse-dev.
#![allow(dead_code, non_camel_case_types, clippy::upper_case_acronyms)]

use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr;

pub const PA_STREAM_PLAYBACK: c_int = 1;
pub const PA_SAMPLE_S16LE: c_int = 3;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct pa_sample_spec {
    pub format: c_int,
    pub rate: u32,
    pub channels: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct pa_buffer_attr {
    pub maxlength: u32,
    pub tlength: u32,
    pub prebuf: u32,
    pub minreq: u32,
    pub fragsize: u32,
}

pub type pa_simple = c_void;

type PaSimpleNewFn = unsafe extern "C" fn(
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const pa_sample_spec,
    map: *const c_void,
    attr: *const pa_buffer_attr,
    error: *mut c_int,
) -> *mut pa_simple;
type PaSimpleWriteFn = unsafe extern "C" fn(s: *mut pa_simple, data: *const c_void, bytes: usize, error: *mut c_int) -> c_int;
type PaSimpleDrainFn = unsafe extern "C" fn(s: *mut pa_simple, error: *mut c_int) -> c_int;
type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut pa_simple);
type PaStrerrorFn = unsafe extern "C" fn(error: c_int) -> *const c_char;

struct Lib {
    _handle: *mut c_void,
    pa_simple_new: PaSimpleNewFn,
    pa_simple_write: PaSimpleWriteFn,
    pa_simple_drain: PaSimpleDrainFn,
    pa_simple_free: PaSimpleFreeFn,
    pa_strerror: Option<PaStrerrorFn>,
}

unsafe impl Send for Lib {}
unsafe impl Sync for Lib {}

pub struct PulseSimple {
    lib: Lib,
    handle: *mut pa_simple,
    channels: usize,
}

unsafe impl Send for PulseSimple {}

impl PulseSimple {
    pub fn open(rate: u32, channels: u16, app_name: &str, stream_name: &str) -> Result<Self, String> {
        if !matches!(channels, 1 | 2) || !(8_000..=192_000).contains(&rate) {
            return Err("unsupported pulse PCM geometry".into());
        }
        let lib = unsafe { Lib::open()? };
        let app = CString::new(app_name).map_err(|_| "invalid app name")?;
        let stream = CString::new(stream_name).map_err(|_| "invalid stream name")?;
        let ss = pa_sample_spec {
            format: PA_SAMPLE_S16LE,
            rate,
            channels: channels as u8,
        };
        // Bounded buffer: ~100ms target latency, explicit max/tlength.
        let bytes_per_frame = channels as u32 * 2;
        let tlength = (rate / 10).max(480) * bytes_per_frame;
        let attr = pa_buffer_attr {
            maxlength: tlength.saturating_mul(4),
            tlength,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: u32::MAX,
        };
        let mut err: c_int = 0;
        let handle = unsafe {
            (lib.pa_simple_new)(
                ptr::null(),
                app.as_ptr(),
                PA_STREAM_PLAYBACK,
                ptr::null(),
                stream.as_ptr(),
                &ss,
                ptr::null(),
                &attr,
                &mut err,
            )
        };
        if handle.is_null() {
            return Err(format!("pa_simple_new failed: {}", lib.err_str(err)));
        }
        Ok(Self {
            lib,
            handle,
            channels: usize::from(channels),
        })
    }

    pub fn write_i16(&mut self, samples: &[i16]) -> Result<(), String> {
        if samples.len() % self.channels != 0 {
            return Err("partial PCM frame".into());
        }
        if samples.is_empty() {
            return Ok(());
        }
        let mut err: c_int = 0;
        let bytes = samples.len() * 2;
        let rc = unsafe { (self.lib.pa_simple_write)(self.handle, samples.as_ptr() as *const c_void, bytes, &mut err) };
        if rc < 0 {
            return Err(format!("pa_simple_write failed: {}", self.lib.err_str(err)));
        }
        Ok(())
    }

    pub fn drain(&mut self) -> Result<(), String> {
        let mut err: c_int = 0;
        let rc = unsafe { (self.lib.pa_simple_drain)(self.handle, &mut err) };
        if rc < 0 {
            return Err(format!("pa_simple_drain failed: {}", self.lib.err_str(err)));
        }
        Ok(())
    }
}

impl Drop for PulseSimple {
    fn drop(&mut self) {
        unsafe { (self.lib.pa_simple_free)(self.handle) };
    }
}

impl Lib {
    unsafe fn open() -> Result<Self, String> {
        const NAMES: &[&[u8]] = &[b"libpulse-simple.so.0\0", b"libpulse-simple.so\0"];
        let mut handle = ptr::null_mut();
        for name in NAMES {
            handle = unsafe { libc::dlopen(name.as_ptr() as *const c_char, libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return Err("libpulse-simple.so.0 unavailable (PulseAudio/PipeWire-Pulse runtime not found)".into());
        }
        unsafe fn sym<T: Copy>(handle: *mut c_void, name: &[u8]) -> Result<T, String> {
            let p = unsafe { libc::dlsym(handle, name.as_ptr() as *const c_char) };
            if p.is_null() {
                let msg = unsafe { std::ffi::CStr::from_ptr(name.as_ptr() as *const c_char).to_string_lossy() };
                return Err(format!("missing symbol {msg} in libpulse-simple"));
            }
            Ok(unsafe { std::mem::transmute_copy(&p) })
        }
        let result = (|| -> Result<Lib, String> {
            Ok(Lib {
                _handle: handle,
                pa_simple_new: unsafe { sym(handle, b"pa_simple_new\0")? },
                pa_simple_write: unsafe { sym(handle, b"pa_simple_write\0")? },
                pa_simple_drain: unsafe { sym(handle, b"pa_simple_drain\0")? },
                pa_simple_free: unsafe { sym(handle, b"pa_simple_free\0")? },
                pa_strerror: unsafe { sym(handle, b"pa_strerror\0") }.ok(),
            })
        })();
        if result.is_err() {
            unsafe {
                libc::dlclose(handle);
            }
        }
        result
    }

    fn err_str(&self, err: c_int) -> String {
        if let Some(f) = self.pa_strerror {
            unsafe {
                let p = f(err);
                if !p.is_null() {
                    if let Ok(s) = std::ffi::CStr::from_ptr(p).to_str() {
                        return format!("{s} ({err})");
                    }
                }
            }
        }
        format!("error {err}")
    }
}

impl Drop for Lib {
    fn drop(&mut self) {
        unsafe { libc::dlclose(self._handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_geometry_is_rejected_without_touching_audio() {
        for (rate, channels) in [(0, 2), (48_000, 0), (48_000, 257), (u32::MAX, 2)] {
            let err = PulseSimple::open(rate, channels, "catplay-test", "test")
                .err()
                .unwrap();
            assert_eq!(err, "unsupported pulse PCM geometry");
        }
    }
}
