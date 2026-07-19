use serialport::SerialPort;
use std::collections::VecDeque;
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::io::{Read, Write};
use std::time::{Duration, Instant};
use tmr_modem_protocol::{
    Decoder, Kind, MAX_RF_BYTES, Packet, ProtocolError, put_u16, put_u32, put_u64, read_u16,
    read_u32, read_u64,
};

const MAX_BACKLOG_PACKETS: usize = 256;

#[derive(Debug)]
pub enum ModemError {
    Serial(serialport::Error),
    Io(std::io::Error),
    Protocol(ProtocolError),
    Timeout,
    MalformedResponse,
    Radio(i16),
    PayloadTooLarge { actual: usize, maximum: usize },
    BacklogFull { maximum: usize },
    TransmitFailed(TransmitResult),
}

impl Display for ModemError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for ModemError {}

impl From<serialport::Error> for ModemError {
    fn from(error: serialport::Error) -> Self {
        Self::Serial(error)
    }
}

impl From<std::io::Error> for ModemError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ProtocolError> for ModemError {
    fn from(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RadioConfig {
    pub frequency_hz: u32,
    pub bandwidth_hz: u32,
    pub spreading_factor: u8,
    pub coding_rate: u8,
    pub power_dbm: i8,
    pub preamble_symbols: u16,
}

impl Default for RadioConfig {
    fn default() -> Self {
        Self {
            frequency_hz: 915_800_000,
            bandwidth_hz: 500_000,
            spreading_factor: 7,
            coding_rate: 5,
            power_dbm: -9,
            preamble_symbols: 8,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModemInfo {
    pub firmware_version: u16,
    pub capabilities: u32,
    pub max_rf_bytes: u16,
    pub config: RadioConfig,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceivedFrame {
    pub received_at_us: u64,
    pub rssi_centi_dbm: i16,
    pub snr_centi_db: i16,
    pub frequency_error_hz: i32,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransmitResult {
    pub requested_at_us: u64,
    pub called_at_us: u64,
    pub armed_at_us: u64,
    pub tx_done_at_us: u64,
    pub finished_at_us: u64,
    pub status: i16,
    pub bytes: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CadResult {
    pub started_at_us: u64,
    pub finished_at_us: u64,
    pub status: i16,
}

trait ModemPort: Read + Write {}

impl<T: Read + Write> ModemPort for T {}

pub struct Modem {
    port: Box<dyn ModemPort>,
    decoder: Decoder,
    backlog: VecDeque<Packet>,
    next_request: u16,
}

impl Modem {
    pub fn open(path: &str, baud: u32) -> Result<Self, ModemError> {
        let mut port = serialport::new(path, baud)
            .timeout(Duration::from_millis(50))
            .open()?;
        port.write_data_terminal_ready(false)?;
        port.write_request_to_send(false)?;
        Ok(Self::from_port(port))
    }

    fn from_port(port: Box<dyn SerialPort>) -> Self {
        Self {
            port: Box::new(port),
            decoder: Decoder::default(),
            backlog: VecDeque::new(),
            next_request: 1,
        }
    }

    #[cfg(test)]
    fn from_test_port(port: impl ModemPort + 'static) -> Self {
        Self {
            port: Box::new(port),
            decoder: Decoder::default(),
            backlog: VecDeque::new(),
            next_request: 1,
        }
    }

    fn allocate_request(&mut self) -> u16 {
        let request = self.next_request;
        self.next_request = self.next_request.wrapping_add(1).max(1);
        request
    }

    fn send(&mut self, kind: Kind, body: Vec<u8>) -> Result<u16, ModemError> {
        let request_id = self.allocate_request();
        let bytes = Packet {
            kind,
            request_id,
            body,
        }
        .encode()?;
        self.port.write_all(&bytes)?;
        self.port.flush()?;
        Ok(request_id)
    }

    fn wait_for<F>(&mut self, timeout: Duration, predicate: F) -> Result<Packet, ModemError>
    where
        F: Fn(&Packet) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(position) = self.backlog.iter().position(&predicate) {
                return self
                    .backlog
                    .remove(position)
                    .ok_or(ModemError::MalformedResponse);
            }
            if Instant::now() >= deadline {
                return Err(ModemError::Timeout);
            }
            let mut bytes = [0_u8; 256];
            match self.port.read(&mut bytes) {
                Ok(size) => {
                    for byte in &bytes[..size] {
                        if let Some(result) = self.decoder.push(*byte) {
                            let Ok(packet) = result else {
                                continue;
                            };
                            if predicate(&packet) {
                                return Ok(packet);
                            }
                            if self.backlog.len() >= MAX_BACKLOG_PACKETS {
                                return Err(ModemError::BacklogFull {
                                    maximum: MAX_BACKLOG_PACKETS,
                                });
                            }
                            self.backlog.push_back(packet);
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                Err(error) => return Err(ModemError::Io(error)),
            }
        }
    }

    fn wait_for_request(
        &mut self,
        request_id: u16,
        response: Kind,
        timeout: Duration,
    ) -> Result<Packet, ModemError> {
        let packet = self.wait_for(timeout, |packet| {
            packet.request_id == request_id
                && (packet.kind == response || packet.kind == Kind::Error)
        })?;
        if packet.kind == Kind::Error {
            return Err(ModemError::Radio(parse_status(&packet.body)?));
        }
        Ok(packet)
    }

    fn request(
        &mut self,
        kind: Kind,
        body: Vec<u8>,
        response: Kind,
        timeout: Duration,
    ) -> Result<Packet, ModemError> {
        let request_id = self.send(kind, body)?;
        self.wait_for_request(request_id, response, timeout)
    }

    pub fn ping(&mut self) -> Result<u64, ModemError> {
        let packet = self.request(Kind::Ping, Vec::new(), Kind::Pong, Duration::from_secs(2))?;
        read_u64(&packet.body, 0).ok_or(ModemError::MalformedResponse)
    }

    pub fn clock_us(&mut self) -> Result<u64, ModemError> {
        let packet = self.request(
            Kind::GetClock,
            Vec::new(),
            Kind::ClockReport,
            Duration::from_secs(2),
        )?;
        read_u64(&packet.body, 0).ok_or(ModemError::MalformedResponse)
    }

    pub fn get_info(&mut self) -> Result<ModemInfo, ModemError> {
        let packet = self.request(
            Kind::GetInfo,
            Vec::new(),
            Kind::Info,
            Duration::from_secs(2),
        )?;
        parse_info(&packet.body)
    }

    pub fn configure(&mut self, config: RadioConfig) -> Result<(), ModemError> {
        let packet = self.request(
            Kind::Configure,
            encode_config(config),
            Kind::ConfigureResult,
            Duration::from_secs(3),
        )?;
        require_ok(&packet.body)
    }

    pub fn set_receive(&mut self, enabled: bool) -> Result<(), ModemError> {
        let packet = self.request(
            Kind::SetReceive,
            vec![u8::from(enabled)],
            Kind::ReceiveState,
            Duration::from_secs(2),
        )?;
        require_ok(&packet.body)
    }

    pub fn transmit_now(&mut self, bytes: &[u8]) -> Result<TransmitResult, ModemError> {
        validate_payload(bytes)?;
        let mut body = Vec::with_capacity(bytes.len() + 2);
        put_u16(
            &mut body,
            u16::try_from(bytes.len()).map_err(|_| ModemError::PayloadTooLarge {
                actual: bytes.len(),
                maximum: MAX_RF_BYTES,
            })?,
        );
        body.extend_from_slice(bytes);
        let packet = self.request(
            Kind::TransmitNow,
            body,
            Kind::TransmitResult,
            Duration::from_secs(12),
        )?;
        checked_transmit_result(&packet.body)
    }

    pub fn queue_transmit_at(&mut self, at_us: u64, bytes: &[u8]) -> Result<u16, ModemError> {
        validate_payload(bytes)?;
        let mut body = Vec::with_capacity(bytes.len() + 10);
        put_u64(&mut body, at_us);
        put_u16(
            &mut body,
            u16::try_from(bytes.len()).map_err(|_| ModemError::PayloadTooLarge {
                actual: bytes.len(),
                maximum: MAX_RF_BYTES,
            })?,
        );
        body.extend_from_slice(bytes);
        let request_id = self.send(Kind::TransmitAt, body)?;
        self.wait_for_request(request_id, Kind::TransmitQueued, Duration::from_secs(2))?;
        Ok(request_id)
    }

    pub fn wait_transmit_result(
        &mut self,
        request_id: u16,
        timeout: Duration,
    ) -> Result<TransmitResult, ModemError> {
        let packet = self.wait_for_request(request_id, Kind::TransmitResult, timeout)?;
        checked_transmit_result(&packet.body)
    }

    pub fn cancel_transmit(&mut self) -> Result<bool, ModemError> {
        let packet = self.request(
            Kind::CancelTransmit,
            Vec::new(),
            Kind::CancelResult,
            Duration::from_secs(2),
        )?;
        match parse_status(&packet.body)? {
            0 => Ok(true),
            -1 => Ok(false),
            state => Err(ModemError::Radio(state)),
        }
    }

    pub fn cad(&mut self) -> Result<CadResult, ModemError> {
        let packet = self.request(
            Kind::Cad,
            Vec::new(),
            Kind::CadResult,
            Duration::from_secs(3),
        )?;
        parse_cad_result(&packet.body)
    }

    pub fn received_frame(&mut self, timeout: Duration) -> Result<ReceivedFrame, ModemError> {
        let packet = self.wait_for(timeout, |packet| packet.kind == Kind::ReceivedFrame)?;
        parse_received_frame(&packet.body)
    }

    pub fn received_frame_exact(
        &mut self,
        expected: &[u8],
        timeout: Duration,
    ) -> Result<ReceivedFrame, ModemError> {
        let packet = self.wait_for(timeout, |packet| {
            packet.kind == Kind::ReceivedFrame
                && packet.body.len() >= 18
                && packet.body.get(18..) == Some(expected)
        })?;
        parse_received_frame(&packet.body)
    }
}

fn validate_payload(bytes: &[u8]) -> Result<(), ModemError> {
    if bytes.len() > MAX_RF_BYTES {
        return Err(ModemError::PayloadTooLarge {
            actual: bytes.len(),
            maximum: MAX_RF_BYTES,
        });
    }
    Ok(())
}

fn encode_config(config: RadioConfig) -> Vec<u8> {
    let mut body = Vec::with_capacity(13);
    put_u32(&mut body, config.frequency_hz);
    put_u32(&mut body, config.bandwidth_hz);
    body.extend_from_slice(&[
        config.spreading_factor,
        config.coding_rate,
        config.power_dbm.cast_unsigned(),
    ]);
    put_u16(&mut body, config.preamble_symbols);
    body
}

fn parse_config(body: &[u8], offset: usize) -> Result<RadioConfig, ModemError> {
    Ok(RadioConfig {
        frequency_hz: read_u32(body, offset).ok_or(ModemError::MalformedResponse)?,
        bandwidth_hz: read_u32(body, offset + 4).ok_or(ModemError::MalformedResponse)?,
        spreading_factor: *body.get(offset + 8).ok_or(ModemError::MalformedResponse)?,
        coding_rate: *body.get(offset + 9).ok_or(ModemError::MalformedResponse)?,
        power_dbm: body
            .get(offset + 10)
            .copied()
            .ok_or(ModemError::MalformedResponse)?
            .cast_signed(),
        preamble_symbols: read_u16(body, offset + 11).ok_or(ModemError::MalformedResponse)?,
    })
}

fn parse_info(body: &[u8]) -> Result<ModemInfo, ModemError> {
    if body.len() != 21 {
        return Err(ModemError::MalformedResponse);
    }
    Ok(ModemInfo {
        firmware_version: read_u16(body, 0).ok_or(ModemError::MalformedResponse)?,
        capabilities: read_u32(body, 2).ok_or(ModemError::MalformedResponse)?,
        max_rf_bytes: read_u16(body, 6).ok_or(ModemError::MalformedResponse)?,
        config: parse_config(body, 8)?,
    })
}

fn parse_received_frame(body: &[u8]) -> Result<ReceivedFrame, ModemError> {
    if body.len() < 18 {
        return Err(ModemError::MalformedResponse);
    }
    let length = usize::from(read_u16(body, 16).ok_or(ModemError::MalformedResponse)?);
    if body.len() != 18 + length {
        return Err(ModemError::MalformedResponse);
    }
    Ok(ReceivedFrame {
        received_at_us: read_u64(body, 0).ok_or(ModemError::MalformedResponse)?,
        rssi_centi_dbm: read_u16(body, 8)
            .ok_or(ModemError::MalformedResponse)?
            .cast_signed(),
        snr_centi_db: read_u16(body, 10)
            .ok_or(ModemError::MalformedResponse)?
            .cast_signed(),
        frequency_error_hz: read_u32(body, 12)
            .ok_or(ModemError::MalformedResponse)?
            .cast_signed(),
        bytes: body[18..].to_vec(),
    })
}

fn parse_status(body: &[u8]) -> Result<i16, ModemError> {
    if body.len() < 2 {
        return Err(ModemError::MalformedResponse);
    }
    Ok(read_u16(body, 0)
        .ok_or(ModemError::MalformedResponse)?
        .cast_signed())
}

fn require_ok(body: &[u8]) -> Result<(), ModemError> {
    let state = parse_status(body)?;
    if state == 0 {
        Ok(())
    } else {
        Err(ModemError::Radio(state))
    }
}

fn parse_transmit_result(body: &[u8]) -> Result<TransmitResult, ModemError> {
    if body.len() != 44 {
        return Err(ModemError::MalformedResponse);
    }
    Ok(TransmitResult {
        requested_at_us: read_u64(body, 0).ok_or(ModemError::MalformedResponse)?,
        called_at_us: read_u64(body, 8).ok_or(ModemError::MalformedResponse)?,
        armed_at_us: read_u64(body, 16).ok_or(ModemError::MalformedResponse)?,
        tx_done_at_us: read_u64(body, 24).ok_or(ModemError::MalformedResponse)?,
        finished_at_us: read_u64(body, 32).ok_or(ModemError::MalformedResponse)?,
        status: parse_status(&body[40..42])?,
        bytes: read_u16(body, 42).ok_or(ModemError::MalformedResponse)?,
    })
}

fn checked_transmit_result(body: &[u8]) -> Result<TransmitResult, ModemError> {
    let result = parse_transmit_result(body)?;
    if result.status == 0 {
        Ok(result)
    } else {
        Err(ModemError::TransmitFailed(result))
    }
}

fn parse_cad_result(body: &[u8]) -> Result<CadResult, ModemError> {
    if body.len() != 18 {
        return Err(ModemError::MalformedResponse);
    }
    Ok(CadResult {
        started_at_us: read_u64(body, 0).ok_or(ModemError::MalformedResponse)?,
        finished_at_us: read_u64(body, 8).ok_or(ModemError::MalformedResponse)?,
        status: parse_status(&body[16..18])?,
    })
}

#[cfg(test)]
mod tests {
    use super::{MAX_BACKLOG_PACKETS, Modem, ModemError, TransmitResult};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::rc::Rc;
    use std::time::Duration;
    use tmr_modem_protocol::{Kind, Packet, put_u16, put_u64};

    struct FakePort {
        input: VecDeque<u8>,
        writes: Rc<RefCell<Vec<u8>>>,
    }

    impl Read for FakePort {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            if self.input.is_empty() {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "empty"));
            }
            let size = output.len().min(self.input.len());
            for byte in &mut output[..size] {
                *byte = self.input.pop_front().expect("available byte");
            }
            Ok(size)
        }
    }

    impl Write for FakePort {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.writes.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn modem(packets: impl IntoIterator<Item = Packet>) -> (Modem, Rc<RefCell<Vec<u8>>>) {
        let mut input = VecDeque::new();
        for packet in packets {
            input.extend(packet.encode().unwrap());
        }
        let writes = Rc::new(RefCell::new(Vec::new()));
        (
            Modem::from_test_port(FakePort {
                input,
                writes: Rc::clone(&writes),
            }),
            writes,
        )
    }

    #[test]
    fn matching_error_returns_immediately() {
        let mut body = Vec::new();
        put_u16(&mut body, (-2_i16).cast_unsigned());
        let (mut modem, _) = modem([Packet {
            kind: Kind::Error,
            request_id: 1,
            body,
        }]);
        assert!(matches!(modem.ping(), Err(ModemError::Radio(-2))));
    }

    #[test]
    fn oversized_payload_is_rejected_without_serial_write() {
        let (mut modem, writes) = modem([]);
        assert!(matches!(
            modem.transmit_now(&vec![0; 256]),
            Err(ModemError::PayloadTooLarge {
                actual: 256,
                maximum: 255
            })
        ));
        assert!(writes.borrow().is_empty());
    }

    #[test]
    fn backlog_fails_explicitly_at_its_bound() {
        let packets = (0..=MAX_BACKLOG_PACKETS).map(|request_id| Packet {
            kind: Kind::Pong,
            request_id: u16::try_from(request_id).unwrap(),
            body: vec![0; 8],
        });
        let (mut modem, _) = modem(packets);
        assert!(matches!(
            modem.wait_for(Duration::from_secs(1), |_| false),
            Err(ModemError::BacklogFull {
                maximum: MAX_BACKLOG_PACKETS
            })
        ));
    }

    #[test]
    fn failed_transmit_preserves_all_timing() {
        let mut body = Vec::new();
        for value in 1..=5 {
            put_u64(&mut body, value);
        }
        put_u16(&mut body, (-5_i16).cast_unsigned());
        put_u16(&mut body, 3);
        let (mut modem, _) = modem([Packet {
            kind: Kind::TransmitResult,
            request_id: 1,
            body,
        }]);
        assert!(matches!(
            modem.transmit_now(&[1, 2, 3]),
            Err(ModemError::TransmitFailed(TransmitResult {
                requested_at_us: 1,
                called_at_us: 2,
                armed_at_us: 3,
                tx_done_at_us: 4,
                finished_at_us: 5,
                status: -5,
                bytes: 3,
            }))
        ));
    }

    #[test]
    fn unrelated_packet_remains_correlated_in_backlog() {
        let (mut modem, _) = modem([
            Packet {
                kind: Kind::Pong,
                request_id: 99,
                body: 99_u64.to_be_bytes().to_vec(),
            },
            Packet {
                kind: Kind::Pong,
                request_id: 1,
                body: 1_u64.to_be_bytes().to_vec(),
            },
        ]);
        assert_eq!(modem.ping().unwrap(), 1);
        assert_eq!(modem.backlog.len(), 1);
        assert_eq!(modem.backlog[0].request_id, 99);
    }

    #[test]
    fn cancel_transmit_distinguishes_canceled_and_idle() {
        let mut canceled_body = Vec::new();
        put_u16(&mut canceled_body, 0);
        let mut idle_body = Vec::new();
        put_u16(&mut idle_body, (-1_i16).cast_unsigned());
        let (mut pending, _) = modem([Packet {
            kind: Kind::CancelResult,
            request_id: 1,
            body: canceled_body,
        }]);
        let (mut idle, _) = modem([Packet {
            kind: Kind::CancelResult,
            request_id: 1,
            body: idle_body,
        }]);
        assert!(matches!(pending.cancel_transmit(), Ok(true)));
        assert!(matches!(idle.cancel_transmit(), Ok(false)));
    }
}
