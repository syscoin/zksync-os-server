use super::MAX_BLOCKS_PER_MESSAGE;
use super::ProtocolEvent;
use super::config::ExternalNodeProtocolConfig;
use crate::version::ZksProtocolVersionSpec;
use crate::wire::message::ZksMessage;
use crate::wire::replays::{RecordOverride, WireReplayRecord};
use alloy::primitives::BlockNumber;
use alloy::primitives::bytes::BytesMut;
use futures::{Stream, StreamExt};
use reth_network_peers::PeerId;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use zksync_os_storage_api::ReplayRecord;

/// Background task that drives the external-node side of a `zks` connection.
///
/// Sends a `GetBlockReplays` request immediately, then forwards each received `BlockReplays`
/// record to the local sequencer via `replay_sender` and advances `starting_block`.
///
/// Once the replay request is out, the connection has an inactivity timeout: if no message
/// arrives within `replay_inactivity_timeout` (or the message stream terminates while the RLPx
/// session stays up), a [`ProtocolEvent::ReplayStreamStalled`] is emitted so the service can
/// disconnect the peer and let a fresh session re-request replays. Without this, a session
/// whose data flow silently dies leaves the external node waiting forever.
pub(super) async fn run_en_connection<P: ZksProtocolVersionSpec>(
    conn: impl Stream<Item = ZksMessage<P>> + Unpin,
    outbound_tx: mpsc::Sender<BytesMut>,
    events_sender: mpsc::UnboundedSender<ProtocolEvent>,
    peer_id: PeerId,
    config: ExternalNodeProtocolConfig,
) {
    let ExternalNodeProtocolConfig {
        chain_id,
        starting_block,
        record_overrides,
        max_blocks_per_message,
        replay_sender,
        verification: _,
        replay_inactivity_timeout,
    } = config;

    if send_replay_request::<P>(
        &outbound_tx,
        &starting_block,
        record_overrides,
        max_blocks_per_message,
    )
    .await
    .is_err()
    {
        return;
    }
    receive_replays(
        conn,
        chain_id,
        starting_block,
        replay_sender,
        events_sender,
        peer_id,
        replay_inactivity_timeout,
    )
    .await;
}

async fn send_replay_request<P: ZksProtocolVersionSpec>(
    outbound_tx: &mpsc::Sender<BytesMut>,
    starting_block: &Arc<RwLock<BlockNumber>>,
    record_overrides: Vec<RecordOverride>,
    max_blocks_per_message: u64,
) -> Result<(), ()> {
    let next_block = *starting_block.read().unwrap();
    tracing::info!(next_block, "requesting block replays from main node");
    // The field remains optional to preserve the published `zks/5` request encoding. `None` is
    // valid on the wire and makes the main node fall back to one record per response.
    let max_blocks_per_message = Some(max_blocks_per_message.clamp(1, MAX_BLOCKS_PER_MESSAGE));
    let msg =
        ZksMessage::<P>::get_block_replays(next_block, max_blocks_per_message, record_overrides);
    outbound_tx.send(msg.encoded()).await.map_err(|_| ())
}

