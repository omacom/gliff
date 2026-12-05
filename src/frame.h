#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <span>

namespace gliff {

inline constexpr std::size_t kFrameHeaderLength = 8;
inline constexpr std::uint32_t kMaxFrameBody = 1U << 20;
inline constexpr std::uint32_t kMaxPayload = 64U * 1024U * 1024U;
inline constexpr std::uint32_t kMaxFramePayload = 2U * kMaxPayload;

struct FrameHeader {
  std::uint32_t bodyLength = 0;
  std::uint32_t payloadLength = 0;
};

// The wire header is two little-endian u32 lengths: CBOR body, then raw payload.
[[nodiscard]] std::array<std::uint8_t, kFrameHeaderLength> encodeFrameHeader(
    FrameHeader header);
[[nodiscard]] FrameHeader decodeFrameHeader(
    const std::array<std::uint8_t, kFrameHeaderLength>& bytes);

// Validate the per-payload and aggregate limits before writing a frame.
void validatePayloadLengths(std::span<const std::size_t> lengths);

}  // namespace gliff
