use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::thread::sleep;
use std::time::{Duration, Instant};
use tmr_core::frame::{Frame, FrameType};
use tmr_core::link_score::{LinkScore, LinkScoringConfig, LinkScoringMethod, score_neighbor};
use tmr_core::neighbor::{BEACON_PAYLOAD_VERSION, DiscoveryConfig, LinkMetrics, NeighborDiscovery};
use tmr_core::reliable_link::{ReliableLink, RetryConfig, RetryMethod, TransmitOutcome};
use tmr_core::{BROADCAST_NODE, NodeId};
use tmr_host::{Modem, ModemError, ModemInfo, RadioConfig, ReceivedFrame};

const EXPECTED_FIRMWARE_VERSION: u16 = 1;
const EXPECTED_CAPABILITIES: u32 = 0x1f;
const EXPECTED_MAX_RF_BYTES: u16 = 255;
const BAUD: u32 = 115_200;
const NEIGHBOR_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Scenario {
    Link,
    LinkScoring,
}

impl FromStr for Scenario {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "link" => Ok(Self::Link),
            "link-scoring" => Ok(Self::LinkScoring),
            _ => Err(format!(
                "unknown scenario: {value} (expected link or link-scoring)"
            )),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Options {
    port_a: String,
    port_b: String,
    scenario: Scenario,
    method: RetryMethod,
    output: PathBuf,
}

#[derive(Debug, Eq, PartialEq)]
enum ParseOutcome {
    Run(Options),
    Help,
}

struct BenchResult {
    rejection_ms: u128,
    configuration_rollback: bool,
    phantom_receive_absent: bool,
    cad_receive_recovered: bool,
    deadline_us: u64,
    called_us: u64,
    schedule_error_us: u64,
    setup_us: u64,
    radio_tx_us: u64,
    cleanup_us: u64,
    lost_ack_retries: u64,
    duplicates: u64,
    partition_attempts: u64,
    partition_retries: u64,
    custody_holds: u64,
}

struct PreflightResult {
    ping_a_us: u64,
    ping_b_us: u64,
    info_a: ModemInfo,
    info_b: ModemInfo,
}

#[derive(Clone, Copy)]
struct ScoreCheckpoint {
    signal: LinkScore,
    delivery: LinkScore,
    balanced: LinkScore,
}

struct DirectionResult {
    sender: NodeId,
    receiver: NodeId,
    baseline: ScoreCheckpoint,
    degraded: ScoreCheckpoint,
    expired_at_us: u64,
    eligible_after_one: bool,
    eligible_after_two: bool,
    rediscovered: ScoreCheckpoint,
}

struct ScoringResult {
    a_to_b: DirectionResult,
    b_to_a: DirectionResult,
    beacon_frames: u64,
}

fn context<T, E: std::fmt::Display>(
    result: Result<T, E>,
    operation: &str,
) -> Result<T, Box<dyn Error>> {
    result.map_err(|error| format!("{operation}: {error}").into())
}

fn modem_contract_checks(
    a: &mut Modem,
    b: &mut Modem,
) -> Result<(u128, bool, bool, bool), Box<dyn Error>> {
    let valid = context(a.get_info(), "read initial modem info")?.config;
    let invalid = RadioConfig {
        spreading_factor: 0,
        ..valid
    };
    context(a.set_receive(true), "enable receive before rollback probe")?;
    context(
        b.set_receive(false),
        "disable peer receive for rollback probe",
    )?;
    if !matches!(a.configure(invalid), Err(tmr_host::ModemError::Radio(_))) {
        return Err("invalid configuration was not rejected".into());
    }
    let rollback_probe = b"config-rollback-rx";
    context(
        b.transmit_now(rollback_probe),
        "transmit configuration rollback probe",
    )?;
    let rollback_restored_receive = a
        .received_frame_exact(rollback_probe, Duration::from_secs(2))
        .is_ok();
    context(
        a.configure(valid),
        "reapply valid configuration while receiving",
    )?;
    let success_probe = b"config-success-rx";
    context(
        b.transmit_now(success_probe),
        "transmit successful configuration receive probe",
    )?;
    let configuration_rollback = context(a.get_info(), "read rolled-back modem info")?.config
        == valid
        && rollback_restored_receive
        && a.received_frame_exact(success_probe, Duration::from_secs(2))
            .is_ok();
    if !configuration_rollback {
        return Err("invalid configuration did not restore configuration and receive mode".into());
    }

    context(a.set_receive(false), "disable receive for phantom probe")?;
    context(a.transmit_now(b"phantom-probe"), "transmit phantom probe")?;
    let phantom_receive_absent = matches!(
        a.received_frame(Duration::from_millis(250)),
        Err(tmr_host::ModemError::Timeout)
    );
    if !phantom_receive_absent {
        return Err("transmit produced a phantom receive event".into());
    }

    context(a.set_receive(true), "enable receive before CAD")?;
    context(
        b.set_receive(false),
        "disable peer receive before CAD probe",
    )?;
    let cad = context(a.cad(), "run CAD")?;
    if cad.finished_at_us < cad.started_at_us {
        return Err("CAD timestamps were not monotonic".into());
    }
    let cad_probe = b"cad-rx";
    context(b.transmit_now(cad_probe), "transmit CAD receive probe")?;
    let cad_receive_recovered = a
        .received_frame_exact(cad_probe, Duration::from_secs(2))
        .is_ok();
    if !cad_receive_recovered {
        return Err("receive did not recover after CAD".into());
    }

    let late_deadline = context(a.clock_us(), "read clock before late schedule")?;
    let rejection_started = Instant::now();
    if !matches!(
        a.queue_transmit_at(late_deadline, b"late"),
        Err(tmr_host::ModemError::Radio(_))
    ) {
        return Err("late scheduled transmit was not rejected".into());
    }
    let rejection_ms = rejection_started.elapsed().as_millis();
    if rejection_ms >= 250 {
        return Err("modem rejection was not surfaced promptly".into());
    }
    Ok((
        rejection_ms,
        configuration_rollback,
        phantom_receive_absent,
        cad_receive_recovered,
    ))
}

fn usage() -> &'static str {
    concat!(
        "Usage: tmr-host --port-a PATH --port-b PATH --output PATH [OPTIONS]\n\n",
        "Options:\n",
        "  --scenario link|link-scoring  Bench scenario (default: link)\n",
        "  --method fixed|linear|exponential\n",
        "                                Retry method for link scenario (default: fixed)\n",
        "  --help                        Show this help\n"
    )
}

