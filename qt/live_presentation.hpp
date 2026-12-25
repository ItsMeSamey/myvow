#pragma once
#include <QtWidgets>
#include <algorithm>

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
