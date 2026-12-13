//! Keeps dictation out of a meeting's transcript.
//!
//! A meeting records the microphone the whole time. When you dictate into
//! another app while it records (push-to-talk, toggle or `voxtype record`),
//! the meeting hears the same words and they end up as your lines in the
//! transcript. While dictation records, and for a short tail after it stops,
//! the meeting's microphone samples are replaced with silence. The loopback
//! (the other side of the call) is never touched, and the silence keeps the
//! microphone track the same length, so both tracks stay aligned.
//!
//! The tail covers the samples that reach the meeting after the key is
//! released: those still in the capture and echo-cancellation buffers, and
//! the last syllable said while letting go.

use std::time::{Duration, Instant};

use crate::config::MeetingAudioConfig;

/// Default length of the tail after dictation stops, in milliseconds.
pub const DEFAULT_TAIL_MS: u32 = 500;

/// Longest tail accepted, in milliseconds.
pub const MAX_TAIL_MS: u32 = 5000;

/// What changed at an [`DictationMute::observe`] call, for the daemon's log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Dictation started recording: the meeting's microphone is now silenced.
    Muted,
    /// The tail after dictation ended: the meeting hears the microphone again.
    Unmuted,
}

/// Decides, poll by poll, whether the meeting's microphone samples are
/// silenced because dictation is recording.
#[derive(Debug, Clone)]
pub struct DictationMute {
    enabled: bool,
    tail: Duration,
    dictating: bool,
    /// While set, the meeting stays muted until then (the tail).
    until: Option<Instant>,
    /// Whether the last `observe` left the microphone muted.
    was_muted: bool,
}

impl DictationMute {
    pub fn new(enabled: bool, tail_ms: u32) -> Self {
        Self {
            enabled,
            tail: Duration::from_millis(u64::from(tail_ms.min(MAX_TAIL_MS))),
            dictating: false,
            until: None,
            was_muted: false,
        }
    }

    pub fn from_config(audio: &MeetingAudioConfig) -> Self {
        Self::new(audio.mute_while_dictating, audio.dictation_mute_tail_ms)
    }

    /// Whether the meeting's microphone is silenced at `now`, given what the
    /// last [`observe`](Self::observe) saw.
    pub fn muted(&self, now: Instant) -> bool {
        self.enabled && (self.dictating || self.until.is_some_and(|until| now < until))
    }

    /// Record whether dictation is recording at `now`. Call it once per
    /// meeting poll, before [`apply`](Self::apply). The tail starts at the
    /// first poll that sees dictation stopped, so it is never shorter than
    /// configured.
    pub fn observe(&mut self, dictating: bool, now: Instant) -> Option<Change> {
        if !self.enabled {
            return None;
        }
        if dictating {
            self.until = None;
        } else if self.dictating {
            self.until = Some(now + self.tail);
        }
        self.dictating = dictating;
        if self.until.is_some_and(|until| now >= until) {
            self.until = None;
        }
        let muted = self.muted(now);
        let change = match (self.was_muted, muted) {
            (false, true) => Some(Change::Muted),
            (true, false) => Some(Change::Unmuted),
            _ => None,
        };
        self.was_muted = muted;
        change
    }

    /// Silence `samples` when the microphone is muted at `now`. Returns
    /// whether it did.
    pub fn apply(&self, samples: &mut [f32], now: Instant) -> bool {
        if !self.muted(now) {
            return false;
        }
        samples.fill(0.0);
        true
    }
}

impl Default for DictationMute {
    fn default() -> Self {
        Self::new(true, DEFAULT_TAIL_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn samples_pass_while_nobody_dictates() {
        let mut gate = DictationMute::new(true, 500);
        let t0 = Instant::now();
        assert_eq!(gate.observe(false, t0), None);
        let mut mic = vec![0.5; 4];
        assert!(!gate.apply(&mut mic, t0));
        assert_eq!(mic, vec![0.5; 4]);
    }

    #[test]
    fn dictation_silences_the_meeting_mic_and_the_tail_follows_it() {
        let mut gate = DictationMute::new(true, 500);
        let t0 = Instant::now();
        assert_eq!(gate.observe(true, t0), Some(Change::Muted));
        let mut mic = vec![0.5; 4];
        assert!(gate.apply(&mut mic, t0));
        assert_eq!(mic, vec![0.0; 4]);

        // Still dictating: no new change, still muted.
        assert_eq!(gate.observe(true, t0 + ms(2000)), None);
        assert!(gate.muted(t0 + ms(2000)));

        // Released: the tail runs from the first poll that sees it.
        let released = t0 + ms(3000);
        assert_eq!(gate.observe(false, released), None);
        assert!(gate.muted(released + ms(499)));
        let mut mic = vec![0.5; 4];
        assert!(gate.apply(&mut mic, released + ms(499)));
        assert_eq!(mic, vec![0.0; 4]);

        // Past the tail the meeting hears the mic again.
        assert_eq!(
            gate.observe(false, released + ms(500)),
            Some(Change::Unmuted)
        );
        let mut mic = vec![0.5; 4];
        assert!(!gate.apply(&mut mic, released + ms(500)));
        assert_eq!(mic, vec![0.5; 4]);
    }

    #[test]
    fn dictating_again_within_the_tail_keeps_the_mic_muted() {
        let mut gate = DictationMute::new(true, 500);
        let t0 = Instant::now();
        gate.observe(true, t0);
        gate.observe(false, t0 + ms(1000));
        assert_eq!(gate.observe(true, t0 + ms(1200)), None);
        // The old tail no longer ends the mute.
        assert_eq!(gate.observe(true, t0 + ms(1600)), None);
        assert!(gate.muted(t0 + ms(1600)));
        gate.observe(false, t0 + ms(2000));
        assert!(gate.muted(t0 + ms(2400)));
        assert_eq!(gate.observe(false, t0 + ms(2500)), Some(Change::Unmuted));
    }

    #[test]
    fn zero_tail_unmutes_at_the_first_poll_after_dictation() {
        let mut gate = DictationMute::new(true, 0);
        let t0 = Instant::now();
        gate.observe(true, t0);
        assert_eq!(gate.observe(false, t0 + ms(50)), Some(Change::Unmuted));
        assert!(!gate.muted(t0 + ms(50)));
    }

    #[test]
    fn disabled_never_touches_the_samples() {
        let mut gate = DictationMute::new(false, 500);
        let t0 = Instant::now();
        assert_eq!(gate.observe(true, t0), None);
        let mut mic = vec![0.5; 4];
        assert!(!gate.apply(&mut mic, t0));
        assert_eq!(mic, vec![0.5; 4]);
    }

    #[test]
    fn the_tail_is_capped() {
        let mut gate = DictationMute::new(true, 60_000);
        let t0 = Instant::now();
        gate.observe(true, t0);
        gate.observe(false, t0);
        assert!(gate.muted(t0 + ms(u64::from(MAX_TAIL_MS) - 1)));
        assert!(!gate.muted(t0 + ms(u64::from(MAX_TAIL_MS))));
    }

    #[test]
    fn follows_the_config() {
        let mut audio = MeetingAudioConfig::default();
        assert!(!audio.mute_while_dictating);
        assert_eq!(audio.dictation_mute_tail_ms, DEFAULT_TAIL_MS);
        let mut gate = DictationMute::from_config(&audio);
        assert_eq!(gate.observe(true, Instant::now()), None);
        audio.mute_while_dictating = true;
        let mut gate = DictationMute::from_config(&audio);
        assert_eq!(gate.observe(true, Instant::now()), Some(Change::Muted));
    }
}
