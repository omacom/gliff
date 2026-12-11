#pragma once

#include "message.h"

#include <QList>
#include <QStringList>
#include <QUrl>

namespace gliff {

struct ClipboardFileManifest {
  QList<ClipboardFile> files;
  QStringList sourcePaths;
  QStringList roots;
  QString error;

  [[nodiscard]] bool isValid() const { return error.isEmpty(); }
};

// Builds a bounded manifest from local clipboard URLs. Symbolic links and
// non-local URLs are rejected so a transfer never follows an indirect path.
[[nodiscard]] ClipboardFileManifest buildClipboardFileManifest(
    const QList<QUrl>& urls);

// Maps a validated protocol path to an entry beneath a private temporary root.
[[nodiscard]] QString clipboardFilePath(const QString& root,
                                        const QString& relativePath);

}  // namespace gliff
