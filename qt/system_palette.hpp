#pragma once
#include <QApplication>
#include <QColor>
#include <QDir>
#include <QFileInfo>
#include <QPalette>
#include <QSettings>
#include <QStandardPaths>
#include <QStringList>
#include <optional>

// Generic Qt under MyWM has no KDE platform-theme plugin. Respect explicit
// KDE system colors there, but never override an explicitly selected QPA
// theme (or a different desktop's native platform theme).
namespace SystemPalette {
inline bool needsKdeFallback(){
 const auto qpa=qEnvironmentVariable("QT_QPA_PLATFORMTHEME");
 return (qpa.isEmpty()||(qpa=="xdgdesktopportal"&&qEnvironmentVariable("MYWM_QT_THEME_DEFAULT")==qpa)) &&
        qEnvironmentVariable("XDG_CURRENT_DESKTOP").split(':').contains("mywm",Qt::CaseInsensitive);
}
inline QColor color(const QSettings&settings,const QString&section,const QString&key){
 auto parts=settings.value("Colors:"+section+'/'+key).toStringList();
 if(parts.size()==1)parts=parts.first().split(',');
 if(parts.size()!=3)return {};
 int rgb[3];
 for(int i=0;i<3;++i){bool ok;rgb[i]=parts[i].trimmed().toInt(&ok);if(!ok||rgb[i]<0||rgb[i]>255)return {};}
 return QColor(rgb[0],rgb[1],rgb[2]);
}
inline QColor mix(QColor a,QColor b,qreal t){
 return QColor::fromRgbF(a.redF()*(1-t)+b.redF()*t,a.greenF()*(1-t)+b.greenF()*t,a.blueF()*(1-t)+b.blueF()*t);
}
inline std::optional<QPalette> read(const QString&path,const QPalette&base){
 if(!QFileInfo(path).isFile())return {};
 QSettings s(path,QSettings::IniFormat);s.sync();
 const auto get=[&](const char*section,const char*key){return color(s,QString::fromLatin1(section),QString::fromLatin1(key));};
 const auto window=get("Window","BackgroundNormal"),windowText=get("Window","ForegroundNormal"),
  view=get("View","BackgroundNormal"),text=get("View","ForegroundNormal"),
  button=get("Button","BackgroundNormal"),buttonText=get("Button","ForegroundNormal"),
  selection=get("Selection","BackgroundNormal"),selectedText=get("Selection","ForegroundNormal");
 // Do not mix a partial/invalid scheme into a native palette.
 for(auto c:{window,windowText,view,text,button,buttonText,selection,selectedText})if(!c.isValid())return {};
 if(s.status()!=QSettings::NoError)return {};
 const auto orColor=[](QColor a,QColor b){return a.isValid()?a:b;};
 const auto alternate=orColor(get("View","BackgroundAlternate"),mix(view,text,.04)),
  windowDisabled=orColor(get("Window","ForegroundInactive"),mix(window,windowText,.55)),
  textDisabled=orColor(get("View","ForegroundInactive"),mix(view,text,.55)),
  buttonDisabled=orColor(get("Button","ForegroundInactive"),mix(button,buttonText,.55)),
  selectionDisabled=orColor(get("Selection","ForegroundInactive"),mix(selection,selectedText,.55)),
  tooltip=orColor(get("Tooltip","BackgroundNormal"),window),
  tooltipText=orColor(get("Tooltip","ForegroundNormal"),windowText),
  link=orColor(get("View","ForegroundLink"),selection),
  visited=orColor(get("View","ForegroundVisited"),link);
 QPalette p=base;
 for(auto g:{QPalette::Active,QPalette::Inactive,QPalette::Disabled}){
  const bool disabled=g==QPalette::Disabled;
  const auto set=[&](QPalette::ColorRole role,QColor c){p.setColor(g,role,c);};
  set(QPalette::Window,window);set(QPalette::WindowText,disabled?windowDisabled:windowText);
  set(QPalette::Base,view);set(QPalette::AlternateBase,alternate);set(QPalette::Text,disabled?textDisabled:text);
  set(QPalette::Button,button);set(QPalette::ButtonText,disabled?buttonDisabled:buttonText);
  set(QPalette::Highlight,selection);set(QPalette::HighlightedText,disabled?selectionDisabled:selectedText);
  set(QPalette::PlaceholderText,textDisabled);set(QPalette::ToolTipBase,tooltip);set(QPalette::ToolTipText,tooltipText);
  set(QPalette::Link,link);set(QPalette::LinkVisited,visited);
  // Bevel/edge roles have no direct entries in kdeglobals; derive from
  // the actual background/foreground rather than leave light style defaults.
  set(QPalette::Light,mix(button,buttonText,.25));set(QPalette::Midlight,mix(button,buttonText,.12));
  set(QPalette::Mid,mix(window,windowText,.20));set(QPalette::Dark,mix(window,view,.6));
  set(QPalette::Shadow,mix(window,view,.9));set(QPalette::BrightText,windowText);
#if QT_VERSION >= QT_VERSION_CHECK(6,6,0)
  set(QPalette::Accent,selection);
#endif
 }
 return p;
}
inline bool apply(){
 if(!needsKdeFallback())return false;
 static std::optional<QPalette> native;
 auto path=QDir(QStandardPaths::writableLocation(QStandardPaths::GenericConfigLocation)).filePath("kdeglobals");
 auto p=read(path,native.value_or(qApp->palette()));
 if(!p){
  // A removed or invalid config relinquishes the fallback immediately.
  if(native){const auto original=*native;native.reset();if(qApp->palette()!=original)qApp->setPalette(original);}
  return false;
 }
 if(!native)native=qApp->palette();
 if(qApp->palette()!=*p)qApp->setPalette(*p);
 return true;
}
} // namespace SystemPalette
