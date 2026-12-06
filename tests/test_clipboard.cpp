#include "clipboardfiles.h"
#include "clipboardtransfers.h"

#include <QBuffer>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QSignalSpy>
#include <QTemporaryDir>
#include <QtTest>

#include <deque>
#include <memory>

namespace {

struct Envelope {
  gliff::ProtocolMessage message;
  QList<QByteArray> payloads;
};

using Queue = std::deque<Envelope>;

bool deliver(Queue& queue, gliff::ClipboardTransfers& receiver,
             gliff::MessageDirection senderDirection) {
  while (!queue.empty()) {
    Envelope envelope = std::move(queue.front());
    queue.pop_front();
    const auto decoded = gliff::parseClipboardMessage(senderDirection, envelope.message);
    if (!decoded) return false;
    quint64 payloadLength = 0;
    for (const auto& payload : envelope.payloads) {
      payloadLength += static_cast<quint64>(payload.size());
    }
    if (payloadLength > std::numeric_limits<quint32>::max()) return false;
    receiver.receive(*decoded, static_cast<quint32>(payloadLength));
    for (qsizetype index = 0; index < envelope.payloads.size(); ++index) {
      quint32 remaining = 0;
      for (qsizetype next = index + 1; next < envelope.payloads.size(); ++next) {
        remaining += static_cast<quint32>(envelope.payloads.at(next).size());
      }
      receiver.receivePayload(envelope.payloads.at(index), remaining);
    }
  }
  return true;
}

}  // namespace

class ClipboardTests final : public QObject {
  Q_OBJECT

 private slots:
  void manifestIncludesFilesAndEmptyDirectories() {
    QTemporaryDir temporary;
    QVERIFY(temporary.isValid());
    const QString root = temporary.path() + QStringLiteral("/folder");
    QVERIFY(QDir().mkpath(root + QStringLiteral("/nested/empty")));
    QFile file(root + QStringLiteral("/nested/data.txt"));
    QVERIFY(file.open(QIODevice::WriteOnly));
    QCOMPARE(file.write("hello"), 5);
    file.close();

    const auto manifest = gliff::buildClipboardFileManifest(
        {QUrl::fromLocalFile(root)});
    QVERIFY2(manifest.isValid(), qPrintable(manifest.error));
    QCOMPARE(manifest.roots, QStringList{QStringLiteral("folder")});
    QCOMPARE(manifest.files.size(), 4);
    QCOMPARE(manifest.sourcePaths.size(), manifest.files.size());
    bool foundData = false;
    bool foundEmptyDirectory = false;
    for (qsizetype index = 0; index < manifest.files.size(); ++index) {
      const auto& entry = manifest.files.at(index);
      if (entry.path == QStringLiteral("folder/nested/data.txt")) {
        QCOMPARE(entry.size, quint64{5});
        QVERIFY(!entry.directory);
        QCOMPARE(manifest.sourcePaths.at(index), QFileInfo(file).canonicalFilePath());
        foundData = true;
      }
      if (entry.path == QStringLiteral("folder/nested/empty")) {
        QVERIFY(entry.directory);
        foundEmptyDirectory = true;
      }
    }
    QVERIFY(foundData);
    QVERIFY(foundEmptyDirectory);
  }

  void duplicateRootsReceiveDistinctNames() {
    QTemporaryDir temporary;
    QVERIFY(temporary.isValid());
    const QString first = temporary.path() + QStringLiteral("/one/same.txt");
    const QString second = temporary.path() + QStringLiteral("/two/same.txt");
    QVERIFY(QDir().mkpath(QFileInfo(first).absolutePath()));
    QVERIFY(QDir().mkpath(QFileInfo(second).absolutePath()));
    for (const QString& path : {first, second}) {
      QFile file(path);
      QVERIFY(file.open(QIODevice::WriteOnly));
      QCOMPARE(file.write("x"), 1);
    }
    const auto manifest = gliff::buildClipboardFileManifest(
        {QUrl::fromLocalFile(first), QUrl::fromLocalFile(second)});
    QVERIFY2(manifest.isValid(), qPrintable(manifest.error));
    QCOMPARE(manifest.roots,
             (QStringList{QStringLiteral("same.txt"), QStringLiteral("same (2).txt")}));
  }

