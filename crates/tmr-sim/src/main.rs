use std::process::ExitCode;
use std::str::FromStr;
use tmr_core::reliable_link::RetryMethod;
use tmr_sim::{run_neighbor_experiment, run_partition_experiment};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Scenario {
    Link,
    Neighbors,
}

fn usage(program: &str) {
    eprintln!(
        "Usage: {program} [--scenario link|neighbors] [--method fixed|linear|exponential] [--partition-ms N] [--drop-first-acks N]"
    );
}

fn run() -> Result<bool, String> {
    let args: Vec<String> = std::env::args().collect();
    let mut scenario = Scenario::Link;
    let mut method = RetryMethod::Fixed;
    let mut partition_ms = 1_500_u64;
    let mut drop_first_acks = 1_u32;
    let mut link_option_seen = false;
    let mut index = 1;
    while index < args.len() {
        let option = &args[index];
        if option == "--help" {
            usage(&args[0]);
            return Ok(true);
        }
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("missing value for {option}"))?;
        match option.as_str() {
            "--scenario" => {
                scenario = match value.as_str() {
                    "link" => Scenario::Link,
                    "neighbors" => Scenario::Neighbors,
                    _ => return Err("invalid scenario".to_owned()),
                };
            }
            "--method" => {
                link_option_seen = true;
                method = RetryMethod::from_str(value).map_err(|error| error.to_string())?;
            }
            "--partition-ms" => {
                link_option_seen = true;
                partition_ms = value.parse().map_err(|_| "invalid partition".to_owned())?;
            }
            "--drop-first-acks" => {
                link_option_seen = true;
                drop_first_acks = value.parse().map_err(|_| "invalid ACK count".to_owned())?;
            }
            _ => return Err(format!("unknown option: {option}")),
        }
        index += 2;
    }

    match scenario {
        Scenario::Link => {
            let result = run_partition_experiment(method, partition_ms, drop_first_acks)
                .map_err(|error| error.to_string())?;
            let passed = result.delivered == 1;
            println!(
                "{{\"result\":\"{}\",\"method\":\"{}\",\"partition_ms\":{},\"drop_first_acks\":{},\"delivered_at_us\":{},\"data_attempts\":{},\"retries\":{},\"custody_holds\":{},\"duplicates\":{},\"airtime_us\":{},\"channel_airtime_us\":{},\"collisions\":{},\"captures\":{},\"half_duplex_drops\":{}}}",
                if passed { "delivered" } else { "failed" },
                result.method.as_str(),
                result.partition_ms,
                result.drop_first_acks,
                result.delivered_at_us,
                result.data_attempts,
                result.retries,
                result.custody_holds,
                result.duplicates,
                result.airtime_us,
                result.channel_airtime_us,
                result.collisions,
                result.captures,
                result.half_duplex_drops,
            );
            Ok(passed)
        }
        Scenario::Neighbors => {
            if link_option_seen {
                return Err("link options cannot be used with the neighbors scenario".to_owned());
            }
            let result = run_neighbor_experiment().map_err(|error| error.to_string())?;
            println!(
                "{{\"scenario\":\"neighbors\",\"result\":\"passed\",\"converged_at_us\":{},\"expired_at_us\":{},\"rediscovered_at_us\":{},\"beacon_tx\":{},\"beacon_rx\":{},\"airtime_us\":{},\"channel_airtime_us\":{},\"maximum_live_history\":{}}}",
                result.converged_at_us,
                result.expired_at_us,
                result.rediscovered_at_us,
                result.beacon_tx,
                result.beacon_rx,
                result.airtime_us,
                result.channel_airtime_us,
                result.maximum_live_history,
            );
            Ok(true)
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            usage(
                &std::env::args()
                    .next()
                    .unwrap_or_else(|| "tmr-sim".to_owned()),
            );
            ExitCode::from(2)
        }
    }
}
