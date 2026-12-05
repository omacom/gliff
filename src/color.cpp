#include "color.h"

#include <algorithm>
#include <cmath>
#include <limits>
#include <stdexcept>

namespace gliff {
namespace {

std::size_t checkedProduct(std::size_t first, std::size_t second) {
  if (first == 0 || second == 0 || first > std::numeric_limits<std::size_t>::max() / second) {
    throw std::invalid_argument("image dimensions are empty or too large");
  }
  return first * second;
}

std::size_t scaledEdge(std::size_t index, std::size_t sourceLength,
                       std::size_t destinationLength) {
  if (index > std::numeric_limits<std::size_t>::max() / sourceLength) {
    throw std::invalid_argument("scaled image edge is too large");
  }
  return index * sourceLength / destinationLength;
}

std::uint8_t channelByte(double value) {
  return static_cast<std::uint8_t>(std::clamp(std::round(value), 0.0, 255.0));
}

void validateBgraSize(std::span<const std::uint8_t> bgra, std::size_t stride,
                      std::size_t width, std::size_t height) {
  if (height == 0) {
    throw std::invalid_argument("image dimensions are empty or too large");
  }
  const auto rowBytes = checkedProduct(width, 4);
  if (stride < rowBytes) {
    throw std::invalid_argument("BGRA stride is shorter than one image row");
  }
  const auto lastRow = checkedProduct(height - 1, stride);
  if (lastRow > std::numeric_limits<std::size_t>::max() - rowBytes ||
      bgra.size() < lastRow + rowBytes) {
    throw std::invalid_argument("BGRA buffer is shorter than its dimensions and stride");
  }
}

}  // namespace

Yuv444 bgraToYuv444(std::span<const std::uint8_t> bgra, std::size_t stride,
                    std::size_t width, std::size_t height) {
  validateBgraSize(bgra, stride, width, height);
  Yuv444 output(width, height);
  for (std::size_t row = 0; row < height; ++row) {
    const auto* line = bgra.data() + row * stride;
    for (std::size_t column = 0; column < width; ++column) {
      const auto pixel = column * 4;
      const double blue = line[pixel];
      const double green = line[pixel + 1];
      const double red = line[pixel + 2];
      const auto index = row * width + column;
      output.y[index] = channelByte(16.0 + 0.1826 * red + 0.6142 * green + 0.0620 * blue);
      output.u[index] = channelByte(128.0 - 0.1006 * red - 0.3386 * green + 0.4392 * blue);
      output.v[index] = channelByte(128.0 + 0.4392 * red - 0.3989 * green - 0.0403 * blue);
    }
  }
  return output;
}

std::vector<std::uint8_t> yuv444ToBgra(const Yuv444& source) {
  const auto samples = checkedProduct(source.width, source.height);
  if (source.y.size() != samples || source.u.size() != samples || source.v.size() != samples) {
    throw std::invalid_argument("4:4:4 plane size does not match frame dimensions");
  }
  const auto rowBytes = checkedProduct(source.width, 4);
  std::vector<std::uint8_t> output(checkedProduct(rowBytes, source.height));
  for (std::size_t row = 0; row < source.height; ++row) {
    auto* line = output.data() + row * rowBytes;
    for (std::size_t column = 0; column < source.width; ++column) {
      const auto index = row * source.width + column;
      const double luma = static_cast<double>(source.y[index]) - 16.0;
      const double cb = static_cast<double>(source.u[index]) - 128.0;
      const double cr = static_cast<double>(source.v[index]) - 128.0;
      const auto pixel = column * 4;
      line[pixel] = channelByte(1.1644 * luma + 2.1124 * cb);
      line[pixel + 1] = channelByte(1.1644 * luma - 0.2132 * cb - 0.5329 * cr);
      line[pixel + 2] = channelByte(1.1644 * luma + 1.7927 * cr);
      line[pixel + 3] = 255;
    }
  }
  return output;
}

std::vector<std::uint8_t> downscaleBgra(std::span<const std::uint8_t> source,
                                        std::size_t sourceWidth,
                                        std::size_t sourceHeight,
                                        std::size_t destinationWidth,
                                        std::size_t destinationHeight) {
  const auto sourceBytes = checkedProduct(checkedProduct(sourceWidth, sourceHeight), 4);
  if (source.size() < sourceBytes) {
    throw std::invalid_argument("BGRA buffer is shorter than its dimensions");
  }
  if (checkedProduct(sourceWidth, sourceHeight) >
      std::numeric_limits<std::uint64_t>::max() / 255U) {
    throw std::invalid_argument("source image is too large to average safely");
  }
  const auto destinationRowBytes = checkedProduct(destinationWidth, 4);
  std::vector<std::uint8_t> output(checkedProduct(destinationRowBytes, destinationHeight));
  for (std::size_t y = 0; y < destinationHeight; ++y) {
    const auto y0 = scaledEdge(y, sourceHeight, destinationHeight);
    const auto y1 = std::max(scaledEdge(y + 1, sourceHeight, destinationHeight), y0 + 1);
    auto* line = output.data() + y * destinationRowBytes;
    for (std::size_t x = 0; x < destinationWidth; ++x) {
      const auto x0 = scaledEdge(x, sourceWidth, destinationWidth);
      const auto x1 = std::max(scaledEdge(x + 1, sourceWidth, destinationWidth), x0 + 1);
      std::uint64_t sums[4] = {0, 0, 0, 0};
      for (std::size_t sy = y0; sy < y1; ++sy) {
        for (std::size_t sx = x0; sx < x1; ++sx) {
          const auto pixel = (sy * sourceWidth + sx) * 4;
          for (std::size_t channel = 0; channel < 4; ++channel) {
            sums[channel] += source[pixel + channel];
          }
        }
      }
      const auto count = static_cast<std::uint64_t>((y1 - y0) * (x1 - x0));
      const auto destinationPixel = x * 4;
      for (std::size_t channel = 0; channel < 4; ++channel) {
        line[destinationPixel + channel] = static_cast<std::uint8_t>((sums[channel] + count / 2) / count);
      }
    }
  }
  return output;
}

double psnr(std::span<const std::uint8_t> first, std::span<const std::uint8_t> second) {
  const auto count = std::min(first.size(), second.size());
  if (count == 0) {
    return 0.0;
  }
  long double squaredError = 0.0;
  for (std::size_t index = 0; index < count; ++index) {
    const auto difference = static_cast<double>(first[index]) - second[index];
    squaredError += difference * difference;
  }
  const auto meanSquaredError = squaredError / count;
  if (meanSquaredError == 0.0) {
    return 99.0;
  }
  return 10.0 * std::log10((255.0 * 255.0) / static_cast<double>(meanSquaredError));
}

}  // namespace gliff
