//! Opt-in offline voice activation. Native capture and recognition have no
//! recording/Drive dependencies and never save or transmit microphone samples.
use crate::{
    config::VoiceOptions, ui_model::VoiceStatus, voice_mic::MicSession, voice_vosk::VoskListener,
};
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError},
    time::{Duration, Instant},
};

const DEBOUNCE: Duration = Duration::from_secs(3);
const TEST_DURATION: Duration = Duration::from_secs(12);
const HEALTH_INTERVAL: Duration = Duration::from_secs(2);
const READ_WAIT: Duration = Duration::from_millis(100);
const MAX_RETRY: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum VoiceCommand {
    Configure(VoiceOptions),
    ScanDevices,
    Test,
    Shutdown,
}
#[derive(Debug)]
pub enum VoiceEvent {
    State(VoiceStatus, String),
    Level(Option<u8>),
    Devices(Vec<(String, String)>),
    Clip(VoiceOptions),
}

#[derive(Default)]
struct Gate {
    last: Option<Instant>,
    test: Option<Instant>,
}
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Clip,
    TestPassed,
    TestTimedOut,
    Suppress,
}
impl Gate {
    fn start_test(&mut self, now: Instant) {
        self.test = Some(now + TEST_DURATION);
    }
    fn timeout(&mut self, now: Instant) -> bool {
        if self.test.is_some_and(|t| now >= t) {
            self.test = None;
            self.last = Some(now);
            true
        } else {
            false
        }
    }
    fn detected(&mut self, now: Instant) -> Decision {
        if self.test.is_some() {
            if self.timeout(now) {
                return Decision::TestTimedOut;
            }
            self.test = None;
            self.last = Some(now);
            return Decision::TestPassed;
        }
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < DEBOUNCE)
        {
            return Decision::Suppress;
        }
        self.last = Some(now);
        Decision::Clip
    }
}
fn emit(on: &mut impl FnMut(VoiceEvent), state: VoiceStatus, detail: &str) {
    on(VoiceEvent::State(state, detail.into()));
}
fn clear_capture(
    mic: &mut Option<MicSession>,
    engine: &mut Option<VoskListener>,
    pcm: &mut Vec<i16>,
) {
    *mic = None; // Stop/release the actual microphone first.
    *engine = None;
    pcm.fill(0);
    pcm.clear();
}
fn delay_retry(retry: &mut Instant, backoff: &mut Duration) {
    *retry = Instant::now() + *backoff;
    *backoff = (*backoff * 2).min(MAX_RETRY);
}

