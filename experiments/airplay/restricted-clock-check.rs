#[cfg(test)]
mod tests {
    use catplay_carplay::clock::{Clock, MediaClock, MediaClockSession, NtpU64, RtcpTimeSyncPacket};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    };
    struct ClockFixture(Arc<AtomicU64>, Instant);
    impl Clock for ClockFixture {
        fn elapsed_ns(&self) -> i128 {
            self.0.load(Ordering::Relaxed) as i128
        }
        fn encode_ns(&self, t: Instant) -> i128 {
            t.saturating_duration_since(self.1).as_nanos() as i128
        }
        fn decode_ns(&self, ns: i128) -> Instant {
            self.1 + Duration::from_nanos(ns.max(0) as u64)
        }
    }
    fn fixture() -> (MediaClockSession<ClockFixture>, Arc<AtomicU64>) {
        let ticks = Arc::new(AtomicU64::new(1_000_000_000));
        (
            MediaClockSession::new_restricted_with_clock(ClockFixture(ticks.clone(), Instant::now())),
            ticks,
        )
    }
    fn advance(t: &AtomicU64, ms: u64) {
        t.fetch_add(ms * 1_000_000, Ordering::Relaxed);
    }
    fn response(req: RtcpTimeSyncPacket, offset_ms: i128) -> RtcpTimeSyncPacket {
        let remote = NtpU64::from_monotonic_nanos(req.t3.as_nanos() + offset_ms * 1_000_000);
        RtcpTimeSyncPacket::build_response(req.t3, remote, remote)
    }
    fn sync(c: &mut MediaClockSession<ClockFixture>, t: &AtomicU64) {
        for _ in 0..3 {
            let req = c.create_ping();
            advance(t, 10);
            assert!(c.feed_restricted(response(req, 20)));
            advance(t, 50);
        }
        assert!(c.is_synchronized());
    }
    #[test]
    fn strict_packet_kind_size_and_version() {
        let req = RtcpTimeSyncPacket::build_request(NtpU64(1));
        assert!(RtcpTimeSyncPacket::parse_response_strict(&req.serialize()).is_none());
        let valid = response(req, 20).serialize();
        assert!(RtcpTimeSyncPacket::parse_response_strict(&valid).is_some());
        let mut bad = valid.to_vec();
        bad.push(0);
        assert!(RtcpTimeSyncPacket::parse_response_strict(&bad).is_none());
        let mut bad = valid;
        bad[0] = 0xa0;
        assert!(RtcpTimeSyncPacket::parse_response_strict(&bad).is_none());
    }
    #[test]
    fn initial_burst_rejects_unsolicited_replayed_and_superseded_response() {
        let (mut c, t) = fixture();
        let unsolicited = RtcpTimeSyncPacket::build_request(NtpU64(1));
        assert!(!c.feed_restricted(response(unsolicited, 20)));
        let old = c.create_ping();
        advance(&t, 50);
        let next = c.create_ping();
        advance(&t, 10);
        assert!(!c.feed_restricted(response(old, 20)));
        let good = response(next, 20);
        assert!(c.feed_restricted(good));
        for _ in 0..4 {
            assert!(!c.feed_restricted(good));
        }
        assert!(!c.is_synchronized());
        for _ in 0..2 {
            advance(&t, 50);
            let req = c.create_ping();
            advance(&t, 10);
            assert!(c.feed_restricted(response(req, 20)));
        }
        assert!(c.is_synchronized());
    }
    #[test]
    fn negative_service_delay_and_late_probe_rejected() {
        let (mut c, t) = fixture();
        let req = c.create_ping();
        advance(&t, 10);
        let r = response(req, 20);
        let reversed = RtcpTimeSyncPacket::build_response(r.t1, NtpU64::from_monotonic_nanos(r.t2.as_nanos() + 5_000_000), r.t3);
        assert!(!c.feed_restricted(reversed));
        advance(&t, 300);
        assert!(!c.feed_restricted(r));
        assert!(!c.is_synchronized());
    }
    #[test]
    fn stale_or_discontinuous_clock_never_resumes() {
        let (mut c, t) = fixture();
        sync(&mut c, &t);
        advance(&t, 3000);
        assert!(!c.is_synchronized());
        let req = c.create_ping();
        advance(&t, 10);
        assert!(!c.feed_restricted(response(req, 20)));
        let (mut c, t) = fixture();
        sync(&mut c, &t);
        let req = c.create_ping();
        advance(&t, 10);
        assert!(!c.feed_restricted(response(req, 500)));
        assert!(!c.is_synchronized());
        let req = c.create_ping();
        advance(&t, 10);
        assert!(!c.feed_restricted(response(req, 20)));
    }
}
