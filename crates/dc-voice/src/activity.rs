//! Display-only speaking activity; never gates or changes transmitted audio.
//!
//! Adapted from Serein `crates/discord-voice/src/activity.rs` (`hold`, `hold_at`),
//! MIT OR Apache-2.0. The input gate and preview meter were dropped.

/// Serein's local indicator threshold, -45 dBFS. Detects sound, not speech.
pub(crate) const LOCAL_THRESHOLD_DB: i16 = -45;

/// Remote speakers: about -45 dBFS mean energy over one 960-sample frame.
pub(crate) fn hold(energy: f32, previous: u8) -> u8 {
    if energy.is_finite() && energy > 960.0 * 0.000_031_623 {
        10 // 200 ms at the transport's 20 ms cadence.
    } else {
        previous.saturating_sub(1)
    }
}

/// Local microphone against a threshold in dBFS.
pub(crate) fn hold_at(energy: f32, previous: u8, threshold: i16) -> u8 {
    if energy.is_finite()
        && energy > 960.0 * 10.0_f32.powf(f32::from(threshold.clamp(-80, 0)) / 10.0)
    {
        10
    } else {
        previous.saturating_sub(1)
    }
}

/// This client's own speaking indicator, from the newest frame the voice gate let out this tick.
///
/// Push to talk follows the gate alone, which there is the key held plus `pttReleaseDelay`: the browser engine's
/// `setPTTActive` sets `speaking` on key down and clears it after the delay with no voice detector in that mode, and
/// the native engine gets only `pttReleaseDelay` for it (`setInputMode`, modules 510098 and 31595). A quiet voice
/// while the key is held still shows. Voice activity keeps the sound check over the gated frames.
pub(crate) fn local_hold(latest: Option<&crate::Frame>, push_to_talk: bool, previous: u8) -> u8 {
    if push_to_talk {
        return u8::from(latest.is_some());
    }
    hold_at(latest.map_or(0.0, energy), previous, LOCAL_THRESHOLD_DB)
}

pub(crate) fn energy(frame: &crate::Frame) -> f32 {
    frame.iter().filter(|s| s.is_finite()).map(|s| s * s).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_holds_for_ten_frames() {
        let loud = energy(&[0.1; 960]);
        let quiet = energy(&[0.001; 960]);
        assert_eq!(hold(loud, 0), 10);
        assert_eq!(hold(quiet, 10), 9);
        assert_eq!(hold(f32::NAN, 1), 0);
        assert_eq!(hold_at(loud, 0, LOCAL_THRESHOLD_DB), 10);
        assert_eq!(hold_at(quiet, 3, LOCAL_THRESHOLD_DB), 2);
    }

    #[test]
    fn push_to_talk_shows_speaking_for_the_whole_hold_even_when_quiet() {
        let silent = [0.0; 960];
        let loud = [0.1; 960];
        // Key held (the gate lets the frame out): speaking, however quiet the microphone is.
        assert!(local_hold(Some(&silent), true, 0) > 0);
        assert!(local_hold(Some(&loud), true, 0) > 0);
        // Key released and the release delay over: the gate lets nothing out, and the indicator ends at once.
        assert_eq!(local_hold(None, true, 10), 0);
        // Voice activity: a silent gated frame does not light it, sound does, and it holds as before.
        assert_eq!(local_hold(Some(&silent), false, 0), 0);
        assert_eq!(local_hold(Some(&loud), false, 0), 10);
        assert_eq!(local_hold(None, false, 10), 9);
    }
}
