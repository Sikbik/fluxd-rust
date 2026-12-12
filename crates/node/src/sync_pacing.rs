//! Coordinate the PoN header window with local block progress. A full window
//! is backpressure, and a momentarily empty window can still be mid-download.

use fluxd_storage::fjall::IdleMemtableTrim;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// The caller has already observed a full window. Register before re-reading
/// the height to catch a block that committed as the header task went to sleep.
/// Bound the wait so a chain rewind or silent peer is still noticed.
pub(super) async fn wait_for_room(
    progress: Option<&Notify>,
    idle: Duration,
    mut has_room: impl FnMut() -> Result<bool, String>,
) -> Result<(), String> {
    let Some(progress) = progress else {
        tokio::time::sleep(idle).await;
        return Ok(());
    };
    let wait = async {
        loop {
            let notified = progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if has_room()? {
                return Ok(());
            }
            notified.await;
        }
    };
    tokio::time::timeout(idle, wait).await.unwrap_or(Ok(()))
}

#[derive(Default)]
pub(super) struct QuietTip {
    observed: Option<(i32, Instant)>,
    awaiting_flush: bool,
}

impl QuietTip {
    /// Request a single allocator trim when a sequence of asynchronous
    /// rotations finishes. Busy polls and new blocks postpone that trim.
    pub(super) fn trim_after_flush(&mut self, progress: IdleMemtableTrim) -> bool {
        match progress {
            IdleMemtableTrim::Rotated(_) => self.awaiting_flush = true,
            IdleMemtableTrim::Deferred => {}
            IdleMemtableTrim::Idle => return std::mem::take(&mut self.awaiting_flush),
        }
        false
    }

    /// Release IBD cache capacity only after the same applied height has sat
    /// idle for two polling intervals. Peer-advertised heights cannot keep the
    /// large caches resident indefinitely.
    pub(super) fn ready(&mut self, height: i32, busy: bool, now: Instant) -> bool {
        if busy {
            self.observed = None;
            return false;
        }
        match self.observed {
            Some((last, since)) if height == last => {
                now.saturating_duration_since(since)
                    >= Duration::from_secs(2 * super::IDLE_SLEEP_SECS)
            }
            _ => {
                self.observed = Some((height, now));
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_tip_releases_pages_once_after_the_final_flush() {
        use IdleMemtableTrim::{Deferred, Idle, Rotated};
        let mut tip = QuietTip::default();
        assert!(!tip.trim_after_flush(Idle));
        assert!(!tip.trim_after_flush(Deferred));
        assert!(!tip.trim_after_flush(Idle));
        for waves in [1, 3] {
            for count in (1..=waves).rev() {
                assert!(!tip.trim_after_flush(Rotated(count)));
                assert!(!tip.trim_after_flush(Deferred));
                assert!(!tip.ready(10, true, Instant::now()));
                assert!(!tip.trim_after_flush(Deferred));
            }
            assert!(tip.trim_after_flush(Idle));
            assert!(!tip.trim_after_flush(Idle));
        }
    }

    #[tokio::test]
    async fn full_window_wakes_on_commits_and_rechecks_before_sleep() {
        let notify = Notify::new();
        let mut reads = 0;
        // Simulate a publication immediately after the height read. A
        // notification registered too late would lose this wakeup.
        let wait = wait_for_room(Some(&notify), Duration::from_secs(30), || {
            reads += 1;
            notify.notify_waiters();
            Ok(reads == 3)
        });
        tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reads, 3);
        let err = wait_for_room(Some(&notify), Duration::from_secs(1), || {
            Err("height read failed".into())
        })
        .await
        .unwrap_err();
        assert_eq!(err, "height read failed");
    }

    #[tokio::test]
    async fn stalled_window_returns_to_the_outer_rewind_check() {
        let notify = Notify::new();
        wait_for_room(Some(&notify), Duration::from_millis(1), || Ok(false))
            .await
            .unwrap();
    }

    #[test]
    fn trim_requires_a_quiet_tip_without_inflight_work() {
        let mut quiet = QuietTip::default();
        let t = Instant::now();
        let step = Duration::from_secs(super::super::IDLE_SLEEP_SECS);
        for i in 0..10 {
            assert!(!quiet.ready(100 + i * 160, false, t + step * i as u32));
        }
        let t = t + step * 10;
        assert!(!quiet.ready(1700, false, t));
        assert!(!quiet.ready(1700, false, t + step));
        assert!(!quiet.ready(1700, true, t + step * 2));
        assert!(!quiet.ready(1700, false, t + step * 3));
        assert!(quiet.ready(1700, false, t + step * 5));
    }
}
