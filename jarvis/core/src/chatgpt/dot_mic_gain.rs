//! A small provisional gain for Dot before its normal microphone estimate is ready.
//! The caller estimates the microphone from the original PCM, never this output.

const START_GAIN: f32 = 3.0;
const OVER_ECHO_GAIN: f32 = 3.0;
const PEAK_LIMIT: f32 = 29_000.0;
// A temporary gain should not raise a louder room/signal above three times the
// existing quiet-mic measurement's minimum RMS (40). This is only an energy
// guard, not a speech classifier or permission to remove anything.
const START_RMS_LIMIT: f32 = 120.0;
const BLOCK: usize = 160; // 10 ms / 16 kHz
const RISE_PER_SAMPLE: f32 = 2.0 / 320.0;
const FALL_PER_SAMPLE: f32 = 2.0 / 160.0;

pub(super) struct DotMicGain {
    current: f32,
    echo_risk: bool,
    echo_prefix: usize,
    fed: bool,
    bootstrap_seen: bool,
    bootstrap_notice: bool,
}

impl Default for DotMicGain {
    fn default() -> Self {
        Self {
            current: 1.0,
            echo_risk: true,
            echo_prefix: 0,
            fed: false,
            bootstrap_seen: false,
            bootstrap_notice: false,
        }
    }
}

impl DotMicGain {
    pub(super) fn set_echo_risk(&mut self, risk: bool) {
        self.echo_risk = risk;
    }

    pub(super) fn expect_echo(&mut self, samples: usize) {
        self.echo_prefix = self.echo_prefix.max(samples);
    }

    /// Report once that the provisional gain was permitted, not that speech was recognized.
    pub(super) fn take_bootstrap_notice(&mut self) -> bool {
        std::mem::take(&mut self.bootstrap_notice)
    }

    // A real wake word may already have supplied the normal estimate. Do not
    // regress that path by replacing its initial gain with the provisional one.
    pub(super) fn prime(&mut self, estimate: Option<f32>, listening_cap: f32) {
        if !self.fed {
            if let Some(gain) = estimate {
                self.current = gain.clamp(1.0, listening_cap);
            }
        }
    }

