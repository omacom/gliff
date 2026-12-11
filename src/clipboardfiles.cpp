#include "clipboardfiles.h"

#include <QDir>
#include <QFileInfo>
#include <QSet>

#include <algorithm>
#include <functional>
#include <limits>
#include <set>

namespace gliff {
namespace {

constexpr qsizetype kMaxEntries = 10'000;
constexpr qsizetype kMaxPathBytes = 512 * 1024;
constexpr quint64 kMaxTotalBytes = 4ULL * 1024ULL * 1024ULL * 1024ULL;

QString uniqueRootName(QString name, const QSet<QString>& used, bool isDirectory) {
  if (!used.contains(name)) return name;
  const qsizetype dot = name.lastIndexOf(QLatin1Char('.'));
  const QString suffix = !isDirectory && dot > 0 ? name.mid(dot + 1) : QString();
  const QString stem = suffix.isEmpty() ? name : name.left(dot);
  for (quint32 index = 2; index < std::numeric_limits<quint32>::max(); ++index) {
    const QString candidate = suffix.isEmpty()
                                  ? QStringLiteral("%1 (%2)").arg(stem).arg(index)
                                  : QStringLiteral("%1 (%2).%3").arg(stem).arg(index).arg(suffix);
    if (!used.contains(candidate)) return candidate;
  }
  return {};
}

}  // namespace

ClipboardFileManifest buildClipboardFileManifest(const QList<QUrl>& urls) {
  ClipboardFileManifest result;
  if (urls.isEmpty()) return result;

  QSet<QString> usedRoots;
  std::set<QString> usedPaths;
  qsizetype pathBytes = 0;
  quint64 totalBytes = 0;

  auto appendEntry = [&](const QString& relativePath, const QString& sourcePath,
                         bool directory, quint64 size) {
    const qsizetype entryBytes = relativePath.toUtf8().size();
    if (result.files.size() >= kMaxEntries ||
        pathBytes > kMaxPathBytes - entryBytes ||
        size > kMaxTotalBytes - totalBytes ||
        relativePath.isEmpty() || relativePath.startsWith(QLatin1Char('/')) ||
        relativePath.contains(QChar::Null) || usedPaths.contains(relativePath)) {
      result.error = QStringLiteral("clipboard file selection exceeds Gliff's transfer limits");
      return false;
    }
    const QStringList components = relativePath.split(QLatin1Char('/'), Qt::KeepEmptyParts);
    if (std::any_of(components.cbegin(), components.cend(), [](const QString& component) {
          return component.isEmpty() || component == QStringLiteral(".") ||
                 component == QStringLiteral("..");
        })) {
      result.error = QStringLiteral("clipboard file selection contains an unsafe path");
      return false;
    }
    pathBytes += entryBytes;
    totalBytes += size;
    usedPaths.insert(relativePath);
    result.files.append(ClipboardFile{relativePath, size, directory});
    result.sourcePaths.append(sourcePath);
    return true;
  };

  std::function<bool(const QFileInfo&, const QString&)> appendTree;
  appendTree = [&](const QFileInfo& info, const QString& relativePath) {
    if (info.isSymLink()) {
      result.error = QStringLiteral("symbolic links are not sent through the clipboard");
      return false;
    }
    if (info.isDir()) {
      if (!appendEntry(relativePath, {}, true, 0)) return false;
      QDir directory(info.absoluteFilePath());
      const auto entries = directory.entryInfoList(
          QDir::AllEntries | QDir::Hidden | QDir::System | QDir::NoDotAndDotDot,
          QDir::Name | QDir::DirsFirst);
      for (const QFileInfo& child : entries) {
        if (!appendTree(child, relativePath + QLatin1Char('/') + child.fileName())) {
          return false;
        }
      }
      return true;
    }
    if (!info.isFile() || !info.isReadable()) {
      result.error = QStringLiteral("clipboard selection contains an unreadable or unsupported entry");
      return false;
    }
    return appendEntry(relativePath, info.canonicalFilePath(), false,
                       static_cast<quint64>(info.size()));
  };

  for (const QUrl& url : urls) {
    if (!url.isLocalFile()) {
      result.error = QStringLiteral("only local files can be sent through the clipboard");
      return result;
    }
    QFileInfo info(url.toLocalFile());
    if (!info.exists() || info.isSymLink()) {
      result.error = QStringLiteral("clipboard selection contains a missing file or symbolic link");
      return result;
    }
    QString rootName = info.fileName();
    if (rootName.isEmpty() || rootName == QStringLiteral(".") ||
        rootName == QStringLiteral("..")) {
      result.error = QStringLiteral("clipboard selection has no safe file name");
      return result;
    }
    rootName = uniqueRootName(std::move(rootName), usedRoots, info.isDir());
    if (rootName.isEmpty()) {
      result.error = QStringLiteral("could not create unique clipboard file names");
      return result;
    }
    usedRoots.insert(rootName);
    result.roots.append(rootName);
    if (!appendTree(info, rootName)) return result;
  }
  return result;
}

QString clipboardFilePath(const QString& root, const QString& relativePath) {
  if (relativePath.isEmpty() || relativePath.startsWith(QLatin1Char('/')) ||
      relativePath.contains(QChar::Null)) {
    return {};
  }
  const QStringList components = relativePath.split(QLatin1Char('/'), Qt::KeepEmptyParts);
  if (std::any_of(components.cbegin(), components.cend(), [](const QString& component) {
        return component.isEmpty() || component == QStringLiteral(".") ||
               component == QStringLiteral("..");
      })) {
    return {};
  }
  return QDir(root).filePath(relativePath);
}

}  // namespace gliff
