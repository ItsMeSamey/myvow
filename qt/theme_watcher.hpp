#pragma once
#include <smallthingz/system_palette.hpp>
#include <QFileSystemWatcher>
#include <QIcon>
#include <QLabel>
#include <QPointer>
#include <QScopedValueRollback>
#include <QStyleHints>
#include <QTimer>
#include <QToolTip>
#include <QWidget>
#include <sys/stat.h>
#include <tuple>

// Match the configured system palette in a generic MyWM Qt process. Native
// platform themes still own colours when explicitly selected. No settings
// are written and no idle polling is used.
class VowThemeWatcher final : public QObject {
  QFileSystemWatcher files;
  QTimer deferred;
  const QString config = QDir(QStandardPaths::writableLocation(
      QStandardPaths::GenericConfigLocation)).filePath("kdeglobals");
  QPalette last;
  std::optional<QPalette> nativeTip;
  std::optional<QString> nativeIcons;
  bool refreshing = false;
  using FileStamp = std::tuple<dev_t,ino_t,off_t,time_t,long,time_t,long>;
  std::optional<FileStamp> watchedStamp;
  std::optional<FileStamp> currentStamp() const {
    struct stat st{};
    if (::stat(QFile::encodeName(config).constData(), &st) != 0 || !S_ISREG(st.st_mode)) return {};
    return FileStamp(st.st_dev, st.st_ino, st.st_size, st.st_mtim.tv_sec,
                     st.st_mtim.tv_nsec, st.st_ctim.tv_sec, st.st_ctim.tv_nsec);
  }

  void schedule() {
    if (!refreshing)
      deferred.start();
  }
  void armFile() {
    const auto current = currentStamp();
    const bool replaced = watchedStamp.has_value() != current.has_value() ||
      (watchedStamp && current && (std::get<0>(*watchedStamp) != std::get<0>(*current) ||
                                  std::get<1>(*watchedStamp) != std::get<1>(*current)));
    if (replaced && files.files().contains(config)) files.removePath(config);
    if (current && !files.files().contains(config)) files.addPath(config);
    const auto directory = QFileInfo(config).absolutePath();
    if (QFileInfo(directory).isDir() && !files.directories().contains(directory)) files.addPath(directory);
    watchedStamp = current;
  }
  void syncIcons(bool fallback) {
    QString selected;
    if (fallback) {
      const QSettings settings(config, QSettings::IniFormat);
      const auto name = settings.value("Icons/Theme").toString().trimmed();
      if (!name.isEmpty() && name != "." && name != ".." &&
          !name.contains('/') && !name.contains('\\')) {
        for (const auto &directory : QIcon::themeSearchPaths())
          if (QFileInfo(QDir(directory).filePath(name + "/index.theme")).isFile()) {
            selected = name;
            break;
          }
      }
    }
    const auto previous = QIcon::themeName();
    if (!selected.isEmpty()) {
      if (!nativeIcons)
        nativeIcons = previous;
      if (selected != previous)
        QIcon::setThemeName(selected);
    } else if (nativeIcons) {
      if (*nativeIcons != previous)
        QIcon::setThemeName(*nativeIcons);
      nativeIcons.reset();
    }
    if (QIcon::themeName() != previous) {
      for (auto *widget : QApplication::allWidgets()) {
        const auto icon = widget->property("vowThemeIcon").toString();
        if (auto *label = qobject_cast<QLabel *>(widget); label && !icon.isEmpty())
          label->setPixmap(QIcon::fromTheme(icon).pixmap(18));
      }
    }
  }
  void refresh() {
    if (refreshing) return;
    QScopedValueRollback<bool> guard(refreshing, true);
    if (smallthingz::SystemPalette::needsKdeFallback()) armFile();
    const bool fallback = smallthingz::SystemPalette::apply();
    const auto palette = qApp->palette();
    if (fallback) {
      if (!nativeTip) nativeTip = QToolTip::palette();
      if (QToolTip::palette() != palette) QToolTip::setPalette(palette);
    } else if (nativeTip) {
      if (QToolTip::palette() != *nativeTip) QToolTip::setPalette(*nativeTip);
      nativeTip.reset();
    }
    syncIcons(fallback);
    if (last == palette) return;
    last = palette;
    // Qt's stylesheet engines may retain resolved palette() brushes.
    // Refresh only actual local rules, only on a real palette transition.
    QList<QPointer<QWidget>> styled;
    for (auto *widget : QApplication::allWidgets())
      if (!widget->styleSheet().isEmpty()) styled.append(widget);
    for (const auto &widget : styled)
      if (widget) widget->setStyleSheet(widget->styleSheet());
  }

protected:
  bool eventFilter(QObject *object, QEvent *event) override {
    if (event->type() == QEvent::ApplicationPaletteChange ||
        event->type() == QEvent::ThemeChange || event->type() == QEvent::StyleChange)
      schedule();
    return QObject::eventFilter(object, event);
  }

public:
  VowThemeWatcher() : last(qApp->palette()) {
    deferred.setSingleShot(true);
    deferred.setInterval(100);
    connect(&deferred, &QTimer::timeout, this, [this] { refresh(); });
    if (smallthingz::SystemPalette::needsKdeFallback()) {
      armFile();
      connect(&files, &QFileSystemWatcher::fileChanged, this,
              [this](const QString &) { schedule(); });
      connect(&files, &QFileSystemWatcher::directoryChanged, this,
              [this](const QString &) {
                // Watch paths can still describe the old inode after an
                // atomic replacement; compare metadata, not path membership.
                if (currentStamp() != watchedStamp) schedule();
              });
    }
#if QT_VERSION >= QT_VERSION_CHECK(6,5,0)
    connect(qApp->styleHints(), &QStyleHints::colorSchemeChanged, this,
            [this] { schedule(); });
#endif
    refresh();
  }
  void watchWindow(QWidget *window) { window->installEventFilter(this); }
};
