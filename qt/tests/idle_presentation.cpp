// Synthetic, no daemon, user state, audio or device access.
#include "../live_presentation.hpp"
#include <cstdio>

int main(int argc, char **argv) {
  qputenv("QT_QPA_PLATFORM", "offscreen");
  QApplication app(argc, argv);
  QComboBox rate;
  int codec = -1;
  int inserted = 0, removed = 0, reset = 0;
  auto *model = rate.model();
  QObject::connect(model, &QAbstractItemModel::rowsInserted, &rate,
                   [&]{ ++inserted; });
  QObject::connect(model, &QAbstractItemModel::rowsRemoved, &rate,
                   [&]{ ++removed; });
  QObject::connect(model, &QAbstractItemModel::modelReset, &rate,
                   [&]{ ++reset; });
  syncBitrateOptions(rate, 0, 96, codec);
  if (codec != 0 || rate.count() != 6 || rate.currentData().toInt() != 96) return 1;
  QPersistentModelIndex stable(model->index(3, 0));
  const int firstInsert = inserted, firstRemove = removed, firstReset = reset;
  for (int i=0; i<1000; ++i) syncBitrateOptions(rate, 0, 96, codec);
  syncBitrateOptions(rate, 0, 128, codec);
  if (inserted != firstInsert || removed != firstRemove || reset != firstReset ||
      !stable.isValid() || stable.data(Qt::UserRole).toInt()!=96 || rate.currentData().toInt()!=128) return 2;
  syncBitrateOptions(rate, 1, 512, codec);
  if (codec != 1 || rate.count()!=10 || rate.currentData().toInt()!=512 || stable.isValid()) return 3;
  syncBitrateOptions(rate, 2, 0, codec);
  if (rate.count()!=1 || rate.currentText()!="Variable") return 4;
  syncBitrateOptions(rate, 3, 0, codec);
  if (rate.count()!=1 || rate.currentText()!="990 kb/s") return 5;
  syncBitrateOptions(rate, 0, 999, codec);
  if (rate.currentData().toInt()!=0 || rate.count()!=6) return 6;

  // Same-context status updates must not disturb a pending selection;
  // profile changes, even within one family, dismiss the old chooser.
  BitratePopupContext displayed;
  BitratePopupContext old{QStringLiteral("peer-a"), QJsonValue("owner-a"), 0, 0, 1};
  if (deferBitratePopup(rate, old, displayed)) return 13;
  syncBitrateOptions(rate, 1, 512, codec);
  rate.show();
  rate.showPopup();
  if (!rate.view()->isVisible() || !deferBitratePopup(rate, old, displayed)) return 14;
  syncBitrateOptions(rate, 1, 256, codec);
  if (rate.currentData().toInt()!=512) return 15;
  auto changed = old;
  changed.codec = 0;
  if (deferBitratePopup(rate, changed, displayed) || rate.view()->isVisible()) return 16;
  syncBitrateOptions(rate, changed.codec, 128, codec);
  if (rate.findData(512)!=-1 || rate.currentData().toInt()!=128) return 17;
  QPersistentModelIndex sameFamily(model->index(3,0));
  int activated = 0;
  QObject::connect(&rate, &QComboBox::activated, &rate, [&](int){++activated;});
  for (int change=0; change<3; ++change) {
    rate.showPopup();
    if (!rate.view()->isVisible()) return 18;
    if (change==0) changed.peer = QStringLiteral("peer-b");
    if (change==1) changed.owner = QJsonValue("owner-b");
    if (change==2) {changed.direction=1; changed.sender=1;}
    if (deferBitratePopup(rate, changed, displayed) || rate.view()->isVisible()) return 19;
    syncBitrateOptions(rate, changed.codec, 64, codec);
    if (!sameFamily.isValid() || rate.currentData().toInt()!=64 || activated!=0) return 20;
  }
  rate.hide();

  LinkHistory graph;
  for (int i=0; i<1000; ++i) if (graph.record({}, {})) return 7;
  if (!graph.record("session-a", 28.0)) return 8;
  if (!graph.record("session-b", {})) return 9;
  if (!graph.record({}, {})) return 10; // clear old samples exactly once
  for (int i=0; i<1000; ++i) if (graph.record({}, {})) return 11;
  if (!graph.record("session-c", 17.0)) return 12;
  std::fprintf(stderr, "VOW_IDLE_PRESENTATION PASS stable bitrate models, codec transitions, disconnected graph no append or repaint\n");
  return 0;
}
