#include "frame.h"

#include <limits>
#include <stdexcept>

namespace gliff {
namespace {

std::uint32_t readLittleEndian(const std::uint8_t* bytes) {
  return static_cast<std::uint32_t>(bytes[0]) |
         (static_cast<std::uint32_t>(bytes[1]) << 8U) |
         (static_cast<std::uint32_t>(bytes[2]) << 16U) |
         (static_cast<std::uint32_t>(bytes[3]) << 24U);
}

void writeLittleEndian(std::uint32_t value, std::uint8_t* bytes) {
  bytes[0] = static_cast<std::uint8_t>(value & 0xffU);
  bytes[1] = static_cast<std::uint8_t>((value >> 8U) & 0xffU);
  bytes[2] = static_cast<std::uint8_t>((value >> 16U) & 0xffU);
  bytes[3] = static_cast<std::uint8_t>((value >> 24U) & 0xffU);
}

void validateHeader(FrameHeader header) {
  if (header.bodyLength > kMaxFrameBody) {
    throw std::length_error("CBOR frame body exceeds the protocol limit");
  }
  if (header.payloadLength > kMaxFramePayload) {
    throw std::length_error("frame payload exceeds the protocol limit");
  }
}

}  // namespace

std::array<std::uint8_t, kFrameHeaderLength> encodeFrameHeader(FrameHeader header) {
  validateHeader(header);
  std::array<std::uint8_t, kFrameHeaderLength> bytes{};
  writeLittleEndian(header.bodyLength, bytes.data());
  writeLittleEndian(header.payloadLength, bytes.data() + 4);
  return bytes;
}

FrameHeader decodeFrameHeader(const std::array<std::uint8_t, kFrameHeaderLength>& bytes) {
  FrameHeader header{readLittleEndian(bytes.data()), readLittleEndian(bytes.data() + 4)};
  validateHeader(header);
  return header;
}

void validatePayloadLengths(std::span<const std::size_t> lengths) {
  std::uint64_t total = 0;
  for (const auto length : lengths) {
    if (length > kMaxPayload) {
      throw std::length_error("individual payload exceeds the protocol limit");
    }
    total += length;
    if (total > kMaxFramePayload || total > std::numeric_limits<std::uint32_t>::max()) {
      throw std::length_error("aggregate payload exceeds the protocol limit");
    }
  }
}

}  // namespace gliff
