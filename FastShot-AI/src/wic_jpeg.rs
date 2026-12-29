//! Fast Windows Imaging Component (WIC) JPEG encoder.
//! Uses `GUID_WICPixelFormat24bppBGR` directly (no R/B channel swap) and built-in Windows SIMD codecs.
use std::ffi::c_void;
use windows::core::{w, Interface, Result, HRESULT};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
    IWICBitmapEncoder, IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, IStream, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    STREAM_SEEK_SET,
};

#[repr(C)]
struct RawPropBag2 {
    dw_type: u32,
    vt: u16,
    cf_type: u16,
    dw_hint: u32,
    pstr_name: *mut u16,
    clsid: windows::core::GUID,
}

#[repr(C)]
struct RawVariant {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    flt_val: f32,
    pad: [u8; 12],
}

unsafe fn set_jpeg_quality(this: *mut c_void, quality: u8) {
    // IPropertyBag2 vtable: 0=QI, 1=AddRef, 2=Release, 3=Read, 4=Write
    type WriteFn = unsafe extern "system" fn(
        this: *mut c_void,
        c_properties: u32,
        p_prop_bag: *const RawPropBag2,
        p_var_value: *const RawVariant,
    ) -> HRESULT;
    if this.is_null() {
        return;
    }
    let vtbl = *(this as *const *const usize);
    let write_fn: WriteFn = std::mem::transmute(*vtbl.add(4));
    let name = w!("ImageQuality");
    let pb = RawPropBag2 {
        dw_type: 1, // PROPBAG2_TYPE_DATA
        vt: 4,      // VT_R4
        cf_type: 0,
        dw_hint: 0,
        pstr_name: name.as_ptr() as *mut u16,
        clsid: windows::core::GUID::zeroed(),
    };
    let var = RawVariant {
        vt: 4, // VT_R4
        w_reserved1: 0,
        w_reserved2: 0,
        w_reserved3: 0,
        flt_val: (quality.clamp(1, 100) as f32) / 100.0,
        pad: [0; 12],
    };
    let _ = write_fn(this, 1, &pb, &var);
}

/// Encode tightly-packed 24-bit BGR pixels into JPEG bytes using WIC.
pub fn encode_bgr24_jpeg(bgr: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream: IStream = CreateStreamOnHGlobal(Default::default(), true)?;

        let encoder: IWICBitmapEncoder =
            factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;

        let mut frame = None;
        let mut props = None;
        encoder.CreateNewFrame(&mut frame, &mut props)?;
        let frame = frame.ok_or_else(windows::core::Error::empty)?;

        if let Some(bag) = props {
            set_jpeg_quality(bag.as_raw(), quality);
        }

        frame.Initialize(None)?;
        frame.SetSize(width, height)?;
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt)?;

        let stride = width * 3;
        frame.WritePixels(height, stride, bgr)?;
        frame.Commit()?;
        encoder.Commit()?;

        let mut pos = 0u64;
        stream.Seek(0, STREAM_SEEK_SET, Some(&mut pos))?;
        let mut stat = windows::Win32::System::Com::STATSTG::default();
        stream.Stat(&mut stat, windows::Win32::System::Com::STATFLAG_NONAME)?;
        let size = stat.cbSize as usize;
        let mut out = vec![0u8; size];
        let mut read = 0u32;
        stream
            .Read(out.as_mut_ptr().cast::<c_void>(), size as u32, Some(&mut read))
            .ok()?;
        out.truncate(read as usize);
        Ok(out)
    }
}
