//! Native Windows single- or multi-endpoint playback loopback. PCM is sent only to our FFmpeg child.
//! No capture files, microphone access, network endpoints or audio-device changes.
use anyhow::{ensure, Context, Result};
use std::{
    io::Write,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tracing::{info, warn};
use windows::Win32::{
    Media::Audio::{
        eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_NOPERSIST, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        DEVICE_STATE_ACTIVE, WAVEFORMATEX,
    },
    System::{
        Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
            COINIT_MULTITHREADED,
        },
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    },
};

const RATE: u64 = 48_000;
const CHANNELS: usize = 2;
const FRAME_BYTES: usize = CHANNELS * 4;
const LATENCY_FRAMES: u64 = RATE / 10;
const BLOCK_FRAMES: usize = 480;
const CAPACITY_FRAMES: usize = RATE as usize * 2;
// Bound COM streams, PCM timelines, and enumeration even on machines with many virtual devices.
pub const MAX_OUTPUTS: usize = 8;
const MAX_ENUMERATED_OUTPUTS: u32 = 128;
const MAX_PACKETS_PER_DRAIN: usize = 64;

pub struct AudioBridge {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    level: Arc<AtomicU32>,
    active_outputs: Arc<AtomicU32>,
    limited: Arc<AtomicBool>,
}
impl AudioBridge {
    pub fn spawn(
        out: impl Write + Send + 'static,
        volume: f32,
        device_id: Option<String>,
        all_outputs: bool,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let level = Arc::new(AtomicU32::new(f32::NAN.to_bits()));
        let meter = Arc::clone(&level);
        let active_outputs = Arc::new(AtomicU32::new(0));
        let active = Arc::clone(&active_outputs);
        let limited = Arc::new(AtomicBool::new(false));
        let limited_flag = Arc::clone(&limited);
        let worker = thread::Builder::new()
            .name("system-audio".into())
            .spawn(move || {
                if let Err(error) = run(
                    out,
                    &flag,
                    volume,
                    &meter,
                    &active,
                    &limited_flag,
                    device_id.as_deref(),
                    all_outputs,
                ) {
                    if !flag.load(Ordering::Acquire) {
                        warn!(%error, "system audio worker disconnected");
                    }
                }
                meter.store(f32::NAN.to_bits(), Ordering::Relaxed);
                active.store(0, Ordering::Relaxed);
                limited_flag.store(false, Ordering::Relaxed);
            })
            .context("start native loopback worker")?;
        Ok(Self {
            stop,
            worker: Some(worker),
            level,
            active_outputs,
            limited,
        })
    }
    pub fn peak(&self) -> Option<f32> {
        let value = f32::from_bits(self.level.load(Ordering::Relaxed));
        value.is_finite().then_some(value)
    }
    /// Number of actually opened render endpoint streams, not enumeration count.
    pub fn active_outputs(&self) -> u32 {
        self.active_outputs.load(Ordering::Relaxed)
    }
    pub fn output_limit_reached(&self) -> bool {
        self.limited.load(Ordering::Relaxed)
    }
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }
    // Call ONLY after FFmpeg has terminated, because its stdin may be backpressured.
    pub fn join(&mut self) {
        self.request_stop();
        if let Some(worker) = self.worker.take() {
            // Reaped FFmpeg unblocks the pipe. A faulty driver can still hang a
            // COM call; bound shutdown rather than freeze the recorder forever.
            let start = Instant::now();
            while !worker.is_finished() && start.elapsed() < Duration::from_secs(2) {
                thread::sleep(Duration::from_millis(10));
            }
            if !worker.is_finished() {
                warn!("system audio driver did not return promptly; detaching stopped worker");
            } else if worker.join().is_err() {
                warn!("system audio worker panicked");
            }
        }
    }
}
impl Drop for AudioBridge {
    fn drop(&mut self) {
        self.request_stop();
        // Detaching is intentional if the owner could not reap the child.
        // Never block the UI/shutdown by joining a potentially stuck pipe writer.
    }
}

