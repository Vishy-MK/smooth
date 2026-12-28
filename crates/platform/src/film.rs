//! Recording a part of the screen into an MP4 file. Windows hands over the pictures on the graphics card, and they stay
//! there until its encoder has made a film of them.
use smooth_core::snap::Area;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

const FPS: u32 = 30;
/// A picture that does not change is written again this often, so that players can jump to any place.
const STILL: Duration = Duration::from_millis(500);
const RATE: u32 = 48_000;
/// Two channels of 16 bits.
const FRAME: u32 = 4;
/// The time of Media Foundation, in 100 ns.
const SECOND: i64 = 10_000_000;

/// Record `area` of a monitor until `stop` says something or its other end is gone. `started` is called with the first
/// picture. Without `sound` the film is silent; a microphone is never listened to.
pub fn record(monitor: isize, area: Area, sound: bool, path: &Path, started: impl FnOnce(), stop: &Receiver<()>) -> Result<()> {
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        let r = run(monitor, area, sound, path, started, stop);
        let _ = MFShutdown();
        if r.is_err() {
            let _ = std::fs::remove_file(path);
        }
        r
    }
}

unsafe fn run(monitor: isize, area: Area, sound: bool, path: &Path, started: impl FnOnce(), stop: &Receiver<()>) -> Result<()> {
    unsafe {
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))?;
        let (device, context) = (device.ok_or(E_FAIL)?, context.ok_or(E_FAIL)?);
        // The encoder uses it from threads of its own.
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);

        let eyes = Eyes::open(&device, monitor)?;
        let last = still(&device, area)?;
        // Some encoders of graphics cards are picky about sizes; the one of Windows is not.
        let mut film = Film::new(&device, area, sound, path, true).or_else(|_| Film::new(&device, area, sound, path, false))?;

        let patience = Instant::now() + Duration::from_secs(3);
        while !eyes.look(&context, area, &last)? {
            if Instant::now() > patience {
                return Err(E_FAIL.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let start = Instant::now();
        started();
        film.picture(&context, &last, Duration::ZERO)?;
        let (mut shown, mut n) = (Duration::ZERO, 0);
        loop {
            n += 1;
            let due = start + Duration::from_secs(1) * n / FPS;
            let end = !matches!(stop.recv_timeout(due.saturating_duration_since(Instant::now())), Err(RecvTimeoutError::Timeout));
            let now = start.elapsed();
            // Whatever goes wrong now, what there is so far should not be lost.
            let new = eyes.look(&context, area, &last);
            let mut done = end || new.is_err();
            if new.unwrap_or(false) || done || now - shown >= STILL {
                done |= film.picture(&context, &last, now).is_err();
                shown = now;
            }
            done |= film.sound(now, n).is_err();
            if done {
                return film.writer.Finalize();
            }
            // After a pause of the computer it does not try to catch up.
            n = n.max((start.elapsed().as_millis() as u32 / 10).saturating_mul(FPS) / 100);
        }
    }
}

/// A texture as large as the film, for the picture that was seen last.
unsafe fn still(device: &ID3D11Device, a: Area) -> Result<ID3D11Texture2D> {
    unsafe {
        let mut t = None;
        let d = D3D11_TEXTURE2D_DESC {
            Width: a.w() as u32,
            Height: a.h() as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            ..Default::default()
        };
        device.CreateTexture2D(&d, None, Some(&mut t))?;
        t.ok_or(E_FAIL.into())
    }
}

/// What a monitor shows, with the pointer.
struct Eyes {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: windows::Graphics::SizeInt32,
}
impl Eyes {
    unsafe fn open(device: &ID3D11Device, monitor: isize) -> Result<Eyes> {
        unsafe {
            let item: GraphicsCaptureItem = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForMonitor(HMONITOR(monitor as _))?;
            let d: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
            let session = pool.CreateCaptureSession(&item)?;
            // The red dot in the pill says that it is recording; the yellow frame of Windows would only be in the way.
            let _ = session.SetIsBorderRequired(false);
            session.StartCapture()?;
            Ok(Eyes { pool, session, size })
        }
    }
    /// Take the newest picture, if there is one. An error once the screen has another size.
    unsafe fn look(&self, context: &ID3D11DeviceContext, a: Area, to: &ID3D11Texture2D) -> Result<bool> {
        unsafe {
            let mut newest = None;
            while let Ok(f) = self.pool.TryGetNextFrame() {
                newest = Some(f);
            }
            let Some(f) = newest else { return Ok(false) };
            if f.ContentSize()? != self.size {
                return Err(E_CHANGED_STATE.into());
            }
            let from: ID3D11Texture2D = f.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
            let part = D3D11_BOX { left: a.l as u32, top: a.t as u32, front: 0, right: a.r as u32, bottom: a.b as u32, back: 1 };
            context.CopySubresourceRegion(to, 0, 0, 0, 0, &from, 0, Some(&part));
            Ok(true)
        }
    }
}
impl Drop for Eyes {
    fn drop(&mut self) {
        let _ = (self.session.Close(), self.pool.Close());
    }
}

/// The file.
struct Film {
    writer: IMFSinkWriter,
    video: u32,
    samples: IMFVideoSampleAllocatorEx,
    audio: Option<(u32, Track)>,
}
/// What has been heard so far.
#[derive(Default)]
struct Track {
    ear: Option<Ear>,
    written: u64,
}

impl Film {
    unsafe fn new(device: &ID3D11Device, a: Area, sound: bool, path: &Path, card: bool) -> Result<Film> {
        unsafe {
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or(E_FAIL)?;
            manager.ResetDevice(device, token)?;

            let mut how = None;
            MFCreateAttributes(&mut how, 4)?;
            let how = how.ok_or(E_FAIL)?;
            how.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, card as u32)?;
            how.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager)?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &how)?;

            let (w, h) = (a.w() as u32, a.h() as u32);
            // No player likes more than this.
            let k = (4096.0 / w as f64).min(2304.0 / h as f64).min(1.0);
            let small = |v: u32| (v as f64 * k) as u32 & !1;
            let picture = |kind: &GUID, w: u32, h: u32| -> Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, kind)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
                t.SetUINT64(&MF_MT_FRAME_RATE, (FPS as u64) << 32 | 1)?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                Ok(t)
            };
            let out = picture(&MFVideoFormat_H264, small(w), small(h))?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, (small(w) * small(h) * 4).clamp(2_000_000, 30_000_000))?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            let video = writer.AddStream(&out)?;
            // Not RGB32: its textures have no alpha, and a copy from one that has some is dropped without a word.
            let raw = picture(&MFVideoFormat_ARGB32, w, h)?;
            writer.SetInputMediaType(video, &raw, None)?;

            let audio = if sound {
                let track = |kind: &GUID, bytes: u32| -> Result<IMFMediaType> {
                    let t = MFCreateMediaType()?;
                    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                    t.SetGUID(&MF_MT_SUBTYPE, kind)?;
                    t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                    t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
                    t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                    t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes)?;
                    Ok(t)
                };
                let stream = writer.AddStream(&track(&MFAudioFormat_AAC, 20_000)?)?;
                let pcm = track(&MFAudioFormat_PCM, RATE * FRAME)?;
                pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, FRAME)?;
                writer.SetInputMediaType(stream, &pcm, None)?;
                Some((stream, Track { ear: Ear::open().ok(), written: 0 }))
            } else {
                None
            };

            let mut p = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut p)?;
            let samples = IMFVideoSampleAllocatorEx::from_raw(p);
            samples.SetDirectXManager(&manager)?;
            let mut like = None;
            MFCreateAttributes(&mut like, 2)?;
            let like = like.ok_or(E_FAIL)?;
            like.SetUINT32(&MF_SA_D3D11_BINDFLAGS, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32)?;
            samples.InitializeSampleAllocatorEx(3, 12, &like, &raw)?;

            writer.BeginWriting()?;
            Ok(Film { writer, video, samples, audio })
        }
    }
    unsafe fn picture(&self, context: &ID3D11DeviceContext, from: &ID3D11Texture2D, at: Duration) -> Result<()> {
        unsafe {
            let s = match self.samples.AllocateSample() {
                Ok(s) => s,
                // The encoder is behind; it gets the next one.
                Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(()),
                Err(e) => return Err(e),
            };
            let b = s.GetBufferByIndex(0)?;
            let d: IMFDXGIBuffer = b.cast()?;
            let mut p = std::ptr::null_mut();
            d.GetResource(&ID3D11Texture2D::IID, &mut p)?;
            let to = ID3D11Texture2D::from_raw(p);
            context.CopySubresourceRegion(&to, d.GetSubresourceIndex()?, 0, 0, 0, from, 0, None);
            b.SetCurrentLength(b.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            s.SetSampleTime(at.as_nanos() as i64 / 100)?;
            s.SetSampleDuration(SECOND / FPS as i64)?;
            self.writer.WriteSample(self.video, &s)
        }
    }
    /// Write what was heard until `now`.
    unsafe fn sound(&mut self, now: Duration, n: u32) -> Result<()> {
        unsafe {
            let Some((stream, t)) = &mut self.audio else { return Ok(()) };
            // Headphones were pulled out, or put in: listen to what is there now.
            if t.ear.is_none() && n % FPS == 0 {
                t.ear = Ear::open().ok();
            }
            let mut pcm = vec![];
            if t.ear.as_ref().is_some_and(|e| e.hear(&mut pcm).is_err()) {
                t.ear = None;
            }
            // Windows says nothing at all while nothing plays.
            let missing = silence(t.written + pcm.len() as u64 / FRAME as u64, now);
            pcm.splice(0..0, std::iter::repeat_n(0, missing as usize * FRAME as usize));
            if pcm.is_empty() {
                return Ok(());
            }
            let b = MFCreateMemoryBuffer(pcm.len() as u32)?;
            let mut p = std::ptr::null_mut();
            b.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), p, pcm.len());
            b.Unlock()?;
            b.SetCurrentLength(pcm.len() as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&b)?;
            let frames = pcm.len() as i64 / FRAME as i64;
            s.SetSampleTime(t.written as i64 * SECOND / RATE as i64)?;
            s.SetSampleDuration(frames * SECOND / RATE as i64)?;
            t.written += frames as u64;
            self.writer.WriteSample(*stream, &s)
        }
    }
}
/// How much silence has to be put in for the sound to keep up with the pictures. A little behind is normal.
fn silence(have: u64, now: Duration) -> u64 {
    let should = now.as_millis() as u64 * RATE as u64 / 1000;
    let behind = should.saturating_sub(have);
    if behind > RATE as u64 / 10 {
        behind
    } else {
        0
    }
}

