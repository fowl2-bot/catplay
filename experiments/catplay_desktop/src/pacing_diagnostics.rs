//! Bounded, allocation-free frame timing statistics. All clocks are local
//! monotonic clocks. Submission is not physical scanout.
use std::time::Instant;

#[derive(Default)]
struct Samples {
    count: u64,
    sum_ms: f64,
    max_ms: f64,
}
impl Samples {
    fn add(&mut self, ms: f64) {
        self.count += 1;
        self.sum_ms += ms;
        self.max_ms = if self.count == 1 { ms } else { self.max_ms.max(ms) };
    }
    fn mean(&self) -> f64 {
        self.sum_ms / self.count.max(1) as f64
    }
}

fn signed_ms(a: Instant, b: Instant) -> f64 {
    if a >= b { a.duration_since(b).as_secs_f64()*1000.0 }
    else { -b.duration_since(a).as_secs_f64()*1000.0 }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PacingSummary {
    pub decode_samples: u64,
    pub decode_lead_mean_ms: f64,
    pub decode_lead_max_ms: f64,
    pub decoded_wait_mean_ms: f64,
    pub decoded_wait_max_ms: f64,
    pub submit_late_mean_ms: f64,
    pub submit_late_max_ms: f64,
    pub interval_error_mean_ms: f64,
    pub interval_error_max_ms: f64,
    pub update_call_mean_ms: f64,
    pub update_call_max_ms: f64,
    pub fresh: u64,
    pub late_over_period: u64,
    pub blocked_ticks: u64,
    pub redraws: u64,
}

#[derive(Default)]
pub struct Pacing {
    decode_lead: Samples,
    decoded_wait: Samples,
    submit_late: Samples,
    submit_call: Samples,
    interval_error: Samples,
    last_submit: Option<(u64, Instant, Instant)>,
    late_over_period: u64,
    blocked_ticks: u64,
    redraws: u64,
}

impl Pacing {
    /// Snapshot current pacing window metrics without resetting counters.
    pub fn summary(&self) -> PacingSummary {
        PacingSummary {
            decode_samples: self.decode_lead.count,
            decode_lead_mean_ms: self.decode_lead.mean(),
            decode_lead_max_ms: self.decode_lead.max_ms,
            decoded_wait_mean_ms: self.decoded_wait.mean(),
            decoded_wait_max_ms: self.decoded_wait.max_ms,
            submit_late_mean_ms: self.submit_late.mean(),
            submit_late_max_ms: self.submit_late.max_ms,
            interval_error_mean_ms: self.interval_error.mean(),
            interval_error_max_ms: self.interval_error.max_ms,
            update_call_mean_ms: self.submit_call.mean(),
            update_call_max_ms: self.submit_call.max_ms,
            fresh: self.submit_late.count,
            late_over_period: self.late_over_period,
            blocked_ticks: self.blocked_ticks,
            redraws: self.redraws,
        }
    }
    pub fn decode(&mut self, now: Instant, deadline: Instant) {
        self.decode_lead.add(signed_ms(deadline,now));
    }
    pub fn blocked(&mut self) { self.blocked_ticks += 1; }
    pub fn promoted(&mut self, decoded_at: Instant, now: Instant) {
        self.decoded_wait.add(signed_ms(now,decoded_at).max(0.0));
    }
    pub fn submission(&mut self, before: Instant, after: Instant,
        fresh: Option<(u64, Instant)>, period_ms: Option<f64>) {
        self.submit_call.add(signed_ms(after,before).max(0.0));
        let Some((generation, deadline)) = fresh else {
            self.redraws += 1;
            return;
        };
        let late = signed_ms(before,deadline);
        self.submit_late.add(late);
        if period_ms.is_some_and(|p| late > p) { self.late_over_period += 1; }
        if let Some((last_generation,last_deadline,last_before)) = self.last_submit {
            if last_generation == generation {
                let actual = signed_ms(before,last_before);
                let expected = signed_ms(deadline,last_deadline);
                self.interval_error.add((actual-expected).abs());
            }
        }
        self.last_submit = Some((generation,deadline,before));
    }
    pub fn log_and_reset(&mut self, enabled: bool) {
        if enabled {
            let s = self.summary();
            eprintln!("video_pacing: decode_lead_mean_ms={:.2} decode_lead_max_ms={:.2} decoded_wait_mean_ms={:.2} decoded_wait_max_ms={:.2} submit_late_mean_ms={:.2} submit_late_max_ms={:.2} interval_error_mean_ms={:.2} interval_error_max_ms={:.2} update_call_mean_ms={:.2} update_call_max_ms={:.2} fresh={} late_over_period={} blocked_ticks={} redraws={}",
                s.decode_lead_mean_ms, s.decode_lead_max_ms,
                s.decoded_wait_mean_ms, s.decoded_wait_max_ms,
                s.submit_late_mean_ms, s.submit_late_max_ms,
                s.interval_error_mean_ms, s.interval_error_max_ms,
                s.update_call_mean_ms, s.update_call_max_ms,
                s.fresh, s.late_over_period, s.blocked_ticks, s.redraws);
        }
        let last = self.last_submit;
        *self = Self::default();
        self.last_submit = last;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn distinguishes_deadlines_from_presentation_jitter() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut p = Pacing::default();
        p.decode(ms(3),ms(10));
        p.decode(ms(20),ms(15));
        assert_eq!(p.decode_lead.mean(),1.0);
        assert_eq!(p.decode_lead.max_ms,7.0);
        p.promoted(ms(5),ms(10));
        p.submission(ms(12),ms(14),Some((1,ms(10))),Some(10.0));
        p.submission(ms(35),ms(37),Some((1,ms(20))),Some(10.0));
        assert_eq!(p.submit_late.max_ms,15.0);
        assert_eq!(p.late_over_period,1);
        assert_eq!(p.interval_error.max_ms,13.0);
        p.submission(ms(40),ms(42),Some((2,ms(40))),Some(10.0));
        assert_eq!(p.interval_error.count,1);
    }
}
