//! Dedicated event-driven microphone stream for offline voice recognition.
//! No playback/loopback flag, recording, file I/O, network, or persisted audio.
use anyhow::{bail, ensure, Context, Result};
use std::{
    marker::PhantomData,
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, PCWSTR, PWSTR},
    Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Foundation::HANDLE,
        Media::Audio::{
            eCapture, eConsole, Handset, Headset, IAudioCaptureClient, IAudioClient, IMMDevice,
            IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator, Microphone,
            PKEY_AudioEndpoint_FormFactor, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY,
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            AUDCLNT_STREAMFLAGS_NOPERSIST, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            DEVICE_STATE_ACTIVE, WAVEFORMATEX,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
            StructuredStorage::{
                PropVariantClear, PropVariantToStringAlloc, PropVariantToUInt32, PROPVARIANT,
            },
            CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
        },
    },
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{CreateEventW, WaitForSingleObject},
};

pub const SAMPLE_RATE: u32 = 16_000;
pub const MAX_READ_FRAMES: usize = SAMPLE_RATE as usize; // ≤ one second / 32 KiB.
const MAX_ENDPOINTS: u32 = 128;
const MAX_PACKETS_PER_READ: usize = 128;
const MAX_WAIT: Duration = Duration::from_millis(250);
const STALL_TIMEOUT: Duration = Duration::from_secs(5);
const LEGACY_PREFIX: &str =
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Speech\\AudioInput\\TokenEnums\\MMAudioIn\\";

struct Apartment;
impl Apartment {
    fn enter() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}
struct ComString(PWSTR);
impl ComString {
    fn text(&self) -> Result<String> {
        ensure!(
            !self.0 .0.is_null(),
            "Missing microphone endpoint property."
        );
        let value = unsafe { self.0.to_string()? };
        ensure!(
            value.len() <= 2048,
            "Microphone endpoint property too large."
        );
        Ok(value)
    }
}
impl Drop for ComString {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 .0.cast())) };
        }
    }
}
struct Property(PROPVARIANT);
impl Drop for Property {
    fn drop(&mut self) {
        unsafe {
            let _ = PropVariantClear(&mut self.0);
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Accept the earlier SAPI token format or an opaque Core Audio ID. The
/// resulting string is passed ONLY to IMMDeviceEnumerator::GetDevice and is
/// subsequently checked against the actual, active capture endpoint ID.
fn selection_endpoint(selection: &str) -> Result<&str> {
    ensure!(
        selection.len() <= 1024 && !selection.chars().any(char::is_control),
        "Invalid microphone device ID."
    );
    let id = if selection
        .get(..LEGACY_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(LEGACY_PREFIX))
    {
        &selection[LEGACY_PREFIX.len()..]
    } else {
        selection
    };
    ensure!(
        !id.is_empty() && id.trim() == id && !id.contains(['/', '\\']),
        "Invalid microphone device ID."
    );
    Ok(id)
}

fn endpoint_id(device: &IMMDevice) -> Result<String> {
    let owned = ComString(unsafe { device.GetId()? });
    let text = owned.text()?;
    ensure!(
        selection_endpoint(&text)? == text,
        "Invalid native microphone endpoint ID."
    );
    Ok(text)
}
fn microphone_label(name: &str) -> bool {
    let lower = name.to_lowercase();
    ![
        "stereo mix",
        "wave out mix",
        "waveout mix",
        "what u hear",
        "what you hear",
        "loopback",
        "monitor of",
        "cable output",
        "virtual audio cable",
    ]
    .iter()
    .any(|blocked| lower.contains(blocked))
}
fn label_and_check(device: &IMMDevice) -> Result<String> {
    ensure!(
        unsafe { device.GetState()? } == DEVICE_STATE_ACTIVE,
        "Selected microphone unavailable."
    );
    let endpoint: IMMEndpoint = device.cast()?;
    ensure!(
        unsafe { endpoint.GetDataFlow()? } == eCapture,
        "Selected device is not a capture endpoint."
    );
    let store = unsafe { device.OpenPropertyStore(STGM_READ)? };
    let form = Property(unsafe { store.GetValue(&PKEY_AudioEndpoint_FormFactor)? });
    let factor = unsafe { PropVariantToUInt32(&form.0)? };
    ensure!(
        [Microphone.0 as u32, Headset.0 as u32, Handset.0 as u32].contains(&factor),
        "Selected capture device is not a microphone."
    );
    let name = Property(unsafe { store.GetValue(&PKEY_Device_FriendlyName)? });
    let full = ComString(unsafe { PropVariantToStringAlloc(&name.0)? }).text()?;
    ensure!(
        microphone_label(&full),
        "Playback mix and loopback devices are unsupported."
    );
    let label: String = full.chars().filter(|c| !c.is_control()).take(120).collect();
    let label = label.trim().to_owned();
    ensure!(!label.is_empty(), "Missing microphone display name.");
    Ok(label)
}
fn create_enumerator() -> Result<IMMDeviceEnumerator> {
    Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? })
}
fn select_device(
    enumerator: &IMMDeviceEnumerator,
    selection: Option<&str>,
) -> Result<(IMMDevice, String)> {
    let explicit = selection.map(selection_endpoint).transpose()?;
    let device = if let Some(id) = explicit {
        let id = wide(id);
        unsafe { enumerator.GetDevice(PCWSTR(id.as_ptr()))? }
    } else {
        unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)? }
    };
    let _label = label_and_check(&device)?;
    let actual = endpoint_id(&device)?;
    ensure!(
        explicit.is_none_or(|id| actual.eq_ignore_ascii_case(id)),
        "Windows returned a different microphone."
    );
    Ok((device, actual))
}