struct ComApartment;
impl ComApartment {
    fn init() -> Result<Self> {
        // SAFETY: this is a dedicated thread, and successful initialization is balanced by Drop.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
fn clock(frequency: i64) -> Result<u64> {
    let mut counter = 0i64;
    // SAFETY: valid mutable out pointer; QPC frequency captured once and checked.
    unsafe {
        QueryPerformanceCounter(&mut counter)?;
    }
    ensure!(counter >= 0 && frequency > 0, "invalid audio clock");
    Ok(((counter as u128 * 10_000_000) / frequency as u128) as u64)
}
fn endpoint_id(device: &IMMDevice) -> Result<String> {
    // SAFETY: GetId returns a COM-owned allocation, copied before CoTaskMemFree.
    unsafe {
        let ptr = device.GetId()?;
        ensure!(!ptr.0.is_null(), "missing playback endpoint ID");
        let text = ptr.to_string();
        CoTaskMemFree(Some(ptr.0.cast()));
        let text = text?;
        ensure!(
            !text.is_empty() && text.len() <= 2048 && !text.contains(['\0', '\r', '\n']),
            "invalid playback endpoint ID"
        );
        Ok(text)
    }
}

struct Endpoint {
    id: String,
    // Release the endpoint service before its owning client; both drop on the COM thread.
    capture: IAudioCaptureClient,
    client: IAudioClient,
}
impl Endpoint {
    fn open(device: &IMMDevice, id: String) -> Result<Self> {
        // GetDevice may also return disconnected/disabled hardware.
        ensure!(
            unsafe { device.GetState()? } == DEVICE_STATE_ACTIVE,
            "playback output is not active"
        );
        // SAFETY: COM is initialized on the worker; lifetimes of interfaces and format
        // are managed by Windows smart pointers and Initialize copies the format.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            // Shared-mode audio engine converts the selected endpoint mix to stereo 48k float PCM.
            let format = WAVEFORMATEX {
                wFormatTag: 3,
                nChannels: 2,
                nSamplesPerSec: RATE as u32,
                nAvgBytesPerSec: RATE as u32 * FRAME_BYTES as u32,
                nBlockAlign: FRAME_BYTES as u16,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                        | AUDCLNT_STREAMFLAGS_NOPERSIST,
                    2_000_000,
                    0,
                    &format,
                    None,
                )
                .context("initialize WASAPI shared playback loopback")?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                id,
                client,
                capture,
            })
        }
    }
    fn drain(&self, timeline: &mut Timeline, epoch: u64, now: u64) -> Result<()> {
        // SAFETY: the capture interface lives on this thread. ReleaseBuffer is called
        // exactly once for each successful GetBuffer, including malformed packets.
        unsafe {
            for _ in 0..MAX_PACKETS_PER_DRAIN {
                if self.capture.GetNextPacketSize()? == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut count = 0u32;
                let mut flags = 0u32;
                let mut stamp = 0u64;
                self.capture.GetBuffer(
                    &mut data,
                    &mut count,
                    &mut flags,
                    None,
                    Some(&mut stamp),
                )?;
                let packet_result = (|| -> Result<()> {
                    ensure!(count <= RATE as u32 * 2, "oversized loopback audio packet");
                    if count == 0 {
                        return Ok(());
                    }
                    // A missing/unreliable timestamp must not place repeated packets at
                    // the same guessed `now - n` position. Use a recent continuous anchor
                    // only when safe; otherwise the common clock emits silence.
                    let Some(start) = timeline.packet_frame(stamp, epoch, now, count, flags) else {
                        return Ok(());
                    };
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                        ensure!(!data.is_null(), "null playback packet");
                        let bytes = std::slice::from_raw_parts(data, count as usize * FRAME_BYTES);
                        for (i, frame) in bytes.chunks_exact(FRAME_BYTES).enumerate() {
                            let index = start + i as i64;
                            if index < 0 {
                                continue;
                            }
                            let l = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
                            let r = f32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
                            timeline.put(index as u64, [finite_sample(l), finite_sample(r)]);
                        }
                    } else {
                        // Explicit silent packets overwrite any overlapped timestamp; never
                        // leave stale samples behind on a driver discontinuity.
                        for i in 0..count {
                            let index = start + i as i64;
                            if index >= 0 {
                                timeline.put(index as u64, [0.0; 2]);
                            }
                        }
                    }
                    Ok(())
                })();
                self.capture.ReleaseBuffer(count)?;
                packet_result?;
            }
        }
        Ok(())
    }
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
fn finite_sample(sample: f32) -> f32 {
    // Float PCM occasionally exceeds nominal full scale. Keep headroom for the
    // mixed limiter, but reject NaN/Inf or pathological driver values.
    if sample.is_finite() {
        sample.clamp(-4.0, 4.0)
    } else {
        0.0
    }
}
#[derive(Clone, Copy)]
struct Slot {
    frame: u64,
    samples: [f32; 2],
}
const EMPTY_SLOT: Slot = Slot {
    frame: u64::MAX,
    samples: [0.0; 2],
};
fn qpc_frame(stamp: u64, epoch: u64) -> i64 {
    ((stamp as i128 - epoch as i128) * RATE as i128 / 10_000_000) as i64
}
struct Timeline {
    slots: Vec<Slot>,
    sent: u64,
    last_packet_end: Option<i64>,
}
impl Timeline {
    fn new(sent: u64) -> Self {
        Self {
            slots: vec![EMPTY_SLOT; CAPACITY_FRAMES],
            sent,
            last_packet_end: None,
        }
    }
    fn packet_frame(
        &mut self,
        stamp: u64,
        epoch: u64,
        now: u64,
        count: u32,
        flags: u32,
    ) -> Option<i64> {
        let discontinuity = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
        let timestamp_error =
            flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 || stamp == 0;
        let start = if !timestamp_error {
            Some(qpc_frame(stamp, epoch))
        } else if discontinuity {
            None
        } else {
            let current = qpc_frame(now, epoch);
            self.last_packet_end.filter(|previous| {
                // Bound estimates to the retained timeline and plausible near-current
                // QPC. An old or broken clock cannot create arbitrary future audio.
                *previous >= current.saturating_sub(CAPACITY_FRAMES as i64)
                    && previous.saturating_add(i64::from(count))
                        <= current.saturating_add(LATENCY_FRAMES as i64)
            })
        };
        self.last_packet_end = start.map(|start| start.saturating_add(i64::from(count)));
        start
    }
    fn put(&mut self, time: u64, frame: [f32; 2]) {
        if time >= self.sent && time - self.sent < self.slots.len() as u64 {
            let slot = time as usize % self.slots.len();
            // Exactly one sample per endpoint per QPC frame, even when packets overlap.
            self.slots[slot] = Slot {
                frame: time,
                samples: frame,
            };
        }
    }
    #[cfg(test)]
    fn clear(&mut self) {
        self.slots.fill(EMPTY_SLOT);
        self.last_packet_end = None;
    }
    fn take(&mut self) -> [f32; 2] {
        let i = self.sent as usize % self.slots.len();
        let slot = std::mem::replace(&mut self.slots[i], EMPTY_SLOT);
        let samples = if slot.frame == self.sent {
            slot.samples
        } else {
            [0.0; 2]
        };
        self.sent += 1;
        samples
    }
    #[cfg(test)]
    fn output(&mut self, dst: &mut [u8]) {
        for frame in dst.chunks_exact_mut(FRAME_BYTES) {
            let samples = self.take();
            frame[..4].copy_from_slice(&samples[0].to_le_bytes());
            frame[4..].copy_from_slice(&samples[1].to_le_bytes());
        }
    }
}
impl AsMut<Timeline> for Timeline {
    fn as_mut(&mut self) -> &mut Timeline {
        self
    }
}
struct ActiveTrack {
    endpoint: Endpoint,
    timeline: Timeline,
}
impl AsMut<Timeline> for ActiveTrack {
    fn as_mut(&mut self) -> &mut Timeline {
        &mut self.timeline
    }
}

