use serialport::SerialPort;
use std::collections::VecDeque;
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::io::{Read, Write};
use std::time::{Duration, Instant};
use tmr_modem_protocol::{
    Decoder, Kind, Packet, ProtocolError, put_u16, put_u32, put_u64, read_u16, read_u32, read_u64,
};

#[derive(Debug)]
pub enum ModemError {
    Serial(serialport::Error),
    Io(std::io::Error),
    Protocol(ProtocolError),
    Timeout,
    MalformedResponse,
    Radio(i16),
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
    pub bytes: u16,
}

pub struct Modem {
    port: Box<dyn SerialPort>,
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
        Ok(Self {
            port,
            decoder: Decoder::default(),
            backlog: VecDeque::new(),
            next_request: 1,
        })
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
                            self.backlog.push_back(packet);
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                Err(error) => return Err(ModemError::Io(error)),
            }
        }
    }

    fn request(
        &mut self,
        kind: Kind,
        body: Vec<u8>,
        response: Kind,
        timeout: Duration,
    ) -> Result<Packet, ModemError> {
        let request_id = self.send(kind, body)?;
        self.wait_for(timeout, |packet| {
            packet.kind == response && packet.request_id == request_id
        })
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

    pub fn configure(&mut self, config: RadioConfig) -> Result<(), ModemError> {
        let mut body = Vec::with_capacity(13);
        put_u32(&mut body, config.frequency_hz);
        put_u32(&mut body, config.bandwidth_hz);
        body.extend_from_slice(&[
            config.spreading_factor,
            config.coding_rate,
            config.power_dbm.cast_unsigned(),
        ]);
        put_u16(&mut body, config.preamble_symbols);
        let packet = self.request(
            Kind::Configure,
            body,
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
        let mut body = Vec::with_capacity(bytes.len() + 2);
        put_u16(
            &mut body,
            u16::try_from(bytes.len()).map_err(|_| ModemError::MalformedResponse)?,
        );
        body.extend_from_slice(bytes);
        let packet = self.request(
            Kind::TransmitNow,
            body,
            Kind::TransmitResult,
            Duration::from_secs(12),
        )?;
        parse_transmit_result(&packet.body)
    }

    pub fn queue_transmit_at(&mut self, at_us: u64, bytes: &[u8]) -> Result<u16, ModemError> {
        let mut body = Vec::with_capacity(bytes.len() + 10);
        put_u64(&mut body, at_us);
        put_u16(
            &mut body,
            u16::try_from(bytes.len()).map_err(|_| ModemError::MalformedResponse)?,
        );
        body.extend_from_slice(bytes);
        let request_id = self.send(Kind::TransmitAt, body)?;
        self.wait_for(Duration::from_secs(2), |packet| {
            packet.kind == Kind::TransmitQueued && packet.request_id == request_id
        })?;
        Ok(request_id)
    }

    pub fn wait_transmit_result(
        &mut self,
        request_id: u16,
        timeout: Duration,
    ) -> Result<TransmitResult, ModemError> {
        let packet = self.wait_for(timeout, |packet| {
            packet.kind == Kind::TransmitResult && packet.request_id == request_id
        })?;
        parse_transmit_result(&packet.body)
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

fn require_ok(body: &[u8]) -> Result<(), ModemError> {
    let state = read_u16(body, 0)
        .ok_or(ModemError::MalformedResponse)?
        .cast_signed();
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
    require_ok(&body[40..42])?;
    Ok(TransmitResult {
        requested_at_us: read_u64(body, 0).ok_or(ModemError::MalformedResponse)?,
        called_at_us: read_u64(body, 8).ok_or(ModemError::MalformedResponse)?,
        armed_at_us: read_u64(body, 16).ok_or(ModemError::MalformedResponse)?,
        tx_done_at_us: read_u64(body, 24).ok_or(ModemError::MalformedResponse)?,
        finished_at_us: read_u64(body, 32).ok_or(ModemError::MalformedResponse)?,
        bytes: read_u16(body, 42).ok_or(ModemError::MalformedResponse)?,
    })
}