pub fn run(rx: Receiver<VoiceCommand>, mut on: impl FnMut(VoiceEvent)) {
    let mut options = VoiceOptions::default();
    options.enabled = false;
    let mut engine: Option<VoskListener> = None;
    let mut mic: Option<MicSession> = None;
    let mut pcm = Vec::<i16>::with_capacity(16_000);
    let mut gate = Gate::default();
    let mut retry = Instant::now();
    let mut backoff = Duration::from_secs(1);
    let mut health = Instant::now();
    let mut meter_at = Instant::now();
    let mut previous_level = None;
    let mut transient_until: Option<Instant> = None;
    let mut last_tick = Instant::now();
    emit(&mut on, VoiceStatus::Disabled, "Voice clipping is off.");
    loop {
        // Disabled mode blocks instead of polling or allocating a recognizer.
        let cmd = if !options.enabled {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break,
            }
        } else if mic.is_none() && Instant::now() < retry {
            match rx.recv_timeout(
                retry
                    .saturating_duration_since(Instant::now())
                    .min(READ_WAIT),
            ) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => None,
            }
        } else {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => None,
            }
        };
        match cmd {
            Some(VoiceCommand::Shutdown) => break,
            Some(VoiceCommand::Configure(new)) => {
                if new != options {
                    clear_capture(&mut mic, &mut engine, &mut pcm);
                    options = new;
                    gate = Gate::default();
                    transient_until = None;
                    on(VoiceEvent::Level(None));
                    previous_level = None;
                    retry = Instant::now();
                    backoff = Duration::from_secs(1);
                    if options.enabled {
                        emit(
                            &mut on,
                            VoiceStatus::Starting,
                            "Starting the local voice recognizer.",
                        );
                    } else {
                        emit(&mut on, VoiceStatus::Disabled, "Voice clipping is off.");
                    }
                }
                continue;
            }
            Some(VoiceCommand::ScanDevices) => {
                let devices = crate::voice_mic::list_devices().unwrap_or_default();
                on(VoiceEvent::Devices(devices));
                // A manual refresh can recover quickly after a disconnected device.
                if options.enabled && mic.is_none() {
                    retry = Instant::now();
                }
                continue;
            }
            Some(VoiceCommand::Test) => {
                if !options.enabled {
                    continue;
                }
                if mic.is_some() && engine.is_some() {
                    if engine.as_mut().is_some_and(|e| e.reset().is_ok())
                        && mic.as_mut().is_some_and(|m| m.reset().is_ok())
                    {
                        pcm.fill(0);
                        pcm.clear();
                        gate.start_test(Instant::now());
                        transient_until = None;
                        emit(
                            &mut on,
                            VoiceStatus::Testing,
                            "Say your activation phrase. This test will not save a clip.",
                        );
                    } else {
                        clear_capture(&mut mic, &mut engine, &mut pcm);
                        emit(
                            &mut on,
                            VoiceStatus::Unavailable,
                            "Voice test could not start. Reconnecting.",
                        );
                        delay_retry(&mut retry, &mut backoff);
                    }
                } else {
                    emit(
                        &mut on,
                        VoiceStatus::Unavailable,
                        "Voice test needs an available microphone and verified VoicePack.",
                    );
                }
                continue;
            }
            None => {}
        }
        if !options.enabled {
            continue;
        }
        let now = Instant::now();
        if now.saturating_duration_since(last_tick) > Duration::from_secs(10) && mic.is_some() {
            // Sleep/wake or stalled driver: never use a partially retained utterance.
            mic = None;
            if let Some(e) = engine.as_mut() {
                if e.reset().is_err() {
                    engine = None
                }
            }
            pcm.fill(0);
            pcm.clear();
            gate = Gate::default();
            transient_until = None;
            retry = now;
            on(VoiceEvent::Level(None));
            previous_level = None;
        }
        last_tick = now;
        if mic.is_none() {
            if now < retry {
                continue;
            }
            if options.validate().is_err() {
                emit(
                    &mut on,
                    VoiceStatus::Unavailable,
                    "Voice settings are invalid. Review the activation phrase and sensitivity.",
                );
                retry = now + MAX_RETRY;
                continue;
            }
            if engine.is_none() {
                let result = crate::voice_vosk::default_pack()
                    .and_then(|p| VoskListener::open(&p, &options.phrase, options.sensitivity));
                match result {
                    Ok(e) => {
                        engine = Some(e);
                        retry = Instant::now();
                    }
                    Err(_) => {
                        emit(&mut on,VoiceStatus::Unavailable,"Offline VoicePack is missing or could not be verified. Install the approved voice component next to RustyClip.");
                        delay_retry(&mut retry, &mut backoff);
                    }
                }
                // Check queued disable/shutdown before ever opening the mic.
                continue;
            }
            match MicSession::open(options.microphone.as_deref()) {
                Ok(m) => {
                    mic = Some(m);
                    backoff = Duration::from_secs(1);
                    health = Instant::now() + HEALTH_INTERVAL;
                    last_tick = Instant::now();
                    emit(
                        &mut on,
                        VoiceStatus::Listening,
                        "Listening locally for your activation phrase.",
                    );
                }
                Err(_) => {
                    emit(&mut on,VoiceStatus::Unavailable,"Microphone unavailable. Check your Windows microphone permission or device selection.");
                    on(VoiceEvent::Level(None));
                    previous_level = None;
                    delay_retry(&mut retry, &mut backoff);
                }
            }
            continue;
        }
        let now = Instant::now();
        if now >= health {
            health = now + HEALTH_INTERVAL;
            if !mic.as_ref().is_some_and(|m| {
                m.still_selected(options.microphone.as_deref())
                    .unwrap_or(false)
            }) {
                mic = None;
                if let Some(e) = engine.as_mut() {
                    if e.reset().is_err() {
                        engine = None
                    }
                }
                pcm.fill(0);
                pcm.clear();
                gate = Gate::default();
                transient_until = None;
                retry = now;
                on(VoiceEvent::Level(None));
                previous_level = None;
                emit(
                    &mut on,
                    VoiceStatus::Starting,
                    "Microphone changed; reconnecting.",
                );
                continue;
            }
        }
        if gate.timeout(now) {
            emit(
                &mut on,
                VoiceStatus::TestTimedOut,
                "No command detected. Try again or adjust sensitivity.",
            );
            transient_until = Some(now + DEBOUNCE);
        }
        if transient_until.is_some_and(|t| now >= t) {
            transient_until = None;
            emit(
                &mut on,
                VoiceStatus::Listening,
                "Listening locally for your activation phrase.",
            );
        }
        let result = mic
            .as_mut()
            .expect("active microphone")
            .read(READ_WAIT, &mut pcm);
        if result.is_err() {
            mic = None;
            if let Some(e) = engine.as_mut() {
                if e.reset().is_err() {
                    engine = None
                }
            }
            pcm.fill(0);
            pcm.clear();
            gate = Gate::default();
            transient_until = None;
            on(VoiceEvent::Level(None));
            previous_level = None;
            emit(
                &mut on,
                VoiceStatus::Unavailable,
                "Microphone disconnected. Reconnecting automatically.",
            );
            delay_retry(&mut retry, &mut backoff);
            continue;
        }
        let now = Instant::now();
        if now >= meter_at {
            meter_at = now + Duration::from_millis(125);
            let value = mic.as_ref().and_then(MicSession::level);
            if previous_level != value {
                on(VoiceEvent::Level(value));
                previous_level = value;
            }
        }
        let mut failed = false;
        let mut recognition_stall = false;
        // Small bounded chunks keep command checks responsive and match WAV QA.
        for chunk in pcm.chunks(320) {
            let at = Instant::now();
            match engine.as_mut().expect("active recognizer").feed(chunk) {
                Ok(true) => {
                    let now = Instant::now();
                    match gate.detected(now) {
                        Decision::Clip => {
                            emit(&mut on, VoiceStatus::Detected, "Voice command detected.");
                            on(VoiceEvent::Clip(options.clone()));
                            transient_until = Some(now + DEBOUNCE);
                        }
                        Decision::TestPassed => {
                            emit(
                                &mut on,
                                VoiceStatus::TestPassed,
                                "Command detected. No clip was saved in test mode.",
                            );
                            transient_until = Some(now + DEBOUNCE);
                        }
                        Decision::TestTimedOut => {
                            emit(
                                &mut on,
                                VoiceStatus::TestTimedOut,
                                "No command detected before the test ended.",
                            );
                            transient_until = Some(now + DEBOUNCE);
                        }
                        Decision::Suppress => {}
                    }
                }
                Ok(false) => {}
                Err(_) => {
                    failed = true;
                    break;
                }
            }
            // Verification may outlast the capture driver's small event buffer.
            // Discard any stale remainder and restart the recognition-only stream;
            // never splice old and new microphone packets into another command.
            if at.elapsed() > Duration::from_millis(250) {
                recognition_stall = true;
                break;
            }
        }
        pcm.fill(0);
        pcm.clear();
        if recognition_stall && !failed {
            failed = !(mic.as_mut().is_some_and(|m| m.reset().is_ok())
                && engine.as_mut().is_some_and(|e| e.reset().is_ok()));
        }
        if failed {
            clear_capture(&mut mic, &mut engine, &mut pcm);
            gate = Gate::default();
            transient_until = None;
            emit(
                &mut on,
                VoiceStatus::Unavailable,
                "Local recognition stopped. Retrying without interrupting recording.",
            );
            on(VoiceEvent::Level(None));
            previous_level = None;
            delay_retry(&mut retry, &mut backoff);
        }
    }
    clear_capture(&mut mic, &mut engine, &mut pcm);
    on(VoiceEvent::Level(None));
    emit(&mut on, VoiceStatus::Disabled, "Voice clipping is off.");
}