/// One common QPC frame clock for all endpoint timelines. Missing frames contribute
/// silence; endpoint-specific timelines are created at the current output frame,
/// so a hotplug cannot restart time or repeat another endpoint's samples.
struct Mixer {
    sent: u64,
    limiter_gain: f32,
}
impl Mixer {
    fn new() -> Self {
        Self {
            sent: 0,
            limiter_gain: 1.0,
        }
    }
    fn output<T: AsMut<Timeline>>(&mut self, dst: &mut [u8], tracks: &mut [T], volume: f32) -> f32 {
        let mut peak: f32 = 0.0;
        for frame in dst.chunks_exact_mut(FRAME_BYTES) {
            let mut mixed = [0.0f32; 2];
            for track in tracks.iter_mut() {
                let timeline = track.as_mut();
                debug_assert_eq!(timeline.sent, self.sent);
                let samples = timeline.take();
                mixed[0] += samples[0];
                mixed[1] += samples[1];
            }
            // Preserve a quiet device's level rather than normalizing by the number
            // of connected (possibly idle) outputs. Peak protection shares gain
            // across stereo, fast attack/slow release, with FFmpeg's downstream
            // limiter still active for the final microphone + playback mix.
            for sample in &mut mixed {
                *sample *= volume;
            }
            let amplitude = mixed[0].abs().max(mixed[1].abs());
            let target = if amplitude > 0.98 {
                0.98 / amplitude
            } else {
                1.0
            };
            self.limiter_gain = target.min(self.limiter_gain + (1.0 - self.limiter_gain) * 0.0004);
            mixed[0] = (mixed[0] * self.limiter_gain).clamp(-0.98, 0.98);
            mixed[1] = (mixed[1] * self.limiter_gain).clamp(-0.98, 0.98);
            peak = peak.max(mixed[0].abs()).max(mixed[1].abs());
            frame[..4].copy_from_slice(&mixed[0].to_le_bytes());
            frame[4..].copy_from_slice(&mixed[1].to_le_bytes());
            self.sent += 1;
        }
        peak
    }
}

