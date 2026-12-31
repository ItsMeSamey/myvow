#pragma once
#include <QtWidgets>
#include <algorithm>
#include <functional>
#include <memory>
#include <utility>

// Periodic status is presentation work, not audio-service liveness. The
// daemon remains independent, and Bridge::send admits actions directly even
// when this window is hidden. Keep the visible cadence and refresh immediately
// on reveal; never wake to obtain an unused snapshot while hidden/minimized.
class VisibleStatusPoll final : public QObject {
  QWidget &window;
  QTimer timer;
  std::function<void()> request;

  void reconcile(bool visible) {
    if (!visible || window.isMinimized()) {
      timer.stop();
      return;
    }
    if (timer.isActive()) return;
    timer.start();
    request();
  }
  bool eventFilter(QObject *watched, QEvent *event) override {
    if (watched == &window) {
      switch (event->type()) {
      case QEvent::Show:
        // Show can be sent before the visible flag changes. A spontaneous
        // Hide on minimization can retain that flag; treat Hide explicitly.
        reconcile(true);
        break;
      case QEvent::Hide:
        reconcile(false);
        break;
      case QEvent::WindowStateChange:
        reconcile(window.isVisible());
        break;
      default:
        break;
      }
    }
    return false;
  }

public:
  explicit VisibleStatusPoll(QWidget &owner, std::function<void()> callback)
      : window(owner), request(std::move(callback)) {
    timer.setInterval(400);
    connect(&timer, &QTimer::timeout, this, [this] {
      if (!window.isVisible() || window.isMinimized()) {
        timer.stop();
        return;
      }
      request();
    });
    window.installEventFilter(this);
    reconcile(window.isVisible());
  }
  ~VisibleStatusPoll() override { window.removeEventFilter(this); }
};

// A click authorizes the command displayed when the button was pressed, not
// whichever peer, link or request appears in a later status snapshot. The
// same primitive also covers keyboard/accessibility/programmatic clicks.
inline void bindStableAction(QAbstractButton &button, QObject *context,
                             std::function<QJsonObject()> current,
                             std::function<void(QJsonObject)> dispatch) {
  auto pressed = std::make_shared<QJsonObject>();
  QObject::connect(&button, &QAbstractButton::pressed, context,
                   [pressed, current] { *pressed = current(); });
  QObject::connect(&button, &QAbstractButton::clicked, context,
                   [pressed, current, dispatch](bool) {
    auto command = std::exchange(*pressed, QJsonObject{});
    if (!command.isEmpty() && command == current()) dispatch(std::move(command));
  });
}

// Keep peer item identity stable across discovery snapshots. In particular,
// inserting an earlier key must not retarget a row while it is being clicked.
// Existing rows retain their presentation order; new peers append in the
// deterministic snapshot key order. Selection is always restored by peer ID.
class PeerRoster final {
  QHash<QString, QListWidgetItem *> rows;
public:
  void sync(QListWidget &list, const QMap<QString, QString> &names,
            const QSet<QString> &nearby, const QString &active,
            const QString &selected) {
    QSignalBlocker blocker(list);
    for (auto it = rows.begin(); it != rows.end();) {
      if (!names.contains(it.key())) {
        delete it.value();
        it = rows.erase(it);
      } else ++it;
    }
    for (auto it = names.cbegin(); it != names.cend(); ++it) {
      const auto &key = it.key();
      auto item = rows.value(key, nullptr);
      if (!item) {
        item = new QListWidgetItem(&list);
        item->setData(Qt::UserRole, key);
        rows.insert(key, item);
      }
      if (item->text() != it.value()) item->setText(it.value());
      const QString icon = key == active ? "network-connect"
          : nearby.contains(key) ? "phone" : "network-offline";
      if (item->data(Qt::UserRole + 1) != icon) {
        item->setIcon(QIcon::fromTheme(icon));
        item->setData(Qt::UserRole + 1, icon);
      }
    }
    auto current = rows.value(selected, nullptr);
    if (list.currentItem() != current) list.setCurrentItem(current);
  }
};

