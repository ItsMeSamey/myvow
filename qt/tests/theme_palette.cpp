// Standalone synthetic offscreen test; never instantiate Window/audio service.
#ifdef VOW_LEGACY_THEME_FIXTURE
#include "../theme_watcher.hpp"
#else
#include "../theme_options.hpp"
#endif
#include "../preferences.hpp"
#include "../mixer.hpp"
#include "../media.hpp"
#include <QSaveFile>
#include <cstdio>

static bool writeConfig(const QString &file, bool dark, const QString &icon) {
  const auto bg = dark ? "31,34,38" : "235,237,240";
  const auto fg = dark ? "240,242,244" : "21,23,27";
  QByteArray text;
  for (const auto *section : {"Window", "View", "Button", "Tooltip"}) {
    text += QByteArray("[Colors:") + section + "]\nBackgroundNormal=" +
            bg + "\nForegroundNormal=" + fg + "\n";
  }
  text += "[Colors:Selection]\nBackgroundNormal=60,120,190\nForegroundNormal=255,255,255\n";
  text += "[Icons]\nTheme=" + icon.toUtf8() + "\n";
  QSaveFile out(file);
  return out.open(QIODevice::WriteOnly) && out.write(text) == text.size() && out.commit();
}
static bool fixtureIcon(const QString &root, const QString &name, QColor color) {
  QDir dir(root);
  if (!dir.mkpath(name + "/16x16/actions")) return false;
  QFile index(dir.filePath(name + "/index.theme"));
  if (!index.open(QIODevice::WriteOnly)) return false;
  const auto body = "[Icon Theme]\nName=" + name.toUtf8() +
      "\nDirectories=16x16/actions\n[16x16/actions]\nSize=16\nType=Fixed\nContext=Actions\n";
  if (index.write(body) != body.size()) return false;
  index.close();
  QImage glyph(16,16,QImage::Format_ARGB32);
  glyph.fill(color);
  return glyph.save(dir.filePath(name + "/16x16/actions/vow-probe.png"));
}
static bool waitFor(const std::function<bool()> &test, int timeout = 1800) {
  QElapsedTimer clock;
  clock.start();
  do {
    QApplication::processEvents();
    if (test()) return true;
    QThread::msleep(10);
  } while (clock.elapsed() < timeout);
  return false;
}
static QColor cachedPixel(QLabel &label) {
  const auto pixmap=label.pixmap();
  if (pixmap.isNull()) return {};
  const auto image=pixmap.toImage();
  return image.pixelColor(image.width()/2,image.height()/2);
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
  if (argc < 2 || argc > 3) return 1;
  const QFileInfo scratch(QString::fromLocal8Bit(argv[1]));
  const auto directory = scratch.canonicalFilePath();
  const auto mode=argc==3?QByteArray(argv[2]):QByteArray("missing");
  if(mode!="missing"&&mode!="existing"&&mode!="native")return 1;
  // Dedicated empty project artifact directory; never use an actual config.
  if (directory.isEmpty() || !scratch.isDir() || scratch.dir().dirName() != ".tmp" ||
      !scratch.fileName().startsWith("myvow-theme-test-") ||
      !QDir(directory).entryList(QDir::AllEntries|QDir::Hidden|QDir::NoDotAndDotDot).isEmpty()) return 2;
  const auto configDir=directory+"/new-config";
  const auto iconRoot=directory+"/icons";
  if(!QDir().mkpath(directory+"/empty-system")||!QDir().mkpath(iconRoot))return 2;
  qputenv("QT_QPA_PLATFORM","offscreen");
  qputenv("XDG_CONFIG_HOME",configDir.toUtf8());
  qputenv("XDG_CONFIG_DIRS",(directory+"/empty-system").toUtf8());
  qputenv("XDG_CURRENT_DESKTOP","mywm");
  qunsetenv("MYWM_QT_THEME_DEFAULT");
  if(mode=="native") qputenv("QT_QPA_PLATFORMTHEME","vow-fixture-explicit");
  else qunsetenv("QT_QPA_PLATFORMTHEME");
  QApplication app(argc,argv);
  app.setStyle("Fusion");
  const auto nativeStyle=app.style()->objectName();
  QPalette native=app.palette();
  native.setColor(QPalette::Window,QColor(194,202,211));
  native.setColor(QPalette::Button,QColor(194,202,211));
  app.setPalette(native);
  QPalette nativeTip=QToolTip::palette();
  nativeTip.setColor(QPalette::ToolTipBase,QColor(101,115,123));
  QToolTip::setPalette(nativeTip);
  const QString nativeIcon="vow-fixture-native", iconA="vow-fixture-a", iconB="vow-fixture-b";
  if(!fixtureIcon(iconRoot,nativeIcon,Qt::green)||!fixtureIcon(iconRoot,iconA,Qt::red)||!fixtureIcon(iconRoot,iconB,Qt::blue))return 3;
  QIcon::setThemeSearchPaths({iconRoot});QIcon::setThemeName(nativeIcon);
  const auto config=configDir+"/kdeglobals";
  if(mode!="missing"&&(!QDir().mkpath(configDir)||!writeConfig(config,true,iconA)))return 4;
#ifdef VOW_LEGACY_THEME_FIXTURE
  VowThemeWatcher watcher;
#else
  smallthingz::DesktopUi watcher(app, vowThemeOptions());
#endif
  QWidget panel;
  panel.setObjectName("vowWindow");
  panel.setStyleSheet("QPushButton{border:0;background:palette(button);padding:8px}");
  QVBoxLayout layout(&panel);
  QPushButton button("Fixture");
  QLabel label;
  label.setProperty("vowThemeIcon","vow-probe");
  label.setPixmap(QIcon::fromTheme("vow-probe").pixmap(18));
  Switch control("Fixture");
  Level level(0,150);
  StreamMixer mixer;
  Players players;
  for(auto *w:QList<QWidget*>{&button,&label,&control,&level,&mixer,&players})layout.addWidget(w);
#ifdef VOW_LEGACY_THEME_FIXTURE
  watcher.watchWindow(&panel);
#endif
  panel.resize(420,480);panel.show();
  const auto currentButton=[&]{auto image=button.grab().toImage();return image.pixelColor(3,3);};
  // Let any genuine show/style events retire before fresh config creation.
  QElapsedTimer settled;settled.start();
  while(settled.elapsed()<250){QApplication::processEvents();QThread::msleep(10);}
  if(app.style()->objectName()!=nativeStyle)return 5;
  if(mode=="native"){
    if(app.palette().color(QPalette::Window)!=native.color(QPalette::Window)||
       QToolTip::palette()!=nativeTip||QIcon::themeName()!=nativeIcon||cachedPixel(label)!=Qt::green)return 6;
    if(!writeConfig(config,false,iconB))return 7;
    QElapsedTimer clock;clock.start();while(clock.elapsed()<350){QApplication::processEvents();QThread::msleep(10);}
    if(app.palette().color(QPalette::Window)!=native.color(QPalette::Window)||QToolTip::palette()!=nativeTip||
       QIcon::themeName()!=nativeIcon||cachedPixel(label)!=Qt::green)return 8;
    std::puts("VOW_THEME native platform palette/tooltip/icon authority PASS");return 0;
  }
  if(mode=="missing"){
    if(QFileInfo::exists(configDir)||!QDir().mkpath(configDir)||!writeConfig(config,true,iconA))return 9;
  }
  const auto expect=[&](bool dark,const QString &theme,QColor glyph){
    return matches(dark)&&QIcon::themeName()==theme&&cachedPixel(label)==glyph&&
       currentButton()==(dark?QColor(31,34,38):QColor(235,237,240));
  };
  if(!waitFor([&]{return expect(true,iconA,Qt::red);})){
    std::fprintf(stderr,"VOW_THEME initial config not delivered: palette=%s tooltip=%s icon=%s cached=%s button=%s\n",
        qPrintable(app.palette().color(QPalette::Window).name()),qPrintable(QToolTip::palette().color(QPalette::ToolTipBase).name()),
        qPrintable(QIcon::themeName()),qPrintable(cachedPixel(label).name()),qPrintable(currentButton().name()));return 10;
  }
  for(int i=0;i<4;++i){
    const bool dark=i%2!=0;
    const auto name=dark?iconA:iconB;
    if(!writeConfig(config,dark,name)||!waitFor([&]{return expect(dark,name,dark?Qt::red:Qt::blue);}))return 11;
  }
  // Remove fallback config. Shared policy must restore exact Qt native name,
  // palette and tooltip, not retain an obsolete KDE override.
  if(!QFile::remove(config)||!waitFor([&]{return app.palette().color(QPalette::Window)==native.color(QPalette::Window)&&
       QToolTip::palette()==nativeTip&&QIcon::themeName()==nativeIcon&&cachedPixel(label)==Qt::green;}))return 12;
  QKeyEvent press(QEvent::KeyPress,Qt::Key_Space,Qt::NoModifier);
  QKeyEvent release(QEvent::KeyRelease,Qt::Key_Space,Qt::NoModifier);
  QApplication::sendEvent(&control,&press);QApplication::sendEvent(&control,&release);
  if(!control.isChecked())return 13;
#ifndef VOW_LEGACY_THEME_FIXTURE
  if(!level.findChild<QSlider*>("vowLevelSlider")||mixer.objectName()!="vowStreamMixer"||players.objectName()!="vowPlayers")return 14;
#endif
  std::printf("VOW_THEME %s live config/4 atomic replacements, native restore, cached icon, real QSS and switch PASS\n",mode.constData());
}
