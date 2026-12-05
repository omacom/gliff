#include "framedconnection.h"

#include "message.h"

#include <QIODevice>
#include <QObject>
#include <QSignalSpy>
#include <QTest>

#include <algorithm>

namespace gliff {

namespace {

// In-memory QIODevice whose written bytes are fed back as readable data,
// like a loopback socket. Optionally accepts only a limited number of bytes
// per write to exercise FramedConnection's partial-write recovery.
class LoopbackDevice final : public QIODevice {
  Q_OBJECT
 public:
  explicit LoopbackDevice(qint64 writeLimit = 0) : m_writeLimit(writeLimit) {
    open(QIODevice::ReadWrite | QIODevice::Unbuffered);
  }

  qint64 bytesAvailable() const override { return m_incoming.size(); }

  void feed(QByteArray data) {
    m_incoming.append(std::move(data));
    emit readyRead();
  }

  const QByteArray& written() const { return m_written; }
  qint64 writtenBytes() const { return m_written.size(); }

 protected:
  qint64 readData(char* data, qint64 maxSize) override {
    const auto count = std::min(maxSize, qint64(m_incoming.size()));
    std::copy_n(m_incoming.constData(), count, data);
    m_incoming.remove(0, static_cast<int>(count));
    return count;
  }

  qint64 writeData(const char* data, qint64 size) override {
    const auto accepted =
        m_writeLimit > 0 ? std::min<qint64>(size, m_writeLimit) : size;
    m_written.append(data, static_cast<int>(accepted));
    // Socket-like devices (QLocalSocket, StdioDevice) report drained bytes
    // themselves; plain QIODevice only does so for buffered devices. The
    // signal is deferred because FramedConnection does not expect it to be
    // emitted re-entrantly from inside write().
    QMetaObject::invokeMethod(
        this, [this, accepted] { emit bytesWritten(accepted); },
        Qt::QueuedConnection);
    return accepted;
  }

 private:
  qint64 m_writeLimit = 0;
  QByteArray m_incoming;
  QByteArray m_written;
};

}  // namespace

class FramedConnectionTest final : public QObject {
  Q_OBJECT

 private slots:
  void roundTripsSplitFrames() {
    LoopbackDevice device;
    FramedConnection connection(&device, MessageDirection::Client,
                                MessageDirection::Server);

    QSignalSpy receivedSpy(
        &connection, &FramedConnection::messageReceived);
    const auto original = makeClientPingMessage(42);
    QVERIFY(connection.sendMessage(original));

    const auto frame = device.written();
    QVERIFY(frame.size() > 4);
    QVERIFY(receivedSpy.isEmpty());

    // Feed the frame back in tiny chunks; the connection must reassemble it.
    for (int offset = 0; offset < frame.size(); offset += 3) {
      device.feed(frame.mid(offset, 3));
    }
    QCOMPARE(receivedSpy.count(), 1);
    QCOMPARE(receivedSpy.at(0).at(0).value<ProtocolMessage>().variant,
             original.variant);
    QCOMPARE(receivedSpy.at(0).at(0).value<ProtocolMessage>().fields,
             original.fields);
    QCOMPARE(receivedSpy.at(0).at(1).value<quint32>(), 0u);
    QVERIFY(connection.isOpen());
  }

  void recombinesPayloads() {
    // Payload-bearing messages are validated against the direction the
    // connection decodes with, so this loopback round trip uses a server
    // clipboard-data message and a Server/Server connection.
    LoopbackDevice device;
    FramedConnection connection(&device, MessageDirection::Server,
                                MessageDirection::Server);

    QSignalSpy receivedSpy(&connection,
                           &FramedConnection::messageReceived);
    QSignalSpy payloadSpy(&connection, &FramedConnection::payloadChunk);

    const QByteArray payload(5000, u'x');
    const auto original = makeClipboardDataMessage(
        MessageDirection::Server, 3, 0, static_cast<quint32>(payload.size()),
        true);
    QVERIFY(connection.sendMessage(original, {payload}));

    device.feed(device.written());
    QCOMPARE(receivedSpy.count(), 1);

    QByteArray reassembled;
    for (const auto& args : payloadSpy) {
      reassembled.append(args.at(0).value<QByteArray>());
      QCOMPARE(args.at(1).value<quint32>(),
               quint32(payload.size() - reassembled.size()));
    }
    QCOMPARE(reassembled, payload);
  }

  void completesPartialWrites() {
    LoopbackDevice limitedDevice(1);
    FramedConnection limitedConnection(&limitedDevice, MessageDirection::Client,
                                       MessageDirection::Server);
    QVERIFY(limitedConnection.sendMessage(makeClientPingMessage(42)));

    LoopbackDevice fullDevice;
    FramedConnection fullConnection(&fullDevice, MessageDirection::Client,
                                    MessageDirection::Server);
    QVERIFY(fullConnection.sendMessage(makeClientPingMessage(42)));

    // The throttled device only ever accepts one byte per write, but the
    // connection must still drain its whole write queue byte by byte as
    // bytesWritten notifications arrive.
    QTRY_COMPARE(limitedDevice.written(), fullDevice.written());
    QVERIFY(limitedConnection.isOpen());
  }
};

}  // namespace gliff

QTEST_GUILESS_MAIN(gliff::FramedConnectionTest)

#include "framedconnectiontest.moc"