    /// Keep every PCM sample, even when echo limits our willingness to boost it.
    /// The frame's peak and energy limits apply before the smooth gain. A newly
    /// unsafe peak or playback cap takes priority over smoothing.
    pub(super) fn apply(&mut self, pcm: &[i16], estimate: Option<f32>, feed_cap: f32) -> Vec<i16> {
        let mut out = Vec::with_capacity(pcm.len());
        let mut at = 0;
        while at < pcm.len() {
            let prefix = self.echo_prefix != 0;
            let block = if prefix {
                BLOCK.min(self.echo_prefix)
            } else {
                BLOCK
            };
            let end = pcm.len().min(at + block);
            let block = &pcm[at..end];
            let risk = self.echo_risk || prefix;
            self.echo_prefix = self.echo_prefix.saturating_sub(block.len());

            let peak = block
                .iter()
                .map(|&v| f32::from(v).abs())
                .fold(0.0, f32::max);
            // Do not change original large peaks. Never add gain that clips them.
            let mut cap = feed_cap.max(1.0).min((PEAK_LIMIT / peak.max(1.0)).max(1.0));
            if risk {
                cap = cap.min(OVER_ECHO_GAIN);
            }
            let desired = if let Some(gain) = estimate {
                gain
            } else if risk {
                // In the absence of a real estimate, never boost known/possible
                // echo, a gated/muted mic, or an unverified initial capture.
                cap = 1.0;
                1.0
            } else {
                let rms = (block.iter().map(|&v| f32::from(v).powi(2)).sum::<f32>()
                    / block.len() as f32)
                    .sqrt();
                // Do not pile the full provisional boost onto a loud signal.
                cap = cap
                    .min(START_GAIN)
                    .min((START_RMS_LIMIT / rms.max(1.0)).max(1.0));
                START_GAIN
            };
            let target = desired.clamp(1.0, cap);
            if estimate.is_none() && target > 1.0 && !self.bootstrap_seen {
                self.bootstrap_seen = true;
                self.bootstrap_notice = true;
            }
            self.current = self.current.clamp(1.0, cap);
            for &sample in block {
                if self.current < target {
                    self.current = (self.current + RISE_PER_SAMPLE).min(target);
                } else {
                    self.current = (self.current - FALL_PER_SAMPLE).max(target);
                }
                // Gain=1 preserves even an originally saturated input sample.
                let scaled = if self.current == 1.0 {
                    sample
                } else {
                    (f32::from(sample) * self.current) as i16
                };
                out.push(scaled);
            }
            at = end;
        }
        self.fed |= !pcm.is_empty();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn clean() -> DotMicGain {
        let mut state = DotMicGain::default();
        state.set_echo_risk(false);
        state
    }

    #[test]
    fn first_safe_input_is_raised_before_estimate() {
        let mut s = clean();
        // E.g. a soft question after a programmatic start without a wake sample.
        let pcm = vec![20; 640];
        let got = s.apply(&pcm, None, 10.0);
        assert_eq!(got.len(), pcm.len());
        assert!(got[20] > pcm[20]);
        assert!(s.take_bootstrap_notice());
        assert!(!s.take_bootstrap_notice());
        assert!((58..=60).contains(&got[319]));
        assert!(got[500] >= 58);
        assert!(got.windows(2).all(|p| p[1] >= p[0] && p[1] - p[0] <= 1));
    }

    #[test]
    fn quiet_signal_stays_boosted_without_a_calibration_or_a_noise_guess() {
        let mut s = clean();
        for _ in 0..150 {
            s.apply(&[15; BLOCK], None, 3.0);
        }
        let got = s.apply(&[15; BLOCK], None, 3.0);
        assert!(got.iter().all(|&x| (44..=45).contains(&x)));
    }

    #[test]
    fn unknown_mute_echo_and_expected_prefix_receive_no_provisional_boost() {
        let mut s = DotMicGain::default();
        let pcm = [20; 160];
        assert_eq!(s.apply(&pcm, None, 10.0), pcm);
        s.set_echo_risk(false);
        s.expect_echo(85);
        let got = s.apply(&[20; 480], None, 10.0);
        assert_eq!(&got[..85], &[20; 85]);
        assert!(got[100] > 20);
        s.set_echo_risk(true);
        assert_eq!(s.apply(&pcm, None, 10.0), pcm);
        assert_eq!(s.apply(&[0; 320], None, 10.0), [0; 320]);
    }

    #[test]
    fn known_estimate_is_preserved_and_transition_is_smooth_under_cap() {
        let mut s = clean();
        s.apply(&[30; 640], None, 10.0);
        let got = s.apply(&[30; 1280], Some(10.0), 10.0);
        assert!(got[0] >= 90 && got[0] <= 91);
        assert!(got.windows(2).all(|p| p[1] >= p[0] && p[1] - p[0] <= 1));
        assert!(got.last().copied().unwrap() >= 299);
        s.set_echo_risk(true);
        let echo = s.apply(&[30; 320], Some(20.0), 10.0);
        assert!(echo.iter().all(|&x| x <= 90));
        // Echo/over-reply and other strict caps have priority even on transitions.
        assert_eq!(s.apply(&[30; 320], Some(20.0), 1.0), [30; 320]);

        let mut wake = clean();
        wake.prime(Some(8.0), 10.0);
        assert!(
            wake.apply(&[20; 320], Some(8.0), 10.0)
                .iter()
                .all(|&x| x == 160)
        );
        // The user spoke loudly already: no extra fixed amplification.
        let mut loud = clean();
        loud.prime(Some(1.0), 10.0);
        assert_eq!(loud.apply(&[500; 320], Some(1.0), 10.0), [500; 320]);
    }

    #[test]
    fn peak_and_energy_guards_do_not_clip_or_remove_input() {
        let mut s = clean();
        s.apply(&[20; 640], None, 10.0);
        let loud = [28_000, -28_000, i16::MIN, 400, -400];
        assert_eq!(s.apply(&loud, None, 10.0), loud);
        let guarded = s.apply(&[10_000; 320], Some(20.0), 10.0);
        assert!(guarded.iter().all(|&x| (10_000..=29_000).contains(&x)));
        let room = s.apply(&[140; 640], None, 10.0);
        assert_eq!(room, [140; 640]);
        assert_eq!(s.apply(&[], None, 10.0).len(), 0);
    }
}
