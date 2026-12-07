use std::time::Duration;
use tokio::time::Instant;
use zksync_os_types::{PubdataMode, SystemTxType, ZkTransaction};

// The pinned committer accepts first-block timestamps for at least three days.
// Sealing idle imports by day one leaves two days for commit submission on that schedule.
const ROOT_ONLY_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) struct BatchDeadlineAnchor {
    first_block_timestamp: Option<u64>,
    defer_imports: bool,
    timeout: Option<Duration>,
    armed: bool,
}

impl BatchDeadlineAnchor {
    pub(super) fn new(pubdata_mode: PubdataMode) -> Self {
        Self {
            first_block_timestamp: None,
            defer_imports: pubdata_mode == PubdataMode::RelayedL2Calldata,
            timeout: None,
            armed: false,
        }
    }

    pub(super) fn observe_block(
        &mut self,
        timestamp: u64,
        transactions: &[ZkTransaction],
        caught_up: bool,
        batch_timeout: Duration,
    ) -> Option<(u64, Duration)> {
        let first_timestamp = *self.first_block_timestamp.get_or_insert(timestamp);
        // Executing an edge batch on Gateway can emit the next root for the edge to import.
        // Use the longer deadline while imports are the only reason to settle.
        let only_imports = self.defer_imports
            && !transactions.is_empty()
            && transactions.iter().all(|tx| {
                matches!(
                    tx.as_system_tx_type(),
                    Some(SystemTxType::ImportInteropRoots(_))
                )
            });
        let timeout = self.timeout.get_or_insert(if only_imports {
            ROOT_ONLY_MAX_AGE
        } else {
            batch_timeout
        });
        // Reconstruct the earliest timeout even before replay reaches the persisted tip.
        if !only_imports && batch_timeout < *timeout {
            *timeout = batch_timeout;
            self.armed = false;
        }
        if !caught_up || self.armed {
            return None;
        }
        self.armed = true;
        Some((first_timestamp, *timeout))
    }
}

// SYSCOIN: Preserve the timestamp-based deadline for benign clock skew while bounding malformed
// future replay/canonization timestamps.
const MAX_FUTURE_TIMESTAMP_SKEW: Duration = Duration::from_secs(5 * 60);