/// Read-only metadata enumeration. No microphone audio client is opened.
pub fn list_devices() -> Result<Vec<(String, String)>> {
    let _apartment = Apartment::enter()?;
    let enumerator = create_enumerator()?;
    let collection = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
    let count = unsafe { collection.GetCount()? }.min(MAX_ENDPOINTS);
    let mut devices: Vec<(String, String)> = Vec::new();
    for index in 0..count {
        let Ok(device) = (unsafe { collection.Item(index) }) else {
            continue;
        };
        let Ok(label) = label_and_check(&device) else {
            continue;
        };
        let Ok(id) = endpoint_id(&device) else {
            continue;
        };
        if !devices.iter().any(|(old, _)| old.eq_ignore_ascii_case(&id)) {
            devices.push((id, label));
        }
    }
    devices.sort_by(|a, b| {
        a.1.to_lowercase()
            .cmp(&b.1.to_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    });
    // Keep distinct physical endpoints selectable even if names are identical.
    let mut begin = 0;
    while begin < devices.len() {
        let label = devices[begin].1.to_lowercase();
        let mut end = begin + 1;
        while end < devices.len() && devices[end].1.to_lowercase() == label {
            end += 1;
        }
        if end - begin > 1 {
            for (index, (_, name)) in devices[begin..end].iter_mut().enumerate() {
                *name = format!("{name} ({})", index + 1);
            }
        }
        begin = end;
    }
    Ok(devices)
}

struct AudioEvent(windows_sys::Win32::Foundation::HANDLE);
impl AudioEvent {
    fn new() -> Result<Self> {
        // Auto-reset, initially nonsignaled, no named/global event.
        let handle = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(handle))
    }
    fn wait(&self, timeout: Duration) -> Result<bool> {
        let millis = timeout.min(MAX_WAIT).as_millis() as u32;
        match unsafe { WaitForSingleObject(self.0, millis) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            WAIT_FAILED => Err(std::io::Error::last_os_error().into()),
            _ => bail!("Unexpected microphone event wait result."),
        }
    }
}
impl Drop for AudioEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn append_packet(out: &mut Vec<i16>, frames: usize, bytes: Option<&[u8]>) -> Result<()> {
    ensure!(
        frames <= MAX_READ_FRAMES.saturating_sub(out.len()),
        "Microphone packet exceeds the bounded read capacity."
    );
    if let Some(bytes) = bytes {
        ensure!(bytes.len() == frames * 2, "Invalid microphone PCM packet.");
        out.extend(
            bytes
                .chunks_exact(2)
                .map(|p| i16::from_le_bytes([p[0], p[1]])),
        );
    } else {
        out.resize(out.len() + frames, 0);
    }
    Ok(())
}
fn peak_level(samples: &[i16]) -> Option<u8> {
    let peak = samples.iter().map(|&s| i32::from(s).abs()).max()?;
    Some(((peak * 100 + 16_384) / 32_768).min(100) as u8)
}