/// What the computer plays.
struct Ear {
    client: IAudioClient,
    packets: IAudioCaptureClient,
}
impl Ear {
    unsafe fn open() -> Result<Ear> {
        unsafe {
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IAudioClient = e.GetDefaultAudioEndpoint(eRender, eMultimedia)?.Activate(CLSCTX_ALL, None)?;
            let f = WAVEFORMATEX { wFormatTag: WAVE_FORMAT_PCM as u16, nChannels: 2, nSamplesPerSec: RATE, nAvgBytesPerSec: RATE * FRAME, nBlockAlign: FRAME as u16, wBitsPerSample: 16, cbSize: 0 };
            let how = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, how, SECOND, 0, &f, None)?;
            let packets = client.GetService()?;
            client.Start()?;
            Ok(Ear { client, packets })
        }
    }
    unsafe fn hear(&self, to: &mut Vec<u8>) -> Result<()> {
        unsafe {
            while self.packets.GetNextPacketSize()? > 0 {
                let (mut p, mut n, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                self.packets.GetBuffer(&mut p, &mut n, &mut flags, None, None)?;
                let len = n as usize * FRAME as usize;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || p.is_null() {
                    to.resize(to.len() + len, 0);
                } else {
                    to.extend_from_slice(std::slice::from_raw_parts(p, len));
                }
                self.packets.ReleaseBuffer(n)?;
            }
            Ok(())
        }
    }
}
impl Drop for Ear {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_fills_only_real_gaps() {
        assert_eq!(silence(48_000, Duration::from_secs(1)), 0);
        assert_eq!(silence(46_000, Duration::from_secs(1)), 0, "the last packet is still on its way");
        assert_eq!(silence(48_000, Duration::from_secs(3)), 96_000);
        assert_eq!(silence(50_000, Duration::from_secs(1)), 0);
    }

