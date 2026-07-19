use crate::NodeId;
use crate::neighbor::{LinkMetrics, NeighborEntry};
use std::error::Error;
use std::fmt::{Display, Formatter};

pub const MAX_LINK_SCORE: u16 = 1_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkScoringMethod {
    Signal,
    Delivery,
    Balanced,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkScoringConfig {
    pub rssi_min_centi_dbm: i16,
    pub rssi_max_centi_dbm: i16,
    pub snr_min_centi_db: i16,
    pub snr_max_centi_db: i16,
    pub min_expected_beacons: u64,
    pub stale_after_us: u64,
}

impl Default for LinkScoringConfig {
    fn default() -> Self {
        Self {
            rssi_min_centi_dbm: -12_000,
            rssi_max_centi_dbm: -7_000,
            snr_min_centi_db: -1_500,
            snr_max_centi_db: 500,
            min_expected_beacons: 3,
            stale_after_us: 6_000_000,
        }
    }
}

impl LinkScoringConfig {
    fn validate(self) -> Result<Self, LinkScoringError> {
        if self.rssi_min_centi_dbm >= self.rssi_max_centi_dbm
            || self.snr_min_centi_db >= self.snr_max_centi_db
            || self.min_expected_beacons == 0
            || self.stale_after_us == 0
        {
            return Err(LinkScoringError::InvalidConfig);
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkScore {
    pub node: NodeId,
    pub metrics: LinkMetrics,
    pub rssi_score: u16,
    pub snr_score: u16,
    pub signal_score: u16,
    pub delivery_score: u16,
    pub final_score: u16,
    pub received_beacons: u64,
    pub expected_beacons: u64,
    pub age_us: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkScoringError {
    InvalidConfig,
    InvalidCounters,
}

impl Display for LinkScoringError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for LinkScoringError {}

pub fn score_neighbor(
    neighbor: &NeighborEntry,
    now_us: u64,
    method: LinkScoringMethod,
    config: LinkScoringConfig,
) -> Result<Option<LinkScore>, LinkScoringError> {
    let config = config.validate()?;
    if neighbor.received_beacons == 0 || neighbor.received_beacons > neighbor.expected_beacons {
        return Err(LinkScoringError::InvalidCounters);
    }

    let age_us = now_us.saturating_sub(neighbor.last_seen_us);
    if age_us >= config.stale_after_us || neighbor.expected_beacons < config.min_expected_beacons {
        return Ok(None);
    }

    let rssi_score = normalize(
        neighbor.metrics.rssi_centi_dbm,
        config.rssi_min_centi_dbm,
        config.rssi_max_centi_dbm,
    );
    let snr_score = normalize(
        neighbor.metrics.snr_centi_db,
        config.snr_min_centi_db,
        config.snr_max_centi_db,
    );
    let signal_score = u32::midpoint(u32::from(rssi_score), u32::from(snr_score)) as u16;
    let delivery_score = ((u128::from(neighbor.received_beacons) * u128::from(MAX_LINK_SCORE))
        / u128::from(neighbor.expected_beacons)) as u16;
    let final_score = match method {
        LinkScoringMethod::Signal => signal_score,
        LinkScoringMethod::Delivery => delivery_score,
        LinkScoringMethod::Balanced => signal_score.min(delivery_score),
    };

    Ok(Some(LinkScore {
        node: neighbor.node,
        metrics: neighbor.metrics,
        rssi_score,
        snr_score,
        signal_score,
        delivery_score,
        final_score,
        received_beacons: neighbor.received_beacons,
        expected_beacons: neighbor.expected_beacons,
        age_us,
    }))
}

pub fn select_best_neighbor<'a, I>(
    neighbors: I,
    now_us: u64,
    method: LinkScoringMethod,
    config: LinkScoringConfig,
) -> Result<Option<LinkScore>, LinkScoringError>
where
    I: IntoIterator<Item = &'a NeighborEntry>,
{
    let config = config.validate()?;
    let mut best = None;
    for neighbor in neighbors {
        let Some(candidate) = score_neighbor(neighbor, now_us, method, config)? else {
            continue;
        };
        let replace = best.is_none_or(|current: LinkScore| {
            candidate.final_score > current.final_score
                || (candidate.final_score == current.final_score && candidate.node < current.node)
        });
        if replace {
            best = Some(candidate);
        }
    }
    Ok(best)
}

fn normalize(value: i16, minimum: i16, maximum: i16) -> u16 {
    if value <= minimum {
        return 0;
    }
    if value >= maximum {
        return MAX_LINK_SCORE;
    }

    let offset = i32::from(value) - i32::from(minimum);
    let range = i32::from(maximum) - i32::from(minimum);
    ((offset * i32::from(MAX_LINK_SCORE)) / range) as u16
}

#[cfg(test)]
mod tests {
    use super::{
        LinkScore, LinkScoringConfig, LinkScoringError, LinkScoringMethod, MAX_LINK_SCORE,
        score_neighbor, select_best_neighbor,
    };
    use crate::neighbor::{LinkMetrics, NeighborEntry};

    fn neighbor(
        node: u16,
        rssi_centi_dbm: i16,
        snr_centi_db: i16,
        received_beacons: u64,
        expected_beacons: u64,
    ) -> NeighborEntry {
        NeighborEntry {
            node,
            last_seen_us: 1_000,
            sequence: expected_beacons as u32,
            metrics: LinkMetrics {
                rssi_centi_dbm,
                snr_centi_db,
            },
            observations: received_beacons,
            received_beacons,
            expected_beacons,
        }
    }

    fn score(entry: &NeighborEntry, method: LinkScoringMethod) -> LinkScore {
        score_neighbor(entry, 2_000, method, LinkScoringConfig::default())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn defaults_match_the_experimental_profile() {
        assert_eq!(
            LinkScoringConfig::default(),
            LinkScoringConfig {
                rssi_min_centi_dbm: -12_000,
                rssi_max_centi_dbm: -7_000,
                snr_min_centi_db: -1_500,
                snr_max_centi_db: 500,
                min_expected_beacons: 3,
                stale_after_us: 6_000_000,
            }
        );
    }

    #[test]
    fn signal_components_normalize_and_clamp() {
        let low = score(
            &neighbor(1, i16::MIN, i16::MIN, 3, 3),
            LinkScoringMethod::Signal,
        );
        assert_eq!((low.rssi_score, low.snr_score, low.final_score), (0, 0, 0));

        let midpoint = score(&neighbor(1, -9_500, -500, 3, 3), LinkScoringMethod::Signal);
        assert_eq!(
            (
                midpoint.rssi_score,
                midpoint.snr_score,
                midpoint.final_score
            ),
            (500, 500, 500)
        );

        let high = score(
            &neighbor(1, i16::MAX, i16::MAX, 3, 3),
            LinkScoringMethod::Signal,
        );
        assert_eq!(
            (high.rssi_score, high.snr_score, high.final_score),
            (MAX_LINK_SCORE, MAX_LINK_SCORE, MAX_LINK_SCORE)
        );
    }

    #[test]
    fn methods_choose_their_explicit_components() {
        let entry = neighbor(1, -7_000, 500, 3, 4);
        assert_eq!(score(&entry, LinkScoringMethod::Signal).final_score, 1_000);
        assert_eq!(score(&entry, LinkScoringMethod::Delivery).final_score, 750);
        assert_eq!(score(&entry, LinkScoringMethod::Balanced).final_score, 750);
    }

    #[test]
    fn insufficient_or_stale_observations_are_ineligible() {
        let entry = neighbor(1, -7_000, 500, 2, 2);
        assert_eq!(
            score_neighbor(
                &entry,
                2_000,
                LinkScoringMethod::Balanced,
                LinkScoringConfig::default()
            ),
            Ok(None)
        );

        let entry = neighbor(1, -7_000, 500, 3, 3);
        assert_eq!(
            score_neighbor(
                &entry,
                6_001_000,
                LinkScoringMethod::Balanced,
                LinkScoringConfig::default(),
            ),
            Ok(None)
        );
    }

    #[test]
    fn invalid_configuration_and_counters_are_rejected() {
        let entry = neighbor(1, -7_000, 500, 3, 3);
        for config in [
            LinkScoringConfig {
                rssi_max_centi_dbm: -12_000,
                ..LinkScoringConfig::default()
            },
            LinkScoringConfig {
                snr_max_centi_db: -1_500,
                ..LinkScoringConfig::default()
            },
            LinkScoringConfig {
                min_expected_beacons: 0,
                ..LinkScoringConfig::default()
            },
            LinkScoringConfig {
                stale_after_us: 0,
                ..LinkScoringConfig::default()
            },
        ] {
            assert_eq!(
                score_neighbor(&entry, 2_000, LinkScoringMethod::Signal, config),
                Err(LinkScoringError::InvalidConfig)
            );
        }

        let invalid = neighbor(1, -7_000, 500, 4, 3);
        assert_eq!(
            score_neighbor(
                &invalid,
                2_000,
                LinkScoringMethod::Signal,
                LinkScoringConfig::default(),
            ),
            Err(LinkScoringError::InvalidCounters)
        );

        let empty: [NeighborEntry; 0] = [];
        assert_eq!(
            select_best_neighbor(
                empty.iter(),
                2_000,
                LinkScoringMethod::Signal,
                LinkScoringConfig {
                    min_expected_beacons: 0,
                    ..LinkScoringConfig::default()
                },
            ),
            Err(LinkScoringError::InvalidConfig)
        );
    }

    #[test]
    fn selection_ignores_ineligible_entries_and_breaks_final_ties_by_node_id() {
        let ineligible = neighbor(1, -7_000, 500, 2, 2);
        let high_id = neighbor(9, -9_500, -500, 3, 3);
        let low_id = neighbor(4, -9_500, -500, 3, 3);
        let entries = [high_id, ineligible, low_id];

        let selected = select_best_neighbor(
            entries.iter(),
            2_000,
            LinkScoringMethod::Signal,
            LinkScoringConfig::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.node, 4);
    }

    #[test]
    fn selection_uses_only_final_score_before_node_id() {
        let stronger_components = neighbor(9, -7_000, 500, 3, 6);
        let weaker_components = neighbor(4, -9_500, -500, 3, 3);
        let entries = [stronger_components, weaker_components];

        let selected = select_best_neighbor(
            entries.iter(),
            2_000,
            LinkScoringMethod::Balanced,
            LinkScoringConfig::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.node, 4);
        assert_eq!(selected.final_score, 500);
    }
}
