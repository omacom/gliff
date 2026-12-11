#include "chroma.h"

#include <algorithm>
#include <limits>
#include <stdexcept>

namespace gliff {
namespace {

std::size_t checkedSampleCount(std::size_t width, std::size_t height) {
  if (width == 0 || height == 0 || width > std::numeric_limits<std::size_t>::max() / height) {
    throw std::invalid_argument("frame dimensions are empty or too large");
  }
  return width * height;
}

void validateEvenDimensions(std::size_t width, std::size_t height) {
  checkedSampleCount(width, height);
  if ((width % 2) != 0 || (height % 2) != 0) {
    throw std::invalid_argument("4:2:0 frame dimensions must be even");
  }
}

void validate(const Yuv444& frame) {
  const auto samples = checkedSampleCount(frame.width, frame.height);
  if (frame.y.size() != samples || frame.u.size() != samples || frame.v.size() != samples) {
    throw std::invalid_argument("4:4:4 plane size does not match frame dimensions");
  }
}

void validate(const Nv12& frame) {
  validateEvenDimensions(frame.width, frame.height);
  const auto samples = frame.width * frame.height;
  if (frame.y.size() != samples || frame.uv.size() != samples / 2) {
    throw std::invalid_argument("NV12 plane size does not match frame dimensions");
  }
}

}  // namespace

Yuv444::Yuv444(std::size_t frameWidth, std::size_t frameHeight)
    : width(frameWidth),
      height(frameHeight),
      y(checkedSampleCount(frameWidth, frameHeight)),
      u(y.size()),
      v(y.size()) {}

Nv12::Nv12(std::size_t frameWidth, std::size_t frameHeight)
    : width(frameWidth),
      height(frameHeight),
      y(checkedSampleCount(frameWidth, frameHeight)),
      uv(y.size() / 2) {
  validateEvenDimensions(width, height);
}

std::pair<Nv12, Nv12> splitYuv444(const Yuv444& source) {
  validate(source);
  validateEvenDimensions(source.width, source.height);
  const auto width = source.width;
  const auto height = source.height;
  Nv12 main(width, height);
  Nv12 auxiliary(width, height);
  main.y = source.y;

  for (std::size_t by = 0; by < height / 2; ++by) {
    for (std::size_t bx = 0; bx < width / 2; ++bx) {
      const auto sourceIndex = (2 * by) * width + 2 * bx;
      const auto destination = by * width + 2 * bx;
      main.uv[destination] = source.u[sourceIndex];
      main.uv[destination + 1] = source.v[sourceIndex];
    }
  }

  const auto halfHeight = height / 2;
  for (std::size_t y = 0; y < halfHeight; ++y) {
    const auto sourceRow = (2 * y + 1) * width;
    std::copy_n(source.u.begin() + static_cast<std::ptrdiff_t>(sourceRow), width,
                auxiliary.y.begin() + static_cast<std::ptrdiff_t>(y * width));
    std::copy_n(source.v.begin() + static_cast<std::ptrdiff_t>(sourceRow), width,
                auxiliary.y.begin() + static_cast<std::ptrdiff_t>((halfHeight + y) * width));
  }

  for (std::size_t by = 0; by < height / 2; ++by) {
    for (std::size_t bx = 0; bx < width / 2; ++bx) {
      const auto sourceIndex = (2 * by) * width + 2 * bx + 1;
      const auto destination = by * width + 2 * bx;
      auxiliary.uv[destination] = source.u[sourceIndex];
      auxiliary.uv[destination + 1] = source.v[sourceIndex];
    }
  }

  return {std::move(main), std::move(auxiliary)};
}

Yuv444 recombineYuv444(const Nv12& main, const Nv12& auxiliary) {
  validate(main);
  validate(auxiliary);
  if (main.width != auxiliary.width || main.height != auxiliary.height) {
    throw std::invalid_argument("main and auxiliary frame dimensions differ");
  }
  const auto width = main.width;
  const auto height = main.height;
  Yuv444 output(width, height);
  output.y = main.y;
  const auto halfHeight = height / 2;

  for (std::size_t by = 0; by < height / 2; ++by) {
    for (std::size_t bx = 0; bx < width / 2; ++bx) {
      const auto sourceIndex = by * width + 2 * bx;
      const auto evenRow = (2 * by) * width;
      output.u[evenRow + 2 * bx] = main.uv[sourceIndex];
      output.v[evenRow + 2 * bx] = main.uv[sourceIndex + 1];
      output.u[evenRow + 2 * bx + 1] = auxiliary.uv[sourceIndex];
      output.v[evenRow + 2 * bx + 1] = auxiliary.uv[sourceIndex + 1];
    }
  }

  for (std::size_t y = 0; y < halfHeight; ++y) {
    const auto destination = (2 * y + 1) * width;
    const auto uSource = y * width;
    const auto vSource = (halfHeight + y) * width;
    std::copy_n(auxiliary.y.begin() + static_cast<std::ptrdiff_t>(uSource), width,
                output.u.begin() + static_cast<std::ptrdiff_t>(destination));
    std::copy_n(auxiliary.y.begin() + static_cast<std::ptrdiff_t>(vSource), width,
                output.v.begin() + static_cast<std::ptrdiff_t>(destination));
  }

  return output;
}

Yuv444 nv12ToYuv444(const Nv12& source) {
  validate(source);
  const auto width = source.width;
  const auto height = source.height;
  Yuv444 output(width, height);
  output.y = source.y;
  for (std::size_t by = 0; by < height / 2; ++by) {
    for (std::size_t bx = 0; bx < width / 2; ++bx) {
      const auto sourceIndex = by * width + 2 * bx;
      const auto u = source.uv[sourceIndex];
      const auto v = source.uv[sourceIndex + 1];
      for (std::size_t dy = 0; dy < 2; ++dy) {
        for (std::size_t dx = 0; dx < 2; ++dx) {
          const auto destination = (2 * by + dy) * width + 2 * bx + dx;
          output.u[destination] = u;
          output.v[destination] = v;
        }
      }
    }
  }
  return output;
}

Nv12 yuv444ToNv12(const Yuv444& source) { return splitYuv444(source).first; }

}  // namespace gliff
