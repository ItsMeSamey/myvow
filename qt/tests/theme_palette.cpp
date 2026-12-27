// Standalone offscreen synthetic test; never instantiate Window/audio service.
// Build only when authorized and use a private project-local .tmp directory.
#include "../theme_watcher.hpp"
#include "../preferences.hpp"
#include <QSaveFile>
#include <cstdio>

static bool writeConfig(const QString &file, bool dark) {
  const auto bg = dark ? "31,34,38" : "235,237,240";
  const auto fg = dark ? "240,242,244" : "21,23,27";
  QByteArray text;
  for (const auto *section : {"Window", "View", "Button", "Tooltip"}) {
    text += QByteArray("[Colors:") + section + "]\nBackgroundNormal=" +
            bg + "\nForegroundNormal=" + fg + "\n";
  }
  text += "[Colors:Selection]\nBackgroundNormal=60,120,190\nForegroundNormal=255,255,255\n";
  QSaveFile out(file);
  return out.open(QIODevice::WriteOnly) && out.write(text) == text.size() && out.commit();
}
static bool matches(bool dark) {
  const auto p = qApp->palette();
  const QColor bg = dark ? QColor(31,34,38) : QColor(235,237,240);
  const QColor fg = dark ? QColor(240,242,244) : QColor(21,23,27);
  for (auto group : {QPalette::Active, QPalette::Inactive})
    if (p.color(group,QPalette::Window) != bg || p.color(group,QPalette::Text) != fg ||
        QToolTip::palette().color(group,QPalette::ToolTipBase) != bg)
      return false;
  return true;
}
int main(int argc, char **argv) {
  if (argc != 2) return 1;
  const QFileInfo scratch(QString::fromLocal8Bit(argv[1]));
  const auto directory = scratch.canonicalFilePath();
  // Refuse the user's real config; fixture must be an empty, dedicated
  // directory under the project's .tmp, explicitly passed at launch.
  if (directory.isEmpty() || !scratch.isDir() ||
      scratch.dir().dirName() != ".tmp" ||
      !scratch.fileName().startsWith("myvow-theme-test-") ||
      !QDir(directory).entryList(QDir::AllEntries|QDir::Hidden|QDir::NoDotAndDotDot).isEmpty())
    return 2;
  qputenv("QT_QPA_PLATFORM","offscreen");
  qputenv("XDG_CONFIG_HOME",directory.toUtf8());
  qputenv("XDG_CURRENT_DESKTOP","mywm");
  qunsetenv("QT_QPA_PLATFORMTHEME");
  qunsetenv("MYWM_QT_THEME_DEFAULT");
  QApplication app(argc,argv);
  const auto config = QDir(directory).filePath("kdeglobals");
  if (!writeConfig(config,true)) return 3;
  VowThemeWatcher watcher;
  Switch control("Fixture");
  watcher.watchWindow(&control);
  control.show();
  if (!matches(true)) return 4;
  qputenv("QT_QPA_PLATFORMTHEME","gtk3");
  if (smallthingz::SystemPalette::needsKdeFallback()) return 5;
  qputenv("QT_QPA_PLATFORMTHEME","xdgdesktopportal");
  qputenv("MYWM_QT_THEME_DEFAULT","xdgdesktopportal");
  if (!smallthingz::SystemPalette::needsKdeFallback()) return 6;
  qunsetenv("QT_QPA_PLATFORMTHEME");
  qunsetenv("MYWM_QT_THEME_DEFAULT");
  // Atomic replacement exercises the watcher re-arm path. No production
  // polling; bounded test deadline simply verifies the resulting palette.
  QTimer::singleShot(20,&app,[&]{if(!writeConfig(config,false))app.exit(7);});
  QTimer::singleShot(700,&app,[&]{
    if(!matches(false)) {app.exit(8);return;}
    QKeyEvent press(QEvent::KeyPress,Qt::Key_Space,Qt::NoModifier);
    QKeyEvent release(QEvent::KeyRelease,Qt::Key_Space,Qt::NoModifier);
    QApplication::sendEvent(&control,&press);QApplication::sendEvent(&control,&release);
    if(!control.isChecked()) {app.exit(9);return;}
    std::puts("VOW_THEME live configured palette, tooltip, explicit/managed QPA, switch keyboard PASS");
    app.exit(0);
  });
  return app.exec();
}
