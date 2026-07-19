use std::error::Error;
use std::fmt::{Display, Formatter};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoraModemConfig {
    pub spreading_factor: u8,
    pub bandwidth_hz: u32,
    pub coding_rate_denominator: u8,
    pub preamble_symbols: u16,
    pub explicit_header: bool,
    pub crc_enabled: bool,
}

impl Default for LoraModemConfig {
    fn default() -> Self {
        Self {
            spreading_factor: 7,
            bandwidth_hz: 500_000,
            coding_rate_denominator: 5,
            preamble_symbols: 8,
            explicit_header: true,
            crc_enabled: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AirtimeError {
    InvalidSpreadingFactor,
    InvalidBandwidth,
    InvalidCodingRate,
    PayloadTooLarge,
    Overflow,
}

impl Display for AirtimeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for AirtimeError {}

pub fn lora_airtime_us(config: LoraModemConfig, payload_bytes: usize) -> Result<u64, AirtimeError> {
    if !(5..=12).contains(&config.spreading_factor) {
        return Err(AirtimeError::InvalidSpreadingFactor);
    }
    if config.bandwidth_hz == 0 {
        return Err(AirtimeError::InvalidBandwidth);
    }
    if !(5..=8).contains(&config.coding_rate_denominator) {
        return Err(AirtimeError::InvalidCodingRate);
    }
    if payload_bytes > 255 {
        return Err(AirtimeError::PayloadTooLarge);
    }

    let symbol_numerator = 1_u128 << config.spreading_factor;
    let low_data_rate_optimization =
        symbol_numerator.saturating_mul(1_000) >= u128::from(config.bandwidth_hz) * 16;
    let spreading_factor = i32::from(config.spreading_factor);
    let payload_bits = i32::try_from(payload_bytes)
        .map_err(|_| AirtimeError::Overflow)?
        .checked_mul(8)
        .ok_or(AirtimeError::Overflow)?;
    let header_penalty = if config.explicit_header { 0 } else { 20 };
    let crc_bits = if config.crc_enabled { 16 } else { 0 };
    let numerator = payload_bits - (4 * spreading_factor) + 28 + crc_bits - header_penalty;
    let denominator = 4 * (spreading_factor - i32::from(low_data_rate_optimization) * 2);
    let coded_blocks = if numerator <= 0 {
        0
    } else {
        (numerator + denominator - 1) / denominator
    };
    let payload_symbols = 8 + coded_blocks * i32::from(config.coding_rate_denominator);
    let total_quarter_symbols = u128::from(config.preamble_symbols)
        .saturating_mul(4)
        .saturating_add(17)
        .saturating_add(u128::try_from(payload_symbols).map_err(|_| AirtimeError::Overflow)? * 4);
    let numerator_us = total_quarter_symbols
        .checked_mul(symbol_numerator)
        .and_then(|value| value.checked_mul(1_000_000))
        .ok_or(AirtimeError::Overflow)?;
    let denominator_us = u128::from(config.bandwidth_hz) * 4;
    u64::try_from(numerator_us.div_ceil(denominator_us)).map_err(|_| AirtimeError::Overflow)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AirtimeCounter {
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub tx_airtime_us: u64,
    pub rx_airtime_us: u64,
}

impl AirtimeCounter {
    pub fn record_tx(&mut self, airtime_us: u64) {
        self.tx_packets = self.tx_packets.saturating_add(1);
        self.tx_airtime_us = self.tx_airtime_us.saturating_add(airtime_us);
    }

    pub fn record_rx(&mut self, airtime_us: u64) {
        self.rx_packets = self.rx_packets.saturating_add(1);
        self.rx_airtime_us = self.rx_airtime_us.saturating_add(airtime_us);
    }
}

#[cfg(test)]
mod tests {
    use super::{LoraModemConfig, lora_airtime_us};

    #[test]
    fn matches_calibrated_vectors() {
        let cases = [
            (5, 500_000, 8, 2_896),
            (5, 500_000, 64, 9_936),
            (5, 500_000, 255, 34_576),
            (7, 500_000, 64, 29_504),
            (9, 125_000, 64, 390_144),
        ];
        for (spreading_factor, bandwidth_hz, bytes, expected) in cases {
            let config = LoraModemConfig {
                spreading_factor,
                bandwidth_hz,
                ..LoraModemConfig::default()
            };
            assert_eq!(lora_airtime_us(config, bytes), Ok(expected));
        }
    }
}
