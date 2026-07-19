use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use tmr_core::NodeId;
use tmr_core::airtime::{LoraModemConfig, lora_airtime_us};
use tmr_core::reliable_link::{LinkError, ReliableLink, RetryConfig, RetryMethod};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LinkConfig {
    pub delay_us: u64,
    pub available: bool,
    pub drop_every: u32,
    pub drop_first: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PhyStats {
    pub attempted: u64,
    pub dropped: u64,
    pub delivered: u64,
    pub tx_airtime_us: u64,
}

#[derive(Clone, Copy, Debug)]
struct LinkState {
    config: LinkConfig,
    attempts: u64,
}

#[derive(Debug)]
enum Event {
    Heal { from: NodeId, to: NodeId },
    Poll { node: NodeId, generation: u64 },
    Receive { node: NodeId, bytes: Vec<u8> },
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
}

pub struct Lab {
    now_us: u64,
    next_order: u64,
    queue: BinaryHeap<Scheduled>,
    nodes: BTreeMap<NodeId, ReliableLink>,
    generations: BTreeMap<NodeId, u64>,
    links: BTreeMap<(NodeId, NodeId), LinkState>,
    modem: LoraModemConfig,
    phy_stats: PhyStats,
    deliveries: u64,
    delivered_at_us: u64,
}

impl Lab {
    pub fn new(retry: RetryConfig) -> Result<Self, LinkError> {
        Ok(Self {
            now_us: 0,
            next_order: 0,
            queue: BinaryHeap::new(),
            nodes: BTreeMap::from([
                (1, ReliableLink::new(1, retry)?),
                (2, ReliableLink::new(2, retry)?),
            ]),
            generations: BTreeMap::from([(1, 0), (2, 0)]),
            links: BTreeMap::new(),
            modem: LoraModemConfig::default(),
            phy_stats: PhyStats::default(),
            deliveries: 0,
            delivered_at_us: 0,
        })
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

    fn schedule(&mut self, at_us: u64, event: Event) {
        self.queue.push(Scheduled {
            at_us,
            order: self.next_order,
            event,
        });
        self.next_order = self.next_order.saturating_add(1);
    }

    fn schedule_transmissions(&mut self, from: NodeId, transmissions: Vec<(NodeId, Vec<u8>)>) {
        for (to, bytes) in transmissions {
            self.phy_stats.attempted = self.phy_stats.attempted.saturating_add(1);
            let airtime = lora_airtime_us(self.modem, bytes.len()).expect("valid frame size");
            self.phy_stats.tx_airtime_us = self.phy_stats.tx_airtime_us.saturating_add(airtime);
            let delay_us = {
                let Some(link) = self.links.get_mut(&(from, to)) else {
                    self.phy_stats.dropped = self.phy_stats.dropped.saturating_add(1);
                    continue;
                };
                link.attempts = link.attempts.saturating_add(1);
                let patterned_drop = link.config.drop_every != 0
                    && link.attempts % u64::from(link.config.drop_every) == 0;
                let initial_drop = link.attempts <= u64::from(link.config.drop_first);
                if !link.config.available || patterned_drop || initial_drop {
                    self.phy_stats.dropped = self.phy_stats.dropped.saturating_add(1);
                    continue;
                }
                link.config.delay_us
            };
            self.schedule(
                self.now_us.saturating_add(airtime).saturating_add(delay_us),
                Event::Receive { node: to, bytes },
            );
        }
    }

    fn arm(&mut self, node: NodeId) {
        let generation = self.generations.entry(node).or_default();
        *generation = generation.saturating_add(1);
        let current = *generation;
        if let Some(at_us) = self.nodes.get(&node).and_then(ReliableLink::next_wakeup_us) {
            self.schedule(
                at_us,
                Event::Poll {
                    node,
                    generation: current,
                },
            );
        }
    }

    pub fn send(&mut self, from: NodeId, to: NodeId, payload: Vec<u8>) -> Result<u32, LinkError> {
        let mut transmissions = Vec::new();
        let sequence = self
            .nodes
            .get_mut(&from)
            .ok_or(LinkError::InvalidNode)?
            .send(to, payload, self.now_us, &mut |destination, bytes| {
                transmissions.push((destination, bytes.to_vec()));
                true
            })?;
        self.schedule_transmissions(from, transmissions);
        self.arm(from);
        Ok(sequence)
    }

    pub fn heal_at(&mut self, at_us: u64, from: NodeId, to: NodeId) {
        self.schedule(at_us, Event::Heal { from, to });
    }

    pub fn run(&mut self) -> Result<(), LinkError> {
        while let Some(scheduled) = self.queue.pop() {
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
                    self.nodes.get_mut(&node).expect("known node").poll(
                        self.now_us,
                        &mut |destination, bytes| {
                            transmissions.push((destination, bytes.to_vec()));
                            true
                        },
                    );
                    self.schedule_transmissions(node, transmissions);
                    self.arm(node);
                }
                Event::Receive { node, bytes } => {
                    self.phy_stats.delivered = self.phy_stats.delivered.saturating_add(1);
                    let mut transmissions = Vec::new();
                    let mut deliveries = Vec::new();
                    self.nodes.get_mut(&node).expect("known node").receive(
                        &bytes,
                        &mut |destination, frame| {
                            transmissions.push((destination, frame.to_vec()));
                            true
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
        }
    }
}

pub fn run_partition_experiment(
    method: RetryMethod,
    partition_ms: u64,
    drop_first_acks: u32,
) -> Result<LabResult, LinkError> {
    let retry = RetryConfig {
        method,
        ack_timeout_us: 100_000,
        maximum_backoff_us: 800_000,
        fast_attempts: 3,
        custody_retry_us: 500_000,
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
    lab.run()?;
    Ok(lab.result(method, partition_ms, drop_first_acks))
}

#[cfg(test)]
mod tests {
    use super::run_partition_experiment;
    use tmr_core::reliable_link::RetryMethod;

    #[test]
    fn partition_and_lost_ack_deliver_once() {
        let result = run_partition_experiment(RetryMethod::Fixed, 1_500, 1).unwrap();
        assert_eq!(result.delivered, 1);
        assert_eq!(result.duplicates, 1);
        assert!(result.custody_holds >= 1);
        assert!(result.airtime_us > 0);
    }
}