/// Resolve exactly the requested output. An explicit choice never falls back to
/// an unrelated device, because it may carry private playback.
fn select_output<T>(
    device_id: Option<&str>,
    explicit: impl FnOnce(&str) -> Result<T>,
    default: impl FnOnce() -> Result<T>,
) -> Result<T> {
    match device_id {
        Some(id) => explicit(id),
        None => default(),
    }
}

/// Keep one stream per endpoint ID, prioritize the default when capped, and
/// deterministically order every refresh. Driver-mirrored playback across two
/// distinct endpoints cannot be reliably deduplicated and is not suppressed.
fn ordered_outputs<T>(
    mut devices: Vec<(String, T)>,
    default_id: Option<&str>,
) -> (Vec<(String, T)>, bool) {
    devices.sort_by(|(a, _), (b, _)| {
        (Some(a.as_str()) != default_id, a).cmp(&(Some(b.as_str()) != default_id, b))
    });
    devices.dedup_by(|(a, _), (b, _)| a == b);
    let truncated = devices.len() > MAX_OUTPUTS;
    devices.truncate(MAX_OUTPUTS);
    (devices, truncated)
}

fn desired_outputs(
    enumerate: &IMMDeviceEnumerator,
    device_id: Option<&str>,
    all_outputs: bool,
) -> Result<(Vec<(String, IMMDevice)>, bool)> {
    // Explicit choice always wins, even if a manually edited configuration also
    // enables all outputs. Neither selected nor default mode widens silently.
    if device_id.is_some() || !all_outputs {
        let device = select_output(
            device_id,
            |id| {
                let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                // SAFETY: UTF-16 pointer alive through GetDevice; COM worker owns result.
                Ok(unsafe { enumerate.GetDevice(windows::core::PCWSTR(wide.as_ptr()))? })
            },
            || Ok(unsafe { enumerate.GetDefaultAudioEndpoint(eRender, eConsole)? }),
        )?;
        ensure!(
            unsafe { device.GetState()? } == DEVICE_STATE_ACTIVE,
            "playback output is not active"
        );
        let id = endpoint_id(&device)?;
        ensure!(
            device_id.is_none_or(|selected| selected == id),
            "returned output differs from explicit selection"
        );
        return Ok((vec![(id, device)], false));
    }
    // SAFETY: same COM worker; only active render devices, never eCapture/mic.
    let default = unsafe { enumerate.GetDefaultAudioEndpoint(eRender, eConsole) }
        .ok()
        .filter(|device| {
            unsafe { device.GetState() }.is_ok_and(|state| state == DEVICE_STATE_ACTIVE)
        });
    let default_id = default.as_ref().and_then(|d| endpoint_id(d).ok());
    let collection = unsafe { enumerate.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }?;
    let count = unsafe { collection.GetCount()? };
    let mut devices = Vec::new();
    if let (Some(id), Some(device)) = (default_id.as_ref(), default) {
        devices.push((id.clone(), device));
    }
    for index in 0..count.min(MAX_ENUMERATED_OUTPUTS) {
        if let Ok(device) = unsafe { collection.Item(index) } {
            if let Ok(id) = endpoint_id(&device) {
                devices.push((id, device));
            }
        }
    }
    let (selected, limited) = ordered_outputs(devices, default_id.as_deref());
    Ok((selected, limited || count > MAX_ENUMERATED_OUTPUTS))
}

