//! Offline model of strict MF input/output metadata correlation.
//! Not wired into production: native timestamp preservation is unverified.
use std::collections::VecDeque;

const MAX_PENDING: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Scope {
    owner: u64,
    generation: u64,
    transform_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Meta {
    scope: Scope,
    pts_us: u64,
    // Opaque per-input marker represents deadline/submission metadata.
    marker: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Stale,
    TimestampOverflow,
    DuplicatePending,
    Full,
    UnknownTimestamp,
}

fn sample_time(pts_us: u64) -> Result<i64, Fault> {
    i64::try_from(pts_us)
        .ok()
        .and_then(|v| v.checked_mul(10))
        .ok_or(Fault::TimestampOverflow)
}

struct Pending {
    scope: Scope,
    items: VecDeque<Meta>,
}

impl Pending {
    fn new(scope: Scope) -> Self {
        Self {
            scope,
            items: VecDeque::new(),
        }
    }

    // Caller explicitly establishes a fresh decoder/transform. Do not
    // implicitly accept a new scope on arrival of a stale packet.
    fn reset(&mut self, scope: Scope) {
        self.items.clear();
        self.scope = scope;
    }

    fn check_input(&self, meta: Meta) -> Result<i64, Fault> {
        if meta.scope != self.scope {
            return Err(Fault::Stale);
        }
        let ts = sample_time(meta.pts_us)?;
        if self.items.iter().any(|item| item.pts_us == meta.pts_us) {
            return Err(Fault::DuplicatePending);
        }
        if self.items.len() >= MAX_PENDING {
            return Err(Fault::Full);
        }
        Ok(ts)
    }

    // Model commitment only after ProcessInput succeeds. A failed input
    // never occupies a slot. Real integration must drain/recheck on
    // MF_E_NOTACCEPTING without recording an unaccepted input.
    fn accepted(&mut self, meta: Meta) -> Result<(), Fault> {
        self.check_input(meta)?;
        self.items.push_back(meta);
        Ok(())
    }

    fn output(&mut self, scope: Scope, raw_sample_time: i64) -> Result<Meta, Fault> {
        if scope != self.scope {
            return Err(Fault::Stale);
        }
        let index = self
            .items
            .iter()
            .position(|meta| sample_time(meta.pts_us).ok() == Some(raw_sample_time))
            .ok_or(Fault::UnknownTimestamp)?;
        Ok(self.items.remove(index).expect("matching index exists"))
    }
}

fn scope(owner: u64, generation: u64, transform_epoch: u64) -> Scope {
    Scope {
        owner,
        generation,
        transform_epoch,
    }
}

fn meta(scope: Scope, pts_us: u64, marker: u64) -> Meta {
    Meta { scope, pts_us, marker }
}

#[test]
fn reordered_outputs_preserve_exact_input_metadata() {
    let s = scope(1, 2, 3);
    let mut pending = Pending::new(s);
    for (pts, marker) in [(0, 100), (100_000, 101), (66_667, 102), (33_333, 103)] {
        pending.accepted(meta(s, pts, marker)).unwrap();
    }
    for (pts, marker) in [(0, 100), (33_333, 103), (66_667, 102), (100_000, 101)] {
        assert_eq!(pending.output(s, sample_time(pts).unwrap()), Ok(meta(s, pts, marker)));
    }
    assert!(pending.items.is_empty());
}

#[test]
fn fractional_negative_and_unknown_outputs_do_not_consume_metadata() {
    let s = scope(1, 2, 3);
    let mut pending = Pending::new(s);
    pending.accepted(meta(s, 0, 10)).unwrap();
    pending.accepted(meta(s, 100, 11)).unwrap();
    for bad in [-1, 1, 9, 999, 1001, 1009, 1010, i64::MAX] {
        assert_eq!(pending.output(s, bad), Err(Fault::UnknownTimestamp));
        assert_eq!(pending.items.len(), 2);
    }
    assert_eq!(pending.output(s, 1000), Ok(meta(s, 100, 11)));
    assert_eq!(pending.output(s, 1000), Err(Fault::UnknownTimestamp));
    assert_eq!(pending.output(s, 0), Ok(meta(s, 0, 10)));
}

#[test]
fn duplicate_inflight_pts_is_rejected_without_replacing_original() {
    let s = scope(1, 2, 3);
    let mut pending = Pending::new(s);
    pending.accepted(meta(s, 10, 1)).unwrap();
    assert_eq!(pending.accepted(meta(s, 10, 2)), Err(Fault::DuplicatePending));
    assert_eq!(pending.output(s, 100), Ok(meta(s, 10, 1)));
    // After consumption a PTS can be reused. Raw MF timestamps alone cannot
    // distinguish a replayed old output from the new input with the same PTS.
    // Native verification of exactly-once output remains required.
    pending.accepted(meta(s, 10, 3)).unwrap();
    assert_eq!(pending.output(s, 100), Ok(meta(s, 10, 3)));
}

#[test]
fn explicit_scope_reset_rejects_stale_owner_generation_and_transform() {
    let old = scope(1, 2, 3);
    let mut pending = Pending::new(old);
    pending.accepted(meta(old, 10, 1)).unwrap();
    let current = scope(2, 3, 4);
    pending.reset(current);
    pending.accepted(meta(current, 10, 2)).unwrap();
    for stale in [old, scope(1, 3, 4), scope(2, 2, 4), scope(2, 3, 3)] {
        assert_eq!(pending.accepted(meta(stale, 20, 9)), Err(Fault::Stale));
        assert_eq!(pending.output(stale, 100), Err(Fault::Stale));
    }
    assert_eq!(pending.output(current, 100), Ok(meta(current, 10, 2)));
}

#[test]
fn capacity_and_preflight_do_not_commit_unaccepted_inputs() {
    let s = scope(1, 2, 3);
    let mut pending = Pending::new(s);
    for i in 0..MAX_PENDING as u64 {
        assert_eq!(pending.check_input(meta(s, i, i)), Ok((i * 10) as i64));
        assert_eq!(pending.items.len(), i as usize);
        pending.accepted(meta(s, i, i)).unwrap();
    }
    assert_eq!(pending.accepted(meta(s, 1000, 1000)), Err(Fault::Full));
    assert_eq!(pending.items.len(), MAX_PENDING);
    assert_eq!(pending.output(s, 310), Ok(meta(s, 31, 31)));
    pending.accepted(meta(s, 1000, 1000)).unwrap();
    assert_eq!(pending.items.len(), MAX_PENDING);
    pending.reset(scope(1, 3, 4));
    assert!(pending.items.is_empty());
}

#[test]
fn conversion_rejects_overflow_without_mutating_queue() {
    let s = scope(1, 2, 3);
    let mut pending = Pending::new(s);
    let largest = i64::MAX as u64 / 10;
    assert_eq!(sample_time(largest), Ok((largest * 10) as i64));
    for invalid in [largest + 1, u64::MAX] {
        assert_eq!(pending.accepted(meta(s, invalid, 0)), Err(Fault::TimestampOverflow));
    }
    assert!(pending.items.is_empty());
}