async fn receive_replays<P: ZksProtocolVersionSpec>(
    mut conn: impl Stream<Item = ZksMessage<P>> + Unpin,
    chain_id: u64,
    starting_block: Arc<RwLock<BlockNumber>>,
    replay_sender: mpsc::Sender<ReplayRecord>,
    events_sender: mpsc::UnboundedSender<ProtocolEvent>,
    peer_id: PeerId,
    inactivity_timeout: Duration,
) {
    let report_stalled = || {
        let next_block = *starting_block.read().unwrap();
        events_sender
            .send(ProtocolEvent::ReplayStreamStalled {
                peer_id,
                next_block,
            })
            .ok();
    };
    loop {
        // Measure time actually spent waiting on the peer.
        let inactivity_deadline = Instant::now() + inactivity_timeout;
        let msg = tokio::select! {
            msg = conn.next() => msg,
            _ = tokio::time::sleep_until(inactivity_deadline) => {
                // The session may still look established (RLPx pings can flow while the replay
                // stream is dead), so silence past the inactivity timeout is treated as a stall.
                tracing::warn!(
                    ?inactivity_timeout,
                    "no messages from replay peer within inactivity timeout; reporting stall"
                );
                report_stalled();
                return;
            }
        };
        let Some(msg) = msg else {
            // The message stream terminated (e.g. on a decode error) but the RLPx session may
            // still be alive; report a stall so the session gets torn down instead of lingering
            // half-dead with no replay flow.
            tracing::info!("replay message stream ended; reporting stall");
            report_stalled();
            return;
        };
        match msg {
            ZksMessage::GetBlockReplays(_) => {
                tracing::info!("ignoring request as local node is also waiting for records");
            }
            ZksMessage::BlockReplays(response) => {
                for record in response.records {
                    let block_number = record.block_number();
                    tracing::debug!(block_number, "received block replay");
                    let record: ReplayRecord = match record.try_into() {
                        Ok(record) => record,
                        Err(error) => {
                            tracing::info!(%error, "failed to recover replay block; reporting stall");
                            report_stalled();
                            return;
                        }
                    };

                    if P::VERSION == crate::version::ZksVersion::Zks6
                        && record.block_context.chain_id != chain_id
                    {
                        tracing::info!(block_number, "canonical replay belongs to another chain");
                        report_stalled();
                        return;
                    }
                    let Ok(permit) = replay_sender.reserve().await else {
                        tracing::trace!("network replay channel is closed");
                        return;
                    };
                    // SYSCOIN: Trusted peer sessions share this cursor. Reserve capacity
                    // first, then publish the record and advance the cursor under one lock.
                    let expected = {
                        let mut next = starting_block.write().unwrap();
                        if *next == block_number
                            && let Some(following) = block_number.checked_add(1)
                        {
                            permit.send(record);
                            *next = following;
                            continue;
                        }
                        *next
                    };
                    tracing::warn!(
                        block_number,
                        expected,
                        "replay block out of sequence; reporting stall"
                    );
                    report_stalled();
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ProtocolEvent;
    use crate::version::{ZksProtocolV5, ZksProtocolV6};
    use alloy::eips::Encodable2718;
    use alloy::primitives::B256;
    use assert_matches::assert_matches;
    use reth_network_peers::PeerId;
    use std::time::Duration;
    use zksync_os_metadata::NODE_SEMVER_VERSION;
    use zksync_os_storage_api::BlockContext;
    use zksync_os_types::{
        BlockStartCursors, ExecutionVersion, ProtocolSemanticVersion, SystemTxEnvelope,
    };

    const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(1);

    struct TestEnConnection {
        outbound_rx: mpsc::Receiver<BytesMut>,
        replay_rx: mpsc::Receiver<ReplayRecord>,
        events_rx: mpsc::UnboundedReceiver<ProtocolEvent>,
        peer_id: PeerId,
    }

    fn run_test_en_connection(
        conn: impl Stream<Item = ZksMessage<ZksProtocolV5>> + Unpin + Send + 'static,
    ) -> (tokio::task::JoinHandle<()>, TestEnConnection) {
        let (outbound_tx, outbound_rx) = mpsc::channel(8);
        let (replay_tx, replay_rx) = mpsc::channel(8);
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let peer_id = PeerId::random();
        let config = ExternalNodeProtocolConfig {
            chain_id: 31337,
            starting_block: Arc::new(RwLock::new(1)),
            record_overrides: vec![],
            max_blocks_per_message: 64,
            replay_sender: replay_tx,
            verification: None,
            replay_inactivity_timeout: INACTIVITY_TIMEOUT,
        };
        let task = tokio::spawn(run_en_connection::<ZksProtocolV5>(
            conn,
            outbound_tx,
            events_tx,
            peer_id,
            config,
        ));
        (
            task,
            TestEnConnection {
                outbound_rx,
                replay_rx,
                events_rx,
                peer_id,
            },
        )
    }

    fn test_record(block_number: BlockNumber) -> ReplayRecord {
        ReplayRecord::new(
            BlockContext {
                block_number,
                ..Default::default()
            },
            vec![],
            24,
            NODE_SEMVER_VERSION.clone(),
            ProtocolSemanticVersion::new(4, 5, 6),
            B256::random(),
            vec![],
            BlockStartCursors {
                l1_priority_id: 42,
                interop_root_id: 0,
                migration_number: 123,
                interop_fee_number: 456,
            },
        )
    }

    #[tokio::test]
    async fn malformed_canonical_system_tx_does_not_advance_replay_cursor() {
        let mut record = test_record(1);
        record.block_context.chain_id = 5757;
        record.block_context.execution_version = ExecutionVersion::V8 as u32;
        record.protocol_version = ProtocolSemanticVersion::new(0, 33, 2);
        let system = SystemTxEnvelope::set_sl_chain_id(57, 0);
        record.transactions = vec![system.clone().into()];
        let mut wire: <ZksProtocolV6 as ZksProtocolVersionSpec>::Record = record.into();
        let selector = alloy::consensus::Transaction::input(&system);
        let mut malformed = system.encoded_2718().to_vec();
        let offset = malformed
            .windows(4)
            .position(|window| window == &selector[..4])
            .unwrap();
        malformed[offset..offset + 4].fill(0);
        wire.transactions[0] = malformed.into();

        let next = Arc::new(RwLock::new(1));
        let (replay_tx, mut replay_rx) = mpsc::channel(1);
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let peer_id = PeerId::random();
        let incoming = futures::stream::iter([ZksMessage::<ZksProtocolV6>::BlockReplays(
            crate::wire::BlockReplays {
                records: vec![wire],
            },
        )]);
        receive_replays::<ZksProtocolV6>(
            incoming,
            5757,
            next.clone(),
            replay_tx,
            events_tx,
            peer_id,
            INACTIVITY_TIMEOUT,
        )
        .await;

        assert_eq!(*next.read().unwrap(), 1);
        assert!(replay_rx.try_recv().is_err());
        assert_matches!(
            events_rx.try_recv(),
            Ok(ProtocolEvent::ReplayStreamStalled { peer_id: stalled, next_block: 1 })
                if stalled == peer_id
        );
    }

    #[tokio::test]
    async fn canonical_replays_only_advance_the_registered_chain() {
        use crate::version::ZksProtocolV6;
        for (local, remote, patch, allowed) in [
            (5757, 5757, 2, true),
            (5757, 5757, 1, false),
            (5757, 31337, 2, false),
            (31337, 5757, 2, false),
        ] {
            let mut record = test_record(1);
            record.block_context.chain_id = remote;
            record.block_context.execution_version = 8;
            record.protocol_version = ProtocolSemanticVersion::new(0, 33, patch);
            let message = ZksMessage::<ZksProtocolV6>::block_replays(vec![record]);
            let cursor = Arc::new(RwLock::new(1));
            let (sender, mut receiver) = mpsc::channel(1);
            let (events, _results) = mpsc::unbounded_channel();
            receive_replays(
                futures::stream::iter([message]),
                local,
                cursor.clone(),
                sender,
                events,
                PeerId::random(),
                INACTIVITY_TIMEOUT,
            )
            .await;
            assert_eq!(receiver.try_recv().is_ok(), allowed);
            assert_eq!(*cursor.read().unwrap(), if allowed { 2 } else { 1 });
        }
    }

    #[tokio::test]
    async fn simultaneous_peers_advance_one_shared_replay_cursor_once() {
        let cursor = Arc::new(RwLock::new(1));
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send(test_record(0)).await.unwrap();
        let (events, mut results) = mpsc::unbounded_channel();
        let peer = |peer_id| {
            let message = ZksMessage::<ZksProtocolV5>::block_replays(vec![test_record(1)]);
            receive_replays(
                futures::stream::iter([message]).chain(futures::stream::pending()),
                31337,
                cursor.clone(),
                sender.clone(),
                events.clone(),
                peer_id,
                INACTIVITY_TIMEOUT,
            )
        };
        let first = peer(PeerId::random());
        let second_id = PeerId::random();
        let second = peer(second_id);
        tokio::pin!(first, second);
        // Backpressure places both sessions at the channel reservation before either can send.
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(receiver.try_recv().unwrap().block_context.block_number, 0);
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(receiver.try_recv().unwrap().block_context.block_number, 1);
        assert!(futures::poll!(&mut second).is_ready());
        assert!(receiver.try_recv().is_err());
        assert_eq!(*cursor.read().unwrap(), 2);
        assert_matches!(results.try_recv(), Ok(ProtocolEvent::ReplayStreamStalled { peer_id, next_block }) => {
            assert_eq!((peer_id, next_block), (second_id, 2));
        });
    }

    #[tokio::test(start_paused = true)]
    async fn inactivity_timeout_terminates_idle_replay_connection() {
        // A session that stays established but never delivers anything, like the one observed
        // when the main node's outbound flow silently dies.
        let conn = futures::stream::pending::<ZksMessage<ZksProtocolV5>>();
        let (task, mut handles) = run_test_en_connection(conn);

        task.await.expect("connection task must finish on its own");

        // The replay request went out before the stream went quiet.
        assert!(handles.outbound_rx.try_recv().is_ok());
        assert_matches!(
            handles.events_rx.try_recv(),
            Ok(ProtocolEvent::ReplayStreamStalled { peer_id, next_block }) => {
                assert_eq!(peer_id, handles.peer_id);
                assert_eq!(next_block, 1);
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn inactivity_timeout_resets_on_incoming_replays() {
        let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
        let conn = Box::pin(futures::stream::poll_fn(move |cx| msg_rx.poll_recv(cx)));
        let (task, mut handles) = run_test_en_connection(conn);

        // Deliver replays with gaps shorter than the inactivity timeout; cumulative time exceeds
        // the timeout several times over, so this only passes if activity resets the deadline.
        for block_number in 1..=3 {
            tokio::time::sleep(INACTIVITY_TIMEOUT.mul_f64(0.7)).await;
            msg_tx
                .send(ZksMessage::block_replays(vec![test_record(block_number)]))
                .expect("connection task must still be reading");
            let forwarded = handles.replay_rx.recv().await.expect("record forwarded");
            assert_eq!(forwarded.block_context.block_number, block_number);
        }
        assert!(
            !task.is_finished(),
            "inactivity timeout must not fire while replays keep arriving"
        );

        // Now go silent: the inactivity timeout terminates the connection from the next block.
        task.await.expect("connection task must finish on its own");
        assert_matches!(
            handles.events_rx.try_recv(),
            Ok(ProtocolEvent::ReplayStreamStalled { peer_id, next_block }) => {
                assert_eq!(peer_id, handles.peer_id);
                assert_eq!(next_block, 4);
            }
        );
    }

    #[tokio::test]
    async fn stream_end_emits_stalled_event() {
        // A decode error terminates the message stream while the RLPx session stays up; the EN
        // must report the stall so the session gets torn down instead of lingering half-dead.
        let conn = futures::stream::empty::<ZksMessage<ZksProtocolV5>>();
        let (task, mut handles) = run_test_en_connection(conn);

        task.await.expect("connection task must finish on its own");
        assert_matches!(
            handles.events_rx.try_recv(),
            Ok(ProtocolEvent::ReplayStreamStalled { peer_id, next_block }) => {
                assert_eq!(peer_id, handles.peer_id);
                assert_eq!(next_block, 1);
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn out_of_sequence_record_emits_stalled_event() {
        // The cursor starts at 1, so a record for block 5 breaks the sequence. The stream then
        // stays pending: the task must finish via the sequence check, not via stream end.
        let msg = ZksMessage::block_replays(vec![test_record(5)]);
        let conn = Box::pin(futures::stream::iter([msg]).chain(futures::stream::pending()));
        let (task, mut handles) = run_test_en_connection(conn);

        task.await.expect("connection task must finish on its own");
        assert_matches!(
            handles.events_rx.try_recv(),
            Ok(ProtocolEvent::ReplayStreamStalled { peer_id, next_block }) => {
                assert_eq!(peer_id, handles.peer_id);
                assert_eq!(next_block, 1);
            }
        );
        assert!(
            handles.replay_rx.try_recv().is_err(),
            "out-of-sequence record must not be forwarded to the sequencer"
        );
    }
}
