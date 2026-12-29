//! Enumerate H.264 encoders and test negotiation of a 720p NV12 input.
//! This checks activation and media types. It does not prove frame encoding.
use anyhow::Result;
use windows::Win32::{
    Media::MediaFoundation::*,
    System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED},
};

unsafe fn negotiate(activation: &IMFActivate) -> windows::core::Result<()> {
    let transform: IMFTransform = activation.ActivateObject()?;
    let result = (|| {
        if let Ok(attributes) = transform.GetAttributes() {
            let _ = attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
        }
        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        output.SetUINT64(&MF_MT_FRAME_SIZE, (1280u64 << 32) | 720)?;
        output.SetUINT64(&MF_MT_FRAME_RATE, (30u64 << 32) | 1)?;
        output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, 4_000_000)?;
        transform.SetOutputType(0, &output, 0)?;
        let input = MFCreateMediaType()?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        input.SetUINT64(&MF_MT_FRAME_SIZE, (1280u64 << 32) | 720)?;
        input.SetUINT64(&MF_MT_FRAME_RATE, (30u64 << 32) | 1)?;
        input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        transform.SetInputType(0, &input, 0)
    })();
    drop(transform);
    let _ = activation.ShutdownObject();
    result
}

unsafe fn enumerate(label: &str, flags: MFT_ENUM_FLAG) -> windows::core::Result<()> {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut entries: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0;
    MFTEnumEx(
        MFT_CATEGORY_VIDEO_ENCODER,
        flags,
        None,
        Some(&output),
        &mut entries,
        &mut count,
    )?;
    println!("{label}: {count} H.264 encoders");
    for index in 0..count as usize {
        if let Some(activation) = std::ptr::read(entries.add(index)) {
            let mut name = [0u16; 512];
            let name = if activation
                .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, None)
                .is_ok()
            {
                String::from_utf16_lossy(
                    &name[..name.iter().position(|&x| x == 0).unwrap_or(name.len())],
                )
            } else {
                format!("encoder {index}")
            };
            match negotiate(&activation) {
                Ok(()) => println!("  {name} — media types accepted"),
                Err(e) => println!("  {name} — negotiation failed: {e}"),
            }
        }
    }
    CoTaskMemFree(Some(entries.cast()));
    Ok(())
}

fn main() -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            CoUninitialize();
            return Err(e.into());
        }
        let result = (|| -> windows::core::Result<()> {
            enumerate("Hardware", MFT_ENUM_FLAG_HARDWARE)?;
            enumerate("Software", MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT)
        })();
        let _ = MFShutdown();
        CoUninitialize();
        result?;
    }
    Ok(())
}