#[cfg(test)]
pub(crate) struct FixtureEvaluator {
    listener: VoskListener,
}
#[cfg(test)]
impl FixtureEvaluator {
    pub(crate) fn new(options: &VoiceOptions) -> anyhow::Result<Self> {
        let pack = std::env::var_os("RUSTYCLIP_TEST_VOSK_PACK")
            .map(std::path::PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("Explicit RUSTYCLIP_TEST_VOSK_PACK required"))?;
        Ok(Self {
            listener: VoskListener::open(&pack, &options.phrase, options.sensitivity)?,
        })
    }
    pub(crate) fn recognize(&mut self, path: &std::path::Path) -> anyhow::Result<bool> {
        use anyhow::ensure;
        let b = std::fs::read(path)?;
        ensure!(
            b.len() <= 16_000 * 2 * 25 + 4096
                && b.len() >= 12
                && &b[..4] == b"RIFF"
                && &b[8..12] == b"WAVE",
            "Invalid bounded WAV fixture"
        );
        let mut position = 12usize;
        let mut valid = false;
        let mut data = None;
        while position + 8 <= b.len() {
            let len = u32::from_le_bytes(b[position + 4..position + 8].try_into()?) as usize;
            let start = position + 8;
            let end = start
                .checked_add(len)
                .filter(|n| *n <= b.len())
                .ok_or_else(|| anyhow::anyhow!("Truncated WAV chunk"))?;
            match &b[position..position + 4] {
                b"fmt " => {
                    let f = &b[start..end];
                    ensure!(f.len() >= 16, "Invalid WAV format");
                    valid = u16::from_le_bytes(f[0..2].try_into()?) == 1
                        && u16::from_le_bytes(f[2..4].try_into()?) == 1
                        && u32::from_le_bytes(f[4..8].try_into()?) == 16000
                        && u16::from_le_bytes(f[14..16].try_into()?) == 16;
                }
                b"data" => data = Some(&b[start..end]),
                _ => {}
            }
            position = end + (len & 1);
        }
        let data = data.ok_or_else(|| anyhow::anyhow!("Missing WAV data"))?;
        ensure!(
            valid && data.len() % 2 == 0,
            "Fixture must be 16kHz mono PCM16"
        );
        self.listener.reset()?;
        let mut accepted = false;
        let mut chunk = [0_i16; 320];
        let realtime = std::env::var_os("RUSTYCLIP_TEST_VOICE_REALTIME").is_some();
        let started = Instant::now();
        let mut frames = 0usize;
        for bytes in data.chunks(640) {
            let n = bytes.len() / 2;
            for (i, x) in bytes.chunks_exact(2).enumerate() {
                chunk[i] = i16::from_le_bytes([x[0], x[1]]);
            }
            frames += n;
            if realtime {
                let at = started + Duration::from_secs_f64(frames as f64 / 16000.);
                std::thread::sleep(at.saturating_duration_since(Instant::now()));
            }
            let result = self.listener.feed(&chunk[..n])?;
            if result && !accepted && realtime {
                println!("fixture_detection_pcm_ms={:.1} fixture_detection_wall_ms={:.1} final_flush=false",frames as f64/16.,started.elapsed().as_secs_f64()*1000.);
            }
            accepted |= result;
        }
        let result = self.listener.finish()?;
        if result && !accepted && realtime {
            println!(
                "fixture_detection_pcm_ms={:.1} fixture_detection_wall_ms={:.1} final_flush=true",
                frames as f64 / 16.,
                started.elapsed().as_secs_f64() * 1000.
            );
        }
        accepted |= result;
        chunk.fill(0);
        Ok(accepted)
    }
}
#[cfg(test)]
pub(crate) fn recognize_wav_fixture(
    path: &std::path::Path,
    options: &VoiceOptions,
) -> anyhow::Result<bool> {
    FixtureEvaluator::new(options)?.recognize(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_gate_never_exports_and_suppresses_duplicate() {
        let mut g = Gate::default();
        let now = Instant::now();
        g.start_test(now);
        assert_eq!(g.detected(now), Decision::TestPassed);
        assert_eq!(
            g.detected(now + Duration::from_millis(1)),
            Decision::Suppress
        );
        assert_eq!(g.detected(now + DEBOUNCE), Decision::Clip);
    }
    #[test]
    fn late_test_never_exports() {
        let mut g = Gate::default();
        let now = Instant::now();
        g.start_test(now);
        assert_eq!(g.detected(now + TEST_DURATION), Decision::TestTimedOut);
        assert_eq!(g.detected(now + TEST_DURATION), Decision::Suppress);
    }
    #[test]
    fn disabled_worker_never_opens_audio_or_models() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(VoiceCommand::Configure(VoiceOptions::default()))
            .unwrap();
        tx.send(VoiceCommand::Test).unwrap();
        tx.send(VoiceCommand::Shutdown).unwrap();
        let mut events = vec![];
        run(rx, |e| events.push(e));
        assert!(events.iter().all(|e| matches!(
            e,
            VoiceEvent::State(VoiceStatus::Disabled, _) | VoiceEvent::Level(None)
        )));
    }
}
