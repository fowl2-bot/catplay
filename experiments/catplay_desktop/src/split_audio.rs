//! Offline policy for two receiver-local PCM outputs. No device, consent,
//! session or capture authority: the caller must fence each source using
//! current receiver/grant identities before reading and again before submit.
use crate::split::Pane;

const UNITY: i32 = 32768;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MixMode {
    #[default]
    Exclusive,
    /// Explicitly opt in to listening to more than one phone.
    PurposeAware,
}

/// Effective activity during the current PCM interval, NOT the negotiated
/// stream type alone. Each receiver already mixes its own main/alt outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Media,
    Prompt,
    Interactive, // active call or speech interaction
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MixPlan {
    gains: [i32; 2],
}

impl MixPlan {
    /// Nonnegative Q15 gains, with a combined maximum of unity.
    pub fn gains_q15(self) -> [i32; 2] {
        self.gains
    }

    /// Mix equally sized, preconverted stereo PCM slices. The caller owns
    /// preallocated scratch and zero pads short reads. Invalid geometry fails
    /// closed to silence rather than emitting a partial block.
    pub fn mix_into(self, a: &[i16], b: &[i16], out: &mut [i16]) -> bool {
        if a.len() != out.len() || b.len() != out.len() || out.len() % 2 != 0 {
            out.fill(0);
            return false;
        }
        let [ga, gb] = self.gains;
        for ((dst, &a), &b) in out.iter_mut().zip(a).zip(b) {
            // The gain sum <= UNITY, so the accumulator fits i32 and the
            // normalized result fits i16 even for two full-scale signals.
            *dst = ((i32::from(a) * ga + i32::from(b) * gb) / UNITY) as i16;
        }
        true
    }
}

/// Compute one interval's plan from an explicit current speaker selection.
/// No selection means silence. In opt-in mode, a sole interactive source
/// preempts media/prompts; simultaneous interactive sources require the
/// selected pane. Unknown active purpose falls back to exclusive selection.
/// No decision grants microphone access or selects a new receiver session.
pub fn plan(mode: MixMode, selected: Option<Pane>, activity: [Activity; 2]) -> MixPlan {
    use Activity::*;
    let Some(selected) = selected else {
        return MixPlan { gains: [0, 0] };
    };
    let i = if selected == Pane::A { 0 } else { 1 };
    let exclusive = || {
        let mut gains = [0, 0];
        if activity[i] != Idle {
            gains[i] = UNITY;
        }
        gains
    };
    let gains = if mode == MixMode::Exclusive || activity.contains(&Unknown) {
        exclusive()
    } else {
        match activity {
            [Idle, Idle] => [0, 0],
            [Interactive, Interactive] => exclusive(),
            [Interactive, _] | [Media | Prompt, Idle] => [UNITY, 0],
            [_, Interactive] | [Idle, Media | Prompt] => [0, UNITY],
            [Prompt, Media] => [UNITY * 3 / 4, UNITY / 4],
            [Media, Prompt] => [UNITY / 4, UNITY * 3 / 4],
            [Media, Media] | [Prompt, Prompt] => [UNITY / 2; 2],
            _ => exclusive(), // Unknown is handled above.
        }
    };
    MixPlan { gains }
}

#[cfg(test)]
mod tests {
    use super::{Activity::*, MixMode::*, *};

    #[test]
    fn exclusive_is_default_and_no_selection_is_silent() {
        assert_eq!(MixMode::default(), Exclusive);
        for mode in [Exclusive, PurposeAware] {
            assert_eq!(plan(mode, None, [Interactive, Media]).gains_q15(), [0, 0]);
        }
        assert_eq!(plan(Exclusive, Some(Pane::A), [Idle, Media]).gains_q15(), [0, 0]);
        assert_eq!(plan(Exclusive, Some(Pane::B), [Interactive, Media]).gains_q15(), [0, UNITY]);
    }

    #[test]
    fn explicit_opt_in_mixes_ducks_and_prioritizes() {
        let gains = |a, b| plan(PurposeAware, Some(Pane::A), [a, b]).gains_q15();
        assert_eq!(gains(Media, Media), [UNITY / 2; 2]);
        assert_eq!(gains(Media, Prompt), [UNITY / 4, UNITY * 3 / 4]);
        assert_eq!(gains(Prompt, Media), [UNITY * 3 / 4, UNITY / 4]);
        assert_eq!(gains(Prompt, Prompt), [UNITY / 2; 2]);
        assert_eq!(gains(Media, Interactive), [0, UNITY]);
        assert_eq!(gains(Interactive, Prompt), [UNITY, 0]);
        assert_eq!(gains(Interactive, Interactive), [UNITY, 0]);
        assert_eq!(
            plan(PurposeAware, Some(Pane::B), [Interactive, Interactive]).gains_q15(),
            [0, UNITY]
        );
        assert_eq!(gains(Unknown, Interactive), [UNITY, 0]);
        assert_eq!(gains(Idle, Unknown), [0, 0]);
        assert_eq!(gains(Idle, Media), [0, UNITY]);
        assert_eq!(gains(Idle, Idle), [0, 0]);
    }

    #[test]
    fn every_plan_preserves_full_scale_headroom_and_channel_alignment() {
        let all = [Idle, Media, Prompt, Interactive, Unknown];
        for mode in [Exclusive, PurposeAware] {
            for selected in [None, Some(Pane::A), Some(Pane::B)] {
                for a in all {
                    for b in all {
                        let p = plan(mode, selected, [a, b]);
                        let gains = p.gains_q15();
                        assert!(gains.iter().all(|&g| g >= 0));
                        assert!(gains.iter().sum::<i32>() <= UNITY);
                        let mut out = [0; 4];
                        assert!(p.mix_into(&[i16::MAX, i16::MIN, 0, 0], &[i16::MAX, i16::MIN, 0, 0], &mut out));
                        let sum = gains.iter().sum::<i32>();
                        assert_eq!(
                            out,
                            [
                                (i32::from(i16::MAX) * sum / UNITY) as i16,
                                (i32::from(i16::MIN) * sum / UNITY) as i16,
                                0,
                                0
                            ]
                        );
                    }
                }
            }
        }
        let p = plan(PurposeAware, Some(Pane::A), [Media, Media]);
        let mut out = [99; 4];
        assert!(p.mix_into(&[10000, -10000, 0, 0], &[0, 0, 20000, -20000], &mut out));
        assert_eq!(out, [5000, -5000, 10000, -10000]);
        assert!(!p.mix_into(&[0; 2], &[0; 4], &mut out));
        assert_eq!(out, [0; 4]);
        let mut odd = [99; 3];
        assert!(!p.mix_into(&[0; 3], &[0; 3], &mut odd));
        assert_eq!(odd, [0; 3]);
    }
}
