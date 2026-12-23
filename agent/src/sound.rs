//! The sound the remote computer plays, captured as 48 kHz stereo frames to send to the viewer.
use crate::Res;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::*;

/// Samples (both channels) in one 20 ms frame at 48 kHz.
const FRAME_SAMPLES: usize = 1920;

/// Dropping this stops the capture and waits for its thread.
pub struct Sound {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Starts capturing what the default speakers play. `out` gets 3840-byte frames (no kind byte), one per 20 ms.
pub fn start(out: impl Fn(Vec<u8>) + Send + 'static) -> Res<Sound> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel();
    let flag = stop.clone();
    let thread = std::thread::spawn(move || run(&flag, &out, ready_tx));
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(Sound { stop, thread: Some(thread) }),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err("the sound thread stopped".into()),
    }
}

impl Sound {
    pub fn start(out: impl Fn(Vec<u8>) + Send + 'static) -> Res<Sound> {
        start(out)
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// How the device lays out its samples.
#[derive(Clone, Copy)]
struct Layout {
    channels: usize,
    rate: u32,
    float: bool,
}

/// One open loopback capture on the default speakers.
struct Capture {
    client: IAudioClient,
    reader: IAudioCaptureClient,
    layout: Layout,
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: plain COM call on a live client.
        let _ = unsafe { self.client.Stop() };
    }
}

fn open() -> Res<Capture> {
    // SAFETY: plain COM calls; the mix format is only read before it is freed.
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let fmt = client.GetMixFormat()?;
        let layout = layout_of(fmt);
        // 200 ms buffer, 100 ns units.
        let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 2_000_000, 0, fmt, None);
        CoTaskMemFree(Some(fmt as *const _));
        init?;
        let layout = layout?;
        let reader: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok(Capture { client, reader, layout })
    }
}

/// Reads the mix format: float32 or 16-bit whole numbers, plain or in the "extensible" wrapper.
///
/// # Safety
/// `fmt` must point to a valid WAVEFORMATEX (with its extension when the tag says so).
unsafe fn layout_of(fmt: *const WAVEFORMATEX) -> Res<Layout> {
    // SAFETY: the caller guarantees the pointer; packed fields are copied out unaligned.
    let (tag, channels, rate, bits) = unsafe {
        let f = std::ptr::read_unaligned(fmt);
        (f.wFormatTag, f.nChannels as usize, f.nSamplesPerSec, f.wBitsPerSample)
    };
    let float = if u32::from(tag) == WAVE_FORMAT_EXTENSIBLE {
        // SAFETY: an extensible tag means the longer struct follows.
        let sub = unsafe { std::ptr::read_unaligned(&raw const (*(fmt as *const WAVEFORMATEXTENSIBLE)).SubFormat) };
        sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    } else {
        u32::from(tag) == WAVE_FORMAT_IEEE_FLOAT
    };
    if channels == 0 || rate == 0 || !((float && bits == 32) || (!float && bits == 16)) {
        return Err("this sound format is not supported".into());
    }
    Ok(Layout { channels, rate, float })
}

/// Reads whatever packets are waiting and returns them as samples in the order they came.
fn read(cap: &Capture, pending: &mut Vec<i16>, got: &mut bool) -> Res<()> {
    let l = cap.layout;
    // SAFETY: plain COM calls; the buffer is only read between GetBuffer and ReleaseBuffer, for `frames` blocks.
    unsafe {
        while cap.reader.GetNextPacketSize()? > 0 {
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
            cap.reader.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let n = frames as usize * l.channels;
            let samples: Vec<f32> = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                vec![0.0; n]
            } else if l.float {
                std::slice::from_raw_parts(data as *const u8, n * 4)
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes(*b))
                    .collect()
            } else {
                std::slice::from_raw_parts(data as *const u8, n * 2)
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b) as f32 / 32768.0)
                    .collect()
            };
            cap.reader.ReleaseBuffer(frames)?;
            pending.extend(convert(&samples, l.channels, l.rate));
            *got = true;
        }
    }
    Ok(())
}

/// Turns interleaved float samples into signed 16-bit stereo at 48 kHz.
/// Mono is copied to both sides and extra channels beyond the first two are dropped.
/// shortcut: each packet is resampled on its own, so the seams can click faintly; fine for support work.
fn convert(input: &[f32], channels: usize, rate: u32) -> Vec<i16> {
    let n = input.len() / channels.max(1);
    let out_n = (n as u64 * 48000 / u64::from(rate.max(1))) as usize;
    let at = |frame: usize, side: usize| input[frame * channels + side.min(channels - 1)];
    let mut out = Vec::with_capacity(out_n * 2);
    for i in 0..out_n {
        let pos = i as f64 * f64::from(rate) / 48000.0;
        let (a, frac) = ((pos as usize).min(n - 1), (pos.fract()) as f32);
        let b = (a + 1).min(n - 1);
        for side in 0..2 {
            let v = at(a, side) * (1.0 - frac) + at(b, side) * frac;
            out.push((v * 32767.0).round().clamp(-32767.0, 32767.0) as i16);
        }
    }
    out
}

fn frame_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// The capture thread: reads packets every 10 ms, keeps the output steady with silence, and reopens a lost device.
fn run(stop: &AtomicBool, out: &dyn Fn(Vec<u8>), ready: mpsc::Sender<Result<(), String>>) {
    // SAFETY: balanced with CoUninitialize below on this same thread.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if com.is_err() {
        let _ = ready.send(Err(format!("could not start audio: {com:?}")));
        return;
    }
    let mut cap = match open() {
        Ok(c) => Some(c),
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let mut pending: Vec<i16> = Vec::new();
    let (mut last_packet, mut last_emit, mut last_try) = (Instant::now(), Instant::now(), Instant::now());
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        let mut got = false;
        match &cap {
            Some(c) => {
                if read(c, &mut pending, &mut got).is_err() {
                    cap = None; // device removed or changed; try the new default below
                    last_try = Instant::now();
                }
            }
            None if last_try.elapsed() >= Duration::from_secs(1) => {
                cap = open().ok();
                last_try = Instant::now();
            }
            None => {}
        }
        if got {
            last_packet = Instant::now();
        }
        while pending.len() >= FRAME_SAMPLES {
            out(frame_bytes(&pending[..FRAME_SAMPLES]));
            pending.drain(..FRAME_SAMPLES);
            last_emit = Instant::now();
        }
        // Idle speakers deliver nothing, so keep time with zeros (finishing any partial frame first).
        if last_packet.elapsed() >= Duration::from_millis(20) && last_emit.elapsed() >= Duration::from_millis(20) {
            pending.resize(FRAME_SAMPLES, 0);
            out(frame_bytes(&pending));
            pending.clear();
            last_emit = Instant::now();
        }
    }
    drop(cap);
    // SAFETY: balances the successful CoInitializeEx above.
    unsafe { CoUninitialize() };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_stereo_48k_becomes_s16() {
        assert_eq!(convert(&[0.5, -0.5, 1.0, -1.0], 2, 48000), vec![16384, -16384, 32767, -32767]);
    }

    #[test]
    fn mono_44k_becomes_stereo_48k() {
        let out = convert(&vec![0.25; 441], 1, 44100);
        assert_eq!(out.len(), 480 * 2);
        assert!(out.chunks(2).all(|p| p[0] == p[1]));
    }

    #[test]
    fn extra_channels_are_dropped() {
        assert_eq!(convert(&[0.5, -0.5, 1.0, 1.0, 1.0, 1.0], 6, 48000), vec![16384, -16384]);
    }
}
