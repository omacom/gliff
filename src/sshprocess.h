#pragma once

#include <QProcess>
#include <QStringList>

namespace gliff {

struct SshTarget {
  QString host;
  QString serverBinary = QStringLiteral("gliff-server");
  QStringList serverArguments;
  QStringList sshArguments;
};

// Starts the remote server over SSH. This object remains a QIODevice so the
// framed protocol can read stdout and write stdin directly.
class SshProcess final : public QProcess {
  Q_OBJECT

 public:
  explicit SshProcess(QObject* parent = nullptr);
  ~SshProcess() override;

  [[nodiscard]] bool startTarget(const SshTarget& target);

  [[nodiscard]] static QStringList argumentsFor(const SshTarget& target);

 private:
  static bool hostKeyCheckingIsDefault(const SshTarget& target);
  static QString quoteRemoteArgument(QString argument);
};

}  // namespace gliff
