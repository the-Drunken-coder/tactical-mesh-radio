use crate::frame::{Frame, FrameError, FrameType, MAX_FRAME_PAYLOAD_BYTES};
use crate::sequence_window::SequenceWindow;
use crate::{BROADCAST_NODE, NodeId};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{Display, Formatter};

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
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            method: RetryMethod::Fixed,
            ack_timeout_us: 250_000,
            maximum_backoff_us: 2_000_000,
            fast_attempts: 4,
            custody_retry_us: 2_000_000,
        }
    }
}

impl RetryConfig {
    fn validate(self) -> Result<Self, LinkError> {
        if self.ack_timeout_us == 0
            || self.maximum_backoff_us == 0
            || self.custody_retry_us == 0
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

#[derive(Clone, Debug)]
struct PendingFrame {
    destination: NodeId,
    encoded: Vec<u8>,
    attempts_in_cycle: u32,
    total_attempts: u64,
    next_attempt_us: u64,
}

pub struct ReliableLink {
    id: NodeId,
    retry: RetryConfig,
    next_sequence: u32,
    pending: BTreeMap<u32, PendingFrame>,
    receive_windows: BTreeMap<NodeId, SequenceWindow>,
    stats: LinkStats,
}

fn valid_unicast(node: NodeId) -> bool {
    node != 0 && node != BROADCAST_NODE
}

impl ReliableLink {
    pub fn new(id: NodeId, retry: RetryConfig) -> Result<Self, LinkError> {
        if !valid_unicast(id) {
            return Err(LinkError::InvalidNode);
        }
        Ok(Self {
            id,
            retry: retry.validate()?,
            next_sequence: 1,
            pending: BTreeMap::new(),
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
        self.pending.len()
    }

    pub fn next_wakeup_us(&self) -> Option<u64> {
        self.pending
            .values()
            .map(|pending| pending.next_attempt_us)
            .min()
    }

    pub fn set_retry_config(&mut self, retry: RetryConfig) -> Result<(), LinkError> {
        self.retry = retry.validate()?;
        Ok(())
    }

    pub fn send<F>(
        &mut self,
        destination: NodeId,
        payload: Vec<u8>,
        now_us: u64,
        transmit: &mut F,
    ) -> Result<u32, LinkError>
    where
        F: FnMut(NodeId, &[u8]) -> bool,
    {
        if !valid_unicast(destination) || destination == self.id {
            return Err(LinkError::InvalidDestination);
        }
        if payload.len() > MAX_FRAME_PAYLOAD_BYTES {
            return Err(LinkError::PayloadTooLarge);
        }
        let sequence = self.next_sequence;
        if self.pending.contains_key(&sequence) {
            return Err(LinkError::SequenceInUse);
        }
        self.next_sequence = self.next_sequence.wrapping_add(1);
        let encoded = Frame {
            frame_type: FrameType::Data,
            source: self.id,
            destination,
            sequence,
            payload,
        }
        .encode()?;
        self.pending.insert(
            sequence,
            PendingFrame {
                destination,
                encoded,
                attempts_in_cycle: 0,
                total_attempts: 0,
                next_attempt_us: now_us,
            },
        );
        if let Some(pending) = self.pending.get_mut(&sequence) {
            attempt(self.retry, &mut self.stats, pending, now_us, transmit);
        }
        Ok(sequence)
    }

    pub fn receive<T, D>(
        &mut self,
        bytes: &[u8],
        transmit: &mut T,
        deliver: &mut D,
    ) -> Result<(), LinkError>
    where
        T: FnMut(NodeId, &[u8]) -> bool,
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
            if self
                .pending
                .get(&frame.sequence)
                .is_some_and(|pending| pending.destination == frame.source)
            {
                self.pending.remove(&frame.sequence);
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
        if !transmit(frame.source, &ack) {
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

    pub fn poll<F>(&mut self, now_us: u64, transmit: &mut F)
    where
        F: FnMut(NodeId, &[u8]) -> bool,
    {
        let due: Vec<u32> = self
            .pending
            .iter()
            .filter_map(|(sequence, pending)| {
                (pending.next_attempt_us <= now_us).then_some(*sequence)
            })
            .collect();
        for sequence in due {
            if let Some(pending) = self.pending.get_mut(&sequence) {
                attempt(self.retry, &mut self.stats, pending, now_us, transmit);
            }
        }
    }
}

fn attempt<F>(
    retry: RetryConfig,
    stats: &mut LinkStats,
    pending: &mut PendingFrame,
    now_us: u64,
    transmit: &mut F,
) where
    F: FnMut(NodeId, &[u8]) -> bool,
{
    if pending.total_attempts != 0 {
        stats.retries = stats.retries.saturating_add(1);
    }
    pending.total_attempts = pending.total_attempts.saturating_add(1);
    pending.attempts_in_cycle = pending.attempts_in_cycle.saturating_add(1);
    stats.data_tx = stats.data_tx.saturating_add(1);
    if !transmit(pending.destination, &pending.encoded) {
        stats.local_tx_failures = stats.local_tx_failures.saturating_add(1);
    }
    if retry.fast_attempts != 0 && pending.attempts_in_cycle >= retry.fast_attempts {
        pending.attempts_in_cycle = 0;
        pending.next_attempt_us = now_us.saturating_add(retry.custody_retry_us);
        stats.custody_holds = stats.custody_holds.saturating_add(1);
    } else {
        pending.next_attempt_us =
            now_us.saturating_add(retry.retry_delay_us(pending.attempts_in_cycle));
    }
}

#[cfg(test)]
mod tests {
    use super::{ReliableLink, RetryConfig, RetryMethod};

    #[test]
    fn lost_ack_retries_without_duplicate_delivery() {
        let retry = RetryConfig {
            ack_timeout_us: 100,
            maximum_backoff_us: 1_000,
            fast_attempts: 3,
            custody_retry_us: 2_000,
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
                &mut |destination, bytes| {
                    from_receiver.push((destination, bytes.to_vec()));
                    true
                },
                &mut |_, _, _| deliveries += 1,
            )
            .unwrap();
        sender
            .receive(&from_receiver[1].1, &mut |_, _| true, &mut |_, _, _| {})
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
            fast_attempts: 0,
            custody_retry_us: 2_000,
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
}
