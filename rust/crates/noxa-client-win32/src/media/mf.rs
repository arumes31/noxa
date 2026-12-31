//! Media Foundation basics. Its functions are looked up at run time: Windows N
//! editions have no such DLLs, and a normal import would stop noXa from starting.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaSource, IMFMediaType,
    IMFSample, IMFSourceReader, MF_MT_FRAME_SIZE, MF_VERSION, MFSTARTUP_FULL, MFT_ENUM_FLAG,
    MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{Error, GUID, HRESULT, Interface, PCSTR, PCWSTR, PWSTR, Result, w};

#[allow(unsafe_code)]
fn load(dll: PCWSTR, name: PCSTR) -> usize {
    // SAFETY: both names are constant, NUL-terminated strings; the module is
    // never unloaded, so the address stays valid.
    unsafe {
        LoadLibraryExW(dll, None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .ok()
            .and_then(|module| GetProcAddress(module, name))
            .map_or(0, |f| f as usize)
    }
}

macro_rules! imports {
    ($($dll:literal $name:ident($($arg:ident: $ty:ty),*);)*) => {$(
        #[allow(non_snake_case, unsafe_code)]
        unsafe fn $name($($arg: $ty),*) -> Result<()> {
            static ADDRESS: OnceLock<usize> = OnceLock::new();
            let address = *ADDRESS.get_or_init(|| {
                load(w!($dll), PCSTR(concat!(stringify!($name), "\0").as_ptr()))
            });
            if address == 0 {
                return Err(E_NOTIMPL.into());
            }
            // SAFETY: the declared parameters are those of the documented function.
            unsafe {
                std::mem::transmute::<usize, unsafe extern "system" fn($($ty),*) -> HRESULT>(
                    address,
                )($($arg),*)
                .ok()
            }
        }
    )*};
}

type Out<T> = *mut Option<T>;
type List = *mut *mut Option<IMFActivate>;

imports! {
    "mfplat.dll" MFStartup(version: u32, flags: u32);
    "mfplat.dll" MFCreateAttributes(out: Out<IMFAttributes>, size: u32);
    "mfplat.dll" MFCreateMediaType(out: Out<IMFMediaType>);
    "mfplat.dll" MFCreateSample(out: Out<IMFSample>);
    "mfplat.dll" MFCreateMemoryBuffer(size: u32, out: Out<IMFMediaBuffer>);
    "mfplat.dll" MFCreateDXGIDeviceManager(token: *mut u32, out: Out<IMFDXGIDeviceManager>);
    "mfplat.dll" MFTEnumEx(category: GUID, flags: u32, input: *const MFT_REGISTER_TYPE_INFO,
        output: *const MFT_REGISTER_TYPE_INFO, list: List, count: *mut u32);
    "mf.dll" MFEnumDeviceSources(attributes: *mut c_void, list: List, count: *mut u32);
    "mf.dll" MFCreateDeviceSource(attributes: *mut c_void, out: Out<IMFMediaSource>);
    "mfreadwrite.dll" MFCreateSourceReaderFromMediaSource(source: *mut c_void,
        attributes: *mut c_void, out: Out<IMFSourceReader>);
}

fn created<T>(out: Option<T>) -> Result<T> {
    out.ok_or_else(|| Error::from_hresult(E_FAIL))
}

#[allow(unsafe_code)]
pub(super) fn startup() -> Result<()> {
    static STARTED: OnceLock<Result<()>> = OnceLock::new();
    super::ensure_mta();
    // SAFETY: no preconditions; never shut down, like the original.
    let started = STARTED.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) });
    started.clone()
}

#[allow(unsafe_code)]
pub(super) fn attributes() -> Result<IMFAttributes> {
    let mut out = None;
    // SAFETY: `out` is a valid place for the new object.
    unsafe { MFCreateAttributes(&mut out, 4)? };
    created(out)
}

#[allow(unsafe_code)]
pub(super) fn media_type() -> Result<IMFMediaType> {
    let mut out = None;
    // SAFETY: `out` is a valid place for the new object.
    unsafe { MFCreateMediaType(&mut out)? };
    created(out)
}

#[allow(unsafe_code)]
pub(super) fn device_manager() -> Result<(IMFDXGIDeviceManager, u32)> {
    let (mut token, mut out) = (0, None);
    // SAFETY: both are valid places for the results.
    unsafe { MFCreateDXGIDeviceManager(&mut token, &mut out)? };
    Ok((created(out)?, token))
}

