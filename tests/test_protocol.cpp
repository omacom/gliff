#include "chroma.h"
#include "hypripc.h"
#include "message.h"

#include <QtTest>

namespace gliff {

class ProtocolTests final : public QObject {
  Q_OBJECT

 private slots:
  void clientHelloSkipsUnknownOptionalValues() {
    ClientHello sent;
    sent.keymap = QStringLiteral("xkb_keymap { };");
    sent.caps.codecs = {static_cast<Codec>(99), Codec::H264};
    sent.caps.maxWidth = 2560;
    sent.caps.maxHeight = 1600;
    sent.caps.chroma = {static_cast<ChromaMode>(88), ChromaMode::Dual420};
    sent.caps.features = {QStringLiteral("clipboard")};

    const auto received = parseClientHello(makeClientHello(sent));
    QVERIFY(received.has_value());
    QCOMPARE(received->keymap, sent.keymap);
    QCOMPARE(received->caps.codecs, QList<Codec>{Codec::H264});
    QCOMPARE(received->caps.chroma, QList<ChromaMode>{ChromaMode::Dual420});
  }

  void dual420SplitAndRecombinePreservesEveryChromaSample() {
    Yuv444 original(8, 6);
    for (std::size_t index = 0; index < original.y.size(); ++index) {
      original.y[index] = static_cast<std::uint8_t>(index * 7U);
      original.u[index] = static_cast<std::uint8_t>(index * 13U + 17U);
      original.v[index] = static_cast<std::uint8_t>(index * 29U + 31U);
    }

    const auto [main, auxiliary] = splitYuv444(original);
    const Yuv444 result = recombineYuv444(main, auxiliary);
    QCOMPARE(result.width, original.width);
    QCOMPARE(result.height, original.height);
    QVERIFY(result.y == original.y);
    QVERIFY(result.u == original.u);
    QVERIFY(result.v == original.v);
  }

  void largeHeadlessResizesStayWithinEncoderLimits() {
    const auto [width, height] = headlessTarget(2560, 2560, 1.0F);
    QVERIFY(width <= 3840);
    QVERIFY(height <= 2160);
    QVERIFY((width & 1U) == 0);
    QVERIFY((height & 1U) == 0);
  }
};

}  // namespace gliff

QTEST_GUILESS_MAIN(gliff::ProtocolTests)

#include "test_protocol.moc"
