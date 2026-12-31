#include <QtWidgets>
#include <QTest>
#include <cstdio>
#include "../live_presentation.hpp"

// Exact old row-update semantics, retained only to witness the former identity
// mutation while a physical click is held. No production test hook.
static void oldRows(QListWidget &list, const QMap<QString, QString> &names) {
  QSignalBlocker block(list);
  int row = 0;
  for (const auto &key : names.keys()) {
    auto item = list.item(row++);
    if (!item) item = new QListWidgetItem(&list);
    item->setData(Qt::UserRole, key);
    item->setText(names[key]);
  }
  while (list.count() > row) delete list.takeItem(row);
}
static QJsonArray devices(std::initializer_list<QString> names) {
  QJsonArray a;
  for (const auto &n : names) a.append(QJsonObject{{"kind", "Capture"}, {"label", n}, {"name", n}});
  return a;
}
int main(int argc, char **argv) {
  QApplication app(argc, argv);
  QListWidget old, list;
  old.resize(250, 180); list.resize(250, 180);
  QMap<QString, QString> names{{"b", "Tablet"}};
  oldRows(old, names); old.show(); app.processEvents();
  auto oldHeld = old.item(0);
  const auto oldPoint = old.visualItemRect(oldHeld).center();
  QTest::mousePress(old.viewport(), Qt::LeftButton, Qt::NoModifier, oldPoint);
  names["a"] = "New device";
  oldRows(old, names);
  if (oldHeld->data(Qt::UserRole).toString() != "a") return 1;
  QTest::mouseRelease(old.viewport(), Qt::LeftButton, Qt::NoModifier, oldPoint);
  old.hide();

  names.remove("a");
  PeerRoster roster;
  roster.sync(list, names, {"b"}, {}, "b"); list.show(); app.processEvents();
  auto held = list.item(0);
  if (!held || held->data(Qt::UserRole).toString() != "b") return 2;
  QStringList clicked;
  QObject::connect(&list, &QListWidget::itemClicked, &list,
                   [&](QListWidgetItem *item) { clicked.append(item->data(Qt::UserRole).toString()); });
  const auto point = list.visualItemRect(held).center();
  QTest::mousePress(list.viewport(), Qt::LeftButton, Qt::NoModifier, point);
  names["a"] = "New device";
  roster.sync(list, names, {"a", "b"}, {}, "b");
  if (list.item(0) != held || held->data(Qt::UserRole).toString() != "b" || list.currentItem() != held || list.item(1)->data(Qt::UserRole).toString() != "a") return 3;
  QTest::mouseRelease(list.viewport(), Qt::LeftButton, Qt::NoModifier, point);
  if (clicked != QStringList{"b"}) return 4;
  int insert = 0, remove = 0, change = 0;
  auto model = list.model();
  QObject::connect(model, &QAbstractItemModel::rowsInserted, &list, [&] { ++insert; });
  QObject::connect(model, &QAbstractItemModel::rowsRemoved, &list, [&] { ++remove; });
  QObject::connect(model, &QAbstractItemModel::dataChanged, &list, [&] { ++change; });
  for (int i = 0; i < 1000; ++i) roster.sync(list, names, {"a", "b"}, {}, "b");
  if (insert || remove || change || list.currentItem() != held) return 5;
  const auto survivor = list.item(1);
  names.remove("b"); roster.sync(list, names, {"a"}, "a", "a");
  if (list.count() != 1 || list.item(0) != survivor || list.currentItem() != survivor || remove != 1 || list.item(0)->data(Qt::UserRole + 1).toString() != "network-connect") return 6;
  list.hide();

  QComboBox combo;
  combo.resize(250, 40); combo.show(); app.processEvents();
  DevicePopupContext displayed, peer{"a", true, false};
  auto choices = devices({"Mic 1", "Mic 2"});
  int activated = 0;
  QObject::connect(&combo, &QComboBox::activated, &combo, [&](int) { ++activated; });
  syncDeviceOptions(combo, choices, "Mic 1", peer, displayed);
  if (combo.count() != 3 || combo.currentData().toString() != "Mic 1") return 7;
  combo.showPopup(); if (!combo.view()->isVisible()) return 8;
  // Same exact roster/context: a status update must not change pending choice.
  syncDeviceOptions(combo, choices, "Mic 2", peer, displayed);
  if (!combo.view()->isVisible() || combo.currentData().toString() != "Mic 1") return 9;
  peer.peer = "b";
  syncDeviceOptions(combo, choices, "Mic 2", peer, displayed);
  if (combo.view()->isVisible() || combo.currentData().toString() != "Mic 2" || activated) return 10;
  combo.showPopup(); if (!combo.view()->isVisible()) return 11;
  peer.active = false;
  syncDeviceOptions(combo, choices, "Mic 1", peer, displayed);
  if (combo.view()->isVisible() || combo.currentData().toString() != "Mic 1" || activated) return 12;
  combo.showPopup(); if (!combo.view()->isVisible()) return 13;
  peer.duplex = true;
  syncDeviceOptions(combo, choices, "Mic 2", peer, displayed);
  if (combo.view()->isVisible() || combo.currentData().toString() != "Mic 2" || activated) return 14;
  combo.showPopup(); if (!combo.view()->isVisible()) return 15;
  choices = devices({"Mic 1", "Mic 3"});
  syncDeviceOptions(combo, choices, "Mic 2", peer, displayed);
  if (combo.view()->isVisible() || combo.findData("Mic 2") >= 0 || combo.findData("Mic 3") < 0 || combo.currentData().toString() != "" || activated) return 16;
  combo.hide();
  QPushButton commandButton("Connect"); commandButton.resize(140,40);
  commandButton.show(); app.processEvents();
  QJsonObject command{{"Connect", QJsonObject{{"peer_id", "a"}}}};
  QList<QJsonObject> dispatched;
  bindStableAction(commandButton, &commandButton, [&] { return command; },
                   [&](QJsonObject sent) { dispatched.append(sent); });
  const auto buttonPoint = commandButton.rect().center();
  QTest::mousePress(&commandButton, Qt::LeftButton, Qt::NoModifier, buttonPoint);
  command = {{"Connect", QJsonObject{{"peer_id", "b"}}}};
  QTest::mouseRelease(&commandButton, Qt::LeftButton, Qt::NoModifier, buttonPoint);
  if (!dispatched.empty()) return 17;
  QTest::mouseClick(&commandButton, Qt::LeftButton, Qt::NoModifier, buttonPoint);
  if (dispatched != QList<QJsonObject>{command}) return 18;
  // Link/request replacement, not merely different action label, also invalidates.
  command = {{"RespondCapture", QJsonObject{{"session_id", "s"}, {"request_id", 1}, {"allow", true}}}};
  QTest::mousePress(&commandButton, Qt::LeftButton, Qt::NoModifier, buttonPoint);
  command = {{"RespondCapture", QJsonObject{{"session_id", "s"}, {"request_id", 2}, {"allow", true}}}};
  QTest::mouseRelease(&commandButton, Qt::LeftButton, Qt::NoModifier, buttonPoint);
  if (dispatched.size() != 1) return 19;
  commandButton.setFocus(); QTest::keyClick(&commandButton, Qt::Key_Space);
  if (dispatched.size() != 2 || dispatched.last() != command) return 20;
  commandButton.click();
  if (dispatched.size() != 3 || dispatched.last() != command) return 21;
  commandButton.hide();
  std::fprintf(stderr,"VOW_PEER_DEVICE_PRESENTATION PASS held row identity, zero unchanged churn, stable selection/removal, device peer/active/duplex/roster dismissal, no accidental activation, stable pressed action\n");
  return 0;
}
