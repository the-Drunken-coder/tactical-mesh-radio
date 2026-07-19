use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::thread::sleep;
use std::time::{Duration, Instant};
use tmr_core::reliable_link::{ReliableLink, RetryConfig, RetryMethod};
use tmr_host::{Modem, RadioConfig};

struct Options {
    port_a: String,
    port_b: String,
    method: RetryMethod,
    output: PathBuf,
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
        frequency_hz: 1,
        ..valid
    };
    if !matches!(a.configure(invalid), Err(tmr_host::ModemError::Radio(_))) {
        return Err("invalid configuration was not rejected".into());
    }
    let configuration_rollback =
        context(a.get_info(), "read rolled-back modem info")?.config == valid;
    if !configuration_rollback {
        return Err("invalid configuration changed reported modem state".into());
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

fn parse_options() -> Result<Options, String> {
    let args: Vec<String> = std::env::args().collect();
    let mut port_a = None;
    let mut port_b = None;
    let mut method = RetryMethod::Fixed;
    let mut output = None;
    let mut index = 1;
    while index < args.len() {
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("missing value for {}", args[index]))?;
        match args[index].as_str() {
            "--port-a" => port_a = Some(value.clone()),
            "--port-b" => port_b = Some(value.clone()),
            "--method" => {
                method = RetryMethod::from_str(value).map_err(|error| error.to_string())?;
            }
            "--output" => output = Some(PathBuf::from(value)),
            option => return Err(format!("unknown option: {option}")),
        }
        index += 2;
    }
    Ok(Options {
        port_a: port_a.ok_or_else(|| "--port-a is required".to_owned())?,
        port_b: port_b.ok_or_else(|| "--port-b is required".to_owned())?,
        method,
        output: output.ok_or_else(|| "--output is required".to_owned())?,
    })
}

fn retry_config(method: RetryMethod) -> RetryConfig {
    RetryConfig {
        method,
        ..RetryConfig::default()
    }
}

fn send_collected(modem: &mut Modem, frames: Vec<Vec<u8>>) -> Result<(), Box<dyn Error>> {
    for frame in frames {
        modem.transmit_now(&frame)?;
    }
    Ok(())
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
    let mut outgoing = Vec::new();
    sender.send(receiver_id, b"rust-normal".to_vec(), 0, &mut |_, bytes| {
        outgoing.push(bytes.to_vec());
        true
    })?;
    let expected_data = outgoing
        .first()
        .ok_or("normal data was not emitted")?
        .clone();
    send_collected(sender_modem, outgoing)?;
    let received = receiver_modem.received_frame_exact(&expected_data, Duration::from_secs(2))?;
    let mut acknowledgements = Vec::new();
    let mut deliveries = 0;
    receiver.receive(
        &received.bytes,
        0,
        &mut |_, bytes| {
            acknowledgements.push(bytes.to_vec());
            true
        },
        &mut |_, _, _| deliveries += 1,
    )?;
    let expected_ack = acknowledgements
        .first()
        .ok_or("normal ACK was not emitted")?
        .clone();
    send_collected(receiver_modem, acknowledgements)?;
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
    let mut outgoing = Vec::new();
    sender.send(2, b"rust-lost-ack".to_vec(), 0, &mut |_, bytes| {
        outgoing.push(bytes.to_vec());
        true
    })?;
    let expected_data = outgoing
        .first()
        .ok_or("lost-ACK data was not emitted")?
        .clone();
    send_collected(a, outgoing)?;
    let first = b.received_frame_exact(&expected_data, Duration::from_secs(2))?;
    receiver.receive(&first.bytes, 0, &mut |_, _| true, &mut |_, _, _| {})?;

    sleep(Duration::from_micros(retry.ack_timeout_us));
    let mut retry_frames = Vec::new();
    sender.poll(retry.ack_timeout_us, &mut |_, bytes| {
        retry_frames.push(bytes.to_vec());
        true
    });
    let expected_retry = retry_frames
        .first()
        .ok_or("lost-ACK retry was not emitted")?
        .clone();
    send_collected(a, retry_frames)?;
    let duplicate = b.received_frame_exact(&expected_retry, Duration::from_secs(2))?;
    let mut acknowledgements = Vec::new();
    let mut duplicate_deliveries = 0;
    receiver.receive(
        &duplicate.bytes,
        retry.ack_timeout_us,
        &mut |_, bytes| {
            acknowledgements.push(bytes.to_vec());
            true
        },
        &mut |_, _, _| duplicate_deliveries += 1,
    )?;
    let expected_ack = acknowledgements
        .first()
        .ok_or("lost-ACK recovery ACK was not emitted")?
        .clone();
    send_collected(b, acknowledgements)?;
    let ack = a.received_frame_exact(&expected_ack, Duration::from_secs(2))?;
    sender.receive(
        &ack.bytes,
        retry.ack_timeout_us,
        &mut |_, _| true,
        &mut |_, _, _| {},
    )?;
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
    let mut outgoing = Vec::new();
    sender.send(2, b"rust-partition".to_vec(), 0, &mut |_, bytes| {
        outgoing.push(bytes.to_vec());
        true
    })?;
    send_collected(a, outgoing)?;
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
        let mut frames = Vec::new();
        sender.poll(now_us, &mut |_, bytes| {
            frames.push(bytes.to_vec());
            true
        });
        let expected = frames.first().cloned();
        send_collected(a, frames)?;
        if healed {
            if let Some(expected) = expected {
                match b.received_frame_exact(&expected, Duration::from_millis(200)) {
                    Ok(received) => {
                        let mut acknowledgements = Vec::new();
                        receiver.receive(
                            &received.bytes,
                            now_us,
                            &mut |_, bytes| {
                                acknowledgements.push(bytes.to_vec());
                                true
                            },
                            &mut |_, _, _| {},
                        )?;
                        let expected_ack = acknowledgements
                            .first()
                            .ok_or("partition recovery ACK was not emitted")?
                            .clone();
                        send_collected(b, acknowledgements)?;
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

fn run() -> Result<(), Box<dyn Error>> {
    let options = parse_options()?;
    let mut a = Modem::open(&options.port_a, 115_200)?;
    let mut b = Modem::open(&options.port_b, 115_200)?;
    sleep(Duration::from_millis(300));
    a.ping()?;
    b.ping()?;
    a.configure(RadioConfig::default())?;
    b.configure(RadioConfig::default())?;

    let result = run_bench(&mut a, &mut b, options.method);
    let cleanup_a = a.set_receive(false);
    let cleanup_b = b.set_receive(false);
    let result = result?;
    cleanup_a?;
    cleanup_b?;

    let artifact = format!(
        concat!(
            "{{\n  \"verdict\": \"VERIFIED\",\n  \"method\": \"{}\",\n",
            "  \"modem_contract\": {{\"rejection_ms\": {}, \"configuration_rollback\": {}, \"phantom_receive_absent\": {}, \"cad_receive_recovered\": {}}},\n",
            "  \"timestamped_tx\": {{\"deadline_us\": {}, \"called_us\": {}, \"error_us\": {}, \"setup_us\": {}, \"radio_tx_us\": {}, \"cleanup_us\": {}}},\n",
            "  \"normal_bidirectional\": true,\n",
            "  \"lost_ack\": {{\"retries\": {}, \"duplicates\": {}, \"deliveries\": 1}},\n",
            "  \"partition\": {{\"attempts\": {}, \"retries\": {}, \"custody_holds\": {}, \"deliveries\": 1}}\n}}\n"
        ),
        options.method.as_str(),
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
    );
    if let Some(parent) = options.output.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&options.output, &artifact)?;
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
