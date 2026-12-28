//! Recording a part of the screen into an MP4 file. Windows hands over the pictures on the graphics card, and they stay
//! there until its encoder has made a film of them.
use smooth_core::snap::{Area, Clock};
use std::collections::VecDeque;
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
/// So much later the sound is written, in samples, so that all of it has arrived.
const LAG: u64 = RATE as u64 / 10;
/// The time of Media Foundation, in 100 ns.
const SECOND: i64 = 10_000_000;

/// What to do in the middle of it.
pub enum Order {
    Pause(bool),
    Mic(bool),
}
/// What there is to tell in the meantime.
pub enum News {
    /// The first picture is there.
    Began,
    /// The microphone cannot be used, or not any more.
    NoMic,
}
/// What to listen to.
#[derive(Clone, Copy)]
pub struct Hear {
    pub computer: bool,
    pub mic: bool,
}

/// Record `area` of a monitor until the other end of `orders` is gone. The microphone is open only while it is on.
pub fn record(monitor: isize, area: Area, hear: Hear, path: &Path, tell: &dyn Fn(News), orders: &Receiver<Order>) -> Result<()> {
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        let r = run(monitor, area, hear, path, tell, orders);
        let _ = MFShutdown();
        if r.is_err() {
            let _ = std::fs::remove_file(path);
        }
        r
    }
}

