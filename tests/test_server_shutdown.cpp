#include <QProcess>
#include <QProcessEnvironment>
#include <QtTest>

#include <utility>

class ServerShutdownTests final : public QObject {
  Q_OBJECT

 public:
  explicit ServerShutdownTests(QString serverProgram)
      : m_serverProgram(std::move(serverProgram)) {}

 private slots:
  void closesCleanlyWhenTheClientDisconnectsBeforeHello() {
    QProcess server;
    QProcessEnvironment environment = QProcessEnvironment::systemEnvironment();
    environment.insert(QStringLiteral("QT_QPA_PLATFORM"), QStringLiteral("offscreen"));
    environment.insert(QStringLiteral("QT_QPA_PLATFORMTHEME"), QStringLiteral("generic"));
    server.setProcessEnvironment(environment);
    server.setProgram(m_serverProgram);
    server.setArguments({QStringLiteral("--stdio")});
    server.start();
    QVERIFY2(server.waitForStarted(), qPrintable(server.errorString()));
    server.closeWriteChannel();
    QVERIFY2(server.waitForFinished(5000), "gliff-server did not stop after stdin reached EOF");
    QCOMPARE(server.exitStatus(), QProcess::NormalExit);
    QVERIFY2(server.exitCode() == 0, server.readAllStandardError().constData());
  }

  void acceptsTheLegacyAutomaticOutputArgument() {
    QProcess server;
    QProcessEnvironment environment = QProcessEnvironment::systemEnvironment();
    environment.insert(QStringLiteral("QT_QPA_PLATFORM"), QStringLiteral("offscreen"));
    environment.insert(QStringLiteral("QT_QPA_PLATFORMTHEME"), QStringLiteral("generic"));
    server.setProcessEnvironment(environment);
    server.setProgram(m_serverProgram);
    server.setArguments({QStringLiteral("--stdio"), QStringLiteral("--output"),
                         QStringLiteral("auto")});
    server.start();
    QVERIFY2(server.waitForStarted(), qPrintable(server.errorString()));
    server.closeWriteChannel();
    QVERIFY2(server.waitForFinished(5000), "gliff-server did not stop after stdin reached EOF");
    QCOMPARE(server.exitStatus(), QProcess::NormalExit);
    QVERIFY2(server.exitCode() == 0, server.readAllStandardError().constData());
  }

 private:
  QString m_serverProgram;
};

int main(int argc, char* argv[]) {
  QCoreApplication application(argc, argv);
  if (argc < 2) return 2;
  ServerShutdownTests tests(QString::fromLocal8Bit(argv[1]));
  argc = 1;
  return QTest::qExec(&tests, argc, argv);
}

#include "test_server_shutdown.moc"
