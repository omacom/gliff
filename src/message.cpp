#include "message.h"

#include "frame.h"

#include <QCborParserError>

#include <algorithm>
#include <limits>
#include <set>
#include <stdexcept>
#include <string>

namespace gliff {
namespace {

quint32 requiredU32(const QCborValue& value, const char* field) {
  if (!value.isInteger()) {
    throw std::invalid_argument(std::string("invalid Gliff ") + field);
  }
  const qint64 number = value.toInteger(-1);
  if (number < 0 || static_cast<quint64>(number) > std::numeric_limits<quint32>::max()) {
    throw std::invalid_argument(std::string("out of range Gliff ") + field);
  }
  return static_cast<quint32>(number);
}

quint64 requiredU64(const QCborValue& value, const char* field) {
  if (!value.isInteger()) {
    throw std::invalid_argument(std::string("invalid Gliff ") + field);
  }
  const qint64 number = value.toInteger(-1);
  if (number < 0) {
    throw std::invalid_argument(std::string("out of range Gliff ") + field);
  }
  return static_cast<quint64>(number);
}

QStringList parseStrings(const QCborValue& value, const char* field) {
  if (!value.isArray()) {
    throw std::invalid_argument(std::string("invalid Gliff ") + field);
  }
  QStringList result;
  for (const auto& entry : value.toArray()) {
    if (!entry.isString()) {
      throw std::invalid_argument(std::string("invalid Gliff ") + field + " entry");
    }
    result.push_back(entry.toString());
  }
  return result;
}

qint64 cborInteger(quint64 value, const char* field) {
  if (value > static_cast<quint64>(std::numeric_limits<qint64>::max())) {
    throw std::out_of_range(std::string("Gliff ") + field + " exceeds CBOR integer range");
  }
  return static_cast<qint64>(value);
}

qint32 requiredI32(const QCborValue& value, const char* field) {
  if (!value.isInteger()) {
    throw std::invalid_argument(std::string("invalid Gliff ") + field);
  }
  const qint64 number = value.toInteger();
  if (number < std::numeric_limits<qint32>::min() ||
      number > std::numeric_limits<qint32>::max()) {
    throw std::invalid_argument(std::string("out of range Gliff ") + field);
  }
  return static_cast<qint32>(number);
}

bool requiredBool(const QCborValue& value, const char* field) {
  if (!value.isBool()) {
    throw std::invalid_argument(std::string("invalid Gliff ") + field);
  }
  return value.toBool();
}

double requiredDouble(const QCborValue& value, const char* field) {
  if (!value.isDouble() || !std::isfinite(value.toDouble())) {
    throw std::invalid_argument(std::string("invalid Gliff ") + field);
  }
  return value.toDouble();
}

bool safeRelativePath(const QString& path) {
  if (path.isEmpty() || path.startsWith(QLatin1Char('/')) || path.contains(QChar::Null)) {
    return false;
  }
  const auto components = path.split(QLatin1Char('/'), Qt::KeepEmptyParts);
  return std::all_of(components.cbegin(), components.cend(), [](const QString& component) {
    return !component.isEmpty() && component != QStringLiteral(".") &&
           component != QStringLiteral("..");
  });
}

QList<ClipboardFile> parseClipboardFiles(const QCborValue& value) {
  constexpr qsizetype maxEntries = 10'000;
  constexpr qsizetype maxPathBytes = 512 * 1024;
  constexpr quint64 maxTotalBytes = 4ULL * 1024 * 1024 * 1024;
  if (!value.isArray()) {
    throw std::invalid_argument("invalid Gliff clipboard file list");
  }
  const auto entries = value.toArray();
  if (entries.size() > maxEntries) {
    throw std::length_error("Gliff clipboard file list exceeds 10,000 entries");
  }
  QList<ClipboardFile> result;
  std::set<QString> paths;
  qsizetype pathBytes = 0;
  quint64 totalBytes = 0;
  for (const auto& entry : entries) {
    if (!entry.isArray()) {
      throw std::invalid_argument("malformed Gliff clipboard file entry");
    }
    const auto fields = entry.toArray();
    if (fields.size() < 3 || !fields.at(0).isString()) {
      throw std::invalid_argument("malformed Gliff clipboard file entry");
    }
    ClipboardFile file;
    file.path = fields.at(0).toString();
    file.size = requiredU64(fields.at(1), "clipboard file size");
    file.directory = requiredBool(fields.at(2), "clipboard directory flag");
    const auto path = file.path.toUtf8();
    pathBytes += path.size();
    if (pathBytes > maxPathBytes) {
      throw std::length_error("Gliff clipboard paths exceed 512 KiB");
    }
    if (!safeRelativePath(file.path) || !paths.insert(file.path).second ||
        (file.directory && file.size != 0)) {
      throw std::invalid_argument("unsafe or duplicate Gliff clipboard path");
    }
    if (file.size > maxTotalBytes - totalBytes) {
      throw std::length_error("Gliff clipboard file data exceeds 4 GiB");
    }
    totalBytes += file.size;
    result.push_back(std::move(file));
  }
  return result;
}

ClipboardItem parseClipboardItem(const QCborValue& value) {
  if (!value.isArray()) {
    throw std::invalid_argument("malformed Gliff clipboard item");
  }
  const auto envelope = value.toArray();
  if (envelope.size() < 2 || !envelope.at(0).isInteger() ||
      !envelope.at(1).isArray()) {
    throw std::invalid_argument("malformed Gliff clipboard item");
  }
  const auto fields = envelope.at(1).toArray();
  const auto type = envelope.at(0).toInteger(-1);
  if (type == 0) {
    if (fields.isEmpty() || !fields.at(0).isString()) {
      throw std::invalid_argument("malformed Gliff clipboard mime item");
    }
    return {ClipboardItem::Type::Mime, fields.at(0).toString(), 0};
  }
  if (type == 1) {
    if (fields.isEmpty()) {
      throw std::invalid_argument("malformed Gliff clipboard file item");
    }
    return {ClipboardItem::Type::File, {}, requiredU32(fields.at(0), "clipboard file index")};
  }
  throw std::invalid_argument("unknown Gliff clipboard item type");
}

}  // namespace

ProtocolMessage makeClientHello(const ClientHello& hello) {
  QCborArray codecs;
  for (const auto codec : hello.caps.codecs) {
    codecs.append(static_cast<qint64>(codec));
  }
  QCborArray chroma;
  for (const auto mode : hello.caps.chroma) {
    chroma.append(static_cast<qint64>(mode));
  }
  QCborArray features;
  for (const auto& feature : hello.caps.features) {
    features.append(feature);
  }
  QCborArray caps;
  caps.append(codecs);
  caps.append(static_cast<qint64>(hello.caps.maxWidth));
  caps.append(static_cast<qint64>(hello.caps.maxHeight));
  caps.append(chroma);
  caps.append(features);
  QCborArray fields;
  fields.append(static_cast<qint64>(hello.version));
  fields.append(hello.keymap);
  fields.append(caps);
  return {static_cast<quint64>(ClientMessageType::Hello), fields};
}

ProtocolMessage makeResizeMessage(quint32 width, quint32 height, float scale) {
  QCborArray fields;
  fields.append(static_cast<qint64>(width));
  fields.append(static_cast<qint64>(height));
  fields.append(static_cast<double>(scale));
  return {static_cast<quint64>(ClientMessageType::Resize), fields};
}

ProtocolMessage makeKeyMessage(quint32 keycode, bool pressed) {
  QCborArray fields;
  fields.append(static_cast<qint64>(keycode));
  fields.append(pressed);
  return {static_cast<quint64>(ClientMessageType::Key), fields};
}

ProtocolMessage makePointerMotionMessage(double x, double y) {
  QCborArray fields;
  fields.append(x);
  fields.append(y);
  return {static_cast<quint64>(ClientMessageType::PointerMotion), fields};
}

ProtocolMessage makePointerButtonMessage(quint32 button, bool pressed) {
  QCborArray fields;
  fields.append(static_cast<qint64>(button));
  fields.append(pressed);
  return {static_cast<quint64>(ClientMessageType::PointerButton), fields};
}

ProtocolMessage makePointerAxisMessage(Axis axis, double value,
                                       std::optional<qint32> discrete,
                                       bool stop) {
  QCborArray fields;
  fields.append(static_cast<qint64>(axis));
  fields.append(value);
  fields.append(discrete ? QCborValue(*discrete) : QCborValue(QCborValue::Null));
  fields.append(stop);
  return {static_cast<quint64>(ClientMessageType::PointerAxis), fields};
}

ProtocolMessage makeFrameAckMessage(quint64 frameId, quint64 decodedAtMs) {
  QCborArray fields;
  fields.append(cborInteger(frameId, "frame id"));
  fields.append(cborInteger(decodedAtMs, "decode timestamp"));
  return {static_cast<quint64>(ClientMessageType::FrameAck), fields};
}

ProtocolMessage makeRequestKeyframeMessage() {
  return {static_cast<quint64>(ClientMessageType::RequestKeyframe), {}};
}

ProtocolMessage makeClientPingMessage(quint64 timestamp) {
  QCborArray fields;
  fields.append(cborInteger(timestamp, "client ping timestamp"));
  return {static_cast<quint64>(ClientMessageType::Ping), fields};
}

ProtocolMessage makeClientPongMessage(quint64 timestamp) {
  QCborArray fields;
  fields.append(cborInteger(timestamp, "client pong timestamp"));
  return {static_cast<quint64>(ClientMessageType::Pong), fields};
}

ProtocolMessage makeServerPingMessage(quint64 timestamp) {
  QCborArray fields;
  fields.append(cborInteger(timestamp, "server ping timestamp"));
  return {static_cast<quint64>(ServerMessageType::Ping), fields};
}

ProtocolMessage makeServerPongMessage(quint64 timestamp, quint64 serverNowMs) {
  QCborArray fields;
  fields.append(cborInteger(timestamp, "server pong timestamp"));
  fields.append(cborInteger(serverNowMs, "server timestamp"));
  return {static_cast<quint64>(ServerMessageType::Pong), fields};
}

ProtocolMessage makeByeMessage() {
  return {static_cast<quint64>(ClientMessageType::Bye), {}};
}

ProtocolMessage makeKeymapMessage(const QString& keymap) {
  QCborArray fields;
  fields.append(keymap);
  return {static_cast<quint64>(ClientMessageType::Keymap), fields};
}

std::optional<ClientHello> parseClientHello(const ProtocolMessage& message) {
  if (message.variant != static_cast<quint64>(ClientMessageType::Hello)) {
    return std::nullopt;
  }
  if (message.fields.size() < 3 || !message.fields.at(1).isString() ||
      !message.fields.at(2).isArray()) {
    throw std::invalid_argument("malformed Gliff client hello");
  }
  const auto version = requiredU32(message.fields.at(0), "protocol version");
  if (version > std::numeric_limits<quint16>::max()) {
    throw std::invalid_argument("Gliff protocol version is out of range");
  }
  const auto caps = message.fields.at(2).toArray();
  if (caps.size() < 5 || !caps.at(0).isArray() || !caps.at(3).isArray()) {
    throw std::invalid_argument("malformed Gliff client capabilities");
  }
  ClientHello hello;
  hello.version = static_cast<quint16>(version);
  hello.keymap = message.fields.at(1).toString();
  hello.caps.maxWidth = requiredU32(caps.at(1), "maximum width");
  hello.caps.maxHeight = requiredU32(caps.at(2), "maximum height");
  for (const auto& value : caps.at(0).toArray()) {
    const auto id = requiredU32(value, "codec");
    // Protocol version 1 lets these lists grow: skip unknown entries so an
    // optional new codec does not reject an otherwise compatible client.
    if (id > static_cast<quint32>(Codec::Av1)) {
      continue;
    }
    hello.caps.codecs.push_back(static_cast<Codec>(id));
  }
  for (const auto& value : caps.at(3).toArray()) {
    const auto id = requiredU32(value, "chroma mode");
    if (id > static_cast<quint32>(ChromaMode::Single420)) {
      continue;
    }
    hello.caps.chroma.push_back(static_cast<ChromaMode>(id));
  }
  hello.caps.features = parseStrings(caps.at(4), "client features");
  return hello;
}

std::optional<ClientGreeting> parseClientGreeting(const ProtocolMessage& message) {
  if (message.variant != static_cast<quint64>(ClientMessageType::Hello)) {
    return std::nullopt;
  }
  if (message.fields.isEmpty()) {
    throw std::invalid_argument("malformed Gliff client greeting");
  }
  const auto version = requiredU32(message.fields.at(0), "protocol version");
  if (version > std::numeric_limits<quint16>::max()) {
    throw std::invalid_argument("Gliff protocol version is out of range");
  }
  ClientGreeting greeting;
  greeting.version = static_cast<quint16>(version);
  if (greeting.version == kProtocolVersion) {
    greeting.currentVersionHello = parseClientHello(message);
  }
  return greeting;
}

std::optional<ClientControl> parseClientControl(const ProtocolMessage& message) {
  const auto requireFields = [&message](qsizetype count, const char* type) {
    if (message.fields.size() < count) {
      throw std::invalid_argument(std::string("malformed Gliff ") + type + " message");
    }
  };
  switch (static_cast<ClientMessageType>(message.variant)) {
    case ClientMessageType::Resize:
      requireFields(3, "resize");
      return ResizeInput{requiredU32(message.fields.at(0), "resize width"),
                         requiredU32(message.fields.at(1), "resize height"),
                         requiredDouble(message.fields.at(2), "resize scale")};
    case ClientMessageType::Key:
      requireFields(2, "key");
      return KeyInput{requiredU32(message.fields.at(0), "keycode"),
                      requiredBool(message.fields.at(1), "key state")};
    case ClientMessageType::PointerMotion:
      requireFields(2, "pointer motion");
      return PointerMotionInput{requiredDouble(message.fields.at(0), "pointer x"),
                                requiredDouble(message.fields.at(1), "pointer y")};
    case ClientMessageType::PointerButton:
      requireFields(2, "pointer button");
      return PointerButtonInput{requiredU32(message.fields.at(0), "pointer button"),
                                requiredBool(message.fields.at(1), "button state")};
    case ClientMessageType::PointerAxis: {
      requireFields(4, "pointer axis");
      const auto axis = requiredU32(message.fields.at(0), "pointer axis");
      if (axis > static_cast<quint32>(Axis::Horizontal)) {
        throw std::invalid_argument("unknown Gliff pointer axis");
      }
      const auto discrete = message.fields.at(2);
      std::optional<qint32> steps;
      if (!discrete.isNull()) {
        steps = requiredI32(discrete, "discrete pointer axis");
      }
      return PointerAxisInput{static_cast<Axis>(axis),
                              requiredDouble(message.fields.at(1), "pointer axis value"),
                              steps,
                              requiredBool(message.fields.at(3), "pointer axis stop")};
    }
    case ClientMessageType::FrameAck:
      requireFields(2, "frame acknowledgement");
      return FrameAckInput{requiredU64(message.fields.at(0), "acknowledged frame id"),
                           requiredU64(message.fields.at(1), "decode timestamp")};
    case ClientMessageType::RequestKeyframe:
      return RequestKeyframeInput{};
    case ClientMessageType::Ping:
      requireFields(1, "ping");
      return ClientPingInput{requiredU64(message.fields.at(0), "ping timestamp")};
    case ClientMessageType::Bye:
      return ByeInput{};
    case ClientMessageType::Keymap:
      requireFields(1, "keymap");
      if (!message.fields.at(0).isString()) {
        throw std::invalid_argument("invalid Gliff keymap");
      }
      return KeymapInput{message.fields.at(0).toString()};
    case ClientMessageType::Pong:
      requireFields(1, "pong");
      return ClientPongInput{requiredU64(message.fields.at(0), "pong timestamp")};
    case ClientMessageType::Hello:
    case ClientMessageType::ClipboardOffer:
    case ClientMessageType::ClipboardRequest:
    case ClientMessageType::ClipboardData:
    case ClientMessageType::ClipboardAck:
    case ClientMessageType::ClipboardAbort:
      return std::nullopt;
  }
  return std::nullopt;
}

std::optional<ClipboardMessage> parseClipboardMessage(
    MessageDirection direction, const ProtocolMessage& message) {
  const bool client = direction == MessageDirection::Client;
  const auto offer = client ? static_cast<quint64>(ClientMessageType::ClipboardOffer)
                            : static_cast<quint64>(ServerMessageType::ClipboardOffer);
  const auto request = client ? static_cast<quint64>(ClientMessageType::ClipboardRequest)
                              : static_cast<quint64>(ServerMessageType::ClipboardRequest);
  const auto data = client ? static_cast<quint64>(ClientMessageType::ClipboardData)
                           : static_cast<quint64>(ServerMessageType::ClipboardData);
  const auto ack = client ? static_cast<quint64>(ClientMessageType::ClipboardAck)
                          : static_cast<quint64>(ServerMessageType::ClipboardAck);
  const auto abort = client ? static_cast<quint64>(ClientMessageType::ClipboardAbort)
                            : static_cast<quint64>(ServerMessageType::ClipboardAbort);
  const auto requireFields = [&message](qsizetype count, const char* type) {
    if (message.fields.size() < count) {
      throw std::invalid_argument(std::string("malformed Gliff clipboard ") + type);
    }
  };
  if (message.variant == offer) {
    requireFields(3, "offer");
    return ClipboardOfferInfo{requiredU32(message.fields.at(0), "clipboard serial"),
                              parseStrings(message.fields.at(1), "clipboard mime types"),
                              parseClipboardFiles(message.fields.at(2))};
  }
  if (message.variant == request) {
    requireFields(3, "request");
    return ClipboardRequestInfo{requiredU32(message.fields.at(0), "clipboard transfer id"),
                                requiredU32(message.fields.at(1), "clipboard serial"),
                                parseClipboardItem(message.fields.at(2))};
  }
  if (message.variant == data) {
    requireFields(4, "data");
    return ClipboardDataInfo{requiredU32(message.fields.at(0), "clipboard transfer id"),
                             requiredU64(message.fields.at(1), "clipboard offset"),
                             requiredU32(message.fields.at(2), "clipboard data length"),
                             requiredBool(message.fields.at(3), "clipboard done flag")};
  }
  if (message.variant == ack) {
    requireFields(2, "acknowledgement");
    return ClipboardAckInfo{requiredU32(message.fields.at(0), "clipboard transfer id"),
                             requiredU64(message.fields.at(1), "clipboard acknowledged bytes")};
  }
  if (message.variant == abort) {
    requireFields(1, "abort");
    return ClipboardAbortInfo{requiredU32(message.fields.at(0), "clipboard transfer id")};
  }
  return std::nullopt;
}

std::optional<ServerHelloAck> parseServerHelloAck(const ProtocolMessage& message) {
  if (message.variant != static_cast<quint64>(ServerMessageType::HelloAck)) {
    return std::nullopt;
  }
  if (message.fields.size() < 4 || !message.fields.at(1).isArray() ||
      !message.fields.at(2).isArray()) {
    throw std::invalid_argument("malformed Gliff server hello acknowledgement");
  }
  const auto version = requiredU32(message.fields.at(0), "protocol version");
  if (version > std::numeric_limits<quint16>::max()) {
    throw std::invalid_argument("Gliff protocol version is out of range");
  }
  const auto session = message.fields.at(1).toArray();
  if (session.size() < 2 || !session.at(0).isBool() || !session.at(1).isString()) {
    throw std::invalid_argument("malformed Gliff session information");
  }
  ServerHelloAck ack;
  ack.version = static_cast<quint16>(version);
  ack.session.headless = session.at(0).toBool();
  ack.session.output = session.at(1).toString();
  for (const auto& value : message.fields.at(2).toArray()) {
    if (!value.isArray()) {
      throw std::invalid_argument("malformed Gliff output information");
    }
    const auto fields = value.toArray();
    if (fields.size() < 4 || !fields.at(0).isString()) {
      throw std::invalid_argument("malformed Gliff output information");
    }
    ack.outputs.push_back({fields.at(0).toString(),
                           requiredU32(fields.at(1), "output width"),
                           requiredU32(fields.at(2), "output height"),
                           requiredU32(fields.at(3), "output scale")});
  }
  ack.features = parseStrings(message.fields.at(3), "server features");
  return ack;
}

std::optional<StreamConfig> parseServerStreamConfig(
    const ProtocolMessage& message) {
  if (message.variant != static_cast<quint64>(ServerMessageType::StreamConfig)) {
    return std::nullopt;
  }
  if (message.fields.size() < 11) {
    throw std::invalid_argument("malformed Gliff stream configuration");
  }
  const auto codec = requiredU32(message.fields.at(0), "stream codec");
  const auto chroma = requiredU32(message.fields.at(1), "stream chroma mode");
  if (codec > static_cast<quint32>(Codec::Av1) ||
      chroma > static_cast<quint32>(ChromaMode::Single420)) {
    throw std::invalid_argument("unknown Gliff stream codec or chroma mode");
  }
  StreamConfig config;
  config.codec = static_cast<Codec>(codec);
  config.chroma = static_cast<ChromaMode>(chroma);
  const auto pipeline = message.fields.at(2);
  if (!pipeline.isNull()) {
    const auto id = requiredU32(pipeline, "video pipeline");
    if (id > static_cast<quint32>(VideoPipeline::Cpu)) {
      throw std::invalid_argument("unknown Gliff video pipeline");
    }
    config.pipeline = static_cast<VideoPipeline>(id);
  }
  config.width = requiredU32(message.fields.at(3), "stream width");
  config.height = requiredU32(message.fields.at(4), "stream height");
  config.scaleMilli = requiredU32(message.fields.at(5), "stream scale");
  if (!message.fields.at(6).isByteArray()) {
    throw std::invalid_argument("invalid Gliff stream extradata");
  }
  config.extradata = message.fields.at(6).toByteArray();
  const auto auxiliary = message.fields.at(7);
  if (!auxiliary.isNull()) {
    if (!auxiliary.isByteArray()) {
      throw std::invalid_argument("invalid Gliff auxiliary stream extradata");
    }
    config.auxExtradata = auxiliary.toByteArray();
  }
  config.viewWidth = requiredU32(message.fields.at(8), "stream view width");
  config.viewHeight = requiredU32(message.fields.at(9), "stream view height");
  config.fpsCap = requiredU32(message.fields.at(10), "stream frame rate cap");
  return config;
}

std::optional<VideoFrameInfo> parseServerVideoFrame(
    const ProtocolMessage& message) {
  if (message.variant != static_cast<quint64>(ServerMessageType::VideoFrame)) {
    return std::nullopt;
  }
  if (message.fields.size() < 6 || !message.fields.at(3).isArray()) {
    throw std::invalid_argument("malformed Gliff video frame");
  }
  VideoFrameInfo frame;
  frame.frameId = requiredU64(message.fields.at(0), "frame id");
  frame.ptsUs = requiredU64(message.fields.at(1), "frame presentation timestamp");
  frame.keyframe = requiredBool(message.fields.at(2), "keyframe flag");
  for (const auto& value : message.fields.at(3).toArray()) {
    if (!value.isArray()) {
      throw std::invalid_argument("malformed Gliff frame damage rectangle");
    }
    const auto rect = value.toArray();
    if (rect.size() < 4) {
      throw std::invalid_argument("incomplete Gliff frame damage rectangle");
    }
    frame.damage.push_back({requiredI32(rect.at(0), "damage x"),
                            requiredI32(rect.at(1), "damage y"),
                            requiredI32(rect.at(2), "damage width"),
                            requiredI32(rect.at(3), "damage height")});
  }
  frame.dataLength = requiredU32(message.fields.at(4), "frame data length");
  frame.auxiliaryLength = requiredU32(message.fields.at(5), "auxiliary frame data length");
  return frame;
}

std::optional<CursorShapeInfo> parseServerCursorShape(
    const ProtocolMessage& message) {
  if (message.variant != static_cast<quint64>(ServerMessageType::CursorShape)) {
    return std::nullopt;
  }
  if (message.fields.size() < 6) {
    throw std::invalid_argument("malformed Gliff cursor shape");
  }
  return CursorShapeInfo{requiredU32(message.fields.at(0), "cursor id"),
                         requiredU32(message.fields.at(1), "cursor width"),
                         requiredU32(message.fields.at(2), "cursor height"),
                         requiredI32(message.fields.at(3), "cursor hotspot x"),
                         requiredI32(message.fields.at(4), "cursor hotspot y"),
                         requiredU32(message.fields.at(5), "cursor image length")};
}

std::optional<CursorPositionInfo> parseServerCursorPosition(
    const ProtocolMessage& message) {
  if (message.variant != static_cast<quint64>(ServerMessageType::CursorPos)) {
    return std::nullopt;
  }
  if (message.fields.size() < 4) {
    throw std::invalid_argument("malformed Gliff cursor position");
  }
  return CursorPositionInfo{requiredDouble(message.fields.at(0), "cursor x"),
                            requiredDouble(message.fields.at(1), "cursor y"),
                            requiredU32(message.fields.at(2), "cursor shape id"),
                            requiredBool(message.fields.at(3), "cursor visibility")};
}

std::optional<ServerControl> parseServerControl(const ProtocolMessage& message) {
  if (message.variant == static_cast<quint64>(ServerMessageType::Ping)) {
    if (message.fields.isEmpty()) {
      throw std::invalid_argument("malformed Gliff server ping");
    }
    return ServerPingInput{requiredU64(message.fields.at(0), "server ping timestamp")};
  }
  if (message.variant == static_cast<quint64>(ServerMessageType::Pong)) {
    if (message.fields.size() < 2) {
      throw std::invalid_argument("malformed Gliff server pong");
    }
    return ServerPongInput{requiredU64(message.fields.at(0), "server pong timestamp"),
                           requiredU64(message.fields.at(1), "server clock")};
  }
  if (message.variant == static_cast<quint64>(ServerMessageType::Error)) {
    if (message.fields.size() < 2 || !message.fields.at(1).isString()) {
      throw std::invalid_argument("malformed Gliff server error");
    }
    const auto code = requiredU32(message.fields.at(0), "server error code");
    if (code > std::numeric_limits<quint16>::max()) {
      throw std::invalid_argument("Gliff server error code is out of range");
    }
    const auto versionField = message.fields.size() > 2 ? message.fields.at(2)
                                                       : QCborValue(QCborValue::Null);
    std::optional<quint16> version;
    if (!versionField.isNull()) {
      const auto parsed = requiredU32(versionField, "server protocol version");
      if (parsed > std::numeric_limits<quint16>::max()) {
        throw std::invalid_argument("Gliff server protocol version is out of range");
      }
      version = static_cast<quint16>(parsed);
    }
    return ServerErrorInput{static_cast<quint16>(code),
                            message.fields.at(1).toString(), version};
  }
  return std::nullopt;
}

ProtocolMessage makeServerHelloAck(const SessionInfo& session,
                                  const QList<OutputInfo>& outputs,
                                  const QStringList& featureNames) {
  QCborArray sessionFields;
  sessionFields.append(session.headless);
  sessionFields.append(session.output);
  QCborArray encodedOutputs;
  for (const auto& output : outputs) {
    QCborArray fields;
    fields.append(output.name);
    fields.append(static_cast<qint64>(output.width));
    fields.append(static_cast<qint64>(output.height));
    fields.append(static_cast<qint64>(output.scaleMilli));
    encodedOutputs.append(fields);
  }
  QCborArray features;
  for (const auto& feature : featureNames) {
    features.append(feature);
  }
  QCborArray fields;
  fields.append(static_cast<qint64>(kProtocolVersion));
  fields.append(sessionFields);
  fields.append(encodedOutputs);
  fields.append(features);
  return {static_cast<quint64>(ServerMessageType::HelloAck), fields};
}

ProtocolMessage makeServerStreamConfigMessage(const StreamConfig& config) {
  QCborArray fields;
  fields.append(static_cast<qint64>(config.codec));
  fields.append(static_cast<qint64>(config.chroma));
  fields.append(config.pipeline ? QCborValue(static_cast<qint64>(*config.pipeline))
                                : QCborValue(QCborValue::Null));
  fields.append(static_cast<qint64>(config.width));
  fields.append(static_cast<qint64>(config.height));
  fields.append(static_cast<qint64>(config.scaleMilli));
  fields.append(config.extradata);
  fields.append(config.auxExtradata ? QCborValue(*config.auxExtradata)
                                    : QCborValue(QCborValue::Null));
  fields.append(static_cast<qint64>(config.viewWidth));
  fields.append(static_cast<qint64>(config.viewHeight));
  fields.append(static_cast<qint64>(config.fpsCap));
  return {static_cast<quint64>(ServerMessageType::StreamConfig), fields};
}

ProtocolMessage makeServerVideoFrameMessage(const VideoFrameInfo& frame) {
  QCborArray damage;
  for (const auto& rect : frame.damage) {
    QCborArray fields;
    fields.append(rect.x);
    fields.append(rect.y);
    fields.append(rect.width);
    fields.append(rect.height);
    damage.append(fields);
  }
  QCborArray fields;
  fields.append(cborInteger(frame.frameId, "frame id"));
  fields.append(cborInteger(frame.ptsUs, "presentation timestamp"));
  fields.append(frame.keyframe);
  fields.append(damage);
  fields.append(static_cast<qint64>(frame.dataLength));
  fields.append(static_cast<qint64>(frame.auxiliaryLength));
  return {static_cast<quint64>(ServerMessageType::VideoFrame), fields};
}

ProtocolMessage makeServerCursorShapeMessage(quint32 id, quint32 width,
                                             quint32 height, qint32 hotX,
                                             qint32 hotY, quint32 argbLength) {
  QCborArray fields;
  fields.append(static_cast<qint64>(id));
  fields.append(static_cast<qint64>(width));
  fields.append(static_cast<qint64>(height));
  fields.append(hotX);
  fields.append(hotY);
  fields.append(static_cast<qint64>(argbLength));
  return {static_cast<quint64>(ServerMessageType::CursorShape), fields};
}

ProtocolMessage makeServerCursorPositionMessage(double x, double y,
                                                quint32 shapeId, bool visible) {
  QCborArray fields;
  fields.append(x);
  fields.append(y);
  fields.append(static_cast<qint64>(shapeId));
  fields.append(visible);
  return {static_cast<quint64>(ServerMessageType::CursorPos), fields};
}

ProtocolMessage makeServerErrorMessage(quint16 code, const QString& text,
                                       std::optional<quint16> version) {
  QCborArray fields;
  fields.append(static_cast<qint64>(code));
  fields.append(text);
  fields.append(version ? QCborValue(static_cast<qint64>(*version))
                        : QCborValue(QCborValue::Null));
  return {static_cast<quint64>(ServerMessageType::Error), fields};
}

ProtocolMessage makeClipboardOfferMessage(MessageDirection direction,
                                          quint32 serial,
                                          const QStringList& mimeTypes,
                                          const QList<ClipboardFile>& files) {
  QCborArray mimes;
  for (const auto& mime : mimeTypes) {
    mimes.append(mime);
  }
  QCborArray encodedFiles;
  for (const auto& file : files) {
    QCborArray fields;
    fields.append(file.path);
    fields.append(cborInteger(file.size, "clipboard file size"));
    fields.append(file.directory);
    encodedFiles.append(fields);
  }
  QCborArray fields;
  fields.append(static_cast<qint64>(serial));
  fields.append(mimes);
  fields.append(encodedFiles);
  const auto variant = direction == MessageDirection::Client
                           ? static_cast<quint64>(ClientMessageType::ClipboardOffer)
                           : static_cast<quint64>(ServerMessageType::ClipboardOffer);
  return {variant, fields};
}

ProtocolMessage makeClipboardRequestMessage(MessageDirection direction,
                                            quint32 id, quint32 serial,
                                            const ClipboardItem& item) {
  QCborArray itemFields;
  if (item.type == ClipboardItem::Type::Mime) {
    itemFields.append(item.mime);
  } else {
    itemFields.append(static_cast<qint64>(item.fileIndex));
  }
  QCborArray encodedItem;
  encodedItem.append(static_cast<qint64>(item.type == ClipboardItem::Type::Mime ? 0 : 1));
  encodedItem.append(itemFields);
  QCborArray fields;
  fields.append(static_cast<qint64>(id));
  fields.append(static_cast<qint64>(serial));
  fields.append(encodedItem);
  const auto variant = direction == MessageDirection::Client
                           ? static_cast<quint64>(ClientMessageType::ClipboardRequest)
                           : static_cast<quint64>(ServerMessageType::ClipboardRequest);
  return {variant, fields};
}

ProtocolMessage makeClipboardDataMessage(MessageDirection direction,
                                         quint32 id, quint64 offset,
                                         quint32 dataLength, bool done) {
  QCborArray fields;
  fields.append(static_cast<qint64>(id));
  fields.append(cborInteger(offset, "clipboard offset"));
  fields.append(static_cast<qint64>(dataLength));
  fields.append(done);
  const auto variant = direction == MessageDirection::Client
                           ? static_cast<quint64>(ClientMessageType::ClipboardData)
                           : static_cast<quint64>(ServerMessageType::ClipboardData);
  return {variant, fields};
}

ProtocolMessage makeClipboardAckMessage(MessageDirection direction,
                                        quint32 id, quint64 received) {
  QCborArray fields;
  fields.append(static_cast<qint64>(id));
  fields.append(cborInteger(received, "clipboard acknowledgement"));
  const auto variant = direction == MessageDirection::Client
                           ? static_cast<quint64>(ClientMessageType::ClipboardAck)
                           : static_cast<quint64>(ServerMessageType::ClipboardAck);
  return {variant, fields};
}

ProtocolMessage makeClipboardAbortMessage(MessageDirection direction,
                                          quint32 id) {
  QCborArray fields;
  fields.append(static_cast<qint64>(id));
  const auto variant = direction == MessageDirection::Client
                           ? static_cast<quint64>(ClientMessageType::ClipboardAbort)
                           : static_cast<quint64>(ServerMessageType::ClipboardAbort);
  return {variant, fields};
}

QByteArray encodeProtocolMessage(const ProtocolMessage& message,
                                 MessageDirection direction) {
  if (!isKnownMessageVariant(direction, message.variant)) {
    throw std::invalid_argument("unknown protocol message variant");
  }
  QCborArray envelope;
  envelope.append(static_cast<qint64>(message.variant));
  envelope.append(message.fields);
  const QByteArray body = QCborValue(envelope).toCbor();
  if (body.size() > static_cast<qsizetype>(kMaxFrameBody)) {
    throw std::length_error("CBOR frame body exceeds the protocol limit");
  }
  return body;
}

std::optional<ProtocolMessage> decodeProtocolMessage(const QByteArray& body,
                                                     MessageDirection direction) {
  if (body.size() > static_cast<qsizetype>(kMaxFrameBody)) {
    throw std::length_error("CBOR frame body exceeds the protocol limit");
  }
  QCborParserError error;
  const auto decoded = QCborValue::fromCbor(body, &error);
  if (error.error != QCborError::NoError) {
    throw std::invalid_argument("invalid CBOR protocol message at byte " +
                                std::to_string(error.offset) + ": " +
                                error.errorString().toStdString());
  }
  if (!decoded.isArray()) {
    throw std::invalid_argument("protocol message envelope is not an array");
  }
  const auto envelope = decoded.toArray();
  if (envelope.size() != 2 || !envelope.at(0).isInteger() || !envelope.at(1).isArray()) {
    throw std::invalid_argument("protocol message envelope has the wrong shape");
  }
  const auto variant = envelope.at(0).toInteger(-1);
  if (variant < 0) {
    throw std::invalid_argument("protocol message variant is not a nonnegative integer");
  }
  const auto unsignedVariant = static_cast<quint64>(variant);
  if (!isKnownMessageVariant(direction, unsignedVariant)) {
    return std::nullopt;
  }
  return ProtocolMessage{unsignedVariant, envelope.at(1).toArray()};
}

bool isKnownMessageVariant(MessageDirection direction, quint64 variant) noexcept {
  if (direction == MessageDirection::Client) {
    return variant <= static_cast<quint64>(ClientMessageType::Pong);
  }
  return variant <= static_cast<quint64>(ServerMessageType::Ping);
}

bool isIncompatibleError(quint16 code) noexcept {
  return code > 0 && code < 256;
}

QString versionMismatch(quint16 clientVersion, quint16 serverVersion) {
  return clientVersion < serverVersion
             ? QStringLiteral("Client version is too old")
             : QStringLiteral("Server version is too old");
}

void validateProtocolPayload(const ProtocolMessage& message,
                             MessageDirection direction,
                             quint32 payloadLength) {
  const auto fieldLength = [&message](qsizetype index) -> quint32 {
    if (message.fields.size() <= index || !message.fields.at(index).isInteger()) {
      throw std::invalid_argument("payload length field is missing or malformed");
    }
    const auto value = message.fields.at(index).toInteger(-1);
    if (value < 0 || static_cast<quint64>(value) > kMaxPayload) {
      throw std::length_error("individual payload exceeds the protocol limit");
    }
    return static_cast<quint32>(value);
  };

  quint64 declaredPayloadLength = 0;
  if (direction == MessageDirection::Client &&
      message.variant == static_cast<quint64>(ClientMessageType::ClipboardData)) {
    declaredPayloadLength = fieldLength(2);
  } else if (direction == MessageDirection::Server &&
             message.variant == static_cast<quint64>(ServerMessageType::VideoFrame)) {
    const auto mainLength = fieldLength(4);
    const auto auxiliaryLength = fieldLength(5);
    declaredPayloadLength = static_cast<quint64>(mainLength) + auxiliaryLength;
  } else if (direction == MessageDirection::Server &&
             message.variant == static_cast<quint64>(ServerMessageType::CursorShape)) {
    declaredPayloadLength = fieldLength(5);
  } else if (direction == MessageDirection::Server &&
             message.variant == static_cast<quint64>(ServerMessageType::ClipboardData)) {
    declaredPayloadLength = fieldLength(2);
  }

  if (declaredPayloadLength != payloadLength) {
    throw std::invalid_argument("frame payload length does not match its CBOR message");
  }
}

}  // namespace gliff