fn parse_options_from(args: &[String]) -> Result<ParseOutcome, String> {
    let mut port_a = None;
    let mut port_b = None;
    let mut scenario = Scenario::Link;
    let mut method = RetryMethod::Fixed;
    let mut method_seen = false;
    let mut output = None;
    let mut index = 1;
    while index < args.len() {
        if matches!(args[index].as_str(), "--help" | "-h") {
            return Ok(ParseOutcome::Help);
        }
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("missing value for {}", args[index]))?;
        match args[index].as_str() {
            "--port-a" => port_a = Some(value.clone()),
            "--port-b" => port_b = Some(value.clone()),
            "--scenario" => scenario = Scenario::from_str(value)?,
            "--method" => {
                method_seen = true;
                method = RetryMethod::from_str(value).map_err(|error| error.to_string())?;
            }
            "--output" => output = Some(PathBuf::from(value)),
            option => return Err(format!("unknown option: {option}")),
        }
        index += 2;
    }
    let options = Options {
        port_a: port_a.ok_or_else(|| "--port-a is required".to_owned())?,
        port_b: port_b.ok_or_else(|| "--port-b is required".to_owned())?,
        scenario,
        method,
        output: output.ok_or_else(|| "--output is required".to_owned())?,
    };
    if options.port_a == options.port_b {
        return Err("--port-a and --port-b must name distinct serial endpoints".to_owned());
    }
    if options.scenario == Scenario::LinkScoring && method_seen {
        return Err("--method cannot be used with the link-scoring scenario".to_owned());
    }
    Ok(ParseOutcome::Run(options))
}

fn parse_options() -> Result<ParseOutcome, String> {
    parse_options_from(&std::env::args().collect::<Vec<_>>())
}

fn retry_config(method: RetryMethod) -> RetryConfig {
    RetryConfig {
        method,
        ..RetryConfig::default()
    }
}

fn link_transmit(
    modem: &mut Modem,
    bytes: &[u8],
    failure: &mut Option<ModemError>,
) -> TransmitOutcome {
    match modem.transmit_now(bytes) {
        Ok(result) => TransmitOutcome::new(
            true,
            result.finished_at_us.saturating_sub(result.called_at_us),
        ),
        Err(error) => {
            *failure = Some(error);
            TransmitOutcome::new(false, 0)
        }
    }
}

fn check_link_transmit(failure: Option<ModemError>) -> Result<(), Box<dyn Error>> {
    match failure {
        Some(error) => Err(error.into()),
        None => Ok(()),
    }
}

fn normal_exchange(
    sender_id: u16,
    receiver_id: u16,
    sender_modem: &mut Modem,
    receiver_modem: &mut Modem,
    method: RetryMethod,
) -> Result<(), Box<dyn Error>> {
    let mut sender = ReliableLink::new(sender_id, retry_config(method))?;
    let mut receiver = ReliableLink::new(receiver_id, retry_config(method))?;
    let mut expected_data = None;
    let mut transmit_failure = None;
    sender.send(receiver_id, b"rust-normal".to_vec(), 0, &mut |_, bytes| {
        expected_data = Some(bytes.to_vec());
        link_transmit(sender_modem, bytes, &mut transmit_failure)
    })?;
    check_link_transmit(transmit_failure)?;
    let expected_data = expected_data.ok_or("normal data was not emitted")?;
    let received = receiver_modem.received_frame_exact(&expected_data, Duration::from_secs(2))?;
    let mut expected_ack = None;
    let mut transmit_failure = None;
    let mut deliveries = 0;
    receiver.receive(
        &received.bytes,
        0,
        &mut |_, bytes| {
            expected_ack = Some(bytes.to_vec());
            link_transmit(receiver_modem, bytes, &mut transmit_failure)
        },
        &mut |_, _, _| deliveries += 1,
    )?;
    check_link_transmit(transmit_failure)?;
    let expected_ack = expected_ack.ok_or("normal ACK was not emitted")?;
    let ack = sender_modem.received_frame_exact(&expected_ack, Duration::from_secs(2))?;
    sender.receive(&ack.bytes, 0, &mut |_, _| true, &mut |_, _, _| {})?;
    if deliveries != 1 || sender.pending_count() != 0 {
        return Err(format!(
            "normal exchange failed: deliveries={deliveries}, pending={}",
            sender.pending_count()
        )
        .into());
    }
    Ok(())
}