// Input device choices are routed using the selected peer, its active/saved
// state and its capture/duplex mode. A popup from an older context must not
// commit into the new one. The output device is global, so its context stays
// empty, but its roster still must match the choices the user saw.
struct DevicePopupContext {
  QString peer;
  bool active = false, duplex = false;
  bool operator==(const DevicePopupContext &other) const {
    return peer == other.peer && active == other.active && duplex == other.duplex;
  }
};
inline void syncDeviceOptions(QComboBox &box, const QJsonArray &list,
                              const QJsonValue &selected,
                              const DevicePopupContext &next,
                              DevicePopupContext &displayed) {
  const bool rosterChanged = box.property("list").toJsonArray() != list || !box.count();
  if (!(displayed == next) || rosterChanged) {
    // Same Qt mechanism as the bitrate chooser: dismissing is not activation.
    if (box.view()->isVisible()) box.hidePopup();
    displayed = next;
  } else if (box.view()->isVisible()) return;
  if (rosterChanged) {
    box.setProperty("list", list);
    box.clear();
    box.addItem("Automatic", "");
    for (QJsonValue device : list)
      box.addItem((device["kind"] == "Monitor" ? "Desktop · " : "") +
                      device["label"].toString(), device["name"].toString());
  }
  box.setCurrentIndex(qMax(0, box.findData(selected.toString())));
  box.setToolTip(box.currentText());
}

// A visible chooser belongs to the profile whose rows the user saw.
// Status updates in the same context can defer selection changes, but an
// old chooser must be closed before applying a different profile/family.
struct BitratePopupContext {
  QString peer;
  QJsonValue owner;
  int direction = -1, sender = -1, codec = -1;
  bool operator==(const BitratePopupContext &other) const {
    return peer == other.peer && owner == other.owner &&
           direction == other.direction && sender == other.sender &&
           codec == other.codec;
  }
};
inline bool deferBitratePopup(QComboBox &rate,
                              const BitratePopupContext &next,
                              BitratePopupContext &displayed) {
  if (!(displayed == next)) {
    // hidePopup does not activate a row. Qt's widget signals and status
    // rendering run synchronously on the same GUI thread.
    if (rate.view()->isVisible()) rate.hidePopup();
    displayed = next;
    return false;
  }
  return rate.view()->isVisible();
}

// Rebuild the options model only when the codec family changes. A status
// snapshot can change the selected value but never needs to churn rows.
inline void syncBitrateOptions(QComboBox &rate, int codec, int target,
                               int &modelCodec) {
  if (rate.view()->isVisible()) return;
  if (modelCodec != codec || !rate.count()) {
    modelCodec = codec;
    rate.clear();
    if (codec >= 2) {
      rate.addItem(codec == 2 ? "Variable" : "990 kb/s");
    } else {
      rate.addItem("Adaptive", 0);
      for (int n : {32, 64, 96, 128, 160, 192, 256, 320, 512})
        if (codec == 1 || n <= 160)
          rate.addItem(QString("%1 kb/s").arg(n), n);
    }
  }
  if (codec < 2) rate.setCurrentIndex(qMax(0, rate.findData(target)));
}

class LinkHistory : public QWidget {
  QList<double> samples;
  QElapsedTimer clock;
  QString session;

public:
  LinkHistory() {
    setFixedHeight(50);
    setToolTip("Recent round-trip time in milliseconds, newest at right");
  }
  bool record(QString key, QJsonValue rtt) {
    if (key != session) {
      session = key;
      const bool hadSamples = !samples.isEmpty();
      samples.clear();
      clock.invalidate();
      if (key.isEmpty() && hadSamples) { update(); return true; }
    }
    if (key.isEmpty()) return false;
    if (clock.isValid() && clock.elapsed() < 350)
      return false;
    clock.restart();
    samples.append(rtt.toDouble(-1));
    if (samples.size() > 90)
      samples.removeFirst();
    update();
    return true;
  }
  void paintEvent(QPaintEvent *) override {
    QPainter p(this);
    p.fillRect(rect(), palette().alternateBase());
    if (samples.empty())
      return;
    double maxMs = qMax(20., *std::max_element(samples.begin(), samples.end()));
    auto color = palette().highlight().color();
    for (int i = 0; i < samples.size(); ++i) {
      if (samples[i] < 0)
        continue;
      double h = qMax(2., (height() - 5) * samples[i] / maxMs);
      double step = width() / 90.;
      p.fillRect(QRectF(width() - step * (samples.size() - i), height() - h,
                        step - 1, h),
                 color);
    }
  }
};