  void manifestRejectsRemoteUrlsAndSymbolicLinks() {
    const auto remote = gliff::buildClipboardFileManifest(
        {QUrl(QStringLiteral("sftp://example.invalid/file.txt"))});
    QVERIFY(!remote.isValid());

    QTemporaryDir temporary;
    QVERIFY(temporary.isValid());
    const QString target = temporary.path() + QStringLiteral("/target.txt");
    QFile file(target);
    QVERIFY(file.open(QIODevice::WriteOnly));
    QCOMPARE(file.write("x"), 1);
    file.close();
    const QString link = temporary.path() + QStringLiteral("/link.txt");
    QVERIFY(QFile::link(target, link));
    const auto symlink = gliff::buildClipboardFileManifest(
        {QUrl::fromLocalFile(link)});
    QVERIFY(!symlink.isValid());
  }

  void destinationRejectsTraversal() {
    QVERIFY(gliff::clipboardFilePath(QStringLiteral("/tmp/root"),
                                     QStringLiteral("../escape"))
                .isEmpty());
    QVERIFY(gliff::clipboardFilePath(QStringLiteral("/tmp/root"),
                                     QStringLiteral("safe/file"))
                .endsWith(QStringLiteral("/root/safe/file")));
  }

  void concurrentFileTransfersPreserveBytesAcrossChunks() {
    using namespace gliff;
    Queue clientToServer;
    Queue serverToClient;
    ClipboardTransfers client(MessageDirection::Client,
        [&clientToServer](const ProtocolMessage& message,
                          const QList<QByteArray>& payloads) {
          clientToServer.push_back({message, payloads});
          return true;
        });
    ClipboardTransfers server(MessageDirection::Server,
        [&serverToClient](const ProtocolMessage& message,
                          const QList<QByteArray>& payloads) {
          serverToClient.push_back({message, payloads});
          return true;
        });

    const QByteArray contents(700'000, 'g');
    const QByteArray secondContents(120'000, 'h');
    ClipboardOfferInfo offer;
    offer.serial = 9;
    offer.mimeTypes = {QStringLiteral("text/uri-list")};
    offer.files = {{QStringLiteral("data.bin"),
                    static_cast<quint64>(contents.size()), false},
                   {QStringLiteral("second.bin"),
                    static_cast<quint64>(secondContents.size()), false}};
    QVERIFY(client.offer(offer));
    QVERIFY(deliver(clientToServer, server, MessageDirection::Client));

    QBuffer sink;
    QVERIFY(sink.open(QIODevice::ReadWrite));
    QBuffer secondSink;
    QVERIFY(secondSink.open(QIODevice::ReadWrite));
    QSignalSpy finished(&server, &ClipboardTransfers::transferFinished);
    const quint32 id = server.fetch(
        ClipboardItem{ClipboardItem::Type::File, {}, 0}, &sink);
    QVERIFY(id != 0);
    const quint32 secondId = server.fetch(
        ClipboardItem{ClipboardItem::Type::File, {}, 1}, &secondSink);
    QVERIFY(secondId != 0);
    QBuffer source;
    source.setData(contents);
    QVERIFY(source.open(QIODevice::ReadOnly));
    QBuffer secondSource;
    secondSource.setData(secondContents);
    QVERIFY(secondSource.open(QIODevice::ReadOnly));
    QObject::connect(&client, &ClipboardTransfers::requestReceived, &client,
        [&client, &source, &secondSource](const ClipboardRequestInfo& request) {
          QIODevice* selected = request.item.fileIndex == 0 ? &source : &secondSource;
          QVERIFY(client.serve(request.id, selected));
        });
    QVERIFY(deliver(serverToClient, client, MessageDirection::Server));
    QVERIFY(deliver(clientToServer, server, MessageDirection::Client));
    for (int pass = 0; pass < 16 && (!clientToServer.empty() || !serverToClient.empty()); ++pass) {
      QVERIFY(deliver(clientToServer, server, MessageDirection::Client));
      QVERIFY(deliver(serverToClient, client, MessageDirection::Server));
    }
    QCOMPARE(finished.size(), 2);
    QVERIFY(finished.at(0).at(1).toBool());
    QVERIFY(finished.at(1).at(1).toBool());
    QCOMPARE(sink.data(), contents);
    QCOMPARE(secondSink.data(), secondContents);
  }

  void fileTransferRejectsAnEarlyEnd() {
    using namespace gliff;
    Queue clientToServer;
    Queue serverToClient;
    ClipboardTransfers client(MessageDirection::Client,
        [&clientToServer](const ProtocolMessage& message,
                          const QList<QByteArray>& payloads) {
          clientToServer.push_back({message, payloads});
          return true;
        });
    ClipboardTransfers server(MessageDirection::Server,
        [&serverToClient](const ProtocolMessage& message,
                          const QList<QByteArray>& payloads) {
          serverToClient.push_back({message, payloads});
          return true;
        });
    ClipboardOfferInfo offer;
    offer.serial = 10;
    offer.files = {{QStringLiteral("short.bin"), 10, false}};
    QVERIFY(client.offer(offer));
    QVERIFY(deliver(clientToServer, server, MessageDirection::Client));
    QBuffer sink;
    QVERIFY(sink.open(QIODevice::ReadWrite));
    QSignalSpy finished(&server, &ClipboardTransfers::transferFinished);
    const quint32 id = server.fetch(ClipboardItem{ClipboardItem::Type::File, {}, 0}, &sink);
    QVERIFY(id != 0);
    QBuffer source;
    source.setData("short");
    QVERIFY(source.open(QIODevice::ReadOnly));
    QObject::connect(&client, &ClipboardTransfers::requestReceived, &client,
        [&client, &source](const ClipboardRequestInfo& request) {
          QVERIFY(client.serve(request.id, &source));
        });
    QVERIFY(deliver(serverToClient, client, MessageDirection::Server));
    QVERIFY(deliver(clientToServer, server, MessageDirection::Client));
    QVERIFY(deliver(serverToClient, client, MessageDirection::Server));
    QCOMPARE(finished.size(), 1);
    QVERIFY(!finished.at(0).at(1).toBool());
  }

  void cancelledFileTransferNotifiesBothPeers() {
    using namespace gliff;
    Queue clientToServer;
    Queue serverToClient;
    ClipboardTransfers client(MessageDirection::Client,
        [&clientToServer](const ProtocolMessage& message,
                          const QList<QByteArray>& payloads) {
          clientToServer.push_back({message, payloads});
          return true;
        });
    ClipboardTransfers server(MessageDirection::Server,
        [&serverToClient](const ProtocolMessage& message,
                          const QList<QByteArray>& payloads) {
          serverToClient.push_back({message, payloads});
          return true;
        });
    ClipboardOfferInfo offer;
    offer.serial = 11;
    offer.files = {{QStringLiteral("cancel.bin"), 4, false}};
    QVERIFY(client.offer(offer));
    QVERIFY(deliver(clientToServer, server, MessageDirection::Client));
    QBuffer sink;
    QVERIFY(sink.open(QIODevice::ReadWrite));
    QSignalSpy serverFinished(&server, &ClipboardTransfers::transferFinished);
    QSignalSpy clientFinished(&client, &ClipboardTransfers::transferFinished);
    const quint32 id = server.fetch(ClipboardItem{ClipboardItem::Type::File, {}, 0}, &sink);
    QVERIFY(id != 0);
    QBuffer source;
    source.setData("data");
    QVERIFY(source.open(QIODevice::ReadOnly));
    QObject::connect(&client, &ClipboardTransfers::requestReceived, &client,
        [&client, &source](const ClipboardRequestInfo& request) {
          QVERIFY(client.serve(request.id, &source));
        });
    QVERIFY(deliver(serverToClient, client, MessageDirection::Server));
    server.cancel(id);
    QVERIFY(deliver(serverToClient, client, MessageDirection::Server));
    QCOMPARE(serverFinished.size(), 1);
    QVERIFY(!serverFinished.at(0).at(1).toBool());
    QCOMPARE(clientFinished.size(), 1);
    QVERIFY(!clientFinished.at(0).at(1).toBool());
  }
};

QTEST_GUILESS_MAIN(ClipboardTests)
#include "test_clipboard.moc"
