#pragma once
#include <smallthingz/desktop_ui.hpp>
#include <QLabel>
#include <QPointer>

// The shared desktop policy owns all palette/config/stylesheet watching.
// MyVOW keeps its native Qt style and its application-owned cached labels.
inline smallthingz::DesktopThemeOptions vowThemeOptions() {
  smallthingz::DesktopThemeOptions options;
  options.stylePolicy = smallthingz::DesktopStylePolicy::Native;
  options.systemChromePolicy = smallthingz::DesktopSystemChromePolicy::KdeFallbackOnly;
  options.refreshedPopupNames = { "vowWindow", "vowLevelSlider", "vowStreamMixer", "vowPlayers" };
  options.onRevision = [](smallthingz::EffectiveThemeRevision change) {
    if (!change.iconsChanged) return;
    QList<QPointer<QLabel>> labels;
    for (auto *widget : QApplication::allWidgets())
      if (auto *label = qobject_cast<QLabel *>(widget); label && !label->property("vowThemeIcon").toString().isEmpty())
        labels.append(label);
    for (const auto &label : labels)
      if (label) {
        const auto icon = label->property("vowThemeIcon").toString();
        if (!icon.isEmpty()) label->setPixmap(QIcon::fromTheme(icon).pixmap(18));
      }
  };
  return options;
}