/// Converts a block's L2 unix timestamp into an absolute `tokio::time::Instant` at which
/// the batch containing that block should be sealed.
///
/// The deadline is `first_block_timestamp + batch_timeout`, expressed as an absolute wall-clock
/// instant. This makes the deadline restart-resilient: it is derived from the block timestamp
/// (which is deterministic and part of the chain state), not from `std::time::Instant::now()`
/// at the moment the batch was opened.
pub fn deadline_from_block_timestamp(
    block_timestamp: u64,
    batch_timeout: Duration,
    now_unix: u64,
) -> (Instant, u64) {
    let deadline_unix = block_timestamp.saturating_add(batch_timeout.as_secs());

    if deadline_unix <= now_unix {
        // Deadline already passed (e.g. replaying old blocks after a restart).
        // Seal as soon as possible — once catch-up replay is complete.
        (Instant::now(), now_unix)
    } else {
        let delay = Duration::from_secs(deadline_unix - now_unix);
        // SYSCOIN: Replay/canonized timestamps are not a public transaction input in the current
        // fork, but they can still come from WAL/rebuild/consensus state. Preserve the documented
        // `first_block_timestamp + batch_timeout` deadline within a small clock-skew window, but
        // cap malformed future timestamps so they cannot stall sealing or overflow `Instant`
        // arithmetic.
        let max_delay = batch_timeout.saturating_add(MAX_FUTURE_TIMESTAMP_SKEW);
        let delay = delay.min(max_delay);
        let now_instant = Instant::now();
        let Some(instant) = now_instant.checked_add(delay) else {
            return (now_instant, now_unix);
        };
        let unix_deadline = now_unix.saturating_add(delay.as_secs());

        (instant, unix_deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{B256, U256};
    use std::time::{SystemTime, UNIX_EPOCH};
    use zksync_os_contract_interface::InteropRoot;
    use zksync_os_types::SystemTxEnvelope;

    fn import_root(log_id: u64) -> ZkTransaction {
        SystemTxEnvelope::import_interop_roots(
            vec![InteropRoot {
                chainId: U256::from(57001),
                blockOrBatchNumber: U256::from(log_id),
                sides: vec![B256::repeat_byte(1)],
            }],
            log_id,
        )
        .into()
    }

    const NORMAL: Duration = Duration::from_secs(120);

    #[test]
    fn idle_imports_arm_once_at_the_replayed_first_block() {
        let mut anchor = BatchDeadlineAnchor::new(PubdataMode::RelayedL2Calldata);
        assert_eq!(
            anchor.observe_block(100, &[import_root(1)], false, NORMAL),
            None
        );
        assert_eq!(
            anchor.observe_block(101, &[import_root(2)], true, NORMAL),
            Some((100, ROOT_ONLY_MAX_AGE))
        );
        assert_eq!(
            anchor.observe_block(102, &[import_root(3)], true, NORMAL),
            None
        );
        let migration = SystemTxEnvelope::set_sl_chain_id(57001, 1).into();
        assert_eq!(
            anchor.observe_block(103, &[import_root(4), migration], true, NORMAL),
            Some((100, NORMAL))
        );
        assert_eq!(
            anchor.observe_block(104, &[import_root(5)], true, NORMAL),
            None
        );
    }

    #[test]
    fn work_never_postpones_an_existing_deadline() {
        let mut anchor = BatchDeadlineAnchor::new(PubdataMode::RelayedL2Calldata);
        let slow = ROOT_ONLY_MAX_AGE + Duration::from_secs(1);
        assert_eq!(
            anchor.observe_block(100, &[import_root(1)], true, slow),
            Some((100, ROOT_ONLY_MAX_AGE))
        );
        assert_eq!(anchor.observe_block(102, &[], true, slow), None);
    }

    #[test]
    fn replay_preserves_an_idle_deadline_after_slow_work_arrives() {
        let mut anchor = BatchDeadlineAnchor::new(PubdataMode::RelayedL2Calldata);
        let slow = ROOT_ONLY_MAX_AGE + Duration::from_secs(1);
        assert_eq!(
            anchor.observe_block(100, &[import_root(1)], false, slow),
            None
        );
        assert_eq!(anchor.observe_block(101, &[], false, slow), None);
        assert_eq!(
            anchor.observe_block(102, &[import_root(2)], true, slow),
            Some((100, ROOT_ONLY_MAX_AGE))
        );
        assert_eq!(anchor.observe_block(103, &[], true, slow), None);
    }

    #[test]
    fn direct_settlement_and_empty_gateway_blocks_keep_their_timeout() {
        let mut direct = BatchDeadlineAnchor::new(PubdataMode::Blobs);
        assert_eq!(
            direct.observe_block(100, &[import_root(1)], true, NORMAL),
            Some((100, NORMAL))
        );
        let mut gateway = BatchDeadlineAnchor::new(PubdataMode::RelayedL2Calldata);
        assert_eq!(gateway.observe_block(100, &[], false, NORMAL), None);
        assert_eq!(
            gateway.observe_block(101, &[import_root(1)], true, NORMAL),
            Some((100, NORMAL))
        );
    }

    #[test]
    fn historical_settlement_clock_uses_the_same_one_day_ceiling() {
        let first = 1_790_888_107;
        let day = 86_400;
        assert_eq!(
            deadline_from_block_timestamp(first, ROOT_ONLY_MAX_AGE, first + 1).1,
            first + day
        );
        let before = Instant::now();
        let (expired, timestamp) =
            deadline_from_block_timestamp(first, ROOT_ONLY_MAX_AGE, first + day + 1);
        assert!(expired >= before && expired <= Instant::now());
        assert_eq!(timestamp, first + day + 1);
    }

    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before UNIX epoch")
            .as_secs()
    }

    #[test]
    fn past_deadline_seals_immediately() {
        let now = Instant::now();
        let (deadline, unix_deadline) =
            deadline_from_block_timestamp(1, Duration::from_secs(300), now_unix());

        assert!(deadline <= now + Duration::from_secs(1));
        assert!(unix_deadline >= now_unix().saturating_sub(1));
    }

    #[test]
    fn current_timestamp_uses_configured_timeout() {
        let now = Instant::now();
        let timeout = Duration::from_secs(300);
        let (deadline, unix_deadline) =
            deadline_from_block_timestamp(now_unix(), timeout, now_unix());

        assert!(deadline >= now);
        assert!(deadline <= now + timeout + Duration::from_secs(1));
        assert!(unix_deadline <= now_unix().saturating_add(timeout.as_secs()));
    }

    #[test]
    fn small_future_timestamp_preserves_timestamp_based_slack() {
        let now = Instant::now();
        let timeout = Duration::from_secs(300);
        let future_timestamp = now_unix().saturating_add(60);
        let (deadline, unix_deadline) =
            deadline_from_block_timestamp(future_timestamp, timeout, now_unix());

        assert!(deadline >= now + timeout);
        assert!(deadline <= now + timeout + Duration::from_secs(61));
        assert!(unix_deadline <= now_unix().saturating_add(timeout.as_secs() + 60));
    }

    #[test]
    fn far_future_timestamp_is_capped_to_reasonable_delay() {
        let now = Instant::now();
        let timeout = Duration::from_secs(300);
        let future_timestamp = now_unix().saturating_add(10 * 365 * 24 * 60 * 60);
        let (deadline, unix_deadline) =
            deadline_from_block_timestamp(future_timestamp, timeout, now_unix());

        let max_delay = timeout + MAX_FUTURE_TIMESTAMP_SKEW;
        assert!(deadline >= now);
        assert!(deadline <= now + max_delay + Duration::from_secs(1));
        assert!(unix_deadline <= now_unix().saturating_add(max_delay.as_secs()));
    }

    #[test]
    fn extreme_future_timestamp_does_not_panic() {
        let now = Instant::now();
        let timeout = Duration::from_secs(300);
        let (deadline, unix_deadline) =
            deadline_from_block_timestamp(u64::MAX, timeout, now_unix());

        let max_delay = timeout + MAX_FUTURE_TIMESTAMP_SKEW;
        assert!(deadline >= now);
        assert!(deadline <= now + max_delay + Duration::from_secs(1));
        assert!(unix_deadline <= now_unix().saturating_add(max_delay.as_secs()));
    }
}