    /// Length in seconds, size, whether there is sound, and the average colour (blue, green, red) of a picture.
    unsafe fn read(path: &Path) -> Result<(f64, (u32, u32), bool, [f64; 3])> {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            let mut how = None;
            MFCreateAttributes(&mut how, 1)?;
            how.as_ref().unwrap().SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), how.as_ref())?;
            let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let length = r.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)?;
            let size = r.GetNativeMediaType(video, 0)?.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            r.SetCurrentMediaType(video, None, &t)?;
            let (mut sample, mut flags) = (None, 0);
            while sample.is_none() && flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 == 0 {
                r.ReadSample(video, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            }
            let b = sample.ok_or(E_FAIL)?.ConvertToContiguousBuffer()?;
            let (mut p, mut n) = (std::ptr::null_mut(), 0);
            b.Lock(&mut p, None, Some(&mut n))?;
            let mean = mean(std::slice::from_raw_parts(p, n as usize));
            b.Unlock()?;
            let sound = r.GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0).is_ok();
            Ok((u64::try_from(&length)? as f64 / SECOND as f64, ((size >> 32) as u32, size as u32), sound, mean))
        }
    }
    /// What this process has used of the processor so far.
    fn cpu() -> Duration {
        let mut t = [FILETIME::default(); 4];
        let [a, b, k, u] = &mut t;
        unsafe { windows::Win32::System::Threading::GetProcessTimes(windows::Win32::System::Threading::GetCurrentProcess(), a, b, k, u).unwrap() };
        let ns = |t: FILETIME| ((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) * 100;
        Duration::from_nanos(ns(t[2]) + ns(t[3]))
    }
    fn peak() -> usize {
        use windows::Win32::System::ProcessStatus::*;
        let mut m = PROCESS_MEMORY_COUNTERS::default();
        unsafe { K32GetProcessMemoryInfo(windows::Win32::System::Threading::GetCurrentProcess(), &mut m, size_of_val(&m) as u32).unwrap() };
        m.PeakWorkingSetSize
    }
    fn mean(p: &[u8]) -> [f64; 3] {
        let q = p.as_chunks::<4>().0;
        [0, 1, 2].map(|c| q.iter().map(|q| q[c] as f64).sum::<f64>() / q.len() as f64)
    }

    /// `cargo test -p smooth-platform live -- --ignored` records five seconds of the screen, reads the film and deletes it.
    #[test]
    #[ignore = "records the screen for a moment"]
    fn live_film() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let m = crate::util::monitors().remove(0);
            for (sound, a) in [(true, Area::new(0, 0, m.w & !1, m.h & !1)), (false, Area::new(100, 100, 420, 340))] {
                let path = std::env::temp_dir().join(format!("smooth-film-{}-{sound}.mp4", std::process::id()));
                let (stop, wait) = std::sync::mpsc::channel();
                let begun = Instant::now();
                let watch = move || {
                    println!("first picture after {:?}", begun.elapsed());
                    std::thread::spawn(move || {
                        // The start is over by now.
                        std::thread::sleep(Duration::from_secs(1));
                        let (from, busy) = (Instant::now(), cpu());
                        std::thread::sleep(Duration::from_secs(4));
                        println!("processor {:.1} % of one core, most memory {} MB", (cpu() - busy).as_secs_f64() / from.elapsed().as_secs_f64() * 100.0, peak() >> 20);
                        drop(stop);
                    });
                };
                record(m.id, a, sound, &path, watch, &wait).unwrap();
                let all = begun.elapsed();
                let (length, size, heard, colour) = read(&path).unwrap();
                println!("{length:.2} s, {size:?}, sound {heard}, {} KB, {colour:.0?}, finished after {all:?}", path.metadata().unwrap().len() / 1024);
                std::fs::remove_file(path).unwrap();
                assert!((4.5..5.8).contains(&length));
                assert_eq!((size, heard), ((a.w() as u32, a.h() as u32), sound));
                assert!(colour.iter().any(|c| *c > 1.0), "nothing but black");
            }
        }
    }
}