/// A failed capture clock must never guess timestamps or open another device.
/// Keep the FFmpeg PCM input alive using neutral silence paced by the worker's
/// monotonic timer. The caller reports the meter unavailable; no audio is read.
fn silence_only(mut out: impl Write, stop: &AtomicBool) -> Result<()> {
    let start = Instant::now();
    let block = [0u8; BLOCK_FRAMES * FRAME_BYTES];
    let mut sent = 0u64;
    while !stop.load(Ordering::Acquire) {
        let due = (start.elapsed().as_nanos().saturating_mul(RATE as u128) / 1_000_000_000)
            .min(u64::MAX as u128) as u64;
        while sent.saturating_add(BLOCK_FRAMES as u64) <= due && !stop.load(Ordering::Acquire) {
            out.write_all(&block)?;
            sent += BLOCK_FRAMES as u64;
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// Acquire the COM apartment and enumerator lazily on the same worker. A transient
/// audio-service/init failure is retried in the regular bounded discovery cadence;
/// keep the existing audio timeline and emit silence meanwhile.
fn ensure_enumerator(
    apartment: &mut Option<ComApartment>,
    enumerate: &mut Option<IMMDeviceEnumerator>,
) -> Result<()> {
    if apartment.is_none() {
        *apartment = Some(ComApartment::init()?);
    }
    if enumerate.is_none() {
        // SAFETY: this dedicated thread owns the initialized COM apartment.
        *enumerate = Some(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? });
    }
    Ok(())
}

fn run(
    mut out: impl Write,
    stop: &AtomicBool,
    volume: f32,
    meter: &AtomicU32,
    active_outputs: &AtomicU32,
    limited_flag: &AtomicBool,
    device_id: Option<&str>,
    all_outputs: bool,
) -> Result<()> {
    // Set up the timeline before any COM/device operation, so even a failed
    // Windows audio service cannot terminate an otherwise good video recording.
    let mut frequency = 0i64;
    let epoch = match unsafe { QueryPerformanceFrequency(&mut frequency) }
        .map_err(anyhow::Error::from)
        .and_then(|_| clock(frequency))
    {
        Ok(epoch) => epoch,
        Err(error) => {
            warn!(%error, "audio clock unavailable; keeping video with silent playback track");
            return silence_only(out, stop);
        }
    };
    // Reverse drop order releases endpoint clients and enumerator before apartment.
    let mut apartment: Option<ComApartment> = None;
    let mut enumerate: Option<IMMDeviceEnumerator> = None;
    let mut mixer = Mixer::new();
    let mut block = [0u8; BLOCK_FRAMES * FRAME_BYTES];
    let mut tracks: Vec<ActiveTrack> = Vec::new();
    let mut next_scan = Instant::now();
    let mut unavailable = false;
    let mut limited = false;
    let mut peak_hold = 0.0f32;
    while !stop.load(Ordering::Acquire) {
        if Instant::now() >= next_scan {
            next_scan = Instant::now() + Duration::from_secs(2);
            let desired = ensure_enumerator(&mut apartment, &mut enumerate).and_then(|_| {
                let enumerate = enumerate.as_ref().context("missing audio enumerator")?;
                desired_outputs(enumerate, device_id, all_outputs)
            });
            match desired {
                Ok((desired, capped)) => {
                    if capped && !limited {
                        warn!(max_outputs = MAX_OUTPUTS, "too many active playback outputs; default and bounded subset will be captured");
                    }
                    limited = capped;
                    limited_flag.store(capped, Ordering::Relaxed);
                    // Drop removed devices and their unconsumed samples before adding
                    // new ones. Never keep a prior endpoint when following a new default.
                    tracks.retain(|track| desired.iter().any(|(id, _)| id == &track.endpoint.id));
                    let mut degraded = desired.is_empty();
                    if degraded && !unavailable {
                        warn!("no active playback endpoints; emitting silence");
                    }
                    for (id, device) in desired {
                        if tracks.iter().any(|track| track.endpoint.id == id) {
                            continue;
                        }
                        match Endpoint::open(&device, id) {
                            Ok(endpoint) => {
                                tracks.push(ActiveTrack {
                                    endpoint,
                                    timeline: Timeline::new(mixer.sent),
                                });
                                info!("native playback endpoint connected (48 kHz stereo)");
                            }
                            Err(error) => {
                                if !unavailable {
                                    warn!(%error, "requested playback endpoint unavailable; retrying with no fallback");
                                }
                                degraded = true;
                            }
                        }
                    }
                    unavailable = degraded;
                }
                Err(error) => {
                    // In any mode, a failed discovery does not retain a stale or
                    // unintended endpoint. Keep the clock and retry the same choice.
                    tracks.clear();
                    // Recreate the enumerator on next scan (e.g. audio service restart).
                    enumerate = None;
                    limited = false;
                    limited_flag.store(false, Ordering::Relaxed);
                    active_outputs.store(0, Ordering::Relaxed);
                    meter.store(f32::NAN.to_bits(), Ordering::Relaxed);
                    if !unavailable {
                        warn!(%error, "configured playback output unavailable; using silence until it recovers");
                    }
                    unavailable = true;
                }
            }
        }
        let now = match clock(frequency) {
            Ok(now) => now,
            Err(error) => {
                warn!(%error, "audio clock lost; keeping video with silent playback track");
                tracks.clear();
                active_outputs.store(0, Ordering::Relaxed);
                limited_flag.store(false, Ordering::Relaxed);
                meter.store(f32::NAN.to_bits(), Ordering::Relaxed);
                return silence_only(out, stop);
            }
        };
        tracks.retain_mut(|track| {
            if let Err(error) = track.endpoint.drain(&mut track.timeline, epoch, now) {
                if !unavailable {
                    warn!(%error, "playback endpoint interrupted; retrying configured selection");
                }
                unavailable = true;
                next_scan = Instant::now() + Duration::from_secs(1);
                false
            } else {
                true
            }
        });
        active_outputs.store(tracks.len() as u32, Ordering::Relaxed);
        if tracks.is_empty() {
            meter.store(f32::NAN.to_bits(), Ordering::Relaxed);
        }
        // Emit at the system clock rate with a 100ms reorder window, including
        // silence when devices are idle, unavailable, or switched.
        let due = now.saturating_sub(epoch) * RATE / 10_000_000;
        let due = due.saturating_sub(LATENCY_FRAMES);
        while mixer.sent + BLOCK_FRAMES as u64 <= due && !stop.load(Ordering::Acquire) {
            let peak = mixer.output(&mut block, &mut tracks, volume);
            if !tracks.is_empty() {
                peak_hold = peak.max(peak_hold * 0.97);
                meter.store(peak_hold.to_bits(), Ordering::Relaxed);
            } else {
                peak_hold = 0.0;
                meter.store(f32::NAN.to_bits(), Ordering::Relaxed);
            }
            out.write_all(&block)?;
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failure_silence_path_keeps_pcm_alive_without_capturing_any_audio() {
        struct Sink<'a> {
            stop: &'a AtomicBool,
            blocks: usize,
        }
        impl Write for Sink<'_> {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                assert_eq!(data.len(), BLOCK_FRAMES * FRAME_BYTES);
                assert!(data.iter().all(|byte| *byte == 0));
                self.blocks += 1;
                if self.blocks >= 3 {
                    self.stop.store(true, Ordering::Release);
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let stop = AtomicBool::new(false);
        let mut sink = Sink {
            stop: &stop,
            blocks: 0,
        };
        silence_only(&mut sink, &stop).unwrap();
        assert_eq!(sink.blocks, 3);
    }
    #[test]
    fn explicit_output_never_falls_back_to_default() {
        let unavailable = select_output::<u32>(
            Some("selected"),
            |id| {
                assert_eq!(id, "selected");
                Err(anyhow::anyhow!("device unplugged"))
            },
            || panic!("must not resolve default after explicit device failure"),
        );
        assert!(unavailable.is_err());
        assert_eq!(
            select_output(
                Some("selected"),
                |_| Ok(1),
                || panic!("must not resolve default")
            )
            .unwrap(),
            1
        );
        assert_eq!(
            select_output(None, |_| panic!("no explicit device selected"), || Ok(2)).unwrap(),
            2
        );
    }
    #[test]
    fn clearing_timeline_on_device_failure_outputs_silence() {
        let mut timeline = Timeline::new(0);
        timeline.put(0, [0.5, 0.5]);
        timeline.clear();
        let mut data = [1u8; FRAME_BYTES];
        timeline.output(&mut data);
        assert!(data.iter().all(|b| *b == 0));
    }
    #[test]
    fn timeline_inserts_silence_reorders_and_rejects_stale_frames() {
        let mut t = Timeline::new(0);
        t.put(2, [0.25, -0.5]);
        t.put(CAPACITY_FRAMES as u64, [1.0, 1.0]);
        let mut data = [1u8; 3 * FRAME_BYTES];
        t.output(&mut data);
        assert!(data[..2 * FRAME_BYTES].iter().all(|b| *b == 0));
        assert_eq!(f32::from_le_bytes(data[16..20].try_into().unwrap()), 0.25);
        assert_eq!(f32::from_le_bytes(data[20..24].try_into().unwrap()), -0.5);
        t.put(0, [1.0, 1.0]);
        t.output(&mut data);
        assert!(data.iter().all(|b| *b == 0));
    }
    fn read_stereo(bytes: &[u8], frame: usize) -> [f32; 2] {
        let i = frame * FRAME_BYTES;
        [
            f32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()),
            f32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap()),
        ]
    }
    #[test]
    fn uncertain_timestamps_use_only_recent_contiguous_anchor() {
        let mut track = Timeline::new(0);
        let epoch = 10_000_000u64;
        let now = epoch + 1_000_000;
        let error = AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32;
        let discontinuity = AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;
        assert_eq!(track.packet_frame(0, epoch, now, 480, error), None);
        assert_eq!(track.packet_frame(epoch, epoch, now, 480, 0), Some(0));
        assert_eq!(track.packet_frame(0, epoch, now, 480, error), Some(480));
        assert_eq!(track.packet_frame(0, epoch, now, 480, error), Some(960));
        assert_eq!(
            track.packet_frame(0, epoch, now, 480, error | discontinuity),
            None
        );
        assert_eq!(track.packet_frame(0, epoch, now, 480, error), None);
    }
    #[test]
    fn qpc_mix_is_aligned_replaces_duplicates_and_keeps_quiet_tracks() {
        let mut mixer = Mixer::new();
        let mut tracks = [Timeline::new(0), Timeline::new(0)];
        tracks[0].put(1, [0.25, 0.1]);
        tracks[0].put(1, [0.25, 0.1]); // overlapping packet from same endpoint
        tracks[1].put(1, [0.125, -0.1]);
        tracks[1].put(2, [0.25, 0.25]);
        let mut data = [1u8; 3 * FRAME_BYTES];
        mixer.output(&mut data, &mut tracks, 1.0);
        assert_eq!(read_stereo(&data, 0), [0.0, 0.0]);
        assert_eq!(read_stereo(&data, 1), [0.375, 0.0]);
        assert_eq!(read_stereo(&data, 2), [0.25, 0.25]);
        assert_eq!(mixer.sent, 3);
    }
    #[test]
    fn hotplug_drops_old_samples_and_keeps_global_clock() {
        let mut mixer = Mixer::new();
        let mut tracks = vec![Timeline::new(0)];
        tracks[0].put(2, [0.8, 0.8]);
        let mut data = [1u8; FRAME_BYTES];
        mixer.output(&mut data, &mut tracks, 1.0);
        tracks.clear(); // removed device: stale queued audio cannot leak
        mixer.output(&mut data, &mut tracks, 1.0);
        assert_eq!(read_stereo(&data, 0), [0.0, 0.0]);
        tracks.push(Timeline::new(mixer.sent));
        tracks[0].put(0, [0.9, 0.9]); // old timestamp rejected
        tracks[0].put(2, [0.125, -0.125]);
        mixer.output(&mut data, &mut tracks, 1.0);
        assert_eq!(read_stereo(&data, 0), [0.125, -0.125]);
        assert_eq!(mixer.sent, 3);
    }
    #[test]
    fn stereo_limiter_handles_simultaneous_loud_output_and_invalid_samples() {
        assert_eq!(finite_sample(f32::NAN), 0.0);
        assert_eq!(finite_sample(f32::INFINITY), 0.0);
        let mut mixer = Mixer::new();
        let mut tracks = [Timeline::new(0), Timeline::new(0)];
        tracks[0].put(0, [0.75, 0.375]);
        tracks[1].put(0, [0.75, 0.375]);
        let mut data = [0u8; FRAME_BYTES];
        mixer.output(&mut data, &mut tracks, 2.0);
        let samples = read_stereo(&data, 0);
        assert!(samples[0].abs() <= 0.98 && samples[0] > 0.97);
        assert!((samples[1] - samples[0] * 0.5).abs() < 0.00001);
        mixer.output(&mut data, &mut tracks, 0.0);
        assert_eq!(read_stereo(&data, 0), [0.0, 0.0]);
    }
    #[test]
    fn active_output_ids_are_unique_default_first_and_bounded() {
        let mut outputs: Vec<_> = (0..MAX_OUTPUTS + 2)
            .map(|i| (format!("device-{i:02}"), i))
            .collect();
        outputs.push(("z-default".into(), 99));
        outputs.push(("z-default".into(), 99));
        let (outputs, limited) = ordered_outputs(outputs, Some("z-default"));
        assert!(limited);
        assert_eq!(outputs.len(), MAX_OUTPUTS);
        assert_eq!(outputs[0].0, "z-default");
        assert_eq!(
            outputs.iter().filter(|(id, _)| id == "z-default").count(),
            1
        );
    }
    #[test]
    #[ignore = "explicitly authorized neutral audio-only tone; private audio closed; no screen/mic"]
    fn controlled_default_and_all_loopback_fixture() -> Result<()> {
        use std::sync::Mutex;
        ensure!(
            std::env::var("RUSTYCLIP_TEST_ALL_LOOPBACK").as_deref() == Ok("1"),
            "explicit authorization for generated tone and playback-only capture required"
        );
        #[derive(Default)]
        struct Measurements {
            frames: u64,
            energy: [f64; 2],
            in_phase: [f64; 2],
            quadrature: [f64; 2],
            peak: f64,
        }
        #[derive(Default, Clone)]
        struct MeterSink(Arc<Mutex<Measurements>>);
        impl Write for MeterSink {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                let mut m = self
                    .0
                    .lock()
                    .map_err(|_| std::io::Error::other("fixture measurement lock unavailable"))?;
                for frame in data.chunks_exact(FRAME_BYTES) {
                    let phase = m.frames as f64 * 440.0 * std::f64::consts::TAU / RATE as f64;
                    for channel in 0..2 {
                        let offset = channel * 4;
                        let sample =
                            f32::from_le_bytes(frame[offset..offset + 4].try_into().unwrap())
                                as f64;
                        m.energy[channel] += sample * sample;
                        m.in_phase[channel] += sample * phase.cos();
                        m.quadrature[channel] += sample * phase.sin();
                        m.peak = m.peak.max(sample.abs());
                    }
                    m.frames += 1;
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut passes = [false; 2];
        for (index, all) in [false, true].into_iter().enumerate() {
            let sink = MeterSink::default();
            let mut worker = AudioBridge::spawn(sink.clone(), 1.0, None, all)?;
            thread::sleep(Duration::from_secs(3));
            let endpoints = worker.active_outputs();
            let live_peak = worker.peak();
            worker.join();
            let m = sink
                .0
                .lock()
                .map_err(|_| anyhow::anyhow!("fixture measurement lock unavailable"))?;
            let n = (m.frames.max(1)) as f64;
            let rms = ((m.energy[0] + m.energy[1]) / (2.0 * n)).sqrt();
            let amplitude = (0..2)
                .map(|i| 2.0 * m.in_phase[i].hypot(m.quadrature[i]) / n)
                .fold(0.0f64, f64::max);
            eprintln!("{} outputs={} frames={} RMS={:.7} measured_peak={:.7} live_peak={:?} tone440={:.7}", if all {"all"} else {"default"}, endpoints,m.frames,rms,m.peak,live_peak,amplitude);
            passes[index] =
                endpoints > 0 && m.frames > 2 * RATE && rms > 0.0001 && amplitude > 0.0001;
        }
        ensure!(
            passes[0] && passes[1],
            "generated 440Hz fixture missing in one or both modes: default={}, all={}",
            passes[0],
            passes[1]
        );
        Ok(())
    }

    #[test]
    #[ignore = "only when an approved 440Hz fixture is playing through the default output"]
    fn wasapi_fixture() -> Result<()> {
        use std::sync::Mutex;
        ensure!(
            std::env::var("RIMFALL_TEST_LOOPBACK").as_deref() == Ok("1"),
            "explicit loopback test authorization needed"
        );
        #[derive(Default, Clone)]
        struct Stats(Arc<Mutex<(usize, f64, f64, f64)>>);
        impl Write for Stats {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let mut s = self
                    .0
                    .lock()
                    .map_err(|_| std::io::Error::other("stats poisoned"))?;
                for frame in bytes.chunks_exact(FRAME_BYTES) {
                    let v = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as f64;
                    let phase = s.0 as f64 * 440.0 * std::f64::consts::TAU / RATE as f64;
                    s.0 += 1;
                    s.1 += v * v;
                    s.2 += v * phase.cos();
                    s.3 += v * phase.sin();
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let stats = Stats::default();
        let mut worker = AudioBridge::spawn(stats.clone(), 1.0, None, false)?;
        thread::sleep(Duration::from_secs(3));
        worker.join();
        let (n, p, c, s) = *stats
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("stats poisoned"))?;
        ensure!(n > 2 * RATE as usize, "loopback timeline starved");
        let rms = (p / n as f64).sqrt();
        let tone = 2.0 * c.hypot(s) / n as f64;
        eprintln!("loopback samples={n}, RMS={rms:.5}, 440Hz amplitude={tone:.5}");
        ensure!(
            rms > 0.0001 && tone > 0.0001,
            "approved playback tone was not captured"
        );
        Ok(())
    }
}
