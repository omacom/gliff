#pragma once

#include <cstddef>
#include <cstdint>
#include <utility>
#include <vector>

namespace gliff {

// Planar 4:4:4, one byte per sample, tightly packed (stride == width).
struct Yuv444 {
  std::size_t width = 0;
  std::size_t height = 0;
  std::vector<std::uint8_t> y;
  std::vector<std::uint8_t> u;
  std::vector<std::uint8_t> v;

  Yuv444() = default;
  Yuv444(std::size_t width, std::size_t height);
};

// One NV12 frame, tightly packed. The UV plane is interleaved.
struct Nv12 {
  std::size_t width = 0;
  std::size_t height = 0;
  std::vector<std::uint8_t> y;
  std::vector<std::uint8_t> uv;

  Nv12() = default;
  Nv12(std::size_t width, std::size_t height);
};

// The main and auxiliary frames together preserve every 4:4:4 chroma sample.
[[nodiscard]] std::pair<Nv12, Nv12> splitYuv444(const Yuv444& source);
[[nodiscard]] Yuv444 recombineYuv444(const Nv12& main, const Nv12& auxiliary);
[[nodiscard]] Yuv444 nv12ToYuv444(const Nv12& source);
[[nodiscard]] Nv12 yuv444ToNv12(const Yuv444& source);

}  // namespace gliff
