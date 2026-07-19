use crate::frame::{Frame, FrameError, FrameType, MAX_FRAME_PAYLOAD_BYTES};
use crate::sequence_window::SequenceWindow;
use crate::{NodeId, valid_unicast};
use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt::{Display, Formatter};

const SEND_WINDOW_CAPACITY: usize = 63;
const MAX_SEND_DISTANCE: u32 = 63;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransmitOutcome {
    pub accepted: bool,
    pub duration_us: u64,
}

impl TransmitOutcome {
    pub const fn new(accepted: bool, duration_us: u64) -> Self {
        Self {
            accepted,
            duration_us,
        }
    }
}

pub trait IntoTransmitOutcome {
    fn into_transmit_outcome(self) -> TransmitOutcome;
}

impl IntoTransmitOutcome for bool {
    fn into_transmit_outcome(self) -> TransmitOutcome {
        TransmitOutcome::new(self, 0)
    }
}

impl IntoTransmitOutcome for TransmitOutcome {
    fn into_transmit_outcome(self) -> TransmitOutcome {
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryMethod {
    Fixed,
    Linear,
    Exponential,
}

impl RetryMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Linear => "linear",
            Self::Exponential => "exponential",
        }
    }
}

impl std::str::FromStr for RetryMethod {
    type Err = LinkError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "fixed" => Ok(Self::Fixed),
            "linear" => Ok(Self::Linear),
            "exponential" => Ok(Self::Exponential),
            _ => Err(LinkError::UnknownRetryMethod),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryConfig {
    pub method: RetryMethod,
    pub ack_timeout_us: u64,
    pub maximum_backoff_us: u64,
    pub fast_attempts: u32,
    pub custody_retry_us: u64,
    pub maximum_custody_backoff_us: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            method: RetryMethod::Fixed,
            ack_timeout_us: 250_000,
            maximum_backoff_us: 2_000_000,
            fast_attempts: 4,
            custody_retry_us: 2_000_000,
            maximum_custody_backoff_us: 60_000_000,
        }
    }
}

impl RetryConfig {
    fn validate(self) -> Result<Self, LinkError> {
        if self.ack_timeout_us == 0
            || self.maximum_backoff_us == 0
            || self.fast_attempts == 0
            || self.custody_retry_us == 0
            || self.maximum_custody_backoff_us < self.custody_retry_us
            || self.maximum_backoff_us < self.ack_timeout_us
        {
            return Err(LinkError::InvalidRetryConfig);
        }
        Ok(self)
    }

    fn retry_delay_us(self, attempt: u32) -> u64 {
        let multiplier = match self.method {
            RetryMethod::Fixed => 1,
            RetryMethod::Linear => u64::from(attempt),
            RetryMethod::Exponential => 1_u64
                .checked_shl(attempt.saturating_sub(1))
                .unwrap_or(u64::MAX),
        };
        self.ack_timeout_us
            .saturating_mul(multiplier)
            .min(self.maximum_backoff_us)
    }

