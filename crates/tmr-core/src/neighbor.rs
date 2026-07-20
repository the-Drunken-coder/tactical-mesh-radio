use crate::frame::{Frame, FrameError, FrameType};
use crate::{BROADCAST_NODE, NodeId, valid_unicast};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{Display, Formatter};

pub const BEACON_PAYLOAD_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiscoveryConfig {
    pub beacon_interval_us: u64,
    pub neighbor_timeout_us: u64,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            beacon_interval_us: 2_000_000,
            neighbor_timeout_us: 6_000_000,
        }
    }
}

impl DiscoveryConfig {
    fn validate(self) -> Result<Self, DiscoveryError> {
        if self.beacon_interval_us == 0 || self.neighbor_timeout_us < self.beacon_interval_us {
            return Err(DiscoveryError::InvalidConfig);
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LinkMetrics {
    pub rssi_centi_dbm: i16,
    pub snr_centi_db: i16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NeighborEntry {
    pub node: NodeId,
    pub last_seen_us: u64,
    pub sequence: u32,
    pub metrics: LinkMetrics,
    pub observations: u64,
    pub received_beacons: u64,
    pub expected_beacons: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DiscoveryStats {
    pub beacons_tx: u64,
    pub beacons_rx: u64,
    pub neighbors_expired: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    Added,
    Updated,
    IgnoredSelf,
    IgnoredSequence,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscoveryError {
    InvalidNode,
    InvalidConfig,
    NotBeacon,
    InvalidBeaconPayload,
    UnsupportedBeaconVersion,
    Frame(FrameError),
}

impl Display for DiscoveryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for DiscoveryError {}

impl From<FrameError> for DiscoveryError {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

pub struct NeighborDiscovery {
    id: NodeId,
    config: DiscoveryConfig,
    next_beacon_us: u64,
    next_sequence: u32,
    neighbors: BTreeMap<NodeId, NeighborEntry>,
    stats: DiscoveryStats,
}

impl NeighborDiscovery {
    pub fn new(
        id: NodeId,
        config: DiscoveryConfig,
        first_beacon_us: u64,
    ) -> Result<Self, DiscoveryError> {
        if !valid_unicast(id) {
            return Err(DiscoveryError::InvalidNode);
        }
        Ok(Self {
            id,
            config: config.validate()?,
            next_beacon_us: first_beacon_us,
            next_sequence: 1,
            neighbors: BTreeMap::new(),
            stats: DiscoveryStats::default(),
        })
    }

    pub fn stats(&self) -> DiscoveryStats {
        self.stats
    }

    pub fn get(&self, node: NodeId) -> Option<&NeighborEntry> {
        self.neighbors.get(&node)
    }

    pub fn neighbors(&self) -> impl Iterator<Item = &NeighborEntry> {
        self.neighbors.values()
    }

    pub fn next_wakeup_us(&self) -> u64 {
        self.neighbors
            .values()
            .map(|neighbor| {
                neighbor
                    .last_seen_us
                    .saturating_add(self.config.neighbor_timeout_us)
            })
            .min()
            .map_or(self.next_beacon_us, |expiry| {
                expiry.min(self.next_beacon_us)
            })
    }

    pub fn poll<F>(&mut self, now_us: u64, transmit: &mut F) -> Result<Vec<NodeId>, DiscoveryError>
    where
        F: FnMut(NodeId, &[u8]),
    {
        let expired = self.expire(now_us);
        if now_us < self.next_beacon_us {
            return Ok(expired);
        }

        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        let encoded = Frame {
            frame_type: FrameType::Beacon,
            source: self.id,
            destination: BROADCAST_NODE,
            sequence,
            payload: vec![BEACON_PAYLOAD_VERSION],
        }
        .encode()?;
        transmit(BROADCAST_NODE, &encoded);
        self.stats.beacons_tx = self.stats.beacons_tx.saturating_add(1);

        let elapsed = now_us.saturating_sub(self.next_beacon_us);
        let skipped = elapsed / self.config.beacon_interval_us;
        self.next_beacon_us = self.next_beacon_us.saturating_add(
            skipped
                .saturating_add(1)
                .saturating_mul(self.config.beacon_interval_us),
        );
        Ok(expired)
    }

    pub fn observe(
        &mut self,
        bytes: &[u8],
        observed_at_us: u64,
        metrics: LinkMetrics,
    ) -> Result<Observation, DiscoveryError> {
        let frame = Frame::decode(bytes)?;
        if frame.frame_type != FrameType::Beacon {
            return Err(DiscoveryError::NotBeacon);
        }
        if frame.payload.len() != 1 {
            return Err(DiscoveryError::InvalidBeaconPayload);
        }
        if frame.payload[0] != BEACON_PAYLOAD_VERSION {
            return Err(DiscoveryError::UnsupportedBeaconVersion);
        }
        if frame.source == self.id {
            return Ok(Observation::IgnoredSelf);
        }

        let observation = if let Some(neighbor) = self.neighbors.get_mut(&frame.source) {
            let sequence_delta = frame.sequence.wrapping_sub(neighbor.sequence);
            let max_plausible_gap = self.config.neighbor_timeout_us
                / self.config.beacon_interval_us
                + u64::from(
                    !self
                        .config
                        .neighbor_timeout_us
                        .is_multiple_of(self.config.beacon_interval_us),
                );
            let restarted = sequence_delta >= 1 << 31
                && u64::from(frame.sequence) <= max_plausible_gap
                && observed_at_us
                    >= neighbor
                        .last_seen_us
                        .saturating_add(self.config.beacon_interval_us);
            if sequence_delta == 0 || (sequence_delta >= 1 << 31 && !restarted) {
                return Ok(Observation::IgnoredSequence);
            }

            neighbor.last_seen_us = observed_at_us;
            neighbor.sequence = frame.sequence;
            neighbor.metrics = metrics;
            neighbor.observations = neighbor.observations.saturating_add(1);

            if restarted || u64::from(sequence_delta) > max_plausible_gap {
                neighbor.received_beacons = 1;
                neighbor.expected_beacons = 1;
            } else {
                neighbor.received_beacons = neighbor.received_beacons.saturating_add(1);
                neighbor.expected_beacons = neighbor
                    .expected_beacons
                    .saturating_add(u64::from(sequence_delta));
            }
            Observation::Updated
        } else {
            self.neighbors.insert(
                frame.source,
                NeighborEntry {
                    node: frame.source,
                    last_seen_us: observed_at_us,
                    sequence: frame.sequence,
                    metrics,
                    observations: 1,
                    received_beacons: 1,
                    expected_beacons: 1,
                },
            );
            Observation::Added
        };
        self.stats.beacons_rx = self.stats.beacons_rx.saturating_add(1);
        Ok(observation)
    }

    pub fn expire(&mut self, now_us: u64) -> Vec<NodeId> {
        let expired: Vec<NodeId> = self
            .neighbors
            .iter()
            .filter_map(|(node, neighbor)| {
                (now_us
                    >= neighbor
                        .last_seen_us
                        .saturating_add(self.config.neighbor_timeout_us))
                .then_some(*node)
            })
            .collect();
        for node in &expired {
            self.neighbors.remove(node);
        }
        self.stats.neighbors_expired = self
            .stats
            .neighbors_expired
            .saturating_add(expired.len() as u64);
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BEACON_PAYLOAD_VERSION, DiscoveryConfig, DiscoveryError, LinkMetrics, NeighborDiscovery,
        Observation,
    };
    use crate::BROADCAST_NODE;
    use crate::frame::{Frame, FrameType};

    fn beacon(source: u16, sequence: u32) -> Vec<u8> {
        Frame {
            frame_type: FrameType::Beacon,
            source,
            destination: BROADCAST_NODE,
            sequence,
            payload: vec![BEACON_PAYLOAD_VERSION],
        }
        .encode()
        .unwrap()
    }

    #[test]
    fn discovers_refreshes_and_expires_at_the_boundary() {
        let mut discovery = NeighborDiscovery::new(1, DiscoveryConfig::default(), 0).unwrap();
        let first = LinkMetrics {
            rssi_centi_dbm: -8_000,
            snr_centi_db: 500,
        };
        assert_eq!(
            discovery.observe(&beacon(2, 7), 10, first),
            Ok(Observation::Added)
        );
        let updated = LinkMetrics {
            rssi_centi_dbm: -7_500,
            snr_centi_db: 650,
        };
        assert_eq!(
            discovery.observe(&beacon(2, 8), 20, updated),
            Ok(Observation::Updated)
        );
        assert_eq!(discovery.get(2).unwrap().metrics, updated);
        assert_eq!(discovery.get(2).unwrap().observations, 2);
        assert!(discovery.expire(6_000_019).is_empty());
        assert_eq!(discovery.expire(6_000_020), vec![2]);
        assert!(discovery.get(2).is_none());
    }

    #[test]
    fn self_and_invalid_beacons_do_not_create_neighbors() {
        let mut discovery = NeighborDiscovery::new(1, DiscoveryConfig::default(), 0).unwrap();
        assert_eq!(
            discovery.observe(&beacon(1, 1), 0, LinkMetrics::default()),
            Ok(Observation::IgnoredSelf)
        );
        let unsupported = Frame {
            frame_type: FrameType::Beacon,
            source: 2,
            destination: BROADCAST_NODE,
            sequence: 1,
            payload: vec![BEACON_PAYLOAD_VERSION + 1],
        }
        .encode()
        .unwrap();
        assert_eq!(
            discovery.observe(&unsupported, 0, LinkMetrics::default()),
            Err(DiscoveryError::UnsupportedBeaconVersion)
        );
        let malformed = Frame {
            frame_type: FrameType::Beacon,
            source: 2,
            destination: BROADCAST_NODE,
            sequence: 1,
            payload: Vec::new(),
        }
        .encode()
        .unwrap();
        assert_eq!(
            discovery.observe(&malformed, 0, LinkMetrics::default()),
            Err(DiscoveryError::InvalidBeaconPayload)
        );
        assert_eq!(discovery.neighbors().count(), 0);
    }

    #[test]
    fn late_poll_emits_once_and_sequence_wraps() {
        let mut discovery = NeighborDiscovery::new(1, DiscoveryConfig::default(), 100).unwrap();
        discovery.next_sequence = u32::MAX;
        let mut sent = Vec::new();
        discovery
            .poll(10_000_000, &mut |_, bytes| {
                sent.push(Frame::decode(bytes).unwrap());
            })
            .unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].sequence, u32::MAX);
        assert_eq!(discovery.next_wakeup_us(), 10_000_100);
        discovery
            .poll(10_000_100, &mut |_, bytes| {
                sent.push(Frame::decode(bytes).unwrap());
            })
            .unwrap();
        assert_eq!(sent[1].sequence, 0);
    }

    #[test]
    fn sequence_gaps_track_received_and_expected_beacons() {
        let mut discovery = NeighborDiscovery::new(1, DiscoveryConfig::default(), 0).unwrap();
        discovery
            .observe(&beacon(2, 10), 100, LinkMetrics::default())
            .unwrap();
        discovery
            .observe(&beacon(2, 12), 200, LinkMetrics::default())
            .unwrap();
        discovery
            .observe(&beacon(2, 13), 300, LinkMetrics::default())
            .unwrap();

        let neighbor = discovery.get(2).unwrap();
        assert_eq!(neighbor.received_beacons, 3);
        assert_eq!(neighbor.expected_beacons, 4);
        assert_eq!(neighbor.observations, 3);
    }

    #[test]
    fn duplicate_and_reordered_sequences_do_not_refresh_neighbor_state() {
        let mut discovery = NeighborDiscovery::new(1, DiscoveryConfig::default(), 0).unwrap();
        let accepted = LinkMetrics {
            rssi_centi_dbm: -9_000,
            snr_centi_db: -200,
        };
        discovery.observe(&beacon(2, 10), 100, accepted).unwrap();

        let ignored = LinkMetrics {
            rssi_centi_dbm: -7_000,
            snr_centi_db: 500,
        };
        assert_eq!(
            discovery.observe(&beacon(2, 10), 200, ignored),
            Ok(Observation::IgnoredSequence)
        );
        assert_eq!(
            discovery.observe(&beacon(2, 9), 300, ignored),
            Ok(Observation::IgnoredSequence)
        );
        assert_eq!(
            discovery.observe(&beacon(2, 1), 400, ignored),
            Ok(Observation::IgnoredSequence)
        );

        let neighbor = discovery.get(2).unwrap();
        assert_eq!(neighbor.last_seen_us, 100);
        assert_eq!(neighbor.sequence, 10);
        assert_eq!(neighbor.metrics, accepted);
        assert_eq!(neighbor.observations, 1);
        assert_eq!(neighbor.received_beacons, 1);
        assert_eq!(neighbor.expected_beacons, 1);
        assert_eq!(discovery.stats().beacons_rx, 1);
    }

    #[test]
    fn sender_restart_resets_delivery_estimator_without_waiting_for_expiry() {
        let mut discovery = NeighborDiscovery::new(1, DiscoveryConfig::default(), 0).unwrap();
        for (sequence, observed_at_us) in [(10, 0), (11, 2_000_000), (12, 4_000_000)] {
            discovery
                .observe(&beacon(2, sequence), observed_at_us, LinkMetrics::default())
                .unwrap();
        }

        let restarted_metrics = LinkMetrics {
            rssi_centi_dbm: -7_500,
            snr_centi_db: 300,
        };
        assert_eq!(
            discovery.observe(&beacon(2, 1), 6_000_000, restarted_metrics),
            Ok(Observation::Updated)
        );

        let neighbor = discovery.get(2).unwrap();
        assert_eq!(neighbor.last_seen_us, 6_000_000);
        assert_eq!(neighbor.sequence, 1);
        assert_eq!(neighbor.metrics, restarted_metrics);
        assert_eq!(neighbor.observations, 4);
        assert_eq!(neighbor.received_beacons, 1);
        assert_eq!(neighbor.expected_beacons, 1);
    }

    #[test]
    fn received_sequence_wrap_is_a_single_forward_step() {
        let mut discovery = NeighborDiscovery::new(1, DiscoveryConfig::default(), 0).unwrap();
        discovery
            .observe(&beacon(2, u32::MAX), 100, LinkMetrics::default())
            .unwrap();
        assert_eq!(
            discovery.observe(&beacon(2, 0), 200, LinkMetrics::default()),
            Ok(Observation::Updated)
        );

        let neighbor = discovery.get(2).unwrap();
        assert_eq!(neighbor.sequence, 0);
        assert_eq!(neighbor.received_beacons, 2);
        assert_eq!(neighbor.expected_beacons, 2);
    }

    #[test]
    fn implausible_forward_jump_restarts_delivery_estimator() {
        let mut discovery = NeighborDiscovery::new(1, DiscoveryConfig::default(), 0).unwrap();
        for (sequence, observed_at_us) in [(10, 100), (11, 200), (12, 300)] {
            discovery
                .observe(&beacon(2, sequence), observed_at_us, LinkMetrics::default())
                .unwrap();
        }
        assert_eq!(discovery.get(2).unwrap().expected_beacons, 3);

        discovery
            .observe(&beacon(2, 16), 400, LinkMetrics::default())
            .unwrap();
        let neighbor = discovery.get(2).unwrap();
        assert_eq!(neighbor.sequence, 16);
        assert_eq!(neighbor.observations, 4);
        assert_eq!(neighbor.received_beacons, 1);
        assert_eq!(neighbor.expected_beacons, 1);
    }

    #[test]
    fn expiry_removes_delivery_history_before_rediscovery() {
        let mut discovery = NeighborDiscovery::new(1, DiscoveryConfig::default(), 0).unwrap();
        discovery
            .observe(&beacon(2, 10), 0, LinkMetrics::default())
            .unwrap();
        discovery
            .observe(&beacon(2, 12), 100, LinkMetrics::default())
            .unwrap();
        assert_eq!(discovery.get(2).unwrap().expected_beacons, 3);

        assert_eq!(discovery.expire(6_000_100), vec![2]);
        discovery
            .observe(&beacon(2, 20), 6_000_101, LinkMetrics::default())
            .unwrap();
        let neighbor = discovery.get(2).unwrap();
        assert_eq!(neighbor.received_beacons, 1);
        assert_eq!(neighbor.expected_beacons, 1);
        assert_eq!(neighbor.observations, 1);
    }
}
