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
//!
//! The same gate also holds the manual mute (`voxtype meeting mute`, the
//! meeting view's Mute button): you are muted in the call and do not want
//! your microphone in the recording. A manual mute silences the microphone
//! the same way until it is lifted, whatever dictation does and whether or
//! not `mute_while_dictating` is on. Lifting it has no tail.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::config::MeetingAudioConfig;

/// Trigger file in the runtime dir: `voxtype meeting mute` / `unmute` write
/// `mute`, `unmute` or `toggle` into it, and the daemon takes it.
pub const TRIGGER: &str = "meeting_mic_mute";

/// State file in the runtime dir: present while the running meeting's
/// microphone is muted by hand. Read by `voxtype meeting status`.
pub const STATE_FILE: &str = "meeting_mic_muted";

/// What a `meeting_mic_mute` trigger asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Mute,
    Unmute,
    Toggle,
}

impl Request {
    /// The trigger's content.
    pub fn as_str(self) -> &'static str {
        match self {
            Request::Mute => "mute",
            Request::Unmute => "unmute",
            Request::Toggle => "toggle",
        }
    }

    /// Read a trigger's content. Anything unknown is `None`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "mute" => Some(Request::Mute),
            "unmute" => Some(Request::Unmute),
            "toggle" => Some(Request::Toggle),
            _ => None,
        }
    }

    /// The manual mute after this request, from `muted`.
    pub fn apply_to(self, muted: bool) -> bool {
        match self {
            Request::Mute => true,
            Request::Unmute => false,
            Request::Toggle => !muted,
        }
    }
}

/// Take a pending mute trigger from `runtime_dir`. An unreadable or unknown
/// one is removed and ignored.
pub fn take_trigger(runtime_dir: &Path) -> Option<Request> {
    let file = runtime_dir.join(TRIGGER);
    let text = std::fs::read_to_string(&file).ok()?;
    let _ = std::fs::remove_file(&file);
    let request = Request::parse(&text);
    if request.is_none() {
        tracing::warn!("Ignoring an unknown meeting mute request");
    }
    request
}

/// Record in `runtime_dir` whether the running meeting's microphone is
/// muted by hand.
pub fn write_state(runtime_dir: &Path, muted: bool) {
    let file = runtime_dir.join(STATE_FILE);
    if muted {
        if let Err(e) = std::fs::write(&file, "muted\n") {
            tracing::warn!("Failed to write {}: {}", file.display(), e);
        }
    } else {
        let _ = std::fs::remove_file(&file);
    }
}

/// Whether the running meeting's microphone is muted by hand, as the daemon
/// last recorded it in `runtime_dir`.
pub fn read_state(runtime_dir: &Path) -> bool {
    runtime_dir.join(STATE_FILE).exists()
}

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
/// silenced because dictation is recording or because the user muted the
/// meeting's microphone by hand.
#[derive(Debug, Clone)]
pub struct DictationMute {
    enabled: bool,
    tail: Duration,
    dictating: bool,
    /// While set, the meeting stays muted until then (the tail).
    until: Option<Instant>,
    /// Whether the last `observe` or `set_manual` left the microphone muted.
    was_muted: bool,
    /// Muted by hand (`voxtype meeting mute`), until unmuted.
    manual: bool,
}

impl DictationMute {
    pub fn new(enabled: bool, tail_ms: u32) -> Self {
        Self {
            enabled,
            tail: Duration::from_millis(u64::from(tail_ms.min(MAX_TAIL_MS))),
            dictating: false,
            until: None,
            was_muted: false,
            manual: false,
        }
    }

    pub fn from_config(audio: &MeetingAudioConfig) -> Self {
        Self::new(audio.mute_while_dictating, audio.dictation_mute_tail_ms)
    }

    /// Whether the meeting's microphone is silenced at `now`, given what the
    /// last [`observe`](Self::observe) saw and the manual mute.
    pub fn muted(&self, now: Instant) -> bool {
        self.manual
            || (self.enabled && (self.dictating || self.until.is_some_and(|until| now < until)))
    }

    /// Whether the microphone is muted by hand.
    pub fn manual(&self) -> bool {
        self.manual
    }