fn lost_ack_case(
    a: &mut Modem,
    b: &mut Modem,
    method: RetryMethod,
) -> Result<(u64, u64), Box<dyn Error>> {
    let retry = retry_config(method);
    let mut sender = ReliableLink::new(1, retry)?;
    let mut receiver = ReliableLink::new(2, retry)?;
    let mut expected_data = None;
    let mut transmit_failure = None;
    sender.send(2, b"rust-lost-ack".to_vec(), 0, &mut |_, bytes| {
        expected_data = Some(bytes.to_vec());
        link_transmit(a, bytes, &mut transmit_failure)
    })?;
    check_link_transmit(transmit_failure)?;
    let expected_data = expected_data.ok_or("lost-ACK data was not emitted")?;
    let first = b.received_frame_exact(&expected_data, Duration::from_secs(2))?;
    receiver.receive(&first.bytes, 0, &mut |_, _| true, &mut |_, _, _| {})?;

    let retry_at = sender
        .next_wakeup_us()
        .ok_or("lost-ACK retry was not scheduled")?;
    sleep(Duration::from_micros(retry_at));
    let mut expected_retry = None;
    let mut transmit_failure = None;
    sender.poll(retry_at, &mut |_, bytes| {
        expected_retry = Some(bytes.to_vec());
        link_transmit(a, bytes, &mut transmit_failure)
    });
    check_link_transmit(transmit_failure)?;
    let expected_retry = expected_retry.ok_or("lost-ACK retry was not emitted")?;
    let duplicate = b.received_frame_exact(&expected_retry, Duration::from_secs(2))?;
    let mut expected_ack = None;
    let mut transmit_failure = None;
    let mut duplicate_deliveries = 0;
    receiver.receive(
        &duplicate.bytes,
        retry_at,
        &mut |_, bytes| {
            expected_ack = Some(bytes.to_vec());
            link_transmit(b, bytes, &mut transmit_failure)
        },
        &mut |_, _, _| duplicate_deliveries += 1,
    )?;
    check_link_transmit(transmit_failure)?;
    let expected_ack = expected_ack.ok_or("lost-ACK recovery ACK was not emitted")?;
    let ack = a.received_frame_exact(&expected_ack, Duration::from_secs(2))?;
    sender.receive(&ack.bytes, retry_at, &mut |_, _| true, &mut |_, _, _| {})?;
    if duplicate_deliveries != 0 || receiver.stats().delivered != 1 || sender.pending_count() != 0 {
        return Err("lost ACK recovery failed".into());
    }
    Ok((sender.stats().retries, receiver.stats().duplicates))
}

