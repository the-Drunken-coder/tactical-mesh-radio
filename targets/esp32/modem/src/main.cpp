#include <Arduino.h>
#include <RadioLib.h>
#include <SPI.h>

#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstring>

#include "monotonic_clock.h"

namespace {

constexpr int kNss = 8;
constexpr int kSck = 9;
constexpr int kMosi = 10;
constexpr int kMiso = 11;
constexpr int kReset = 12;
constexpr int kBusy = 13;
constexpr int kDio1 = 14;
constexpr int kVext = 36;
constexpr float kTcxoVoltage = 1.8F;
constexpr std::uint8_t kSyncWord = 0x12;
constexpr std::size_t kMaxRfBytes = 255;
constexpr std::size_t kMaxBodyBytes = 512;
constexpr std::size_t kMaxRawBytes = 4 + kMaxBodyBytes + 2;
constexpr std::uint64_t kMinimumTxLeadUs = 20'000;
constexpr std::uint64_t kScheduledTxGuardUs = 60'000;
constexpr int kProtocolError = -2;
constexpr int kRadioNotReady = -3;
constexpr int kScheduledBusy = -4;

constexpr std::uint8_t kVersion = 1;
constexpr std::uint8_t kEnd = 0xc0;
constexpr std::uint8_t kEscape = 0xdb;
constexpr std::uint8_t kEscapedEnd = 0xdc;
constexpr std::uint8_t kEscapedEscape = 0xdd;

enum Kind : std::uint8_t {
  kPing = 0x01, kGetInfo = 0x02, kGetClock = 0x03,
  kConfigure = 0x04, kSetReceive = 0x05, kTransmitNow = 0x06,
  kTransmitAt = 0x07, kCancelTransmit = 0x08, kCad = 0x09,
  kPong = 0x81, kInfo = 0x82, kClockReport = 0x83,
  kConfigureResult = 0x84, kReceiveState = 0x85,
  kTransmitResult = 0x86, kReceivedFrame = 0x87, kCadResult = 0x88,
  kTransmitQueued = 0x89, kCancelResult = 0x8a, kError = 0xff,
};

SPIClass radio_spi(FSPI);
SX1262 radio = new Module(kNss, kDio1, kReset, kBusy, radio_spi);
volatile bool received_flag = false;
bool radio_ready = false;
bool receive_enabled = false;
MonotonicMicros monotonic_clock;

struct RadioConfiguration {
  std::uint32_t frequency_hz;
  std::uint32_t bandwidth_hz;
  std::uint8_t spreading_factor;
  std::uint8_t coding_rate;
  std::int8_t power_dbm;
  std::uint16_t preamble_symbols;
};

RadioConfiguration active_config{915'800'000, 500'000, 7, 5, -9, 8};

std::uint8_t input[kMaxRawBytes]{};
std::size_t input_size = 0;
bool input_escaped = false;

bool tx_pending = false;
std::uint16_t tx_request = 0;
std::uint64_t tx_deadline_us = 0;
std::size_t tx_size = 0;
std::uint8_t tx_data[kMaxRfBytes]{};

void IRAM_ATTR on_receive() { received_flag = true; }

std::uint64_t clock_us() {
  return monotonic_clock.update(micros());
}

std::uint16_t update_crc16(std::uint16_t crc, const std::uint8_t* data,
                           std::size_t size) {
  for (std::size_t i = 0; i < size; ++i) {
    crc ^= static_cast<std::uint16_t>(data[i]) << 8U;
    for (int bit = 0; bit < 8; ++bit)
      crc = (crc & 0x8000U) ? static_cast<std::uint16_t>((crc << 1U) ^ 0x1021U)
                            : static_cast<std::uint16_t>(crc << 1U);
  }
  return crc;
}

std::uint16_t crc16(const std::uint8_t* data, std::size_t size) {
  return update_crc16(0xffff, data, size);
}

void write_escaped(std::uint8_t byte) {
  if (byte == kEnd) { Serial.write(kEscape); Serial.write(kEscapedEnd); }
  else if (byte == kEscape) { Serial.write(kEscape); Serial.write(kEscapedEscape); }
  else Serial.write(byte);
}

void send_packet(Kind kind, std::uint16_t request, const std::uint8_t* body,
                 std::size_t body_size) {
  std::uint8_t header[4]{kVersion, static_cast<std::uint8_t>(kind),
                         static_cast<std::uint8_t>(request >> 8U),
                         static_cast<std::uint8_t>(request)};
  std::uint16_t crc = crc16(header, sizeof(header));
  crc = update_crc16(crc, body, body_size);
  Serial.write(kEnd);
  for (std::uint8_t byte : header) write_escaped(byte);
  for (std::size_t i = 0; i < body_size; ++i) write_escaped(body[i]);
  write_escaped(static_cast<std::uint8_t>(crc >> 8U));
  write_escaped(static_cast<std::uint8_t>(crc));
  Serial.write(kEnd);
}

void put16(std::uint8_t* out, std::uint16_t value) {
  out[0] = static_cast<std::uint8_t>(value >> 8U); out[1] = static_cast<std::uint8_t>(value);
}
void put32(std::uint8_t* out, std::uint32_t value) {
  for (int i = 0; i < 4; ++i) out[i] = static_cast<std::uint8_t>(value >> (24 - 8 * i));
}
void put64(std::uint8_t* out, std::uint64_t value) {
  for (int i = 0; i < 8; ++i) out[i] = static_cast<std::uint8_t>(value >> (56 - 8 * i));
}
std::uint16_t get16(const std::uint8_t* in) {
  return static_cast<std::uint16_t>((static_cast<std::uint16_t>(in[0]) << 8U) | in[1]);
}
std::uint32_t get32(const std::uint8_t* in) {
  std::uint32_t value = 0; for (int i = 0; i < 4; ++i) value = (value << 8U) | in[i]; return value;
}
std::uint64_t get64(const std::uint8_t* in) {
  std::uint64_t value = 0; for (int i = 0; i < 8; ++i) value = (value << 8U) | in[i]; return value;
}

void send_status(Kind kind, std::uint16_t request, int state) {
  std::uint8_t body[2]{}; put16(body, static_cast<std::uint16_t>(state));
  send_packet(kind, request, body, sizeof(body));
}

bool valid_configuration(const RadioConfiguration& config) {
  return config.frequency_hz >= 902'000'000 && config.frequency_hz <= 928'000'000 &&
         config.power_dbm <= 2;
}

int apply_configuration(const RadioConfiguration& config) {
  int state = radio.begin(static_cast<float>(config.frequency_hz) / 1'000'000.0F,
                          static_cast<float>(config.bandwidth_hz) / 1'000.0F,
                          config.spreading_factor, config.coding_rate, kSyncWord,
                          config.power_dbm, config.preamble_symbols, kTcxoVoltage,
                          false);
  if (state == RADIOLIB_ERR_NONE) state = radio.setCurrentLimit(140.0F);
  if (state == RADIOLIB_ERR_NONE) radio.setPacketReceivedAction(on_receive);
  return state;
}

int configure_radio(const RadioConfiguration& candidate) {
  if (!valid_configuration(candidate))
    return RADIOLIB_ERR_INVALID_FREQUENCY;
  const RadioConfiguration previous = active_config;
  const bool previous_ready = radio_ready;
  const bool previous_receive_enabled = receive_enabled;
  receive_enabled = false;
  received_flag = false;
  radio_ready = false;
  int state = apply_configuration(candidate);
  if (state == RADIOLIB_ERR_NONE && previous_receive_enabled)
    state = radio.startReceive();
  if (state == RADIOLIB_ERR_NONE) {
    active_config = candidate;
    radio_ready = true;
    receive_enabled = previous_receive_enabled;
    return state;
  }
  if (previous_ready) {
    int restore_state = apply_configuration(previous);
    if (restore_state == RADIOLIB_ERR_NONE && previous_receive_enabled)
      restore_state = radio.startReceive();
    if (restore_state == RADIOLIB_ERR_NONE) {
      active_config = previous;
      radio_ready = true;
      receive_enabled = previous_receive_enabled;
    }
  }
  return state;
}

void set_receive(bool enabled, std::uint16_t request) {
  const int state = radio_ready
                        ? (enabled ? radio.startReceive() : radio.standby())
                        : kRadioNotReady;
  receive_enabled = enabled && state == RADIOLIB_ERR_NONE;
  received_flag = false;
  std::uint8_t body[3]{}; put16(body, static_cast<std::uint16_t>(state));
  body[2] = receive_enabled ? 1 : 0;
  send_packet(kReceiveState, request, body, sizeof(body));
}

void transmit(std::uint16_t request, std::uint64_t deadline,
              const std::uint8_t* data, std::size_t size) {
  received_flag = false;
  const std::uint64_t called = clock_us();
  int state = radio.startTransmit(data, size);
  const std::uint64_t armed = clock_us();
  std::uint64_t tx_done = armed;
  if (state == RADIOLIB_ERR_NONE) {
    while (digitalRead(kDio1) == LOW && clock_us() - armed < 10'000'000) yield();
    tx_done = clock_us();
    state = digitalRead(kDio1) == LOW ? RADIOLIB_ERR_TX_TIMEOUT : radio.finishTransmit();
  }
  const std::uint64_t finished = clock_us();
  received_flag = false;
  if (receive_enabled && radio.startReceive() != RADIOLIB_ERR_NONE) receive_enabled = false;
  std::uint8_t body[44]{}; put64(body, deadline); put64(body + 8, called);
  put64(body + 16, armed); put64(body + 24, tx_done); put64(body + 32, finished);
  put16(body + 40, static_cast<std::uint16_t>(state));
  put16(body + 42, static_cast<std::uint16_t>(size));
  send_packet(kTransmitResult, request, body, sizeof(body));
}

void handle_received() {
  received_flag = false;
  const std::size_t size = radio.getPacketLength();
  std::uint8_t data[kMaxRfBytes]{};
  const int state = size <= kMaxRfBytes ? radio.readData(data, size) : RADIOLIB_ERR_PACKET_TOO_LONG;
  if (state == RADIOLIB_ERR_NONE) {
    std::uint8_t body[22 + kMaxRfBytes]{}; put64(body, clock_us());
    put16(body + 8, static_cast<std::uint16_t>(std::lround(radio.getRSSI() * 100.0F)));
    put16(body + 10, static_cast<std::uint16_t>(std::lround(radio.getSNR() * 100.0F)));
    put32(body + 12, static_cast<std::uint32_t>(std::lround(radio.getFrequencyError())));
    put16(body + 16, static_cast<std::uint16_t>(size));
    std::memcpy(body + 18, data, size); send_packet(kReceivedFrame, 0, body, 18 + size);
  }
  if (receive_enabled && radio.startReceive() != RADIOLIB_ERR_NONE) receive_enabled = false;
}

void send_info(std::uint16_t request) {
  std::uint8_t body[21]{}; put16(body, 1); put32(body + 2, 0x1f); put16(body + 6, kMaxRfBytes);
  put32(body + 8, active_config.frequency_hz); put32(body + 12, active_config.bandwidth_hz);
  body[16] = active_config.spreading_factor; body[17] = active_config.coding_rate;
  body[18] = static_cast<std::uint8_t>(active_config.power_dbm);
  put16(body + 19, active_config.preamble_symbols); send_packet(kInfo, request, body, sizeof(body));
}

void handle_packet(const std::uint8_t* raw, std::size_t size) {
  if (size < 6 || raw[0] != kVersion || crc16(raw, size - 2) != get16(raw + size - 2)) {
    send_status(kError, 0, -1); return;
  }
  const Kind kind = static_cast<Kind>(raw[1]); const std::uint16_t request = get16(raw + 2);
  const std::uint8_t* body = raw + 4; const std::size_t body_size = size - 6;
  const bool allowed_while_scheduled = kind == kPing || kind == kGetInfo ||
                                       kind == kGetClock || kind == kCancelTransmit;
  if (tx_pending && !allowed_while_scheduled) {
    send_status(kError, request, kScheduledBusy); return;
  }
  if (kind == kPing) { std::uint8_t out[8]{}; put64(out, clock_us()); send_packet(kPong, request, out, 8); }
  else if (kind == kGetInfo) send_info(request);
  else if (kind == kGetClock) { std::uint8_t out[8]{}; put64(out, clock_us()); send_packet(kClockReport, request, out, 8); }
  else if (kind == kSetReceive && body_size == 1) set_receive(body[0] != 0, request);
  else if (kind == kConfigure && body_size == 13) {
    const RadioConfiguration candidate{get32(body), get32(body + 4), body[8], body[9],
                                       static_cast<std::int8_t>(body[10]), get16(body + 11)};
    send_status(kConfigureResult, request, configure_radio(candidate));
  } else if (radio_ready && kind == kTransmitNow && body_size >= 2 && body_size - 2 <= kMaxRfBytes &&
             get16(body) == body_size - 2)
    transmit(request, 0, body + 2, body_size - 2);
  else if (radio_ready && kind == kTransmitAt && body_size >= 10 && get16(body + 8) == body_size - 10 &&
           body_size - 10 <= kMaxRfBytes && !tx_pending && get64(body) >= clock_us() + kMinimumTxLeadUs) {
    tx_deadline_us = get64(body); tx_size = body_size - 10; tx_request = request;
    std::memcpy(tx_data, body + 10, tx_size); tx_pending = true;
    std::uint8_t out[8]{}; put64(out, tx_deadline_us); send_packet(kTransmitQueued, request, out, 8);
  } else if (kind == kCancelTransmit) {
    const int state = tx_pending ? 0 : -1; tx_pending = false; send_status(kCancelResult, request, state);
  } else if (radio_ready && kind == kCad) {
    const std::uint64_t started = clock_us(); int state = radio.scanChannel();
    if (receive_enabled) {
      const int restart_state = radio.startReceive();
      if (restart_state != RADIOLIB_ERR_NONE) { receive_enabled = false; state = restart_state; }
    }
    const std::uint64_t finished = clock_us();
    std::uint8_t out[18]{}; put64(out, started); put64(out + 8, finished); put16(out + 16, static_cast<std::uint16_t>(state));
    send_packet(kCadResult, request, out, sizeof(out));
  } else send_status(kError, request, radio_ready ? kProtocolError : kRadioNotReady);
}

void consume_serial(std::uint8_t byte) {
  if (byte == kEnd) {
    if (input_size != 0) handle_packet(input, input_size);
    input_size = 0; input_escaped = false; return;
  }
  if (input_escaped) {
    input_escaped = false;
    if (byte == kEscapedEnd) byte = kEnd;
    else if (byte == kEscapedEscape) byte = kEscape;
    else { input_size = 0; return; }
  } else if (byte == kEscape) { input_escaped = true; return; }
  if (input_size < sizeof(input)) input[input_size++] = byte; else input_size = 0;
}

}  // namespace

void setup() {
  pinMode(kVext, OUTPUT); digitalWrite(kVext, LOW); Serial.begin(115200); delay(1'200);
  radio_spi.begin(kSck, kMiso, kMosi, kNss); const int state = configure_radio(active_config);
  send_status(kConfigureResult, 0, state);
}

void loop() {
  const std::uint64_t now = clock_us();
  if (tx_pending && now >= tx_deadline_us) {
    tx_pending = false; transmit(tx_request, tx_deadline_us, tx_data, tx_size);
    yield(); return;
  }
  if (tx_pending && tx_deadline_us - now <= kScheduledTxGuardUs) { yield(); return; }
  if (received_flag) { handle_received(); yield(); return; }
  if (Serial.available() > 0) consume_serial(static_cast<std::uint8_t>(Serial.read()));
  yield();
}