    fn custody_delay_us(self, cycle: u32) -> u64 {
        self.custody_retry_us
            .saturating_mul(1_u64.checked_shl(cycle).unwrap_or(u64::MAX))
            .min(self.maximum_custody_backoff_us)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LinkStats {
    pub data_tx: u64,
    pub ack_tx: u64,
    pub retries: u64,
    pub local_tx_failures: u64,
    pub data_rx: u64,
    pub ack_rx: u64,
    pub delivered: u64,
    pub duplicates: u64,
    pub malformed: u64,
    pub not_for_us: u64,
    pub custody_holds: u64,
    pub flow_control_queued: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkError {
    InvalidNode,
    InvalidDestination,
    PayloadTooLarge,
    InvalidRetryConfig,
    UnknownRetryMethod,
    SequenceInUse,
    Frame(FrameError),
}

impl Display for LinkError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for LinkError {}

impl From<FrameError> for LinkError {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RetryPhase {
    Fast { attempts: u32 },
    Custody { cycle: u32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingState {
    Queued,
    Active {
        phase: RetryPhase,
        total_attempts: u64,
        next_attempt_us: u64,
    },
}

#[derive(Clone, Debug)]
struct PendingFrame {
    encoded: Vec<u8>,
    state: PendingState,
}

struct PeerSendState {
    next_sequence: u32,
    order: VecDeque<u32>,
    pending: BTreeMap<u32, PendingFrame>,
}

impl Default for PeerSendState {
    fn default() -> Self {
        Self {
            next_sequence: 1,
            order: VecDeque::new(),
            pending: BTreeMap::new(),
        }
    }
}

impl PeerSendState {
    fn prune_order(&mut self) {
        while self
            .order
            .front()
            .is_some_and(|sequence| !self.pending.contains_key(sequence))
        {
            self.order.pop_front();
        }
    }

    fn in_flight_count(&self) -> usize {
        self.pending
            .values()
            .filter(|pending| matches!(pending.state, PendingState::Active { .. }))
            .count()
    }

    fn queued_count(&self) -> usize {
        self.pending.len().saturating_sub(self.in_flight_count())
    }
}

pub struct ReliableLink {
    id: NodeId,
    retry: RetryConfig,
    send_peers: BTreeMap<NodeId, PeerSendState>,
    receive_windows: BTreeMap<NodeId, SequenceWindow>,
    stats: LinkStats,
}

impl ReliableLink {
    pub fn new(id: NodeId, retry: RetryConfig) -> Result<Self, LinkError> {
        if !valid_unicast(id) {
            return Err(LinkError::InvalidNode);
        }
        Ok(Self {
            id,
            retry: retry.validate()?,
            send_peers: BTreeMap::new(),
            receive_windows: BTreeMap::new(),
            stats: LinkStats::default(),
        })
    }

    pub fn id(&self) -> NodeId {
        self.id
    }

    pub fn stats(&self) -> LinkStats {
        self.stats
    }

    pub fn pending_count(&self) -> usize {
        self.send_peers
            .values()
            .map(|peer| peer.pending.len())
            .sum()
    }

    pub fn in_flight_count(&self, destination: NodeId) -> usize {
        self.send_peers
            .get(&destination)
            .map_or(0, PeerSendState::in_flight_count)
    }

    pub fn queued_count(&self, destination: NodeId) -> usize {
        self.send_peers
            .get(&destination)
            .map_or(0, PeerSendState::queued_count)
    }

    pub fn next_wakeup_us(&self) -> Option<u64> {
        self.send_peers
            .values()
            .flat_map(|peer| peer.pending.values())
            .filter_map(|pending| match pending.state {
                PendingState::Active {
                    next_attempt_us, ..
                } => Some(next_attempt_us),
                PendingState::Queued => None,
            })
            .min()
    }

    pub fn set_retry_config(&mut self, retry: RetryConfig) -> Result<(), LinkError> {
        self.retry = retry.validate()?;
        Ok(())
    }

    pub fn send<F, R>(
        &mut self,
        destination: NodeId,
        payload: Vec<u8>,
        now_us: u64,
        transmit: &mut F,
    ) -> Result<u32, LinkError>
    where
        F: FnMut(NodeId, &[u8]) -> R,
        R: IntoTransmitOutcome,
    {
        if !valid_unicast(destination) || destination == self.id {
            return Err(LinkError::InvalidDestination);
        }
        if payload.len() > MAX_FRAME_PAYLOAD_BYTES {
            return Err(LinkError::PayloadTooLarge);
        }
        let peer = self.send_peers.entry(destination).or_default();
        let sequence = peer.next_sequence;
        if peer.pending.contains_key(&sequence) {
            return Err(LinkError::SequenceInUse);
        }
        peer.next_sequence = peer.next_sequence.wrapping_add(1);
        let encoded = Frame {
            frame_type: FrameType::Data,
            source: self.id,
            destination,
            sequence,
            payload,
        }
        .encode()?;
        peer.order.push_back(sequence);
        peer.pending.insert(
            sequence,
            PendingFrame {
                encoded,
                state: PendingState::Queued,
            },
        );
        let was_queued = peer.in_flight_count() >= SEND_WINDOW_CAPACITY;
        self.promote(destination, now_us, transmit);
        if was_queued || self.queued_count(destination) != 0 {
            self.stats.flow_control_queued = self.stats.flow_control_queued.saturating_add(1);
        }
        Ok(sequence)
    }

    pub fn receive<T, D, R>(
        &mut self,
        bytes: &[u8],
        now_us: u64,
        transmit: &mut T,
        deliver: &mut D,
    ) -> Result<(), LinkError>
    where
        T: FnMut(NodeId, &[u8]) -> R,
        R: IntoTransmitOutcome,
        D: FnMut(NodeId, u32, &[u8]),
    {
        let Ok(frame) = Frame::decode(bytes) else {
            self.stats.malformed = self.stats.malformed.saturating_add(1);
            return Ok(());
        };
        if frame.destination != self.id {
            self.stats.not_for_us = self.stats.not_for_us.saturating_add(1);
            return Ok(());
        }
        if frame.frame_type == FrameType::Ack {
            self.stats.ack_rx = self.stats.ack_rx.saturating_add(1);
            let removed = self.send_peers.get_mut(&frame.source).and_then(|peer| {
                let is_active = peer
                    .pending
                    .get(&frame.sequence)
                    .is_some_and(|pending| matches!(pending.state, PendingState::Active { .. }));
                is_active
                    .then(|| peer.pending.remove(&frame.sequence))
                    .flatten()
            });
            if removed.is_some() {
                if let Some(peer) = self.send_peers.get_mut(&frame.source) {
                    peer.prune_order();
                }
                self.promote(frame.source, now_us, transmit);
            }
            return Ok(());
        }

        self.stats.data_rx = self.stats.data_rx.saturating_add(1);
        let ack = Frame {
            frame_type: FrameType::Ack,
            source: self.id,
            destination: frame.source,
            sequence: frame.sequence,
            payload: Vec::new(),
        }
        .encode()?;
        self.stats.ack_tx = self.stats.ack_tx.saturating_add(1);
        if !transmit(frame.source, &ack)
            .into_transmit_outcome()
            .accepted
        {
            self.stats.local_tx_failures = self.stats.local_tx_failures.saturating_add(1);
        }

        if !self
            .receive_windows
            .entry(frame.source)
            .or_default()
            .accept(frame.sequence)
        {
            self.stats.duplicates = self.stats.duplicates.saturating_add(1);
            return Ok(());
        }
        self.stats.delivered = self.stats.delivered.saturating_add(1);
        deliver(frame.source, frame.sequence, &frame.payload);
        Ok(())
    }

    pub fn poll<F, R>(&mut self, now_us: u64, transmit: &mut F)
    where
        F: FnMut(NodeId, &[u8]) -> R,
        R: IntoTransmitOutcome,
    {
        let due: Vec<(NodeId, u32)> = self
            .send_peers
            .iter()
            .flat_map(|(destination, peer)| {
                peer.pending.iter().filter_map(move |(sequence, pending)| {
                    matches!(
                        pending.state,
                        PendingState::Active {
                            next_attempt_us,
                            ..
                        } if next_attempt_us <= now_us
                    )
                    .then_some((*destination, *sequence))
                })
            })
            .collect();
        for (destination, sequence) in due {
            if let Some(pending) = self
                .send_peers
                .get_mut(&destination)
                .and_then(|peer| peer.pending.get_mut(&sequence))
            {
                attempt(
                    self.retry,
                    &mut self.stats,
                    destination,
                    pending,
                    now_us,
                    transmit,
                );
            }
        }
    }

    fn promote<F, R>(&mut self, destination: NodeId, now_us: u64, transmit: &mut F)
    where
        F: FnMut(NodeId, &[u8]) -> R,
        R: IntoTransmitOutcome,
    {
        let Some(peer) = self.send_peers.get_mut(&destination) else {
            return;
        };
        peer.prune_order();
        let mut base = peer.order.iter().find_map(|sequence| {
            peer.pending.get(sequence).and_then(|pending| {
                matches!(pending.state, PendingState::Active { .. }).then_some(*sequence)
            })
        });
        let mut active = peer.in_flight_count();
        let mut promoted = Vec::new();
        for sequence in &peer.order {
            if active >= SEND_WINDOW_CAPACITY {
                break;
            }
            let Some(pending) = peer.pending.get_mut(sequence) else {
                continue;
            };
            if pending.state != PendingState::Queued {
                continue;
            }
            if base.is_some_and(|oldest| sequence.wrapping_sub(oldest) > MAX_SEND_DISTANCE) {
                break;
            }
            base.get_or_insert(*sequence);
            pending.state = PendingState::Active {
                phase: RetryPhase::Fast { attempts: 0 },
                total_attempts: 0,
                next_attempt_us: now_us,
            };
            active += 1;
            promoted.push(*sequence);
        }
        for sequence in promoted {
            if let Some(pending) = peer.pending.get_mut(&sequence) {
                attempt(
                    self.retry,
                    &mut self.stats,
                    destination,
                    pending,
                    now_us,
                    transmit,
                );
            }
        }
    }
}

fn attempt<F, R>(
    retry: RetryConfig,
    stats: &mut LinkStats,
    destination: NodeId,
    pending: &mut PendingFrame,
    now_us: u64,
    transmit: &mut F,
) where
    F: FnMut(NodeId, &[u8]) -> R,
    R: IntoTransmitOutcome,
{
    let PendingState::Active {
        phase,
        total_attempts,
        ..
    } = pending.state
    else {
        return;
    };
    if total_attempts != 0 {
        stats.retries = stats.retries.saturating_add(1);
    }
    stats.data_tx = stats.data_tx.saturating_add(1);
    let outcome = transmit(destination, &pending.encoded).into_transmit_outcome();
    if !outcome.accepted {
        stats.local_tx_failures = stats.local_tx_failures.saturating_add(1);
    }
    let completed_us = now_us.saturating_add(outcome.duration_us);
    let total_attempts = total_attempts.saturating_add(1);
    pending.state = match phase {
        RetryPhase::Fast { attempts } => {
            let attempts = attempts.saturating_add(1);
            if attempts >= retry.fast_attempts {
                stats.custody_holds = stats.custody_holds.saturating_add(1);
                PendingState::Active {
                    phase: RetryPhase::Custody { cycle: 0 },
                    total_attempts,
                    next_attempt_us: completed_us.saturating_add(retry.custody_delay_us(0)),
                }
            } else {
                PendingState::Active {
                    phase: RetryPhase::Fast { attempts },
                    total_attempts,
                    next_attempt_us: completed_us.saturating_add(retry.retry_delay_us(attempts)),
                }
            }
        }
        RetryPhase::Custody { cycle } => {
            let cycle = cycle.saturating_add(1);
            stats.custody_holds = stats.custody_holds.saturating_add(1);
            PendingState::Active {
                phase: RetryPhase::Custody { cycle },
                total_attempts,
                next_attempt_us: completed_us.saturating_add(retry.custody_delay_us(cycle)),
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::{PendingState, ReliableLink, RetryConfig, RetryMethod, TransmitOutcome};
    use crate::frame::{Frame, FrameType};

    fn ack(source: u16, destination: u16, sequence: u32) -> Vec<u8> {
        Frame {
            frame_type: FrameType::Ack,
            source,
            destination,
            sequence,
            payload: Vec::new(),
        }
        .encode()
        .unwrap()
    }

    #[test]
    fn lost_ack_retries_without_duplicate_delivery() {
        let retry = RetryConfig {
            ack_timeout_us: 100,
            maximum_backoff_us: 1_000,
            fast_attempts: 3,
            custody_retry_us: 2_000,
            maximum_custody_backoff_us: 10_000,
            ..RetryConfig::default()
        };
        let mut sender = ReliableLink::new(1, retry).unwrap();
        let mut receiver = ReliableLink::new(2, retry).unwrap();
        let mut from_sender = Vec::new();
        let sequence = sender
            .send(2, b"hello".to_vec(), 0, &mut |destination, bytes| {
                from_sender.push((destination, bytes.to_vec()));
                true
            })
            .unwrap();
        let mut from_receiver = Vec::new();
        let mut deliveries = 0;
        receiver
            .receive(
                &from_sender[0].1,
                10,
                &mut |destination, bytes| {
                    from_receiver.push((destination, bytes.to_vec()));
                    true
                },
                &mut |source, received_sequence, payload| {
                    assert_eq!(
                        (source, received_sequence, payload),
                        (1, sequence, b"hello".as_slice())
                    );
                    deliveries += 1;
                },
            )
            .unwrap();

        sender.poll(100, &mut |destination, bytes| {
            from_sender.push((destination, bytes.to_vec()));
            true
        });
        receiver
            .receive(
                &from_sender[1].1,
                110,
                &mut |destination, bytes| {
                    from_receiver.push((destination, bytes.to_vec()));
                    true
                },
                &mut |_, _, _| deliveries += 1,
            )
            .unwrap();
        sender
            .receive(
                &from_receiver[1].1,
                120,
                &mut |_, _| true,
                &mut |_, _, _| {},
            )
            .unwrap();

        assert_eq!(deliveries, 1);
        assert_eq!(receiver.stats().duplicates, 1);
        assert_eq!(sender.stats().retries, 1);
        assert_eq!(sender.pending_count(), 0);
    }

    #[test]
    fn methods_change_wakeup_without_changing_link_engine() {
        let mut retry = RetryConfig {
            ack_timeout_us: 100,
            maximum_backoff_us: 1_000,
            fast_attempts: 10,
            custody_retry_us: 2_000,
            maximum_custody_backoff_us: 10_000,
            method: RetryMethod::Linear,
        };
        let mut link = ReliableLink::new(1, retry).unwrap();
        link.send(2, vec![1], 1_000, &mut |_, _| true).unwrap();
        assert_eq!(link.next_wakeup_us(), Some(1_100));
        link.poll(1_100, &mut |_, _| true);
        assert_eq!(link.next_wakeup_us(), Some(1_300));

        retry.method = RetryMethod::Exponential;
        link.set_retry_config(retry).unwrap();
        link.poll(1_300, &mut |_, _| true);
        assert_eq!(link.next_wakeup_us(), Some(1_700));
    }

    #[test]
    fn ack_timeout_starts_after_transmission_completion() {
        let retry = RetryConfig {
            ack_timeout_us: 250_000,
            maximum_backoff_us: 1_000_000,
            fast_attempts: 2,
            ..RetryConfig::default()
        };
        let mut link = ReliableLink::new(1, retry).unwrap();
        link.send(2, vec![1; 64], 10_000, &mut |_, _| {
            TransmitOutcome::new(true, 390_144)
        })
        .unwrap();
        assert_eq!(link.next_wakeup_us(), Some(650_144));
        link.poll(650_143, &mut |_, _| TransmitOutcome::new(true, 390_144));
        assert_eq!(link.stats().data_tx, 1);
        link.poll(650_144, &mut |_, _| TransmitOutcome::new(true, 390_144));
        assert_eq!(link.stats().data_tx, 2);
    }

    #[test]
    fn custody_retries_back_off_without_restarting_fast_cycle() {
        let retry = RetryConfig {
            ack_timeout_us: 100,
            maximum_backoff_us: 1_000,
            fast_attempts: 2,
            custody_retry_us: 1_000,
            maximum_custody_backoff_us: 4_000,
            ..RetryConfig::default()
        };
        let mut link = ReliableLink::new(1, retry).unwrap();
        link.send(2, vec![1], 0, &mut |_, _| true).unwrap();
        assert_eq!(link.next_wakeup_us(), Some(100));
        link.poll(100, &mut |_, _| true);
        assert_eq!(link.next_wakeup_us(), Some(1_100));
        link.poll(1_100, &mut |_, _| true);
        assert_eq!(link.next_wakeup_us(), Some(3_100));
        link.poll(3_100, &mut |_, _| true);
        assert_eq!(link.next_wakeup_us(), Some(7_100));
        link.poll(7_100, &mut |_, _| true);
        assert_eq!(link.next_wakeup_us(), Some(11_100));
        assert_eq!(link.stats().data_tx, 5);
    }

    #[test]
    fn old_custody_frame_cannot_fall_out_of_receive_window() {
        let retry = RetryConfig {
            ack_timeout_us: 100,
            fast_attempts: 10,
            ..RetryConfig::default()
        };
        let mut sender = ReliableLink::new(1, retry).unwrap();
        let mut receiver = ReliableLink::new(2, retry).unwrap();
        let mut sent = Vec::new();
        for byte in 1_u8..=70 {
            sender
                .send(2, vec![byte], 0, &mut |_, bytes| {
                    sent.push(bytes.to_vec());
                    true
                })
                .unwrap();
        }
        assert_eq!(sender.in_flight_count(2), 63);
        assert_eq!(sender.queued_count(2), 7);

        let initially_transmitted = sent.clone();
        for frame in initially_transmitted.iter().skip(1) {
            let mut acknowledgements = Vec::new();
            receiver
                .receive(
                    frame,
                    10,
                    &mut |_, bytes| {
                        acknowledgements.push(bytes.to_vec());
                        true
                    },
                    &mut |_, _, _| {},
                )
                .unwrap();
            sender
                .receive(
                    &acknowledgements[0],
                    20,
                    &mut |_, bytes| {
                        sent.push(bytes.to_vec());
                        true
                    },
                    &mut |_, _, _| {},
                )
                .unwrap();
        }
        assert_eq!(sender.queued_count(2), 6);
        assert_eq!(sent.len(), 64);

        let mut acknowledgements = Vec::new();
        receiver
            .receive(
                &sent[63],
                30,
                &mut |_, bytes| {
                    acknowledgements.push(bytes.to_vec());
                    true
                },
                &mut |_, _, _| {},
            )
            .unwrap();
        sender
            .receive(
                &acknowledgements[0],
                40,
                &mut |_, _| true,
                &mut |_, _, _| {},
            )
            .unwrap();
        assert_eq!(sender.queued_count(2), 6);

        let mut retry_frame = Vec::new();
        sender.poll(100, &mut |_, bytes| {
            retry_frame.push(bytes.to_vec());
            true
        });
        let mut delivered = Vec::new();
        receiver
            .receive(
                &retry_frame[0],
                110,
                &mut |_, _| true,
                &mut |_, sequence, _| delivered.push(sequence),
            )
            .unwrap();
        assert_eq!(delivered, vec![1]);
    }

    #[test]
    fn another_destination_cannot_advance_a_peers_sequence_space() {
        let retry = RetryConfig::default();
        let mut sender = ReliableLink::new(1, retry).unwrap();
        let first = sender.send(2, vec![1], 0, &mut |_, _| true).unwrap();
        for _ in 0..70 {
            let sequence = sender.send(3, vec![2], 0, &mut |_, _| true).unwrap();
            sender
                .receive(&ack(3, 1, sequence), 1, &mut |_, _| true, &mut |_, _, _| {})
                .unwrap();
        }
        let second = sender.send(2, vec![3], 2, &mut |_, _| true).unwrap();
        assert_eq!((first, second), (1, 2));
    }

    #[test]
    fn ack_for_queued_frame_does_not_release_custody() {
        let mut sender = ReliableLink::new(1, RetryConfig::default()).unwrap();
        for _ in 0..64 {
            sender.send(2, vec![1], 0, &mut |_, _| true).unwrap();
        }
        assert!(matches!(
            sender.send_peers[&2].pending[&64].state,
            PendingState::Queued
        ));
        sender
            .receive(&ack(2, 1, 64), 1, &mut |_, _| true, &mut |_, _, _| {})
            .unwrap();
        assert_eq!(sender.pending_count(), 64);
        assert_eq!(sender.queued_count(2), 1);
    }

    #[test]
    fn per_peer_sequence_wrap_preserves_order() {
        let mut sender = ReliableLink::new(1, RetryConfig::default()).unwrap();
        sender.send_peers.insert(2, super::PeerSendState::default());
        sender.send_peers.get_mut(&2).unwrap().next_sequence = u32::MAX;
        let last = sender.send(2, vec![1], 0, &mut |_, _| true).unwrap();
        sender
            .receive(&ack(2, 1, last), 1, &mut |_, _| true, &mut |_, _, _| {})
            .unwrap();
        let wrapped = sender.send(2, vec![2], 2, &mut |_, _| true).unwrap();
        assert_eq!((last, wrapped), (u32::MAX, 0));
    }
}
