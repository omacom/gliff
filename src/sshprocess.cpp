#include "sshprocess.h"

#include <QRegularExpression>

namespace gliff {

SshProcess::SshProcess(QObject* parent) : QProcess(parent) {
  setProcessChannelMode(QProcess::ForwardedErrorChannel);
}

SshProcess::~SshProcess() {
  if (state() == QProcess::NotRunning) {
    return;
  }
  terminate();
  if (!waitForFinished(1000)) {
    kill();
    waitForFinished(1000);
  }
}

bool SshProcess::startTarget(const SshTarget& target) {
  if (target.host.trimmed().isEmpty()) {
    setErrorString(QStringLiteral("SSH host must not be empty"));
    return false;
  }
  if (target.serverBinary.isEmpty()) {
    setErrorString(QStringLiteral("remote server binary must not be empty"));
    return false;
  }
  start(QStringLiteral("ssh"), argumentsFor(target), QIODevice::ReadWrite);
  return true;
}

QStringList SshProcess::argumentsFor(const SshTarget& target) {
  QStringList arguments{
      QStringLiteral("-T"),
      QStringLiteral("-o"), QStringLiteral("Compression=no"),
      QStringLiteral("-o"), QStringLiteral("IPQoS=lowdelay"),
  };
  arguments.append(target.sshArguments);
  if (hostKeyCheckingIsDefault(target)) {
    arguments << QStringLiteral("-o") << QStringLiteral("StrictHostKeyChecking=accept-new");
  }
  arguments << QStringLiteral("--") << target.host;

  QStringList remoteCommand{target.serverBinary, QStringLiteral("--stdio")};
  remoteCommand.append(target.serverArguments);
  QStringList quoted;
  quoted.reserve(remoteCommand.size());
  for (const auto& argument : remoteCommand) {
    quoted.push_back(quoteRemoteArgument(argument));
  }
  arguments << quoted.join(QLatin1Char(' '));
  return arguments;
}

bool SshProcess::hostKeyCheckingIsDefault(const SshTarget& target) {
  QProcess probe;
  probe.setStandardInputFile(QProcess::nullDevice());
  probe.setStandardErrorFile(QProcess::nullDevice());
  QStringList arguments{QStringLiteral("-G")};
  arguments.append(target.sshArguments);
  arguments << QStringLiteral("--") << target.host;
  probe.start(QStringLiteral("ssh"), arguments, QIODevice::ReadOnly);
  if (!probe.waitForStarted(1000) || !probe.waitForFinished(3000)) {
    probe.kill();
    probe.waitForFinished(1000);
    return false;
  }
  const QString config = QString::fromLocal8Bit(probe.readAllStandardOutput());
  static const QRegularExpression defaultCheck(
      QStringLiteral("^stricthostkeychecking ask$"), QRegularExpression::MultilineOption);
  return defaultCheck.match(config).hasMatch();
}

QString SshProcess::quoteRemoteArgument(QString argument) {
  argument.replace(QLatin1Char('\''), QStringLiteral("'\\''"));
  return QLatin1Char('\'') + argument + QLatin1Char('\'');
}

}  // namespace gliff
