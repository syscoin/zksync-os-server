use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;
use zksync_os_storage_api::ReplayRecord;
use zksync_os_types::SystemTxType;

// The v33 mainnet committer accepts the first L2 timestamp for three days. Reserve two
// days for proof generation and L1 submission even when an edge receives only roots.
const IMPORT_ONLY_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Default)]
pub(super) struct BatchDeadline {
    first_block_timestamp: Option<u64>,
    unix_deadline: Option<u64>,
}

impl BatchDeadline {
    pub(super) fn observe(
        &mut self,
        record: &ReplayRecord,
        batch_timeout: Duration,
        direct_poda: bool,
    ) -> u64 {
        let first = *self
            .first_block_timestamp
            .get_or_insert(record.block_context.timestamp);
        let imports_only = direct_poda
            && record.protocol_version.is_direct_poda_v33()
            && record.force_preimages.is_empty()
            && !record.transactions.is_empty()
            && record.transactions.iter().all(|tx| {
                matches!(
                    tx.as_system_tx_type(),
                    Some(SystemTxType::ImportInteropRoots(_))
                )
            });
        let timeout = if imports_only {
            IMPORT_ONLY_TIMEOUT
        } else {
            batch_timeout
        };
        let candidate = first.saturating_add(timeout.as_secs());
        let deadline = self.unix_deadline.get_or_insert(candidate);
        *deadline = (*deadline).min(candidate);
        *deadline
    }
}

pub(super) fn deadline_instant(unix_deadline: u64) -> Instant {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before UNIX epoch")
        .as_secs();
    Instant::now() + Duration::from_secs(unix_deadline.saturating_sub(now_unix))
}
