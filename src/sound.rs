//! A short, quiet "ding" played when a render finishes.
//!
//! The sound is synthesised once into an in-memory WAV and played asynchronously
//! through the Windows multimedia API, so no audio crate or sound file is needed.

use std::sync::OnceLock;

const RATE: u32 = 44_100;

/// A soft bell: a decaying E6 with two quieter overtones, peaking at about 18% volume.
fn ding_wav() -> Vec<u8> {
    let secs = 0.7;
    let n = (RATE as f32 * secs) as usize;
    let partials = [(1318.5_f32, 1.0_f32), (1975.5, 0.28), (2637.0, 0.18)];
    let norm: f32 = partials.iter().map(|p| p.1).sum();
    let mut samples = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f32 / RATE as f32;
        let attack = (t / 0.004).min(1.0);
        let decay = (-t / 0.16).exp();
        let v: f32 = partials
            .iter()
            .map(|&(f, a)| a * (std::f32::consts::TAU * f * t).sin())
            .sum::<f32>()
            / norm;
        samples.push((v * attack * decay * 0.18 * i16::MAX as f32) as i16);
    }

    let data_len = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

/// Plays the ding without blocking. Does nothing on other platforms.
pub fn ding() {
    // Asynchronous playback reads the buffer while it plays, so it must live forever.
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    let wav = WAV.get_or_init(ding_wav);
    #[cfg(windows)]
    {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn PlaySoundW(sound: *const u8, module: isize, flags: u32) -> i32;
        }
        const SND_ASYNC: u32 = 0x0001;
        const SND_NODEFAULT: u32 = 0x0002;
        const SND_MEMORY: u32 = 0x0004;
        // SAFETY: `wav` is a complete, 'static WAV image, as SND_MEMORY requires.
        unsafe {
            PlaySoundW(wav.as_ptr(), 0, SND_ASYNC | SND_NODEFAULT | SND_MEMORY);
        }
    }
    #[cfg(not(windows))]
    let _ = wav;
}

#[cfg(test)]
mod tests {
    #[test]
    fn ding_is_a_valid_quiet_wav() {
        let wav = super::ding_wav();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        let peak = wav[44..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(peak > 1000 && peak < i16::MAX as u16 / 4, "peak {peak}");
    }
}
