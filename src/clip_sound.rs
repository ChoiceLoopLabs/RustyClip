//! Original short two-note clip confirmation; no external file or process.
//! The buffer is process-static because asynchronous WinMM playback borrows it.
use std::sync::OnceLock;
use windows::{
    core::PCWSTR,
    Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_NOSTOP},
};

const SAMPLE_RATE: u32 = 24_000;
const SAMPLES: usize = 5_280; // 220 ms
const DATA_BYTES: usize = SAMPLES * 2;
const WAVE_BYTES: usize = 44 + DATA_BYTES;

#[repr(align(2))]
struct Wave([u8; WAVE_BYTES]);
static WAVE: OnceLock<Wave> = OnceLock::new();

fn tone(t: f32, start: f32, duration: f32, hz: f32) -> f32 {
    let local = t - start;
    if !(0.0..duration).contains(&local) {
        return 0.0;
    }
    let attack = (local / 0.008).min(1.0);
    let release = ((duration - local) / 0.05).min(1.0);
    let envelope = attack * release;
    let phase = std::f32::consts::TAU * hz * local;
    envelope * (phase.sin() + 0.18 * (phase * 2.0).sin())
}

fn wave() -> &'static Wave {
    WAVE.get_or_init(|| {
        let mut bytes = [0; WAVE_BYTES];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[4..8].copy_from_slice(&((WAVE_BYTES - 8) as u32).to_le_bytes());
        bytes[8..16].copy_from_slice(b"WAVEfmt ");
        bytes[16..20].copy_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk
        bytes[20..22].copy_from_slice(&1u16.to_le_bytes()); // integer PCM
        bytes[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
        bytes[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
        bytes[28..32].copy_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
        bytes[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
        bytes[34..36].copy_from_slice(&16u16.to_le_bytes()); // bit depth
        bytes[36..40].copy_from_slice(b"data");
        bytes[40..44].copy_from_slice(&(DATA_BYTES as u32).to_le_bytes());
        for i in 0..SAMPLES {
            let t = i as f32 / SAMPLE_RATE as f32;
            // A restrained, ascending A5/E6 two-tone confirmation (not a system
            // sound). Smooth attack/release avoid clicks and a low amplitude
            // avoids startling the user.
            let signal = 0.14 * tone(t, 0.0, 0.110, 880.0) + 0.14 * tone(t, 0.075, 0.140, 1318.51);
            let value = (signal * i16::MAX as f32) as i16;
            let position = 44 + i * 2;
            bytes[position..position + 2].copy_from_slice(&value.to_le_bytes());
        }
        Wave(bytes)
    })
}

fn play() -> bool {
    // SAFETY: SND_MEMORY interprets the pointer as a complete RIFF/WAVE image,
    // not UTF-16 text. Its aligned, immutable static storage remains valid
    // through asynchronous playback (including process shutdown). SND_NODEFAULT
    // prevents another sound on failure; NOSTOP never interrupts a prior chime.
    unsafe {
        PlaySoundW(
            PCWSTR(wave().0.as_ptr().cast()),
            None,
            SND_ASYNC | SND_MEMORY | SND_NODEFAULT | SND_NOSTOP,
        )
        .as_bool()
    }
}

fn on_success<T, E>(result: &Result<T, E>, enabled: bool, play: impl FnOnce()) {
    if enabled && result.is_ok() {
        play();
    }
}

/// Called once in the recorder's successful export branch, after cataloging.
/// A staged Drive-only clip is a local save, not an upload confirmation.
pub fn after_success<T, E>(result: &Result<T, E>, enabled: bool) {
    on_success(result, enabled, || {
        if play() {
            tracing::info!("clip success chime submitted");
        } else {
            // Missing/muted output must not turn a successful replay into an error.
            tracing::info!("clip success chime unavailable");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn clip_sound_plays_once_only_after_enabled_success() {
        let calls = Cell::new(0);
        let count = || calls.set(calls.get() + 1);
        let success: Result<(), &str> = Ok(());
        let failed: Result<(), &str> = Err("catalog error");
        on_success(&success, false, count);
        on_success(&failed, true, count);
        on_success(&failed, false, count);
        assert_eq!(calls.get(), 0);
        on_success(&success, true, count);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn clip_sound_is_short_valid_pcm_with_silent_edges() {
        let bytes = &wave().0;
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..16], b"WAVEfmt ");
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize,
            WAVE_BYTES - 8
        );
        assert_eq!(
            u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize,
            DATA_BYTES
        );
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            SAMPLE_RATE
        );
        let samples: Vec<_> = bytes[44..]
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes(pair.try_into().unwrap()))
            .collect();
        assert_eq!(samples.len(), SAMPLES);
        assert_eq!(samples[0], 0);
        assert_eq!(samples[SAMPLES - 1], 0);
        let peak = samples
            .iter()
            .map(|sample| sample.unsigned_abs())
            .max()
            .unwrap();
        assert!(peak > 1000 && peak < 12000);
    }

    #[test]
    #[ignore = "plays one short chime on existing Windows output; requires audible test consent"]
    fn native_clip_sound_is_accepted_by_windows() {
        assert!(play(), "Windows rejected the chime");
        // Preserve the same process and its output session until the chime ends.
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}