/// All Windows COM audio interfaces live on the calling voice worker thread.
/// This type is intentionally !Send/!Sync so COM cannot be shut down elsewhere.
pub struct MicSession {
    // Drop capture service/client before event handle; apartment last.
    capture: IAudioCaptureClient,
    client: IAudioClient,
    enumerator: IMMDeviceEnumerator,
    event: AudioEvent,
    endpoint: String,
    first_packet: bool,
    last_packet: Instant,
    level: Option<u8>,
    _thread: PhantomData<Rc<()>>,
    _apartment: Apartment,
}

impl MicSession {
    /// Explicit input is resolved exactly. There is never a fallback to any
    /// other microphone, rendering output, stereo mix or loopback.
    pub fn open(selection: Option<&str>) -> Result<Self> {
        let apartment = Apartment::enter()?;
        let enumerator = create_enumerator()?;
        let (device, endpoint) = select_device(&enumerator, selection)?;
        let event = AudioEvent::new()?;
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
        let format = WAVEFORMATEX {
            wFormatTag: 1, // WAVE_FORMAT_PCM (signed 16-bit little-endian)
            nChannels: 1,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // Shared event-driven mode: both duration and periodicity must be zero.
        // Windows audio engine resamples and downmixes only the selected eCapture
        // endpoint. Intentionally omit AUDCLNT_STREAMFLAGS_LOOPBACK.
        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                        | AUDCLNT_STREAMFLAGS_NOPERSIST,
                    0,
                    0,
                    &format,
                    None,
                )
                .context("initialize selected microphone at 16 kHz mono PCM")?;
            client.SetEventHandle(HANDLE(event.0))?;
        }
        let frames = unsafe { client.GetBufferSize()? } as usize;
        ensure!(
            frames > 0 && frames <= MAX_READ_FRAMES,
            "Microphone buffer exceeds the bounded capture size."
        );
        let capture: IAudioCaptureClient = unsafe { client.GetService()? };
        unsafe { client.Start()? };
        Ok(Self {
            capture,
            client,
            enumerator,
            event,
            endpoint,
            first_packet: true,
            last_packet: Instant::now(),
            level: None,
            _thread: PhantomData,
            _apartment: apartment,
        })
    }

    /// Waits on a Win32 audio event, reuses a bounded sample vector, and drains
    /// complete packets. The caller must zero the samples immediately after
    /// consuming them. A transient capture fault/discontinuity returns an error
    /// so the recognition generation can be reset and retried.
    pub fn read(&mut self, timeout: Duration, out: &mut Vec<i16>) -> Result<()> {
        // Remove previous sensitive PCM contents even when the next wait times out.
        out.fill(0);
        out.clear();
        self.level = None;
        let result = self.read_packets(timeout, out);
        if result.is_err() {
            // Even a late packet/endpoint failure must erase partial PCM.
            out.fill(0);
            out.clear();
            self.level = None;
        }
        result
    }

    fn read_packets(&mut self, timeout: Duration, out: &mut Vec<i16>) -> Result<()> {
        if out.capacity() < MAX_READ_FRAMES {
            out.try_reserve_exact(MAX_READ_FRAMES)?;
        }
        // Already queued packets may remain after a bounded previous drain.
        let pending = unsafe { self.capture.GetNextPacketSize()? };
        if pending == 0 && !self.event.wait(timeout)? {
            ensure!(
                self.last_packet.elapsed() < STALL_TIMEOUT,
                "Microphone stream stalled."
            );
            return Ok(());
        }
        for _ in 0..MAX_PACKETS_PER_READ {
            let pending = unsafe { self.capture.GetNextPacketSize()? } as usize;
            if pending == 0 {
                break;
            }
            ensure!(pending <= MAX_READ_FRAMES, "Oversized microphone packet.");
            if pending > MAX_READ_FRAMES - out.len() {
                // Leave remaining complete packets to the next read.
                break;
            }
            let mut data = ptr::null_mut();
            let mut count = 0u32;
            let mut flags = 0u32;
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut count, &mut flags, None, None)?
            };
            // ReleaseBuffer must occur precisely once for every successful
            // GetBuffer, including malformed, silent, discontinuous packets.
            let packet = (|| -> Result<()> {
                let frames = count as usize;
                ensure!(
                    frames <= MAX_READ_FRAMES - out.len(),
                    "Oversized microphone PCM data."
                );
                if frames == 0 {
                    return Ok(());
                }
                let discontinuity = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
                // The first packet may carry a driver startup discontinuity.
                ensure!(
                    !discontinuity || self.first_packet,
                    "Microphone stream discontinuity."
                );
                self.first_packet = false;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    append_packet(out, frames, None)?;
                } else {
                    ensure!(!data.is_null(), "Missing microphone PCM data.");
                    let bytes = unsafe { std::slice::from_raw_parts(data, frames * 2) };
                    append_packet(out, frames, Some(bytes))?;
                }
                Ok(())
            })();
            let release = unsafe { self.capture.ReleaseBuffer(count) };
            if let Err(error) = packet.and_then(|_| release.map_err(anyhow::Error::from)) {
                out.fill(0);
                out.clear();
                return Err(error);
            }
            if count > 0 {
                self.last_packet = Instant::now();
            }
        }
        self.level = peak_level(out);
        ensure!(
            self.last_packet.elapsed() < STALL_TIMEOUT,
            "Microphone stream stalled."
        );
        Ok(())
    }

    /// Purge queued capture packets when changing test/listen generations.
    /// This does not open a different endpoint or touch recording audio.
    pub fn reset(&mut self) -> Result<()> {
        unsafe {
            self.client.Stop()?;
            self.client.Reset()?;
            self.client.Start()?;
        }
        self.first_packet = true;
        self.last_packet = Instant::now();
        self.level = None;
        Ok(())
    }

    /// Meter from the most recent read, not an additional recording stream.
    pub fn level(&self) -> Option<u8> {
        self.level
    }

    /// A default device change, explicit selection change or lost endpoint
    /// invalidates the stream. Never switch silently while recognizing an utterance.
    pub fn still_selected(&self, selection: Option<&str>) -> Result<bool> {
        let (_, selected) = select_device(&self.enumerator, selection)?;
        Ok(selected.eq_ignore_ascii_case(&self.endpoint))
    }
}

