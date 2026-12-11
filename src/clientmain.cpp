#include "frameview.h"
#include "glifftheme.h"
#include "gliffcontroller.h"

#include <QCommandLineOption>
#include <QCommandLineParser>
#include <QFont>
#include <QGuiApplication>
#include <QQmlApplicationEngine>
#include <QQmlContext>
#include <QQuickStyle>

int main(int argc, char* argv[]) {
  // Gliff reads Omarchy's palette directly; the GTK platform theme is not
  // needed for its Qt Quick controls.
  qputenv("QT_QPA_PLATFORMTHEME", "generic");
  QGuiApplication app(argc, argv);
  app.setApplicationName(QStringLiteral("gliff"));
  app.setOrganizationName(QStringLiteral("Omarchy"));
  app.setApplicationVersion(QStringLiteral("0.1.0"));
  app.setDesktopFileName(QStringLiteral("gliff"));
  app.setFont(QFont(QStringLiteral("monospace")));
  QQuickStyle::setStyle(QStringLiteral("Material"));

  QCommandLineParser parser;
  parser.setApplicationDescription(QStringLiteral("Remote desktop for Hyprland"));
  parser.addHelpOption();
  parser.addVersionOption();
  const QCommandLineOption headlessOption(QStringLiteral("headless"),
                                           QStringLiteral("Create a private remote screen"));
  const QCommandLineOption outputOption(QStringLiteral("output"),
                                         QStringLiteral("Mirror a named remote output"),
                                         QStringLiteral("name"));
  const QCommandLineOption serverBinaryOption(QStringLiteral("server-bin"),
                                               QStringLiteral("Remote gliff-server executable"),
                                               QStringLiteral("command"),
                                               QStringLiteral("gliff-server"));
  const QCommandLineOption lowBandwidthOption(QStringLiteral("low-bandwidth"),
                                                QStringLiteral("Use single-stream 4:2:0 video"));
  const QCommandLineOption fullChromaOption(QStringLiteral("full-chroma"),
                                              QStringLiteral("Require dual-stream 4:2:0 video"));
  parser.addOption(headlessOption);
  parser.addOption(outputOption);
  parser.addOption(serverBinaryOption);
  parser.addOption(lowBandwidthOption);
  parser.addOption(fullChromaOption);
  parser.addPositionalArgument(QStringLiteral("host"), QStringLiteral("SSH destination user@host"));
  parser.process(app);
  if (parser.isSet(headlessOption) && parser.isSet(outputOption)) {
    parser.showHelp(2);
  }
  if (parser.isSet(lowBandwidthOption) && parser.isSet(fullChromaOption)) {
    parser.showHelp(2);
  }

  QStringList serverArguments;
  if (parser.isSet(lowBandwidthOption)) serverArguments.append(QStringLiteral("--low-bandwidth"));
  if (parser.isSet(fullChromaOption)) serverArguments.append(QStringLiteral("--full-chroma"));

  gliff::GliffController controller;
  GliffTheme theme;
  QQmlApplicationEngine engine;
  engine.rootContext()->setContextProperty(QStringLiteral("gliff"), &controller);
  engine.rootContext()->setContextProperty(QStringLiteral("theme"), &theme);
  const QStringList hosts = parser.positionalArguments();
  engine.rootContext()->setContextProperty(QStringLiteral("initialHost"),
                                           hosts.isEmpty() ? QString() : hosts.first());
  engine.rootContext()->setContextProperty(QStringLiteral("initialHeadless"),
                                           parser.isSet(headlessOption));
  engine.rootContext()->setContextProperty(QStringLiteral("initialOutput"),
                                           parser.value(outputOption));
  engine.rootContext()->setContextProperty(QStringLiteral("initialServerBinary"),
                                           parser.value(serverBinaryOption));
  engine.rootContext()->setContextProperty(QStringLiteral("initialServerArguments"),
                                           serverArguments);
  qmlRegisterType<gliff::FrameView>("Omarchy.Gliff", 1, 0, "FrameView");
  engine.load(QUrl(QStringLiteral("qrc:/qt/qml/Omarchy/Gliff/Main.qml")));
  if (engine.rootObjects().isEmpty()) return 1;

  if (!hosts.isEmpty()) {
    controller.connectToHost(hosts.first(), parser.isSet(headlessOption),
                             parser.value(outputOption),
                             parser.value(serverBinaryOption), serverArguments);
  }
  return app.exec();
}