#[cfg(test)]
thread_local! {
    /// How many samples this thread has made.
    pub(super) static SAMPLES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A sample with one empty buffer of `size` bytes.
#[allow(unsafe_code)]
pub(super) fn empty_sample(size: u32) -> Result<IMFSample> {
    #[cfg(test)]
    SAMPLES.set(SAMPLES.get() + 1);
    let (mut buffer, mut sample) = (None, None);
    // SAFETY: both are valid places for the new objects.
    unsafe {
        MFCreateMemoryBuffer(size, &mut buffer)?;
        MFCreateSample(&mut sample)?;
        let sample = created(sample)?;
        sample.AddBuffer(&created(buffer)?)?;
        Ok(sample)
    }
}

/// A sample holding a copy of `data`.
#[allow(unsafe_code)]
pub(super) fn sample(data: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
    let size = u32::try_from(data.len()).map_err(|_| Error::from_hresult(E_FAIL))?;
    let sample = empty_sample(size)?;
    // SAFETY: the buffer was created with room for `size` bytes and is
    // unlocked after the copy.
    unsafe {
        let buffer = sample.GetBufferByIndex(0)?;
        let mut start = std::ptr::null_mut();
        buffer.Lock(&mut start, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), start, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(size)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration)?;
    }
    Ok(sample)
}

/// Calls `read` with the bytes of a sample.
#[allow(unsafe_code)]
pub(super) fn with_bytes<T>(sample: &IMFSample, read: impl FnOnce(&[u8]) -> T) -> Result<T> {
    // SAFETY: a locked buffer has `length` readable bytes until it is unlocked,
    // which happens after `read`.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut start, mut length) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut start, None, Some(&mut length))?;
        let bytes = if start.is_null() {
            &[][..]
        } else {
            std::slice::from_raw_parts(start, length as usize)
        };
        let out = read(bytes);
        buffer.Unlock()?;
        Ok(out)
    }
}

/// The transforms of `category` that turn `input` into `output`, best first.
pub(super) fn transforms(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input: Option<MFT_REGISTER_TYPE_INFO>,
    output: Option<MFT_REGISTER_TYPE_INFO>,
) -> Vec<IMFActivate> {
    let pointer = |info: &Option<MFT_REGISTER_TYPE_INFO>| {
        info.as_ref().map_or(std::ptr::null(), std::ptr::from_ref)
    };
    // SAFETY: the type pointers are null or valid during the call.
    #[allow(unsafe_code)]
    list(|list, count| unsafe {
        MFTEnumEx(
            category,
            flags.0 as u32,
            pointer(&input),
            pointer(&output),
            list,
            count,
        )
    })
}

pub(super) fn device_sources(attributes: &IMFAttributes) -> Vec<IMFActivate> {
    // SAFETY: `attributes` is alive during the call.
    #[allow(unsafe_code)]
    list(|list, count| unsafe { MFEnumDeviceSources(attributes.as_raw(), list, count) })
}

#[allow(unsafe_code)]
fn list(enumerate: impl FnOnce(List, *mut u32) -> Result<()>) -> Vec<IMFActivate> {
    let (mut start, mut count) = (std::ptr::null_mut(), 0);
    if enumerate(&mut start, &mut count).is_err() || start.is_null() {
        return Vec::new();
    }
    // SAFETY: on success Windows returns `count` owned references in memory
    // that the caller frees; each one is moved out once.
    unsafe {
        let items = (0..count as usize).filter_map(|i| start.add(i).read());
        let items = items.collect();
        CoTaskMemFree(Some(start.cast::<c_void>().cast_const()));
        items
    }
}

#[allow(unsafe_code)]
pub(super) fn device_source(attributes: &IMFAttributes) -> Result<IMFMediaSource> {
    let mut out = None;
    // SAFETY: `attributes` is alive and `out` is a valid place.
    unsafe { MFCreateDeviceSource(attributes.as_raw(), &mut out)? };
    created(out)
}

#[allow(unsafe_code)]
pub(super) fn source_reader(
    source: &IMFMediaSource,
    attributes: &IMFAttributes,
) -> Result<IMFSourceReader> {
    let mut out = None;
    // SAFETY: both objects are alive and `out` is a valid place.
    unsafe {
        MFCreateSourceReaderFromMediaSource(source.as_raw(), attributes.as_raw(), &mut out)?;
    }
    created(out)
}

/// A string attribute, or "".
#[allow(unsafe_code)]
pub(super) fn string(attributes: &IMFAttributes, key: &GUID) -> String {
    let (mut text, mut length) = (PWSTR::null(), 0);
    // SAFETY: on success `text` is a NUL-terminated string the caller frees.
    unsafe {
        if attributes
            .GetAllocatedString(key, &mut text, &mut length)
            .is_err()
            || text.is_null()
        {
            return String::new();
        }
        let out = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0.cast::<c_void>().cast_const()));
        out
    }
}

/// A binary attribute, or nothing.
#[allow(unsafe_code)]
pub(super) fn blob(attributes: &IMFAttributes, key: &GUID) -> Vec<u8> {
    // SAFETY: the buffer has the size Windows reported.
    unsafe {
        let mut out = vec![0; attributes.GetBlobSize(key).unwrap_or(0) as usize];
        if out.is_empty() || attributes.GetBlob(key, &mut out, None).is_err() {
            return Vec::new();
        }
        out
    }
}

pub(super) const fn pair(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

/// The frame size of a media type; (0, 0) when it has none.
#[allow(unsafe_code)]
pub(super) fn frame_size(media: &IMFMediaType) -> (u32, u32) {
    // SAFETY: plain attribute read.
    let size = unsafe { media.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    ((size >> 32) as u32, size as u32)
}