    /// Mute (`true`) or unmute (`false`) the meeting's microphone by hand.
    /// Unmuting has no tail, but dictation that is recording (or its tail)
    /// keeps the microphone silent. Returns whether the manual mute changed.
    ///
    /// A later [`observe`](Self::observe) never reports this as a dictation
    /// change: the daemon logs manual changes itself.
    pub fn set_manual(&mut self, muted: bool, now: Instant) -> bool {
        let changed = self.manual != muted;
        self.manual = muted;
        self.was_muted = self.muted(now);
        changed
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
    fn a_manual_mute_silences_the_mic_until_unmuted() {
        let mut gate = DictationMute::new(true, 500);
        let t0 = Instant::now();
        assert!(gate.set_manual(true, t0));
        assert!(gate.manual());
        assert!(!gate.set_manual(true, t0), "muting twice is no change");
        // No dictation change is reported for it.
        assert_eq!(gate.observe(false, t0 + ms(50)), None);
        let mut mic = vec![0.5; 4];
        assert!(gate.apply(&mut mic, t0 + ms(50)));
        assert_eq!(mic, vec![0.0; 4]);
        assert!(gate.muted(t0 + ms(60_000)));

        // Unmuting has no tail.
        assert!(gate.set_manual(false, t0 + ms(1000)));
        assert!(!gate.muted(t0 + ms(1000)));
        assert_eq!(gate.observe(false, t0 + ms(1050)), None);
        let mut mic = vec![0.5; 4];
        assert!(!gate.apply(&mut mic, t0 + ms(1050)));
        assert_eq!(mic, vec![0.5; 4]);
    }

    #[test]
    fn dictation_under_a_manual_mute_changes_nothing() {
        let mut gate = DictationMute::new(true, 500);
        let t0 = Instant::now();
        gate.set_manual(true, t0);
        assert_eq!(gate.observe(true, t0 + ms(100)), None);
        assert_eq!(gate.observe(false, t0 + ms(200)), None);
        // The tail ends, the manual mute holds.
        assert_eq!(gate.observe(false, t0 + ms(800)), None);
        assert!(gate.muted(t0 + ms(800)));
    }

    #[test]
    fn unmuting_while_dictating_keeps_the_mic_muted_through_the_tail() {
        let mut gate = DictationMute::new(true, 500);
        let t0 = Instant::now();
        gate.set_manual(true, t0);
        gate.observe(true, t0 + ms(100));
        gate.set_manual(false, t0 + ms(200));
        assert!(gate.muted(t0 + ms(200)), "dictation still records");
        assert_eq!(gate.observe(false, t0 + ms(300)), None);
        assert!(gate.muted(t0 + ms(799)));
        assert_eq!(gate.observe(false, t0 + ms(800)), Some(Change::Unmuted));
    }

    #[test]
    fn a_manual_mute_works_with_mute_while_dictating_off() {
        let mut gate = DictationMute::new(false, 500);
        let t0 = Instant::now();
        assert!(gate.set_manual(true, t0));
        assert_eq!(gate.observe(true, t0), None);
        let mut mic = vec![0.5; 4];
        assert!(gate.apply(&mut mic, t0));
        assert_eq!(mic, vec![0.0; 4]);
        gate.set_manual(false, t0);
        // Dictation does not mute when turned off.
        assert!(!gate.muted(t0));
    }

    #[test]
    fn requests_round_trip_and_apply() {
        for r in [Request::Mute, Request::Unmute, Request::Toggle] {
            assert_eq!(Request::parse(r.as_str()), Some(r));
        }
        assert_eq!(Request::parse(" toggle\n"), Some(Request::Toggle));
        assert_eq!(Request::parse("mute please"), None);
        assert!(Request::Mute.apply_to(false));
        assert!(Request::Mute.apply_to(true));
        assert!(!Request::Unmute.apply_to(true));
        assert!(Request::Toggle.apply_to(false));
        assert!(!Request::Toggle.apply_to(true));
    }

    #[test]
    fn trigger_and_state_files() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(take_trigger(dir.path()), None);
        std::fs::write(dir.path().join(TRIGGER), "toggle").unwrap();
        assert_eq!(take_trigger(dir.path()), Some(Request::Toggle));
        assert!(!dir.path().join(TRIGGER).exists(), "taken");
        std::fs::write(dir.path().join(TRIGGER), "bogus").unwrap();
        assert_eq!(take_trigger(dir.path()), None);
        assert!(
            !dir.path().join(TRIGGER).exists(),
            "an unknown one is removed"
        );

        assert!(!read_state(dir.path()));
        write_state(dir.path(), true);
        assert!(read_state(dir.path()));
        write_state(dir.path(), false);
        assert!(!read_state(dir.path()));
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