impl Drop for MicSession {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = self.client.Reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_and_raw_device_ids_share_exact_endpoint() -> Result<()> {
        let raw = "{0.0.1.00000000}.{01234567-89ab-cdef-0123-456789abcdef}";
        let legacy = format!("{LEGACY_PREFIX}{raw}");
        assert_eq!(selection_endpoint(raw)?, raw);
        assert_eq!(selection_endpoint(&legacy)?, raw);
        assert!(selection_endpoint(LEGACY_PREFIX).is_err());
        assert!(selection_endpoint("C:\\private.wav").is_err());
        assert!(selection_endpoint("invalid\0device").is_err());
        assert!(selection_endpoint(" leading space").is_err());
        assert!(selection_endpoint(&"a".repeat(1025)).is_err());
        Ok(())
    }
    #[test]
    fn pcm_packets_have_exact_endianness_silence_and_capacity() -> Result<()> {
        let mut out = Vec::new();
        append_packet(&mut out, 3, Some(&[0x01, 0x00, 0x00, 0x80, 0xff, 0x7f]))?;
        assert_eq!(out, vec![1, -32768, 32767]);
        append_packet(&mut out, 2, None)?;
        assert_eq!(&out[3..], &[0, 0]);
        assert!(append_packet(&mut out, MAX_READ_FRAMES, None).is_err());
        assert!(append_packet(&mut out, 2, Some(&[0, 0])).is_err());
        assert_eq!(out.len(), 5);
        assert_eq!(peak_level(&out), Some(100));
        assert_eq!(peak_level(&[0; 10]), Some(0));
        assert_eq!(peak_level(&[]), None);
        Ok(())
    }
    #[test]
    fn rejects_known_loopback_device_labels() {
        for label in [
            "Stereo Mix (Realtek)",
            "Cable Output (VB Audio)",
            "Loopback device",
            "What U Hear",
        ] {
            assert!(!microphone_label(label));
        }
        assert!(microphone_label("Microphone Array (Realtek)"));
    }
}
