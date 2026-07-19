use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::error::Error;
use std::fmt::{Display, Formatter};
use tmr_core::NodeId;
use tmr_core::airtime::{LoraModemConfig, lora_airtime_us};
use tmr_core::reliable_link::{LinkError, ReliableLink, RetryConfig, RetryMethod, TransmitOutcome};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkConfig {
    pub delay_us: u64,
    pub available: bool,
    pub drop_every: u32,
    pub drop_first: u32,
    pub received_power_dbm: i16,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            delay_us: 0,
            available: false,
            drop_every: 0,
            drop_first: 0,
            received_power_dbm: -80,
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
    decodable: bool,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
struct Transmission {
    transmitter: NodeId,
    start_us: u64,
    end_us: u64,
}

#[derive(Debug)]
enum Event {
    Heal { from: NodeId, to: NodeId },
    Poll { node: NodeId, generation: u64 },
    ReceiveComplete { reception: u64 },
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

pub struct Lab {
    now_us: u64,
    next_order: u64,
    next_reception: u64,
    queue: BinaryHeap<Scheduled>,
    nodes: BTreeMap<NodeId, ReliableLink>,
    generations: BTreeMap<NodeId, u64>,
    links: BTreeMap<(NodeId, NodeId), LinkState>,
    channel: ChannelConfig,
    modem: LoraModemConfig,
    phy_stats: PhyStats,
    transmissions: Vec<Transmission>,
    receptions: BTreeMap<u64, Reception>,
    channel_intervals: Vec<(u64, u64)>,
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
            channel_intervals: Vec::new(),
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
        self.nodes.insert(node, ReliableLink::new(node, retry)?);
        self.generations.insert(node, 0);
        Ok(())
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

    fn schedule(&mut self, at_us: u64, event: Event) {
        self.queue.push(Scheduled {
            at_us,
            order: self.next_order,
            event,
        });
        self.next_order = self.next_order.saturating_add(1);
    }

    fn record_channel_interval(&mut self, start_us: u64, end_us: u64) {
        self.channel_intervals.push((start_us, end_us));
        self.channel_intervals.sort_unstable();
        let mut occupied = 0_u64;
        let mut merged: Option<(u64, u64)> = None;
        for &(start, end) in &self.channel_intervals {
            merged = match merged {
                None => Some((start, end)),
                Some((merged_start, merged_end)) if start <= merged_end => {
                    Some((merged_start, merged_end.max(end)))
                }
                Some((merged_start, merged_end)) => {
                    occupied = occupied.saturating_add(merged_end.saturating_sub(merged_start));
                    Some((start, end))
                }
            };
        }
        if let Some((start, end)) = merged {
            occupied = occupied.saturating_add(end.saturating_sub(start));
        }
        self.phy_stats.channel_airtime_us = occupied;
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
                if receiver == logical_destination {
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
                        decodable: !patterned_drop && !initial_drop,
                        bytes: bytes.clone(),
                    },
                );
                self.schedule(end_us, Event::ReceiveComplete { reception });
            }
            if !logical_link_available {
                self.phy_stats.dropped = self.phy_stats.dropped.saturating_add(1);
            }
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
        if let Some(at_us) = self.nodes.get(&node).and_then(ReliableLink::next_wakeup_us) {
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
        self.schedule(at_us, Event::Heal { from, to });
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
            self.now_us = scheduled.at_us;
            match scheduled.event {
                Event::Heal { from, to } => {
                    if let Some(link) = self.links.get_mut(&(from, to)) {
                        link.config.available = true;
                    }
                }
                Event::Poll { node, generation } => {
                    if self.generations.get(&node).copied() != Some(generation) {
                        continue;
                    }
                    let mut transmissions = Vec::new();
                    let modem = self.modem;
                    self.nodes.get_mut(&node).expect("known node").poll(
                        self.now_us,
                        &mut |destination, bytes| {
                            transmissions.push((destination, bytes.to_vec()));
                            TransmitOutcome::new(
                                true,
                                lora_airtime_us(modem, bytes.len()).expect("valid frame size"),
                            )
                        },
                    );
                    self.schedule_transmissions(node, transmissions);
                    self.arm(node);
                }
                Event::ReceiveComplete { reception } => {
                    let Some((delivered, interfered, half_duplex)) =
                        self.reception_outcome(reception)
                    else {
                        continue;
                    };
                    if half_duplex {
                        self.phy_stats.half_duplex_drops =
                            self.phy_stats.half_duplex_drops.saturating_add(1);
                        self.phy_stats.dropped = self.phy_stats.dropped.saturating_add(1);
                        continue;
                    }
                    if !delivered {
                        if interfered {
                            self.phy_stats.collisions = self.phy_stats.collisions.saturating_add(1);
                        }
                        self.phy_stats.dropped = self.phy_stats.dropped.saturating_add(1);
                        continue;
                    }
                    if interfered {
                        self.phy_stats.captures = self.phy_stats.captures.saturating_add(1);
                    }
                    self.phy_stats.delivered = self.phy_stats.delivered.saturating_add(1);
                    let received = self.receptions.get(&reception).expect("known reception");
                    let node = received.receiver;
                    let bytes = received.bytes.clone();
                    let mut transmissions = Vec::new();
                    let mut deliveries = Vec::new();
                    let modem = self.modem;
                    self.nodes.get_mut(&node).expect("known node").receive(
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
                    self.schedule_transmissions(node, transmissions);
                    if !deliveries.is_empty() {
                        self.deliveries = self.deliveries.saturating_add(deliveries.len() as u64);
                        self.delivered_at_us = self.now_us;
                    }
                    self.arm(node);
                }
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
        let sender = self.nodes.get(&1).expect("sender").stats();
        let receiver = self.nodes.get(&2).expect("receiver").stats();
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

#[cfg(test)]
mod tests {
    use super::{
        ChannelConfig, Lab, LinkConfig, RunLimits, SimulationError, run_partition_experiment,
    };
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
}
