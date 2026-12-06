#pragma once

#include "chroma.h"

#include <cstddef>
#include <cstdint>
#include <span>
#include <vector>

namespace gliff {

// CPU reference conversions use BT.709 limited-range coefficients.
[[nodiscard]] Yuv444 bgraToYuv444(std::span<const std::uint8_t> bgra,
                                 std::size_t stride, std::size_t width,
                                 std::size_t height);
[[nodiscard]] std::vector<std::uint8_t> yuv444ToBgra(const Yuv444& source);
[[nodiscard]] std::vector<std::uint8_t> downscaleBgra(
    std::span<const std::uint8_t> source, std::size_t sourceWidth,
    std::size_t sourceHeight, std::size_t destinationWidth,
    std::size_t destinationHeight);
[[nodiscard]] double psnr(std::span<const std::uint8_t> first,
                          std::span<const std::uint8_t> second);

}  // namespace gliff