unsafe fn run(monitor: isize, area: Area, hear: Hear, path: &Path, tell: &dyn Fn(News), orders: &Receiver<Order>) -> Result<()> {
    unsafe {
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))?;
        let (device, context) = (device.ok_or(E_FAIL)?, context.ok_or(E_FAIL)?);
        // The encoder uses it from threads of its own.
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);

        let eyes = Eyes::open(&device, monitor)?;
        let last = still(&device, area)?;
        // Some encoders of graphics cards are picky about sizes; the one of Windows is not.
        let mut film = Film::new(&device, area, path, true).or_else(|_| Film::new(&device, area, path, false))?;

        let patience = Instant::now() + Duration::from_secs(3);
        while !eyes.look(&context, area, &last)? {
            if Instant::now() > patience {
                return Err(E_FAIL.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        film.computer.on = hear.computer;
        film.mic.on = hear.mic;
        let mut clock = Clock::start(Instant::now());
        tell(News::Began);
        film.picture(&context, &last, Duration::ZERO)?;
        let (mut shown, mut n) = (Duration::ZERO, 0);
        loop {
            n += 1;
            let order = if clock.paused() {
                // Nothing at all happens until there is something new.
                orders.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                orders.recv_timeout((Duration::from_secs(1) * n / FPS).saturating_sub(clock.at(Instant::now())))
            };
            let end = matches!(order, Err(RecvTimeoutError::Disconnected));
            match order {
                Ok(Order::Mic(on)) => film.mic = Source { on, ..Source::new(true) },
                Ok(Order::Pause(yes)) => {
                    if yes {
                        let now = clock.at(Instant::now());
                        let _ = film.sound(now, n, 0, tell);
                    } else {
                        // What was heard in between is not wanted.
                        film.computer.forget();
                        film.mic.forget();
                    }
                    clock.pause(yes, Instant::now());
                }
                Err(_) => {}
            }
            if clock.paused() && !end {
                continue;
            }
            let now = clock.at(Instant::now());
            // Whatever goes wrong now, what there is so far should not be lost.
            let new = if clock.paused() { Ok(false) } else { eyes.look(&context, area, &last) };
            let mut done = end || new.is_err();
            if new.unwrap_or(false) || done || now - shown >= STILL {
                done |= film.picture(&context, &last, now).is_err();
                shown = now;
            }
            done |= clock.paused() || film.sound(now, n, if done { 0 } else { LAG }, tell).is_err();
            if done {
                return film.writer.Finalize();
            }
            // After the computer was asleep it does not try to catch up.
            n = (clock.at(Instant::now()).as_millis() as u64 * FPS as u64 / 1000) as u32;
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
    /// There always is a track for sound, because the microphone may be turned on at any time.
    audio: u32,
    /// How many samples it has.
    written: u64,
    computer: Source,
    mic: Source,
}
/// Something to listen to.
struct Source {
    mic: bool,
    on: bool,
    ear: Option<Ear>,
    queue: VecDeque<i16>,
}
impl Source {
    fn new(mic: bool) -> Source {
        Source { mic, on: false, ear: None, queue: VecDeque::new() }
    }
    unsafe fn forget(&mut self) {
        unsafe {
            self.queue.clear();
            if let Some(e) = &self.ear {
                let _ = e.hear(&mut vec![]);
            }
        }
    }
    /// Get what is new. False when a microphone cannot be listened to; what plays may move to other headphones.
    unsafe fn listen(&mut self, written: u64, now: Duration, n: u32) -> bool {
        unsafe {
            if !self.on {
                return true;
            }
            if self.ear.is_none() && (self.mic || n % FPS == 1) {
                self.ear = Ear::open(self.mic).and_then(|e| e.start()).ok();
            }
            let mut new = vec![];
            if self.ear.as_ref().is_some_and(|e| e.hear(&mut new).is_err()) {
                self.ear = None;
            }
            line_up(&mut self.queue, &new, written, now);
            self.on = !self.mic || self.ear.is_some();
            self.on
        }
    }
}
/// Put what has just been heard where it belongs. Windows says nothing at all while nothing plays, and no two clocks
/// run alike, so there may be a gap, or too much.
fn line_up(queue: &mut VecDeque<i16>, new: &[i16], written: u64, now: Duration) {
    if new.is_empty() {
        return;
    }
    let near = RATE as u64 / 20;
    let should = samples(now).saturating_sub(written);
    let is = (queue.len() + new.len()) as u64 / 2;
    if should > is + near {
        queue.extend(std::iter::repeat_n(0, (should - is) as usize * 2));
    }
    queue.extend(new);
    if is > should + near {
        queue.drain(..((is - should) as usize * 2).min(queue.len()));
    }
}
fn samples(t: Duration) -> u64 {
    t.as_micros() as u64 * RATE as u64 / 1_000_000
}
/// So many samples of everything together. Whoever has nothing to say is silent.
fn mix(all: [&mut VecDeque<i16>; 2], n: usize) -> Vec<i16> {
    let mut out = vec![0i16; n * 2];
    for q in all {
        let k = q.len().min(out.len());
        out.iter_mut().zip(q.drain(..k)).for_each(|(o, v)| *o = o.saturating_add(v));
    }
    out
}

impl Film {
    unsafe fn new(device: &ID3D11Device, a: Area, path: &Path, card: bool) -> Result<Film> {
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
            let audio = writer.AddStream(&track(&MFAudioFormat_AAC, 16_000)?)?;
            let pcm = track(&MFAudioFormat_PCM, RATE * FRAME)?;
            pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, FRAME)?;
            writer.SetInputMediaType(audio, &pcm, None)?;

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
            Ok(Film { writer, video, samples, audio, written: 0, computer: Source::new(false), mic: Source::new(true) })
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
    /// Write what was heard, except for the last `lag` samples.
    unsafe fn sound(&mut self, now: Duration, n: u32, lag: u64, tell: &dyn Fn(News)) -> Result<()> {
        unsafe {
            self.computer.listen(self.written, now, n);
            if self.mic.on && !self.mic.listen(self.written, now, n) {
                tell(News::NoMic);
            }
            let n = samples(now).saturating_sub(lag + self.written) as usize;
            // A few pictures' worth at a time is enough.
            if n == 0 || n < lag as usize / 2 {
                return Ok(());
            }
            let pcm = mix([&mut self.computer.queue, &mut self.mic.queue], n);
            let bytes = n as u32 * FRAME;
            let b = MFCreateMemoryBuffer(bytes)?;
            let mut p = std::ptr::null_mut();
            b.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, p, bytes as usize);
            b.Unlock()?;
            b.SetCurrentLength(bytes)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&b)?;
            s.SetSampleTime(self.written as i64 * SECOND / RATE as i64)?;
            s.SetSampleDuration(n as i64 * SECOND / RATE as i64)?;
            self.written += n as u64;
            self.writer.WriteSample(self.audio, &s)
        }
    }
}

/// The microphone, or what the computer plays.
struct Ear {
    client: IAudioClient,
    packets: IAudioCaptureClient,
}
impl Ear {
    unsafe fn open(mic: bool) -> Result<Ear> {
        unsafe {
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IAudioClient = e.GetDefaultAudioEndpoint(if mic { eCapture } else { eRender }, if mic { eConsole } else { eMultimedia })?.Activate(CLSCTX_ALL, None)?;
            let f = WAVEFORMATEX { wFormatTag: WAVE_FORMAT_PCM as u16, nChannels: 2, nSamplesPerSec: RATE, nAvgBytesPerSec: RATE * FRAME, nBlockAlign: FRAME as u16, wBitsPerSample: 16, cbSize: 0 };
            let how = if mic { 0 } else { AUDCLNT_STREAMFLAGS_LOOPBACK } | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, how, SECOND, 0, &f, None)?;
            let packets = client.GetService()?;
            Ok(Ear { client, packets })
        }
    }
    unsafe fn start(self) -> Result<Ear> {
        unsafe { self.client.Start().map(|_| self) }
    }
    unsafe fn hear(&self, to: &mut Vec<i16>) -> Result<()> {
        unsafe {
            while self.packets.GetNextPacketSize()? > 0 {
                let (mut p, mut n, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                self.packets.GetBuffer(&mut p, &mut n, &mut flags, None, None)?;
                let len = n as usize * 2;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || p.is_null() {
                    to.resize(to.len() + len, 0);
                } else {
                    to.extend_from_slice(std::slice::from_raw_parts(p as *const i16, len));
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
    fn sound_stays_where_it_belongs() {
        let s = |ms| Duration::from_millis(ms);
        let mut q = VecDeque::new();
        // The first sound after a second of silence, half of which is written.
        line_up(&mut q, &[7; 960], 24_000, s(1000));
        assert_eq!(q.len(), 48_000);
        assert!(q.iter().take(47_040).all(|v| *v == 0) && q.iter().skip(47_040).all(|v| *v == 7));
        // A little late is normal.
        line_up(&mut q, &[8; 960], 24_000, s(1030));
        assert_eq!(q.len(), 48_960);
        // Far too much: the oldest goes.
        line_up(&mut q, &[9; 48_000], 24_000, s(1040));
        assert_eq!((q.len() as u64 / 2, q.back()), (samples(s(1040)) - 24_000, Some(&9)));
        line_up(&mut q, &[], 24_000, s(9000));
        assert_eq!(q.len() as u64 / 2, samples(s(1040)) - 24_000, "nothing new, nothing to line up");
    }
    #[test]
    fn mixes() {
        let (mut a, mut b) = (VecDeque::from([1, 2, 30_000, 4, 5, 6]), VecDeque::from([10, 20, 30_000]));
        assert_eq!(mix([&mut a, &mut b], 2), [11, 22, i16::MAX, 4]);
        assert_eq!(mix([&mut a, &mut b], 2), [5, 6, 0, 0]);
    }
    /// Is there a microphone, and may we? It is not turned on.
    #[test]
    #[ignore = "needs a microphone"]
    fn live_mic() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            Ear::open(true).unwrap();
        }
    }
    /// Play a tone that is far too quiet to be heard.
    unsafe fn hum(time: Duration) -> Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let c: IAudioClient = e.GetDefaultAudioEndpoint(eRender, eMultimedia)?.Activate(CLSCTX_ALL, None)?;
            let f = WAVEFORMATEX { wFormatTag: WAVE_FORMAT_PCM as u16, nChannels: 2, nSamplesPerSec: RATE, nAvgBytesPerSec: RATE * FRAME, nBlockAlign: FRAME as u16, wBitsPerSample: 16, cbSize: 0 };
            c.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, SECOND, 0, &f, None)?;
            let (r, size): (IAudioRenderClient, u32) = (c.GetService()?, c.GetBufferSize()?);
            c.Start()?;
            let (end, mut t) = (Instant::now() + time, 0u32);
            while Instant::now() < end {
                let n = size - c.GetCurrentPadding()?;
                let p = std::slice::from_raw_parts_mut(r.GetBuffer(n)? as *mut i16, n as usize * 2);
                for q in p.as_chunks_mut::<2>().0 {
                    *q = [((t as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 60.0) as i16; 2];
                    t = (t + 1) % RATE;
                }
                r.ReleaseBuffer(n, 0)?;
                std::thread::sleep(Duration::from_millis(100));
            }
            c.Stop()
        }
    }
    /// The loudest of the sound in a film.
    unsafe fn loudest(path: &Path) -> Result<i32> {
        unsafe {
            let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None)?;
            let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            r.SetCurrentMediaType(audio, None, &t)?;
            let (mut max, mut flags) = (0, 0);
            while flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 == 0 {
                let mut s = None;
                r.ReadSample(audio, 0, None, Some(&mut flags), None, Some(&mut s))?;
                if let Some(s) = s {
                    let b = s.ConvertToContiguousBuffer()?;
                    let (mut p, mut n) = (std::ptr::null_mut(), 0);
                    b.Lock(&mut p, None, Some(&mut n))?;
                    max = std::slice::from_raw_parts(p as *const i16, n as usize / 2).iter().map(|v| (*v as i32).abs()).max().unwrap_or(0).max(max);
                    b.Unlock()?;
                }
            }
            Ok(max)
        }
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
                let (order, orders) = std::sync::mpsc::channel();
                let order = std::cell::Cell::new(Some(order));
                let begun = Instant::now();
                let tell = |_| {
                    println!("first picture after {:?}", begun.elapsed());
                    let order = order.take().unwrap();
                    std::thread::spawn(move || {
                        let used = |what: &str, ms| {
                            let (from, busy) = (Instant::now(), cpu());
                            std::thread::sleep(Duration::from_millis(ms));
                            println!("{what}: processor {:.1} % of one core, most memory {} MB", (cpu() - busy).as_secs_f64() / from.elapsed().as_secs_f64() * 100.0, peak() >> 20);
                        };
                        if sound {
                            std::thread::spawn(|| hum(Duration::from_secs(5)));
                        }
                        std::thread::sleep(Duration::from_secs(1));
                        used("recording", 2500);
                        let _ = order.send(Order::Pause(true));
                        used("paused", 2000);
                        let _ = order.send(Order::Pause(false));
                        std::thread::sleep(Duration::from_millis(1500));
                    });
                };
                record(m.id, a, Hear { computer: sound, mic: false }, &path, &tell, &orders).unwrap();
                let all = begun.elapsed();
                let (length, size, heard, colour) = read(&path).unwrap();
                println!("{length:.2} s, {size:?}, sound {heard}, {} KB, {colour:.0?}, finished after {all:?}", path.metadata().unwrap().len() / 1024);
                let loud = loudest(&path).unwrap();
                println!("loudest {loud}");
                std::fs::remove_file(path).unwrap();
                assert!((4.7..5.4).contains(&length), "the pause does not count");
                assert_eq!((size, heard), ((a.w() as u32, a.h() as u32), true));
                assert!(if sound { loud > 20 } else { loud < 5 }, "sound");
                assert!(colour.iter().any(|c| *c > 1.0), "nothing but black");
            }
        }
    }
}
