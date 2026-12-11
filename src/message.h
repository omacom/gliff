#pragma once

#include <QCborArray>
#include <QCborValue>
#include <QByteArray>
#include <QMetaType>
#include <QStringList>
#include <QtGlobal>

#include <optional>
#include <variant>

namespace gliff {

inline constexpr quint16 kProtocolVersion = 1;
inline constexpr quint16 kErrorVersion = 1;
inline constexpr quint16 kErrorNoChroma = 2;
inline constexpr quint16 kErrorNoCodec = 3;
inline constexpr quint16 kErrorSetup = 256;

enum class MessageDirection { Client, Server };

enum class Codec : quint64 { RawBgra = 0, H264 = 1, H265 = 2, Av1 = 3 };
enum class VideoPipeline : quint64 { Gpu = 0, Cpu = 1 };
enum class ChromaMode : quint64 { Native444 = 0, Dual420 = 1, Single420 = 2 };
enum class Axis : quint64 { Vertical = 0, Horizontal = 1 };

enum class ClientMessageType : quint64 {
  Hello = 0,
  Resize = 1,
  Key = 2,
  PointerMotion = 3,
  PointerButton = 4,
  PointerAxis = 5,
  FrameAck = 6,
  RequestKeyframe = 7,
  ClipboardOffer = 8,
  ClipboardRequest = 9,
  ClipboardData = 10,
  Ping = 11,
  Bye = 12,
  ClipboardAck = 13,
  ClipboardAbort = 14,
  Keymap = 15,
  Pong = 16,
};

enum class ServerMessageType : quint64 {
  HelloAck = 0,
  StreamConfig = 1,
  VideoFrame = 2,
  CursorShape = 3,
  CursorPos = 4,
  ClipboardOffer = 5,
  ClipboardRequest = 6,
  ClipboardData = 7,
  Pong = 8,
  Error = 9,
  ClipboardAck = 10,
  ClipboardAbort = 11,
  Ping = 12,
};

struct Rect {
  qint32 x = 0;
  qint32 y = 0;
  qint32 width = 0;
  qint32 height = 0;
};

struct ClientCaps {
  QList<Codec> codecs;
  quint32 maxWidth = 0;
  quint32 maxHeight = 0;
  QList<ChromaMode> chroma;
  QStringList features;
};

struct OutputInfo {
  QString name;
  quint32 width = 0;
  quint32 height = 0;
  quint32 scaleMilli = 0;
};

struct SessionInfo {
  bool headless = false;
  QString output;
};

struct ClientHello {
  quint16 version = kProtocolVersion;
  QString keymap;
  ClientCaps caps;
};

struct ClientGreeting {
  quint16 version = 0;
  std::optional<ClientHello> currentVersionHello;
};

struct ServerHelloAck {
  quint16 version = kProtocolVersion;
  SessionInfo session;
  QList<OutputInfo> outputs;
  QStringList features;
};

struct StreamConfig {
  Codec codec = Codec::H264;
  ChromaMode chroma = ChromaMode::Dual420;
  std::optional<VideoPipeline> pipeline;
  quint32 width = 0;
  quint32 height = 0;
  quint32 scaleMilli = 1000;
  QByteArray extradata;
  std::optional<QByteArray> auxExtradata;
  quint32 viewWidth = 0;
  quint32 viewHeight = 0;
  quint32 fpsCap = 0;
};

struct VideoFrameInfo {
  quint64 frameId = 0;
  quint64 ptsUs = 0;
  bool keyframe = false;
  QList<Rect> damage;
  quint32 dataLength = 0;
  quint32 auxiliaryLength = 0;
};

struct CursorShapeInfo {
  quint32 id = 0;
  quint32 width = 0;
  quint32 height = 0;
  qint32 hotX = 0;
  qint32 hotY = 0;
  quint32 argbLength = 0;
};

struct CursorPositionInfo {
  double x = 0;
  double y = 0;
  quint32 shapeId = 0;
  bool visible = false;
};

struct ServerPingInput { quint64 timestamp = 0; };
struct ServerPongInput { quint64 timestamp = 0; quint64 serverNowMs = 0; };
struct ServerErrorInput {
  quint16 code = 0;
  QString text;
  std::optional<quint16> version;
};
using ServerControl = std::variant<ServerPingInput, ServerPongInput,
                                   ServerErrorInput>;

struct ClipboardFile {
  QString path;
  quint64 size = 0;
  bool directory = false;
};

struct ClipboardItem {
  enum class Type { Mime, File };
  Type type = Type::Mime;
  QString mime;
  quint32 fileIndex = 0;
};

struct ClipboardOfferInfo {
  quint32 serial = 0;
  QStringList mimeTypes;
  QList<ClipboardFile> files;
};
struct ClipboardRequestInfo {
  quint32 id = 0;
  quint32 serial = 0;
  ClipboardItem item;
};
struct ClipboardDataInfo {
  quint32 id = 0;
  quint64 offset = 0;
  quint32 dataLength = 0;
  bool done = false;
};
struct ClipboardAckInfo { quint32 id = 0; quint64 received = 0; };
struct ClipboardAbortInfo { quint32 id = 0; };
using ClipboardMessage = std::variant<ClipboardOfferInfo, ClipboardRequestInfo,
                                      ClipboardDataInfo, ClipboardAckInfo,
                                      ClipboardAbortInfo>;

struct ResizeInput { quint32 width = 0; quint32 height = 0; double scale = 1; };
struct KeyInput { quint32 keycode = 0; bool pressed = false; };
struct PointerMotionInput { double x = 0; double y = 0; };
struct PointerButtonInput { quint32 button = 0; bool pressed = false; };
struct PointerAxisInput {
  Axis axis = Axis::Vertical;
  double value = 0;
  std::optional<qint32> discrete;
  bool stop = false;
};
struct FrameAckInput { quint64 frameId = 0; quint64 decodedAtMs = 0; };
struct RequestKeyframeInput {};
struct ClientPingInput { quint64 timestamp = 0; };
struct ClientPongInput { quint64 timestamp = 0; };
struct ByeInput {};
struct KeymapInput { QString keymap; };
using ClientControl = std::variant<ResizeInput, KeyInput, PointerMotionInput,
                                   PointerButtonInput, PointerAxisInput,
                                   FrameAckInput, RequestKeyframeInput,
                                   ClientPingInput, ByeInput, KeymapInput,
                                   ClientPongInput>;

// Minicbor's index-only enum representation is [variant, [field0, ...]].
// Keeping the field values as CBOR preserves nested arrays and byte strings;
// typed message constructors are added alongside the client/server port.
struct ProtocolMessage {
  quint64 variant = 0;
  QCborArray fields;
};

[[nodiscard]] ProtocolMessage makeClientHello(const ClientHello& hello);
[[nodiscard]] std::optional<ClientGreeting> parseClientGreeting(
    const ProtocolMessage& message);
[[nodiscard]] std::optional<ClientHello> parseClientHello(
    const ProtocolMessage& message);
[[nodiscard]] std::optional<ClientControl> parseClientControl(
    const ProtocolMessage& message);
[[nodiscard]] std::optional<ClipboardMessage> parseClipboardMessage(
    MessageDirection direction, const ProtocolMessage& message);
[[nodiscard]] ProtocolMessage makeResizeMessage(quint32 width, quint32 height,
                                                float scale);
[[nodiscard]] ProtocolMessage makeKeyMessage(quint32 keycode, bool pressed);
[[nodiscard]] ProtocolMessage makePointerMotionMessage(double x, double y);
[[nodiscard]] ProtocolMessage makePointerButtonMessage(quint32 button,
                                                       bool pressed);
[[nodiscard]] ProtocolMessage makePointerAxisMessage(
    Axis axis, double value, std::optional<qint32> discrete, bool stop);
[[nodiscard]] ProtocolMessage makeFrameAckMessage(quint64 frameId,
                                                  quint64 decodedAtMs);
[[nodiscard]] ProtocolMessage makeRequestKeyframeMessage();
[[nodiscard]] ProtocolMessage makeClientPingMessage(quint64 timestamp);
[[nodiscard]] ProtocolMessage makeClientPongMessage(quint64 timestamp);
[[nodiscard]] ProtocolMessage makeServerPingMessage(quint64 timestamp);
[[nodiscard]] ProtocolMessage makeServerPongMessage(quint64 timestamp,
                                                    quint64 serverNowMs);
[[nodiscard]] ProtocolMessage makeByeMessage();
[[nodiscard]] ProtocolMessage makeKeymapMessage(const QString& keymap);
[[nodiscard]] std::optional<ServerHelloAck> parseServerHelloAck(
    const ProtocolMessage& message);
[[nodiscard]] std::optional<StreamConfig> parseServerStreamConfig(
    const ProtocolMessage& message);
[[nodiscard]] std::optional<VideoFrameInfo> parseServerVideoFrame(
    const ProtocolMessage& message);
[[nodiscard]] std::optional<CursorShapeInfo> parseServerCursorShape(
    const ProtocolMessage& message);
[[nodiscard]] std::optional<CursorPositionInfo> parseServerCursorPosition(
    const ProtocolMessage& message);
[[nodiscard]] std::optional<ServerControl> parseServerControl(
    const ProtocolMessage& message);
[[nodiscard]] ProtocolMessage makeServerHelloAck(
    const SessionInfo& session, const QList<OutputInfo>& outputs,
    const QStringList& features = {});
[[nodiscard]] ProtocolMessage makeServerStreamConfigMessage(
    const StreamConfig& config);
[[nodiscard]] ProtocolMessage makeServerVideoFrameMessage(
    const VideoFrameInfo& frame);
[[nodiscard]] ProtocolMessage makeServerCursorShapeMessage(
    quint32 id, quint32 width, quint32 height, qint32 hotX, qint32 hotY,
    quint32 argbLength);
[[nodiscard]] ProtocolMessage makeServerCursorPositionMessage(
    double x, double y, quint32 shapeId, bool visible);
[[nodiscard]] ProtocolMessage makeServerErrorMessage(
    quint16 code, const QString& text,
    std::optional<quint16> version = kProtocolVersion);
[[nodiscard]] ProtocolMessage makeClipboardOfferMessage(
    MessageDirection direction, quint32 serial, const QStringList& mimeTypes,
    const QList<ClipboardFile>& files);
[[nodiscard]] ProtocolMessage makeClipboardRequestMessage(
    MessageDirection direction, quint32 id, quint32 serial,
    const ClipboardItem& item);
[[nodiscard]] ProtocolMessage makeClipboardDataMessage(
    MessageDirection direction, quint32 id, quint64 offset, quint32 dataLength,
    bool done);
[[nodiscard]] ProtocolMessage makeClipboardAckMessage(
    MessageDirection direction, quint32 id, quint64 received);
[[nodiscard]] ProtocolMessage makeClipboardAbortMessage(
    MessageDirection direction, quint32 id);

// A newer peer may send a message variant unknown to this build. Return
// std::nullopt for that message so the framed transport can skip its payload.
[[nodiscard]] QByteArray encodeProtocolMessage(const ProtocolMessage& message,
                                               MessageDirection direction);
[[nodiscard]] std::optional<ProtocolMessage> decodeProtocolMessage(
    const QByteArray& body, MessageDirection direction);
void validateProtocolPayload(const ProtocolMessage& message,
                             MessageDirection direction,
                             quint32 payloadLength);

[[nodiscard]] bool isKnownMessageVariant(MessageDirection direction,
                                         quint64 variant) noexcept;
[[nodiscard]] bool isIncompatibleError(quint16 code) noexcept;
[[nodiscard]] QString versionMismatch(quint16 clientVersion,
                                     quint16 serverVersion);

}  // namespace gliff

Q_DECLARE_METATYPE(gliff::ProtocolMessage)
Q_DECLARE_METATYPE(gliff::ClientControl)
Q_DECLARE_METATYPE(gliff::ClipboardMessage)
Q_DECLARE_METATYPE(gliff::ServerHelloAck)
Q_DECLARE_METATYPE(gliff::StreamConfig)
Q_DECLARE_METATYPE(gliff::VideoFrameInfo)
