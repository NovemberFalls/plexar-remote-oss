//! H.264 through the encoder built into Windows, set up so that each picture comes out as soon as it goes in.
use crate::Res;
use std::mem::ManuallyDrop;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

const MICROSOFT_H264_ENCODER: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);

pub struct Encoder {
    transform: IMFTransform,
    settings: ICodecAPI,
    time: i64,
    fps: u32,
}

impl Encoder {
    /// The calling thread must have started COM and Media Foundation.
    pub fn new((w, h): (u32, u32), fps: u32, bitrate: u32) -> Res<Self> {
        // SAFETY: plain COM calls.
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&MICROSOFT_H264_ENCODER, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("this Windows has no video encoder (is the Media Feature Pack missing?): {e}"))?;
            let settings: ICodecAPI = transform.cast()?;
            let set = |key: &GUID, v: VARIANT| settings.SetValue(key, &v);
            set(&CODECAPI_AVEncCommonRateControlMode, (eAVEncCommonRateControlMode_CBR.0 as u32).into())?;
            set(&CODECAPI_AVEncCommonMeanBitRate, bitrate.into())?;
            set(&CODECAPI_AVLowLatencyMode, true.into())?;
            // Key pictures are large, so they are only made on request.
            set(&CODECAPI_AVEncMPVGOPSize, (fps * 3600).into())?;

            let kind = |format: &GUID| -> Res<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, format)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, u64::from(w) << 32 | u64::from(h))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, u64::from(fps) << 32 | 1)?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                Ok(t)
            };
            let out = kind(&MFVideoFormat_H264)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
            transform.SetOutputType(0, &out, 0)?;
            transform.SetInputType(0, &kind(&MFVideoFormat_NV12)?, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            Ok(Self { transform, settings, time: 0, fps })
        }
    }

    /// Takes effect from the next picture, without a key picture.
    pub fn set_bitrate(&mut self, bitrate: u32) -> Res<()> {
        // SAFETY: plain COM call.
        unsafe { self.settings.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bitrate.into())? };
        Ok(())
    }

    /// Returns the encoded picture and whether it can be shown without any earlier one.
    pub fn encode(&mut self, nv12: &[u8], key: bool) -> Res<(Vec<u8>, bool)> {
        // SAFETY: plain COM calls; the buffer is locked only while it is filled.
        unsafe {
            if key {
                self.settings.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into())?;
            }
            let buffer = MFCreateMemoryBuffer(nv12.len() as u32)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), to, nv12.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(nv12.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            let step = 10_000_000 / i64::from(self.fps);
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(step)?;
            self.time += step;
            self.transform.ProcessInput(0, &sample, 0)?;

            let (mut data, mut is_key) = (Vec::new(), false);
            while let Some((part, k)) = self.output()? {
                data.extend(part);
                is_key |= k;
            }
            Ok((data, is_key))
        }
    }

    fn output(&self) -> Res<Option<(Vec<u8>, bool)>> {
        // SAFETY: plain COM calls. ProcessOutput does not take ownership, so our extra reference is dropped here.
        unsafe {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(self.transform.GetOutputStreamInfo(0)?.cbSize)?)?;
            let mut out =
                [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(Some(sample.clone())), ..Default::default() }];
            let result = self.transform.ProcessOutput(0, &mut out, &mut 0);
            ManuallyDrop::drop(&mut out[0].pSample);
            ManuallyDrop::drop(&mut out[0].pEvents);
            match result {
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                r => r?,
            }
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut from, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut from, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(from, len as usize).to_vec();
            buffer.Unlock()?;
            Ok(Some((data, sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 1)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const NOISE: u8 = 3;
    const F1: f32 = 0.05;
    const F2: f32 = 0.21;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    #[test]
    #[ignore = "needs the Windows H.264 encoder"]
    fn a_lower_bitrate_makes_smaller_pictures() {
        // SAFETY: this thread's own setup.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
        }
        let (w, h) = (1280usize, 720usize);
        let mut e = Encoder::new((w as u32, h as u32), 60, 8_000_000).unwrap();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut picture = vec![128u8; w * h * 3 / 2];
        let mut run = |e: &mut Encoder, n: usize, first: bool| {
            let (mut last, mut keys) = (0, 0);
            for i in 0..n {
                // A moving texture with a little noise on it: pure noise is too hard for the encoder to shrink.
                for (j, b) in picture[..w * h].iter_mut().enumerate() {
                    let (x, y, t) = ((j % w) as f32, (j / w) as f32, i as f32);
                    let v = 60.0 * (x * F1 + t * 0.3).sin() * (y * 0.07 - t * 0.2).cos()
                        + 40.0 * ((x + y) * F2 + t * 0.7).sin();
                    *b = (128.0 + v) as u8 ^ (next() as u8 & NOISE);
                }
                let (data, key) = e.encode(&picture, first && i == 0).unwrap();
                keys += usize::from(key && !(first && i == 0));
                if i >= n / 2 {
                    last += data.len();
                }
            }
            (last, keys)
        };
        let (before, _) = run(&mut e, 60, true);
        e.set_bitrate(1_000_000).unwrap();
        let (after, keys) = run(&mut e, 60, false);
        assert!(after * 2 < before, "{before} -> {after}");
        assert_eq!(keys, 0, "a key picture after the change");
    }
}