fn partition_case(
    a: &mut Modem,
    b: &mut Modem,
    method: RetryMethod,
) -> Result<(u64, u64, u64), Box<dyn Error>> {
    let retry = retry_config(method);
    let mut sender = ReliableLink::new(1, retry)?;
    let mut receiver = ReliableLink::new(2, retry)?;
    b.set_receive(false)?;
    let started = Instant::now();
    let mut transmit_failure = None;
    sender.send(2, b"rust-partition".to_vec(), 0, &mut |_, bytes| {
        link_transmit(a, bytes, &mut transmit_failure)
    })?;
    check_link_transmit(transmit_failure)?;
    let heal_at = Duration::from_secs(1);
    let experiment_deadline = Duration::from_secs(15);
    let mut healed = false;
    loop {
        if started.elapsed() >= experiment_deadline {
            return Err("partition recovery exceeded 15 second deadline".into());
        }
        let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        if !healed && started.elapsed() >= heal_at {
            b.set_receive(true)?;
            healed = true;
        }
        let wake = sender.next_wakeup_us().ok_or("custody disappeared")?;
        if wake > elapsed_us {
            let wake_duration = Duration::from_micros(wake - elapsed_us);
            if !healed {
                sleep(wake_duration.min(heal_at.saturating_sub(started.elapsed())));
                continue;
            }
            sleep(wake_duration);
        }
        let now_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let mut expected = None;
        let mut transmit_failure = None;
        sender.poll(now_us, &mut |_, bytes| {
            expected = Some(bytes.to_vec());
            link_transmit(a, bytes, &mut transmit_failure)
        });
        check_link_transmit(transmit_failure)?;
        if healed {
            if let Some(expected) = expected {
                match b.received_frame_exact(&expected, Duration::from_millis(200)) {
                    Ok(received) => {
                        let mut expected_ack = None;
                        let mut transmit_failure = None;
                        receiver.receive(
                            &received.bytes,
                            now_us,
                            &mut |_, bytes| {
                                expected_ack = Some(bytes.to_vec());
                                link_transmit(b, bytes, &mut transmit_failure)
                            },
                            &mut |_, _, _| {},
                        )?;
                        check_link_transmit(transmit_failure)?;
                        let expected_ack =
                            expected_ack.ok_or("partition recovery ACK was not emitted")?;
                        let ack = a.received_frame_exact(&expected_ack, Duration::from_secs(2))?;
                        sender.receive(&ack.bytes, now_us, &mut |_, _| true, &mut |_, _, _| {})?;
                        break;
                    }
                    Err(tmr_host::ModemError::Timeout) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    if sender.pending_count() != 0 || receiver.stats().delivered != 1 {
        return Err("partition recovery failed".into());
    }
    Ok((
        sender.stats().data_tx,
        sender.stats().retries,
        sender.stats().custody_holds,
    ))
}

fn run_bench(
    a: &mut Modem,
    b: &mut Modem,
    method: RetryMethod,
) -> Result<BenchResult, Box<dyn Error>> {
    let (rejection_ms, configuration_rollback, phantom_receive_absent, cad_receive_recovered) =
        context(modem_contract_checks(a, b), "modem contract checks")?;

    a.set_receive(true)?;
    b.set_receive(true)?;
    let deadline =
        context(a.clock_us(), "read clock before scheduled transmit")?.saturating_add(300_000);
    let scheduled_request = context(
        a.queue_transmit_at(deadline, b"rust-timestamp"),
        "queue scheduled transmit",
    )?;
    let pressure_started = Instant::now();
    for _ in 0..16 {
        context(a.ping(), "serial pressure ping")?;
    }
    sleep(Duration::from_millis(230).saturating_sub(pressure_started.elapsed()));
    context(
        b.transmit_now(&[0x5a]),
        "transmit scheduled-TX pressure frame",
    )?;
    let scheduled = context(
        a.wait_transmit_result(scheduled_request, Duration::from_secs(2)),
        "wait for scheduled transmit result",
    )?;
    context(
        b.received_frame_exact(b"rust-timestamp", Duration::from_secs(2)),
        "receive scheduled transmit",
    )?;
    let schedule_error_us = scheduled.called_at_us.abs_diff(deadline);
    if schedule_error_us > 2_000 {
        return Err(format!("scheduled transmit missed deadline by {schedule_error_us} us").into());
    }
    let setup_us = scheduled.armed_at_us.saturating_sub(scheduled.called_at_us);
    let radio_tx_us = scheduled
        .tx_done_at_us
        .saturating_sub(scheduled.armed_at_us);
    let cleanup_us = scheduled
        .finished_at_us
        .saturating_sub(scheduled.tx_done_at_us);

    a.set_receive(true)?;
    b.set_receive(true)?;
    context(
        normal_exchange(1, 2, a, b, method),
        "normal A-to-B exchange",
    )?;
    context(
        normal_exchange(2, 1, b, a, method),
        "normal B-to-A exchange",
    )?;
    let (lost_ack_retries, duplicates) = context(lost_ack_case(a, b, method), "lost-ACK exchange")?;
    let (partition_attempts, partition_retries, custody_holds) =
        context(partition_case(a, b, method), "partition exchange")?;

    Ok(BenchResult {
        rejection_ms,
        configuration_rollback,
        phantom_receive_absent,
        cad_receive_recovered,
        deadline_us: deadline,
        called_us: scheduled.called_at_us,
        schedule_error_us,
        setup_us,
        radio_tx_us,
        cleanup_us,
        lost_ack_retries,
        duplicates,
        partition_attempts,
        partition_retries,
        custody_holds,
    })
}

fn validate_modem_info(label: &str, info: ModemInfo) -> Result<(), Box<dyn Error>> {
    if info.firmware_version != EXPECTED_FIRMWARE_VERSION {
        return Err(format!(
            "{label} firmware version {} did not match expected {}",
            info.firmware_version, EXPECTED_FIRMWARE_VERSION
        )
        .into());
    }
    if info.capabilities != EXPECTED_CAPABILITIES {
        return Err(format!(
            "{label} capabilities 0x{:08x} did not match expected 0x{:08x}",
            info.capabilities, EXPECTED_CAPABILITIES
        )
        .into());
    }
    if info.max_rf_bytes != EXPECTED_MAX_RF_BYTES {
        return Err(format!(
            "{label} maximum RF frame size {} did not match expected {}",
            info.max_rf_bytes, EXPECTED_MAX_RF_BYTES
        )
        .into());
    }
    Ok(())
}

fn preflight_and_configure(
    a: &mut Modem,
    b: &mut Modem,
) -> Result<PreflightResult, Box<dyn Error>> {
    let ping_a_us = context(a.ping(), "ping modem A")?;
    let ping_b_us = context(b.ping(), "ping modem B")?;
    let initial_a = context(a.get_info(), "read modem A info")?;
    let initial_b = context(b.get_info(), "read modem B info")?;
    validate_modem_info("modem A", initial_a)?;
    validate_modem_info("modem B", initial_b)?;

    let config = RadioConfig::default();
    context(a.configure(config), "configure modem A")?;
    context(b.configure(config), "configure modem B")?;
    let info_a = context(a.get_info(), "verify modem A configuration")?;
    let info_b = context(b.get_info(), "verify modem B configuration")?;
    validate_modem_info("modem A", info_a)?;
    validate_modem_info("modem B", info_b)?;
    if info_a.config != config || info_b.config != config {
        return Err("modems did not retain the Part 15 bench configuration".into());
    }

    Ok(PreflightResult {
        ping_a_us,
        ping_b_us,
        info_a,
        info_b,
    })
}

fn beacon(source: NodeId, sequence: u32) -> Result<Vec<u8>, Box<dyn Error>> {
    Ok(Frame {
        frame_type: FrameType::Beacon,
        source,
        destination: BROADCAST_NODE,
        sequence,
        payload: vec![BEACON_PAYLOAD_VERSION],
    }
    .encode()?)
}

fn observe_beacon(
    sender: &mut Modem,
    receiver: &mut Modem,
    discovery: &mut NeighborDiscovery,
    sender_node: NodeId,
    sequence: u32,
) -> Result<ReceivedFrame, Box<dyn Error>> {
    let bytes = beacon(sender_node, sequence)?;
    context(sender.transmit_now(&bytes), "transmit scoring beacon")?;
    let received = context(
        receiver.received_frame_exact(&bytes, Duration::from_secs(2)),
        "receive scoring beacon",
    )?;
    context(
        discovery.observe(
            &received.bytes,
            received.received_at_us,
            LinkMetrics {
                rssi_centi_dbm: received.rssi_centi_dbm,
                snr_centi_db: received.snr_centi_db,
            },
        ),
        "record scoring beacon",
    )?;
    Ok(received)
}

fn scoring_checkpoint(
    discovery: &NeighborDiscovery,
    node: NodeId,
    now_us: u64,
) -> Result<ScoreCheckpoint, Box<dyn Error>> {
    let neighbor = discovery.get(node).ok_or("scored neighbor was absent")?;
    let config = LinkScoringConfig::default();
    let required = |method| -> Result<LinkScore, Box<dyn Error>> {
        score_neighbor(neighbor, now_us, method, config)?
            .ok_or_else(|| "neighbor was not eligible for scoring".into())
    };
    Ok(ScoreCheckpoint {
        signal: required(LinkScoringMethod::Signal)?,
        delivery: required(LinkScoringMethod::Delivery)?,
        balanced: required(LinkScoringMethod::Balanced)?,
    })
}

fn scoring_eligible(
    discovery: &NeighborDiscovery,
    node: NodeId,
    now_us: u64,
) -> Result<bool, Box<dyn Error>> {
    let neighbor = discovery.get(node).ok_or("observed neighbor was absent")?;
    Ok(score_neighbor(
        neighbor,
        now_us,
        LinkScoringMethod::Balanced,
        LinkScoringConfig::default(),
    )?
    .is_some())
}

fn wait_past_neighbor_timeout(
    receiver: &mut Modem,
    last_seen_us: u64,
) -> Result<u64, Box<dyn Error>> {
    let target_us = last_seen_us
        .saturating_add(NEIGHBOR_TIMEOUT.as_micros() as u64)
        .saturating_add(100_000);
    let deadline = Instant::now() + NEIGHBOR_TIMEOUT + Duration::from_secs(2);
    loop {
        let now_us = context(receiver.clock_us(), "read receiver clock during expiry")?;
        if now_us >= target_us {
            return Ok(now_us);
        }
        if Instant::now() >= deadline {
            return Err("receiver clock did not pass the neighbor timeout".into());
        }
        let remaining_us = target_us.saturating_sub(now_us);
        sleep(Duration::from_micros(remaining_us.min(250_000)));
    }
}

fn run_scoring_direction(
    sender: &mut Modem,
    receiver: &mut Modem,
    sender_node: NodeId,
    receiver_node: NodeId,
) -> Result<DirectionResult, Box<dyn Error>> {
    context(sender.set_receive(false), "idle scoring sender")?;
    context(receiver.set_receive(true), "enable scoring receiver")?;
    let mut discovery =
        NeighborDiscovery::new(receiver_node, DiscoveryConfig::default(), u64::MAX)?;

    let mut received = None;
    for sequence in 1..=3 {
        received = Some(observe_beacon(
            sender,
            receiver,
            &mut discovery,
            sender_node,
            sequence,
        )?);
    }
    let baseline_at_us = received
        .ok_or("baseline received no beacons")?
        .received_at_us;
    let baseline = scoring_checkpoint(&discovery, sender_node, baseline_at_us)?;
    if baseline.balanced.received_beacons != 3 || baseline.balanced.expected_beacons != 3 {
        return Err("baseline did not contain exactly three received beacons".into());
    }

    context(
        receiver.set_receive(false),
        "disable receiver for missed beacon",
    )?;
    let missed = beacon(sender_node, 4)?;
    context(
        sender.transmit_now(&missed),
        "transmit intentionally missed scoring beacon",
    )?;
    context(
        receiver.set_receive(true),
        "restore receiver after missed beacon",
    )?;
    let degraded_frame = observe_beacon(sender, receiver, &mut discovery, sender_node, 5)?;
    let degraded = scoring_checkpoint(&discovery, sender_node, degraded_frame.received_at_us)?;
    if degraded.delivery.final_score >= baseline.delivery.final_score {
        return Err("sequence gap did not lower the delivery score".into());
    }
    if degraded.balanced.final_score >= baseline.balanced.final_score {
        return Err("sequence gap did not lower the balanced score".into());
    }

    context(
        receiver.set_receive(false),
        "disable receiver for neighbor expiry",
    )?;
    let expired_at_us = wait_past_neighbor_timeout(receiver, degraded_frame.received_at_us)?;
    let expired = discovery.expire(expired_at_us);
    if expired != vec![sender_node] || discovery.get(sender_node).is_some() {
        return Err("neighbor did not expire after the six-second timeout".into());
    }

    context(
        receiver.set_receive(true),
        "restore receiver after neighbor expiry",
    )?;
    let first = observe_beacon(sender, receiver, &mut discovery, sender_node, 6)?;
    let eligible_after_one = scoring_eligible(&discovery, sender_node, first.received_at_us)?;
    let second = observe_beacon(sender, receiver, &mut discovery, sender_node, 7)?;
    let eligible_after_two = scoring_eligible(&discovery, sender_node, second.received_at_us)?;
    let third = observe_beacon(sender, receiver, &mut discovery, sender_node, 8)?;
    let rediscovered = scoring_checkpoint(&discovery, sender_node, third.received_at_us)?;
    if eligible_after_one || eligible_after_two {
        return Err("rediscovered neighbor became eligible before three observations".into());
    }
    if rediscovered.balanced.received_beacons != 3 || rediscovered.balanced.expected_beacons != 3 {
        return Err("rediscovered neighbor did not reset its delivery estimator".into());
    }

    Ok(DirectionResult {
        sender: sender_node,
        receiver: receiver_node,
        baseline,
        degraded,
        expired_at_us,
        eligible_after_one,
        eligible_after_two,
        rediscovered,
    })
}

fn run_scoring_bench(a: &mut Modem, b: &mut Modem) -> Result<ScoringResult, Box<dyn Error>> {
    let a_to_b = context(
        run_scoring_direction(a, b, 1, 2),
        "A-to-B link-scoring direction",
    )?;
    let b_to_a = context(
        run_scoring_direction(b, a, 2, 1),
        "B-to-A link-scoring direction",
    )?;
    Ok(ScoringResult {
        a_to_b,
        b_to_a,
        beacon_frames: 16,
    })
}

fn cleanup_modem(label: &str, modem: &mut Modem) -> Vec<String> {
    let mut errors = Vec::new();
    if let Err(error) = modem.cancel_transmit() {
        errors.push(format!("cancel pending transmit on modem {label}: {error}"));
    }
    if let Err(error) = modem.set_receive(false) {
        errors.push(format!("disable receive on modem {label}: {error}"));
    }
    errors
}

fn cleanup_modems(a: &mut Modem, b: &mut Modem) -> Result<(), Box<dyn Error>> {
    let mut errors = cleanup_modem("A", a);
    errors.extend(cleanup_modem("B", b));
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; ").into())
    }
}

fn json_string(value: &str) -> String {
    let mut output = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character if character.is_control() => {
                write!(output, "\\u{:04x}", u32::from(character))
                    .expect("writing to a String cannot fail");
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

fn radio_config_json(config: RadioConfig) -> String {
    format!(
        concat!(
            "{{\"frequency_hz\":{},\"bandwidth_hz\":{},\"spreading_factor\":{},",
            "\"coding_rate\":{},\"power_dbm\":{},\"preamble_symbols\":{},",
            "\"sync_word\":\"private-0x12\"}}"
        ),
        config.frequency_hz,
        config.bandwidth_hz,
        config.spreading_factor,
        config.coding_rate,
        config.power_dbm,
        config.preamble_symbols,
    )
}

fn modem_json(port: &str, ping_us: u64, info: ModemInfo) -> String {
    format!(
        concat!(
            "{{\"port\":{},\"ping_clock_us\":{},\"firmware_version\":{},",
            "\"capabilities\":{},\"max_rf_bytes\":{},\"config\":{}}}"
        ),
        json_string(port),
        ping_us,
        info.firmware_version,
        info.capabilities,
        info.max_rf_bytes,
        radio_config_json(info.config),
    )
}

fn checkpoint_json(checkpoint: ScoreCheckpoint) -> String {
    let score = checkpoint.balanced;
    format!(
        concat!(
            "{{\"rssi_centi_dbm\":{},\"snr_centi_db\":{},",
            "\"received_beacons\":{},\"expected_beacons\":{},\"age_us\":{},",
            "\"components\":{{\"rssi\":{},\"snr\":{},\"signal\":{},\"delivery\":{}}},",
            "\"final_scores\":{{\"signal\":{},\"delivery\":{},\"balanced\":{}}}}}"
        ),
        score.metrics.rssi_centi_dbm,
        score.metrics.snr_centi_db,
        score.received_beacons,
        score.expected_beacons,
        score.age_us,
        score.rssi_score,
        score.snr_score,
        score.signal_score,
        score.delivery_score,
        checkpoint.signal.final_score,
        checkpoint.delivery.final_score,
        checkpoint.balanced.final_score,
    )
}

fn direction_json(direction: &DirectionResult) -> String {
    format!(
        concat!(
            "{{\"sender_node\":{},\"receiver_node\":{},\"baseline\":{},",
            "\"degraded\":{},\"expiry\":{{\"expired_at_us\":{},\"removed\":true}},",
            "\"rediscovery\":{{\"eligible_after_one\":{},\"eligible_after_two\":{},",
            "\"eligible_after_three\":true,\"checkpoint\":{}}}}}"
        ),
        direction.sender,
        direction.receiver,
        checkpoint_json(direction.baseline),
        checkpoint_json(direction.degraded),
        direction.expired_at_us,
        direction.eligible_after_one,
        direction.eligible_after_two,
        checkpoint_json(direction.rediscovered),
    )
}

fn link_artifact(options: &Options, preflight: &PreflightResult, result: &BenchResult) -> String {
    format!(
        concat!(
            "{{\n  \"verdict\": \"VERIFIED\",\n  \"scenario\": \"link\",\n",
            "  \"method\": \"{}\",\n  \"modems\": {{\"a\": {}, \"b\": {}}},\n",
            "  \"modem_contract\": {{\"rejection_ms\": {}, \"configuration_rollback\": {}, \"phantom_receive_absent\": {}, \"cad_receive_recovered\": {}}},\n",
            "  \"timestamped_tx\": {{\"deadline_us\": {}, \"called_us\": {}, \"error_us\": {}, \"setup_us\": {}, \"radio_tx_us\": {}, \"cleanup_us\": {}}},\n",
            "  \"normal_bidirectional\": true,\n",
            "  \"lost_ack\": {{\"retries\": {}, \"duplicates\": {}, \"deliveries\": 1}},\n",
            "  \"partition\": {{\"attempts\": {}, \"retries\": {}, \"custody_holds\": {}, \"deliveries\": 1}},\n",
            "  \"final_idle\": {{\"modem_a_receive_disabled\": true, \"modem_b_receive_disabled\": true}}\n}}\n"
        ),
        options.method.as_str(),
        modem_json(&options.port_a, preflight.ping_a_us, preflight.info_a),
        modem_json(&options.port_b, preflight.ping_b_us, preflight.info_b),
        result.rejection_ms,
        result.configuration_rollback,
        result.phantom_receive_absent,
        result.cad_receive_recovered,
        result.deadline_us,
        result.called_us,
        result.schedule_error_us,
        result.setup_us,
        result.radio_tx_us,
        result.cleanup_us,
        result.lost_ack_retries,
        result.duplicates,
        result.partition_attempts,
        result.partition_retries,
        result.custody_holds,
    )
}

fn scoring_artifact(
    options: &Options,
    preflight: &PreflightResult,
    result: &ScoringResult,
) -> String {
    format!(
        concat!(
            "{{\n  \"verdict\": \"VERIFIED\",\n  \"scenario\": \"link-scoring\",\n",
            "  \"modems\": {{\"a\": {}, \"b\": {}}},\n",
            "  \"score_config\": {{\"rssi_min_centi_dbm\": -12000, \"rssi_max_centi_dbm\": -7000, \"snr_min_centi_db\": -1500, \"snr_max_centi_db\": 500, \"min_expected_beacons\": 3, \"stale_after_us\": 6000000}},\n",
            "  \"beacon_frames\": {},\n  \"directions\": {{\"a_to_b\": {}, \"b_to_a\": {}}},\n",
            "  \"final_idle\": {{\"modem_a_receive_disabled\": true, \"modem_b_receive_disabled\": true}}\n}}\n"
        ),
        modem_json(&options.port_a, preflight.ping_a_us, preflight.info_a),
        modem_json(&options.port_b, preflight.ping_b_us, preflight.info_b),
        result.beacon_frames,
        direction_json(&result.a_to_b),
        direction_json(&result.b_to_a),
    )
}

fn write_new_artifact(path: &std::path::Path, artifact: &str) -> Result<(), std::io::Error> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(artifact.as_bytes())
}

fn ensure_artifact_path_available(path: &std::path::Path) -> Result<(), std::io::Error> {
    if path.try_exists()? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("output already exists: {}", path.display()),
        ));
    }
    Ok(())
}

fn run() -> Result<(), Box<dyn Error>> {
    let options = match parse_options()? {
        ParseOutcome::Help => {
            print!("{}", usage());
            return Ok(());
        }
        ParseOutcome::Run(options) => options,
    };
    ensure_artifact_path_available(&options.output)?;
    match (
        fs::canonicalize(&options.port_a),
        fs::canonicalize(&options.port_b),
    ) {
        (Ok(port_a), Ok(port_b)) if port_a == port_b => {
            return Err("--port-a and --port-b resolve to the same serial endpoint".into());
        }
        _ => {}
    }
    let mut a = Modem::open(&options.port_a, BAUD)?;
    let mut b = match Modem::open(&options.port_b, BAUD) {
        Ok(modem) => modem,
        Err(open_error) => {
            let cleanup_errors = cleanup_modem("A", &mut a);
            return if cleanup_errors.is_empty() {
                Err(open_error.into())
            } else {
                Err(format!(
                    "open modem B: {open_error}; cleanup also failed: {}",
                    cleanup_errors.join("; ")
                )
                .into())
            };
        }
    };
    sleep(Duration::from_millis(300));

    let scenario_result = (|| -> Result<(PreflightResult, String), Box<dyn Error>> {
        let preflight = preflight_and_configure(&mut a, &mut b)?;
        let artifact = match options.scenario {
            Scenario::Link => {
                let result = run_bench(&mut a, &mut b, options.method)?;
                link_artifact(&options, &preflight, &result)
            }
            Scenario::LinkScoring => {
                let result = run_scoring_bench(&mut a, &mut b)?;
                scoring_artifact(&options, &preflight, &result)
            }
        };
        Ok((preflight, artifact))
    })();
    let cleanup = cleanup_modems(&mut a, &mut b);
    let (_, artifact) = match (scenario_result, cleanup) {
        (Ok(result), Ok(())) => result,
        (Err(scenario_error), Ok(())) => return Err(scenario_error),
        (Ok(_), Err(cleanup_error)) => {
            return Err(
                format!("scenario passed but final idle cleanup failed: {cleanup_error}").into(),
            );
        }
        (Err(scenario_error), Err(cleanup_error)) => {
            return Err(format!(
                "{scenario_error}; final idle cleanup also failed: {cleanup_error}"
            )
            .into());
        }
    };

    if let Some(parent) = options
        .output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    write_new_artifact(&options.output, &artifact)?;
    print!("{artifact}");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("NOT VERIFIED: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ParseOutcome, Scenario, ensure_artifact_path_available, json_string, parse_options_from,
        usage, write_new_artifact,
    };
    use std::fs;
    use std::path::PathBuf;
    use tmr_core::reliable_link::RetryMethod;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn help_is_a_standalone_flag() {
        assert_eq!(
            parse_options_from(&args(&["tmr-host", "--help"])),
            Ok(ParseOutcome::Help)
        );
        assert!(usage().contains("--scenario link|link-scoring"));
    }

    #[test]
    fn link_remains_the_default_scenario() {
        let parsed = parse_options_from(&args(&[
            "tmr-host",
            "--port-a",
            "/dev/a",
            "--port-b",
            "/dev/b",
            "--output",
            "result.json",
        ]))
        .unwrap();
        let ParseOutcome::Run(options) = parsed else {
            panic!("expected runnable options");
        };
        assert_eq!(options.scenario, Scenario::Link);
        assert_eq!(options.method, RetryMethod::Fixed);
        assert_eq!(options.output, PathBuf::from("result.json"));
    }

    #[test]
    fn scoring_scenario_rejects_retry_method() {
        let error = parse_options_from(&args(&[
            "tmr-host",
            "--scenario",
            "link-scoring",
            "--method",
            "exponential",
            "--port-a",
            "/dev/a",
            "--port-b",
            "/dev/b",
            "--output",
            "result.json",
        ]))
        .unwrap_err();
        assert!(error.contains("--method cannot be used"));
    }

    #[test]
    fn duplicate_serial_endpoint_is_rejected_before_opening() {
        let error = parse_options_from(&args(&[
            "tmr-host",
            "--port-a",
            "/dev/same",
            "--port-b",
            "/dev/same",
            "--output",
            "result.json",
        ]))
        .unwrap_err();
        assert!(error.contains("distinct serial endpoints"));
    }

    #[test]
    fn json_string_escapes_paths_without_producing_invalid_escapes() {
        assert_eq!(json_string("a\\b\n\"c"), "\"a\\\\b\\n\\\"c\"");
    }

    #[test]
    fn artifact_writer_refuses_to_overwrite_evidence() {
        let path = std::env::temp_dir().join(format!(
            "tmr-host-artifact-{}-{}.json",
            std::process::id(),
            std::thread::current().name().unwrap_or("unnamed")
        ));
        let _ = fs::remove_file(&path);
        write_new_artifact(&path, "first").unwrap();
        let error = ensure_artifact_path_available(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(error.to_string().contains("output already exists"));
        assert!(write_new_artifact(&path, "second").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        fs::remove_file(path).unwrap();
    }
}
