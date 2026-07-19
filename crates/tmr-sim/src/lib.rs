use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::error::Error;
use std::fmt::{Display, Formatter};
use tmr_core::airtime::{LoraModemConfig, lora_airtime_us};
use tmr_core::frame::{Frame, FrameType, MAX_RADIO_FRAME_BYTES};
use tmr_core::link_score::{
    LinkScore, LinkScoringConfig, LinkScoringError, LinkScoringMethod, score_neighbor,
    select_best_neighbor,
};
use tmr_core::neighbor::{
    DiscoveryConfig, DiscoveryError, DiscoveryStats, LinkMetrics, NeighborDiscovery, NeighborEntry,
};
use tmr_core::reliable_link::{
    LinkError, LinkStats, ReliableLink, RetryConfig, RetryMethod, TransmitOutcome,
};
use tmr_core::{BROADCAST_NODE, NodeId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkConfig {
    pub delay_us: u64,
    pub available: bool,
    pub drop_every: u32,
    pub drop_first: u32,
    pub received_power_dbm: i16,
    pub snr_centi_db: i16,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            delay_us: 0,
            available: false,
            drop_every: 0,
            drop_first: 0,
            received_power_dbm: -80,
            snr_centi_db: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelConfig {
    pub capture_threshold_db: i16,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            capture_threshold_db: 6,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PhyStats {
    pub attempted: u64,
    pub dropped: u64,
    pub delivered: u64,
    pub collisions: u64,
    pub captures: u64,
    pub half_duplex_drops: u64,
    pub tx_airtime_us: u64,
    pub channel_airtime_us: u64,
}

#[derive(Clone, Copy, Debug)]
struct LinkState {
    config: LinkConfig,
    attempts: u64,
}

#[derive(Clone, Debug)]
struct Reception {
    receiver: NodeId,
    start_us: u64,
    end_us: u64,
    received_power_dbm: i16,
    snr_centi_db: i16,
    decodable: bool,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
struct Transmission {
    transmitter: NodeId,
    start_us: u64,
    end_us: u64,
}

#[derive(Clone, Copy, Debug)]
enum Event {
    SetLink {
        from: NodeId,
        to: NodeId,
        available: bool,
    },
    Poll {
        node: NodeId,
        generation: u64,
    },
    ReceiveComplete {
        reception: u64,
    },
}

#[derive(Debug)]
struct Scheduled {
    at_us: u64,
    order: u64,
    event: Event,
}

impl PartialEq for Scheduled {
    fn eq(&self, other: &Self) -> bool {
        (self.at_us, self.order) == (other.at_us, other.order)
    }
}

impl Eq for Scheduled {}

impl PartialOrd for Scheduled {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Scheduled {
    fn cmp(&self, other: &Self) -> Ordering {
        (other.at_us, other.order).cmp(&(self.at_us, self.order))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunLimits {
    pub deadline_us: u64,
    pub max_events: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SimulationError {
    Link(LinkError),
    Discovery(DiscoveryError),
    Scoring(LinkScoringError),
    ScenarioFailed(&'static str),
    TimeLimit { next_event_us: u64 },
    EventLimit { processed: u64 },
}

impl Display for SimulationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for SimulationError {}

impl From<LinkError> for SimulationError {
    fn from(error: LinkError) -> Self {
        Self::Link(error)
    }
}

impl From<DiscoveryError> for SimulationError {
    fn from(error: DiscoveryError) -> Self {
        Self::Discovery(error)
    }
}

impl From<LinkScoringError> for SimulationError {
    fn from(error: LinkScoringError) -> Self {
        Self::Scoring(error)
    }
}

struct SimNode {
    link: ReliableLink,
    discovery: Option<NeighborDiscovery>,
}

impl SimNode {
    fn next_wakeup_us(&self) -> Option<u64> {
        match (
            self.link.next_wakeup_us(),
            self.discovery
                .as_ref()
                .map(NeighborDiscovery::next_wakeup_us),
        ) {
            (Some(link), Some(discovery)) => Some(link.min(discovery)),
            (Some(link), None) => Some(link),
            (None, Some(discovery)) => Some(discovery),
            (None, None) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HistoryStats {
    pub live_transmissions: usize,
    pub live_receptions: usize,
    pub maximum_live_records: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LabResult {
    pub method: RetryMethod,
    pub partition_ms: u64,
    pub drop_first_acks: u32,
    pub delivered: u64,
    pub delivered_at_us: u64,
    pub data_attempts: u64,
    pub retries: u64,
    pub custody_holds: u64,
    pub duplicates: u64,
    pub airtime_us: u64,
    pub channel_airtime_us: u64,
    pub collisions: u64,
    pub captures: u64,
    pub half_duplex_drops: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NeighborLabResult {
    pub converged_at_us: u64,
    pub expired_at_us: u64,
    pub rediscovered_at_us: u64,
    pub beacon_tx: u64,
    pub beacon_rx: u64,
    pub airtime_us: u64,
    pub channel_airtime_us: u64,
    pub maximum_live_history: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkScoringSnapshot {
    pub at_us: u64,
    pub observer: NodeId,
    pub candidates: Vec<LinkScore>,
    pub selected_neighbor: Option<NodeId>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkScoringLabResult {
    pub method: LinkScoringMethod,
    pub disappeared_at_us: u64,
    pub baseline: LinkScoringSnapshot,
    pub asymmetric: LinkScoringSnapshot,
    pub expired: LinkScoringSnapshot,
    pub rediscovered: LinkScoringSnapshot,
    pub beacon_tx: u64,
    pub beacon_rx: u64,
    pub airtime_us: u64,
    pub channel_airtime_us: u64,
    pub collisions: u64,
}

pub struct Lab {
    now_us: u64,
    next_order: u64,
    next_reception: u64,
    queue: BinaryHeap<Scheduled>,
    nodes: BTreeMap<NodeId, SimNode>,
    generations: BTreeMap<NodeId, u64>,
    links: BTreeMap<(NodeId, NodeId), LinkState>,
    channel: ChannelConfig,
    modem: LoraModemConfig,
    phy_stats: PhyStats,
    transmissions: Vec<Transmission>,
    receptions: BTreeMap<u64, Reception>,
    closed_channel_airtime_us: u64,
    channel_tail: Option<(u64, u64)>,
    maximum_live_history: usize,
    deliveries: u64,
    delivered_at_us: u64,
}

impl Lab {
    pub fn new(retry: RetryConfig) -> Result<Self, LinkError> {
        let mut lab = Self {
            now_us: 0,
            next_order: 0,
            next_reception: 0,
            queue: BinaryHeap::new(),
            nodes: BTreeMap::new(),
            generations: BTreeMap::new(),
            links: BTreeMap::new(),
            channel: ChannelConfig::default(),
            modem: LoraModemConfig::default(),
            phy_stats: PhyStats::default(),
            transmissions: Vec::new(),
            receptions: BTreeMap::new(),
            closed_channel_airtime_us: 0,
            channel_tail: None,
            maximum_live_history: 0,
            deliveries: 0,
            delivered_at_us: 0,
        };
        lab.add_node(1, retry)?;
        lab.add_node(2, retry)?;
        Ok(lab)
    }

    pub fn add_node(&mut self, node: NodeId, retry: RetryConfig) -> Result<(), LinkError> {
        if self.nodes.contains_key(&node) {
            return Err(LinkError::InvalidNode);
        }
        self.nodes.insert(
            node,
            SimNode {
                link: ReliableLink::new(node, retry)?,
                discovery: None,
            },
        );
        self.generations.insert(node, 0);
        Ok(())
    }

    pub fn enable_discovery(
        &mut self,
        node: NodeId,
        config: DiscoveryConfig,
        first_beacon_us: u64,
    ) -> Result<(), SimulationError> {
        let sim_node = self.nodes.get_mut(&node).ok_or(LinkError::InvalidNode)?;
        sim_node.discovery = Some(NeighborDiscovery::new(node, config, first_beacon_us)?);
        self.arm(node);
        Ok(())
    }

    pub fn neighbor(&self, node: NodeId, neighbor: NodeId) -> Option<&NeighborEntry> {
        self.nodes.get(&node)?.discovery.as_ref()?.get(neighbor)
    }

    pub fn neighbor_count(&self, node: NodeId) -> usize {
        self.nodes
            .get(&node)
            .and_then(|sim_node| sim_node.discovery.as_ref())
            .map_or(0, |discovery| discovery.neighbors().count())
    }

    pub fn discovery_stats(&self, node: NodeId) -> Option<DiscoveryStats> {
        self.nodes
            .get(&node)?
            .discovery
            .as_ref()
            .map(NeighborDiscovery::stats)
    }

    pub fn set_channel_config(&mut self, channel: ChannelConfig) {
        self.channel = channel;
    }

    pub fn set_link(&mut self, from: NodeId, to: NodeId, config: LinkConfig) {
        self.links.insert(
            (from, to),
            LinkState {
                config,
                attempts: 0,
            },
        );
    }

    pub fn phy_stats(&self) -> PhyStats {
        self.phy_stats
    }

    pub fn history_stats(&self) -> HistoryStats {
        HistoryStats {
            live_transmissions: self.transmissions.len(),
            live_receptions: self.receptions.len(),
            maximum_live_records: self.maximum_live_history,
        }
    }

    fn schedule(&mut self, at_us: u64, event: Event) {
        self.queue.push(Scheduled {
            at_us,
            order: self.next_order,
            event,
        });
        self.next_order = self.next_order.saturating_add(1);
    }

    fn record_channel_interval(&mut self, start_us: u64, end_us: u64) {
        self.channel_tail = match self.channel_tail {
            None => Some((start_us, end_us)),
            Some((tail_start, tail_end)) if start_us <= tail_end => {
                Some((tail_start, tail_end.max(end_us)))
            }
            Some((tail_start, tail_end)) => {
                self.closed_channel_airtime_us = self
                    .closed_channel_airtime_us
                    .saturating_add(tail_end.saturating_sub(tail_start));
                Some((start_us, end_us))
            }
        };
        let open_airtime = self
            .channel_tail
            .map_or(0, |(start, end)| end.saturating_sub(start));
        self.phy_stats.channel_airtime_us =
            self.closed_channel_airtime_us.saturating_add(open_airtime);
    }

    fn prune_history(&mut self) {
        let maximum_link_delay_us = self
            .links
            .values()
            .map(|link| link.config.delay_us)
            .max()
            .unwrap_or(0);
        let maximum_airtime_us = lora_airtime_us(self.modem, MAX_RADIO_FRAME_BYTES)
            .expect("maximum radio frame has valid airtime");
        let cutoff = self
            .now_us
            .saturating_sub(maximum_link_delay_us.saturating_add(maximum_airtime_us));
        self.transmissions
            .retain(|transmission| transmission.end_us >= cutoff);
        self.receptions
            .retain(|_, reception| reception.end_us >= cutoff);
    }

    fn record_history_high_water(&mut self) {
        self.maximum_live_history = self.maximum_live_history.max(
            self.transmissions
                .len()
                .saturating_add(self.receptions.len()),
        );
    }

    fn schedule_transmissions(&mut self, from: NodeId, transmissions: Vec<(NodeId, Vec<u8>)>) {
        for (logical_destination, bytes) in transmissions {
            self.phy_stats.attempted = self.phy_stats.attempted.saturating_add(1);
            let airtime = lora_airtime_us(self.modem, bytes.len()).expect("valid frame size");
            self.phy_stats.tx_airtime_us = self.phy_stats.tx_airtime_us.saturating_add(airtime);
            let tx_start = self.now_us;
            let tx_end = self.now_us.saturating_add(airtime);
            self.transmissions.push(Transmission {
                transmitter: from,
                start_us: tx_start,
                end_us: tx_end,
            });
            self.record_channel_interval(tx_start, tx_end);

            let receivers: Vec<NodeId> = self
                .links
                .keys()
                .filter_map(|(source, receiver)| (*source == from).then_some(*receiver))
                .collect();
            let mut logical_link_available = false;
            for receiver in receivers {
                let Some(link) = self.links.get_mut(&(from, receiver)) else {
                    continue;
                };
                if !link.config.available {
                    continue;
                }
                if receiver == logical_destination || logical_destination == BROADCAST_NODE {
                    logical_link_available = true;
                }
                link.attempts = link.attempts.saturating_add(1);
                let patterned_drop = link.config.drop_every != 0
                    && link.attempts % u64::from(link.config.drop_every) == 0;
                let initial_drop = link.attempts <= u64::from(link.config.drop_first);
                let reception = self.next_reception;
                self.next_reception = self.next_reception.saturating_add(1);
                let start_us = tx_start.saturating_add(link.config.delay_us);
                let end_us = tx_end.saturating_add(link.config.delay_us);
                self.receptions.insert(
                    reception,
                    Reception {
                        receiver,
                        start_us,
                        end_us,
                        received_power_dbm: link.config.received_power_dbm,
                        snr_centi_db: link.config.snr_centi_db,
                        decodable: !patterned_drop && !initial_drop,
                        bytes: bytes.clone(),
                    },
                );
                self.schedule(end_us, Event::ReceiveComplete { reception });
            }
            if !logical_link_available {
                self.phy_stats.dropped = self.phy_stats.dropped.saturating_add(1);
            }
            self.record_history_high_water();
        }
    }

    fn reception_outcome(&self, id: u64) -> Option<(bool, bool, bool)> {
        let reception = self.receptions.get(&id)?;
        let overlaps =
            |start_a: u64, end_a: u64, start_b: u64, end_b: u64| start_a < end_b && start_b < end_a;
        let half_duplex = self.transmissions.iter().any(|transmission| {
            transmission.transmitter == reception.receiver
                && overlaps(
                    reception.start_us,
                    reception.end_us,
                    transmission.start_us,
                    transmission.end_us,
                )
        });
        if half_duplex {
            return Some((false, false, true));
        }
        let mut powers: Vec<(u64, i16)> = self
            .receptions
            .iter()
            .filter_map(|(other_id, other)| {
                (other.receiver == reception.receiver
                    && overlaps(
                        reception.start_us,
                        reception.end_us,
                        other.start_us,
                        other.end_us,
                    ))
                .then_some((*other_id, other.received_power_dbm))
            })
            .collect();
        powers.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.1));
        let interfered = powers.len() > 1;
        let winner = if let Some(&(strongest_id, strongest_power)) = powers.first() {
            match powers.get(1) {
                None => Some(strongest_id),
                Some(&(_, second_power))
                    if strongest_power > second_power
                        && strongest_power.saturating_sub(second_power)
                            >= self.channel.capture_threshold_db =>
                {
                    Some(strongest_id)
                }
                Some(_) => None,
            }
        } else {
            None
        };
        Some((winner == Some(id) && reception.decodable, interfered, false))
    }

    fn arm(&mut self, node: NodeId) {
        let generation = self.generations.entry(node).or_default();
        *generation = generation.saturating_add(1);
        let current = *generation;
        if let Some(at_us) = self.nodes.get(&node).and_then(SimNode::next_wakeup_us) {
            self.schedule(
                at_us.max(self.now_us),
                Event::Poll {
                    node,
                    generation: current,
                },
            );
        }
    }

    pub fn send(&mut self, from: NodeId, to: NodeId, payload: Vec<u8>) -> Result<u32, LinkError> {
        let mut transmissions = Vec::new();
        let modem = self.modem;
        let sequence = self
            .nodes
            .get_mut(&from)
            .ok_or(LinkError::InvalidNode)?
            .link
            .send(to, payload, self.now_us, &mut |destination, bytes| {
                transmissions.push((destination, bytes.to_vec()));
                TransmitOutcome::new(
                    true,
                    lora_airtime_us(modem, bytes.len()).expect("valid frame size"),
                )
            })?;
        self.schedule_transmissions(from, transmissions);
        self.arm(from);
        Ok(sequence)
    }

    pub fn heal_at(&mut self, at_us: u64, from: NodeId, to: NodeId) {
        self.set_link_available_at(at_us, from, to, true);
    }

    pub fn set_link_available_at(&mut self, at_us: u64, from: NodeId, to: NodeId, available: bool) {
        self.schedule(
            at_us,
            Event::SetLink {
                from,
                to,
                available,
            },
        );
    }

    pub fn run(&mut self, limits: RunLimits) -> Result<(), SimulationError> {
        let mut processed = 0_u64;
        while let Some(scheduled) = self.queue.pop() {
            if processed >= limits.max_events {
                return Err(SimulationError::EventLimit { processed });
            }
            if scheduled.at_us > limits.deadline_us {
                return Err(SimulationError::TimeLimit {
                    next_event_us: scheduled.at_us,
                });
            }
            processed = processed.saturating_add(1);
            self.process_event(scheduled.at_us, scheduled.event)?;
        }
        Ok(())
    }

    pub fn advance_to(&mut self, limits: RunLimits) -> Result<(), SimulationError> {
        let mut processed = 0_u64;
        while self
            .queue
            .peek()
            .is_some_and(|scheduled| scheduled.at_us <= limits.deadline_us)
        {
            if processed >= limits.max_events {
                return Err(SimulationError::EventLimit { processed });
            }
            let scheduled = self.queue.pop().expect("peeked event");
            processed = processed.saturating_add(1);
            self.process_event(scheduled.at_us, scheduled.event)?;
        }
        self.now_us = limits.deadline_us;
        self.prune_history();
        Ok(())
    }

    fn process_event(&mut self, at_us: u64, event: Event) -> Result<(), SimulationError> {
        self.now_us = at_us;
        self.prune_history();
        match event {
            Event::SetLink {
                from,
                to,
                available,
            } => {
                if let Some(link) = self.links.get_mut(&(from, to)) {
                    link.config.available = available;
                }
            }
            Event::Poll { node, generation } => {
                if self.generations.get(&node).copied() != Some(generation) {
                    return Ok(());
                }
                let mut transmissions = Vec::new();
                let modem = self.modem;
                let sim_node = self.nodes.get_mut(&node).expect("known node");
                sim_node.link.poll(self.now_us, &mut |destination, bytes| {
                    transmissions.push((destination, bytes.to_vec()));
                    TransmitOutcome::new(
                        true,
                        lora_airtime_us(modem, bytes.len()).expect("valid frame size"),
                    )
                });
                if let Some(discovery) = &mut sim_node.discovery {
                    discovery.poll(self.now_us, &mut |destination, bytes| {
                        transmissions.push((destination, bytes.to_vec()));
                    })?;
                }
                self.schedule_transmissions(node, transmissions);
                self.arm(node);
            }
            Event::ReceiveComplete { reception } => {
                let Some((delivered, interfered, half_duplex)) = self.reception_outcome(reception)
                else {
                    return Ok(());
                };
                if half_duplex {
                    self.phy_stats.half_duplex_drops =
                        self.phy_stats.half_duplex_drops.saturating_add(1);
                    self.phy_stats.dropped = self.phy_stats.dropped.saturating_add(1);
                    return Ok(());
                }
                if !delivered {
                    if interfered {
                        self.phy_stats.collisions = self.phy_stats.collisions.saturating_add(1);
                    }
                    self.phy_stats.dropped = self.phy_stats.dropped.saturating_add(1);
                    return Ok(());
                }
                if interfered {
                    self.phy_stats.captures = self.phy_stats.captures.saturating_add(1);
                }
                self.phy_stats.delivered = self.phy_stats.delivered.saturating_add(1);
                let received = self.receptions.get(&reception).expect("known reception");
                let node = received.receiver;
                let bytes = received.bytes.clone();
                let metrics = LinkMetrics {
                    rssi_centi_dbm: received.received_power_dbm.saturating_mul(100),
                    snr_centi_db: received.snr_centi_db,
                };
                let is_beacon =
                    Frame::decode(&bytes).is_ok_and(|frame| frame.frame_type == FrameType::Beacon);
                let mut transmissions = Vec::new();
                let mut deliveries = Vec::new();
                let modem = self.modem;
                let sim_node = self.nodes.get_mut(&node).expect("known node");
                if is_beacon {
                    if let Some(discovery) = &mut sim_node.discovery {
                        let _ = discovery.observe(&bytes, self.now_us, metrics);
                    }
                } else {
                    sim_node.link.receive(
                        &bytes,
                        self.now_us,
                        &mut |destination, frame| {
                            transmissions.push((destination, frame.to_vec()));
                            TransmitOutcome::new(
                                true,
                                lora_airtime_us(modem, frame.len()).expect("valid frame size"),
                            )
                        },
                        &mut |source, sequence, payload| {
                            deliveries.push((source, sequence, payload.to_vec()));
                        },
                    )?;
                }
                self.schedule_transmissions(node, transmissions);
                if !deliveries.is_empty() {
                    self.deliveries = self.deliveries.saturating_add(deliveries.len() as u64);
                    self.delivered_at_us = self.now_us;
                }
                self.arm(node);
            }
        }
        Ok(())
    }

    pub fn result(
        &self,
        method: RetryMethod,
        partition_ms: u64,
        drop_first_acks: u32,
    ) -> LabResult {
        let sender = self.nodes.get(&1).expect("sender").link.stats();
        let receiver = self.nodes.get(&2).expect("receiver").link.stats();
        LabResult {
            method,
            partition_ms,
            drop_first_acks,
            delivered: self.deliveries,
            delivered_at_us: self.delivered_at_us,
            data_attempts: sender.data_tx,
            retries: sender.retries,
            custody_holds: sender.custody_holds,
            duplicates: receiver.duplicates,
            airtime_us: self.phy_stats.tx_airtime_us,
            channel_airtime_us: self.phy_stats.channel_airtime_us,
            collisions: self.phy_stats.collisions,
            captures: self.phy_stats.captures,
            half_duplex_drops: self.phy_stats.half_duplex_drops,
        }
    }
}

pub fn run_partition_experiment(
    method: RetryMethod,
    partition_ms: u64,
    drop_first_acks: u32,
) -> Result<LabResult, SimulationError> {
    let retry = RetryConfig {
        method,
        ack_timeout_us: 100_000,
        maximum_backoff_us: 800_000,
        fast_attempts: 3,
        custody_retry_us: 500_000,
        maximum_custody_backoff_us: 60_000_000,
    };
    let mut lab = Lab::new(retry)?;
    lab.set_link(
        1,
        2,
        LinkConfig {
            delay_us: 5_000,
            available: partition_ms == 0,
            ..LinkConfig::default()
        },
    );
    lab.set_link(
        2,
        1,
        LinkConfig {
            delay_us: 5_000,
            available: true,
            drop_first: drop_first_acks,
            ..LinkConfig::default()
        },
    );
    lab.send(1, 2, b"experiment".to_vec())?;
    if partition_ms != 0 {
        lab.heal_at(partition_ms.saturating_mul(1_000), 1, 2);
    }
    lab.run(RunLimits {
        deadline_us: partition_ms
            .saturating_mul(1_000)
            .saturating_add(10_000_000),
        max_events: 100_000,
    })?;
    Ok(lab.result(method, partition_ms, drop_first_acks))
}

pub fn run_neighbor_experiment() -> Result<NeighborLabResult, SimulationError> {
    const CONVERGED_AT_US: u64 = 2_000_000;
    const EXPIRED_AT_US: u64 = 8_000_000;
    const REDISCOVERED_AT_US: u64 = 10_000_000;

    let retry = RetryConfig::default();
    let mut lab = Lab::new(retry)?;
    lab.add_node(3, retry)?;
    lab.add_node(4, retry)?;

    for (node, first_beacon_us) in [(1, 0), (2, 500_000), (3, 1_000_000), (4, 1_500_000)] {
        lab.enable_discovery(node, DiscoveryConfig::default(), first_beacon_us)?;
    }

    let link = LinkConfig {
        delay_us: 5_000,
        available: true,
        received_power_dbm: -75,
        snr_centi_db: 700,
        ..LinkConfig::default()
    };
    for (left, right) in [(1, 2), (2, 3), (3, 4)] {
        lab.set_link(left, right, link);
        lab.set_link(right, left, link);
    }
    lab.set_link_available_at(2_100_000, 2, 3, false);
    lab.set_link_available_at(2_100_000, 3, 2, false);
    lab.set_link_available_at(8_100_000, 2, 3, true);
    lab.set_link_available_at(8_100_000, 3, 2, true);

    lab.advance_to(RunLimits {
        deadline_us: CONVERGED_AT_US,
        max_events: 10_000,
    })?;
    if !chain_is_converged(&lab) {
        return Err(SimulationError::ScenarioFailed(
            "neighbor chain did not converge",
        ));
    }

    lab.advance_to(RunLimits {
        deadline_us: EXPIRED_AT_US,
        max_events: 10_000,
    })?;
    if lab.neighbor(2, 3).is_some() || lab.neighbor(3, 2).is_some() {
        return Err(SimulationError::ScenarioFailed(
            "broken middle link did not expire",
        ));
    }

    lab.advance_to(RunLimits {
        deadline_us: REDISCOVERED_AT_US,
        max_events: 10_000,
    })?;
    if !chain_is_converged(&lab) {
        return Err(SimulationError::ScenarioFailed(
            "healed middle link did not rediscover",
        ));
    }

    let (beacon_tx, beacon_rx) = (1..=4).fold((0_u64, 0_u64), |totals, node| {
        let stats = lab.discovery_stats(node).expect("discovery enabled");
        (
            totals.0.saturating_add(stats.beacons_tx),
            totals.1.saturating_add(stats.beacons_rx),
        )
    });
    Ok(NeighborLabResult {
        converged_at_us: CONVERGED_AT_US,
        expired_at_us: EXPIRED_AT_US,
        rediscovered_at_us: REDISCOVERED_AT_US,
        beacon_tx,
        beacon_rx,
        airtime_us: lab.phy_stats.tx_airtime_us,
        channel_airtime_us: lab.phy_stats.channel_airtime_us,
        maximum_live_history: lab.maximum_live_history,
    })
}

pub fn run_link_scoring_experiment(
    method: LinkScoringMethod,
) -> Result<LinkScoringLabResult, SimulationError> {
    const BASELINE_AT_US: u64 = 8_100_000;
    const DISAPPEARED_AT_US: u64 = 8_200_000;
    const EXPIRED_AT_US: u64 = 14_300_000;
    const RESTORED_AT_US: u64 = 14_400_000;
    const REDISCOVERED_AT_US: u64 = 26_100_000;

    let mut lab = link_scoring_lab()?;
    lab.set_link_available_at(DISAPPEARED_AT_US, 2, 1, false);
    lab.set_link_available_at(RESTORED_AT_US, 2, 1, true);

    lab.advance_to(RunLimits {
        deadline_us: BASELINE_AT_US,
        max_events: 10_000,
    })?;
    let baseline = scoring_snapshot(&lab, 1, BASELINE_AT_US, method)?;
    let asymmetric = scoring_snapshot(&lab, 2, BASELINE_AT_US, method)?;
    if baseline.candidates.len() != 2 || asymmetric.candidates.len() != 1 {
        return Err(SimulationError::ScenarioFailed(
            "link scoring candidates did not become eligible",
        ));
    }
    let expected_baseline = match method {
        LinkScoringMethod::Signal => 2,
        LinkScoringMethod::Delivery | LinkScoringMethod::Balanced => 3,
    };
    if baseline.selected_neighbor != Some(expected_baseline) {
        return Err(SimulationError::ScenarioFailed(
            "link scoring method selected the wrong baseline candidate",
        ));
    }
    let forward = baseline
        .candidates
        .iter()
        .find(|candidate| candidate.node == 2)
        .expect("candidate checked above");
    let reverse = asymmetric
        .candidates
        .first()
        .expect("candidate checked above");
    if forward.signal_score == reverse.signal_score {
        return Err(SimulationError::ScenarioFailed(
            "asymmetric link produced identical signal scores",
        ));
    }

    lab.advance_to(RunLimits {
        deadline_us: EXPIRED_AT_US,
        max_events: 10_000,
    })?;
    let expired = scoring_snapshot(&lab, 1, EXPIRED_AT_US, method)?;
    if expired.candidates.len() != 1 || expired.selected_neighbor != Some(3) {
        return Err(SimulationError::ScenarioFailed(
            "disappeared scoring candidate did not expire",
        ));
    }

    lab.advance_to(RunLimits {
        deadline_us: REDISCOVERED_AT_US,
        max_events: 10_000,
    })?;
    let rediscovered = scoring_snapshot(&lab, 1, REDISCOVERED_AT_US, method)?;
    if rediscovered.candidates.len() != 2
        || rediscovered.selected_neighbor != Some(expected_baseline)
    {
        return Err(SimulationError::ScenarioFailed(
            "restored scoring candidate did not become eligible",
        ));
    }

    if lab.phy_stats.collisions != 0
        || lab
            .nodes
            .values()
            .any(|node| node.link.stats() != LinkStats::default())
    {
        return Err(SimulationError::ScenarioFailed(
            "beacon scoring caused collision or reliable-link behavior",
        ));
    }

    let (beacon_tx, beacon_rx) = (1..=3).fold((0_u64, 0_u64), |totals, node| {
        let stats = lab.discovery_stats(node).expect("discovery enabled");
        (
            totals.0.saturating_add(stats.beacons_tx),
            totals.1.saturating_add(stats.beacons_rx),
        )
    });
    Ok(LinkScoringLabResult {
        method,
        disappeared_at_us: DISAPPEARED_AT_US,
        baseline,
        asymmetric,
        expired,
        rediscovered,
        beacon_tx,
        beacon_rx,
        airtime_us: lab.phy_stats.tx_airtime_us,
        channel_airtime_us: lab.phy_stats.channel_airtime_us,
        collisions: lab.phy_stats.collisions,
    })
}

fn link_scoring_lab() -> Result<Lab, SimulationError> {
    let retry = RetryConfig::default();
    let mut lab = Lab::new(retry)?;
    lab.add_node(3, retry)?;

    // Stagger every transmitter by half a second so configured loss cannot be
    // confused with an RF collision.
    for (node, first_beacon_us) in [(1, 1_000_000), (2, 0), (3, 500_000)] {
        lab.enable_discovery(node, DiscoveryConfig::default(), first_beacon_us)?;
    }
    lab.set_link(
        2,
        1,
        LinkConfig {
            delay_us: 5_000,
            available: true,
            drop_every: 2,
            received_power_dbm: -72,
            snr_centi_db: 400,
            ..LinkConfig::default()
        },
    );
    lab.set_link(
        3,
        1,
        LinkConfig {
            delay_us: 5_000,
            available: true,
            received_power_dbm: -88,
            snr_centi_db: 0,
            ..LinkConfig::default()
        },
    );
    // The reverse observation is deliberately weaker, proving that scores are
    // local and directional instead of silently assuming a symmetric link.
    lab.set_link(
        1,
        2,
        LinkConfig {
            delay_us: 5_000,
            available: true,
            received_power_dbm: -100,
            snr_centi_db: -500,
            ..LinkConfig::default()
        },
    );
    Ok(lab)
}

fn scoring_snapshot(
    lab: &Lab,
    observer: NodeId,
    at_us: u64,
    method: LinkScoringMethod,
) -> Result<LinkScoringSnapshot, SimulationError> {
    let discovery = lab
        .nodes
        .get(&observer)
        .and_then(|node| node.discovery.as_ref())
        .ok_or(SimulationError::ScenarioFailed(
            "scoring observer has no discovery state",
        ))?;
    let config = LinkScoringConfig::default();
    let mut candidates = Vec::new();
    for neighbor in discovery.neighbors() {
        if let Some(score) = score_neighbor(neighbor, at_us, method, config)? {
            candidates.push(score);
        }
    }
    let selected_neighbor =
        select_best_neighbor(discovery.neighbors(), at_us, method, config)?.map(|score| score.node);
    Ok(LinkScoringSnapshot {
        at_us,
        observer,
        candidates,
        selected_neighbor,
    })
}

fn chain_is_converged(lab: &Lab) -> bool {
    lab.neighbor_count(1) == 1
        && lab.neighbor(1, 2).is_some()
        && lab.neighbor_count(2) == 2
        && lab.neighbor(2, 1).is_some()
        && lab.neighbor(2, 3).is_some()
        && lab.neighbor_count(3) == 2
        && lab.neighbor(3, 2).is_some()
        && lab.neighbor(3, 4).is_some()
        && lab.neighbor_count(4) == 1
        && lab.neighbor(4, 3).is_some()
}

#[cfg(test)]
mod tests {
    use super::{
        ChannelConfig, Lab, LinkConfig, RunLimits, SimulationError, run_link_scoring_experiment,
        run_neighbor_experiment, run_partition_experiment,
    };
    use tmr_core::link_score::LinkScoringMethod;
    use tmr_core::neighbor::DiscoveryConfig;
    use tmr_core::reliable_link::{RetryConfig, RetryMethod};

    fn three_node_lab() -> Lab {
        let retry = RetryConfig {
            ack_timeout_us: 1_000_000,
            ..RetryConfig::default()
        };
        let mut lab = Lab::new(retry).unwrap();
        lab.add_node(3, retry).unwrap();
        lab
    }

    fn link(power: i16) -> LinkConfig {
        LinkConfig {
            available: true,
            received_power_dbm: power,
            ..LinkConfig::default()
        }
    }

    #[test]
    fn partition_and_lost_ack_deliver_once() {
        let result = run_partition_experiment(RetryMethod::Fixed, 1_500, 1).unwrap();
        assert_eq!(result.delivered, 1);
        assert_eq!(result.duplicates, 1);
        assert!(result.custody_holds >= 1);
        assert!(result.airtime_us > 0);
    }

    #[test]
    fn long_frame_does_not_retry_before_its_ack_can_arrive() {
        let retry = RetryConfig {
            ack_timeout_us: 20_000,
            maximum_backoff_us: 100_000,
            fast_attempts: 2,
            ..RetryConfig::default()
        };
        let mut lab = Lab::new(retry).unwrap();
        lab.set_link(1, 2, link(-70));
        lab.set_link(2, 1, link(-70));
        lab.send(1, 2, vec![1; 239]).unwrap();
        lab.run(RunLimits {
            deadline_us: 200_000,
            max_events: 100,
        })
        .unwrap();
        let result = lab.result(RetryMethod::Fixed, 0, 0);
        assert_eq!(result.delivered, 1);
        assert_eq!(result.data_attempts, 1);
        assert_eq!(result.collisions, 0);
    }

    #[test]
    fn permanent_partition_hits_time_limit() {
        let mut lab = Lab::new(RetryConfig::default()).unwrap();
        lab.set_link(1, 2, LinkConfig::default());
        lab.send(1, 2, vec![1]).unwrap();
        assert!(matches!(
            lab.run(RunLimits {
                deadline_us: 1_000_000,
                max_events: 1_000,
            }),
            Err(SimulationError::TimeLimit { .. })
        ));
    }

    #[test]
    fn event_budget_stops_zero_progress_runs() {
        let mut lab = Lab::new(RetryConfig::default()).unwrap();
        lab.set_link(1, 2, LinkConfig::default());
        lab.send(1, 2, vec![1]).unwrap();
        assert_eq!(
            lab.run(RunLimits {
                deadline_us: u64::MAX,
                max_events: 0,
            }),
            Err(SimulationError::EventLimit { processed: 0 })
        );
    }

    #[test]
    fn equal_power_overlap_collides() {
        let mut lab = three_node_lab();
        lab.set_link(1, 3, link(-80));
        lab.set_link(2, 3, link(-80));
        lab.send(1, 3, vec![1]).unwrap();
        lab.send(2, 3, vec![2]).unwrap();
        let _ = lab.run(RunLimits {
            deadline_us: 100_000,
            max_events: 100,
        });
        assert_eq!(lab.deliveries, 0);
        assert_eq!(lab.phy_stats.collisions, 2);
        assert!(lab.phy_stats.channel_airtime_us < lab.phy_stats.tx_airtime_us);
    }

    #[test]
    fn below_threshold_overlap_collides() {
        let mut lab = three_node_lab();
        lab.set_channel_config(ChannelConfig {
            capture_threshold_db: 6,
        });
        lab.set_link(1, 3, link(-75));
        lab.set_link(2, 3, link(-80));
        lab.send(1, 3, vec![1]).unwrap();
        lab.send(2, 3, vec![2]).unwrap();
        let _ = lab.run(RunLimits {
            deadline_us: 100_000,
            max_events: 100,
        });
        assert_eq!(lab.deliveries, 0);
        assert_eq!(lab.phy_stats.collisions, 2);
    }

    #[test]
    fn stronger_signal_is_captured() {
        let mut lab = three_node_lab();
        lab.set_link(1, 3, link(-70));
        lab.set_link(2, 3, link(-80));
        lab.send(1, 3, vec![1]).unwrap();
        lab.send(2, 3, vec![2]).unwrap();
        let _ = lab.run(RunLimits {
            deadline_us: 100_000,
            max_events: 100,
        });
        assert_eq!(lab.deliveries, 1);
        assert_eq!(lab.phy_stats.captures, 1);
        assert_eq!(lab.phy_stats.collisions, 1);
    }

    #[test]
    fn transmitting_receiver_is_half_duplex() {
        let mut lab = three_node_lab();
        lab.set_link(1, 3, link(-70));
        lab.set_link(3, 1, link(-70));
        lab.send(1, 3, vec![1]).unwrap();
        lab.send(3, 1, vec![2]).unwrap();
        let _ = lab.run(RunLimits {
            deadline_us: 100_000,
            max_events: 100,
        });
        assert_eq!(lab.deliveries, 0);
        assert_eq!(lab.phy_stats.half_duplex_drops, 2);
    }

    #[test]
    fn third_party_transmission_interferes_at_common_receiver() {
        let mut lab = three_node_lab();
        lab.set_link(1, 3, link(-80));
        lab.set_link(2, 3, link(-80));
        lab.set_link(2, 1, link(-60));
        lab.send(1, 3, vec![1]).unwrap();
        lab.send(2, 1, vec![2]).unwrap();
        let _ = lab.run(RunLimits {
            deadline_us: 100_000,
            max_events: 100,
        });
        assert_eq!(lab.deliveries, 0);
        assert!(lab.phy_stats.collisions >= 2);
    }

    #[test]
    fn neighbor_chain_converges_expires_and_rediscovers() {
        let result = run_neighbor_experiment().unwrap();
        assert_eq!(result.converged_at_us, 2_000_000);
        assert_eq!(result.expired_at_us, 8_000_000);
        assert_eq!(result.rediscovered_at_us, 10_000_000);
        assert!(result.beacon_tx > 0);
        assert!(result.beacon_rx > 0);
        assert!(result.airtime_us >= result.channel_airtime_us);
        assert!(result.maximum_live_history > 0);
    }

    #[test]
    fn link_scoring_methods_choose_the_expected_candidate() {
        for (method, expected) in [
            (LinkScoringMethod::Signal, 2),
            (LinkScoringMethod::Delivery, 3),
            (LinkScoringMethod::Balanced, 3),
        ] {
            let result = run_link_scoring_experiment(method).unwrap();
            assert_eq!(result.baseline.selected_neighbor, Some(expected));
            assert_eq!(result.rediscovered.selected_neighbor, Some(expected));
            assert_eq!(result.expired.selected_neighbor, Some(3));
            assert_eq!(result.expired.candidates.len(), 1);
            assert_eq!(result.collisions, 0);
            assert!(result.airtime_us >= result.channel_airtime_us);
        }
    }

    #[test]
    fn link_scoring_exposes_loss_components_and_asymmetry() {
        let result = run_link_scoring_experiment(LinkScoringMethod::Balanced).unwrap();
        let strong_lossy = result
            .baseline
            .candidates
            .iter()
            .find(|candidate| candidate.node == 2)
            .unwrap();
        let weaker_stable = result
            .baseline
            .candidates
            .iter()
            .find(|candidate| candidate.node == 3)
            .unwrap();

        assert_eq!(
            (
                strong_lossy.received_beacons,
                strong_lossy.expected_beacons,
                strong_lossy.signal_score,
                strong_lossy.delivery_score,
                strong_lossy.final_score,
            ),
            (3, 5, 955, 600, 600)
        );
        assert_eq!(
            (
                weaker_stable.received_beacons,
                weaker_stable.expected_beacons,
                weaker_stable.signal_score,
                weaker_stable.delivery_score,
                weaker_stable.final_score,
            ),
            (4, 4, 695, 1_000, 695)
        );
        assert_eq!(result.asymmetric.observer, 2);
        assert_eq!(result.asymmetric.selected_neighbor, Some(1));
        assert_eq!(result.asymmetric.candidates[0].signal_score, 450);
        assert_ne!(
            strong_lossy.signal_score,
            result.asymmetric.candidates[0].signal_score
        );

        let rediscovered = result
            .rediscovered
            .candidates
            .iter()
            .find(|candidate| candidate.node == 2)
            .unwrap();
        assert_eq!(
            (rediscovered.received_beacons, rediscovered.expected_beacons),
            (3, 5)
        );
    }

    #[test]
    fn beacons_are_one_hop_and_preserve_asymmetric_metrics() {
        let retry = RetryConfig::default();
        let mut lab = Lab::new(retry).unwrap();
        lab.add_node(3, retry).unwrap();
        lab.enable_discovery(1, DiscoveryConfig::default(), 0)
            .unwrap();
        lab.enable_discovery(2, DiscoveryConfig::default(), 500_000)
            .unwrap();
        lab.enable_discovery(3, DiscoveryConfig::default(), 1_000_000)
            .unwrap();
        lab.set_link(
            1,
            2,
            LinkConfig {
                available: true,
                received_power_dbm: -67,
                snr_centi_db: 825,
                ..LinkConfig::default()
            },
        );
        lab.set_link(2, 3, link(-80));
        lab.advance_to(RunLimits {
            deadline_us: 1_500_000,
            max_events: 1_000,
        })
        .unwrap();

        let observed = lab.neighbor(2, 1).unwrap();
        assert_eq!(observed.metrics.rssi_centi_dbm, -6_700);
        assert_eq!(observed.metrics.snr_centi_db, 825);
        assert!(lab.neighbor(1, 2).is_none());
        assert!(lab.neighbor(3, 2).is_some());
        assert!(lab.neighbor(3, 1).is_none());
        for node in lab.nodes.values() {
            let stats = node.link.stats();
            assert_eq!(
                (stats.ack_tx, stats.retries, stats.custody_holds),
                (0, 0, 0)
            );
        }
    }

    #[test]
    fn simultaneous_beacons_collide() {
        let mut lab = three_node_lab();
        lab.enable_discovery(1, DiscoveryConfig::default(), 0)
            .unwrap();
        lab.enable_discovery(2, DiscoveryConfig::default(), 0)
            .unwrap();
        lab.enable_discovery(3, DiscoveryConfig::default(), 10_000_000)
            .unwrap();
        lab.set_link(1, 3, link(-80));
        lab.set_link(2, 3, link(-80));
        lab.advance_to(RunLimits {
            deadline_us: 100_000,
            max_events: 100,
        })
        .unwrap();
        assert_eq!(lab.neighbor_count(3), 0);
        assert_eq!(lab.phy_stats.collisions, 2);
    }

    #[test]
    fn beacon_soak_keeps_history_bounded_and_airtime_exact() {
        let retry = RetryConfig::default();
        let mut lab = Lab::new(retry).unwrap();
        let discovery = DiscoveryConfig {
            beacon_interval_us: 100_000,
            neighbor_timeout_us: 300_000,
        };
        lab.enable_discovery(1, discovery, 0).unwrap();
        lab.enable_discovery(2, discovery, 50_000).unwrap();
        lab.set_link(1, 2, link(-70));
        lab.set_link(2, 1, link(-70));
        lab.advance_to(RunLimits {
            deadline_us: 100_000_000,
            max_events: 100_000,
        })
        .unwrap();

        assert!(lab.phy_stats.attempted >= 2_000);
        assert_eq!(
            lab.phy_stats.channel_airtime_us,
            lab.phy_stats.tx_airtime_us
        );
        assert!(lab.history_stats().maximum_live_records < 64);
        assert!(lab.history_stats().live_transmissions < 16);
        assert!(lab.history_stats().live_receptions < 16);
    }
}
