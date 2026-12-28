#pragma once
#include <QtWidgets>

class Level : public QWidget {
  QSlider slider{Qt::Horizontal};
  QLabel value;
  QTimer throttle;
  QElapsedTimer lastChange;
  bool dirty = false;
  void send() {
    if (!dirty)
      return;
    dirty = false;
    if (changed)
      changed(slider.value());
  }
  void display() { value.setText(QString::number(slider.value()) + "%"); }

public:
  std::function<void(int)> changed;
  Level(int low, int high) {
    auto box = new QHBoxLayout(this);
    box->setContentsMargins(0, 0, 0, 0);
    slider.setRange(low, high);
    slider.setPageStep(5);
    slider.setObjectName("vowLevelSlider");
    slider.setStyleSheet(
        "QSlider{min-height:24px} "
        "QSlider::groove:horizontal{height:4px;background:palette(mid)} "
        "QSlider::sub-page:horizontal{background:palette(highlight)} "
        "QSlider::handle:horizontal{width:9px;margin:-6px "
        "0;background:palette(text)} "
        "QSlider::handle:horizontal:focus{background:palette(highlight)} "
        "QSlider::handle:horizontal:disabled{background:palette(mid)}");
    value.setFixedWidth(value.fontMetrics().horizontalAdvance("150%") + 6);
    value.setAlignment(Qt::AlignRight | Qt::AlignVCenter);
    box->addWidget(&slider, 1);
    box->addWidget(&value);
    throttle.setSingleShot(true);
    connect(&throttle, &QTimer::timeout, this, [this] { send(); });
    connect(&slider, &QSlider::valueChanged, this, [this] {
      display();
      lastChange.restart();
      dirty = true;
      if (!throttle.isActive())
        throttle.start(100);
    });
    connect(&slider, &QSlider::sliderReleased, this, [this] { send(); });
  }
  void sync(QString label, QJsonValue level, bool reset = false) {
    slider.setAccessibleName(label);
    if (reset) {
      dirty = false;
      lastChange.invalidate();
      throttle.stop();
      slider.setSliderDown(false);
    }
    if (slider.isSliderDown() ||
        (lastChange.isValid() && lastChange.elapsed() < 1050))
      return;
    QSignalBlocker blocked(slider);
    slider.setEnabled(level.isDouble());
    slider.setValue(level.toInt(100));
    if (level.isDouble())
      display();
    else
      value.setText("—");
  }
};
class SourceRow : public QWidget {
  QLabel title, caption;
  QString name, detail;
  void resizeEvent(QResizeEvent *event) override {
    QWidget::resizeEvent(event);
    elide();
  }
  void elide() {
    title.setText(
        title.fontMetrics().elidedText(name, Qt::ElideRight, title.width()));
    caption.setText(caption.fontMetrics().elidedText(detail, Qt::ElideRight,
                                                     caption.width()));
  }

public:
  Level level{0, 150};
  SourceRow() {
    auto grid = new QGridLayout(this);
    grid->setContentsMargins(0, 4, 0, 4);
    grid->setVerticalSpacing(1);
    grid->setColumnStretch(0, 4);
    grid->setColumnStretch(1, 5);
    for (auto l : {&title, &caption}) {
      l->setTextFormat(Qt::PlainText);
      l->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
    }
    auto f = caption.font();
    f.setPointSizeF(qMax(8., f.pointSizeF() - 1));
    caption.setFont(f);
    grid->addWidget(&title, 0, 0);
    grid->addWidget(&caption, 1, 0);
    grid->addWidget(&level, 0, 1, 2, 1);
  }
  void sync(QJsonValue stream) {
    name = stream["app"].toString().trimmed();
    if (name.isEmpty())
      name = "Audio stream";
    detail = stream["title"].toString().trimmed();
    if (detail == name)
      detail.clear();
    if (detail.isEmpty())
      detail = QString("Stream %1").arg(stream["id"].toInteger());
    if (stream["muted"].toBool())
      detail.prepend("Muted · ");
    setToolTip(name + "\n" + detail);
    elide();
    level.sync(name, stream["volume"]);
  }
};
class StreamMixer : public QScrollArea {
  QVBoxLayout *column;
  QLabel *empty, *here, *there;
  QMap<QString, SourceRow *> rows;

public:
  std::function<void(QString, QJsonObject)> dispatch;
  StreamMixer() {
    auto contents = new QWidget;
    column = new QVBoxLayout(contents);
    column->setAlignment(Qt::AlignTop);
    column->setContentsMargins(0, 8, 10, 4);
    column->setSizeConstraint(QLayout::SetMinAndMaxSize);
    empty = new QLabel("Play audio to see streams here.");
    here = new QLabel("This computer");
    there = new QLabel;
    for (auto label : {here, there, empty}) {
      label->setTextFormat(Qt::PlainText);
      label->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
      column->addWidget(label);
      auto font = label->font();
      font.setWeight(QFont::DemiBold);
      label->setFont(font);
    }
    setWidget(contents);
    setWidgetResizable(true);
    setFrameShape(QFrame::NoFrame);
    setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    setVerticalScrollBarPolicy(Qt::ScrollBarAlwaysOn);
    setObjectName("vowStreamMixer");
    setStyleSheet(
        "QScrollArea,QScrollArea > QWidget > QWidget {background:transparent;} "
        "QScrollBar:vertical{width:6px;background:transparent} "
        "QScrollBar::handle:vertical{background:palette(mid);min-height:18px} "
        "QScrollBar::handle:vertical:disabled{background:transparent} "
        "QScrollBar::add-line:vertical,QScrollBar::sub-line:vertical{height:"
        "0}");
  }
  void sync(const QJsonObject &state, bool connected) {
    auto live = state.value("live");
    auto token = live["session_id"].toString();
    QSet<QString> present;
    for (bool remote : {false, true}) {
      auto list =
          state.value(remote ? "remote_streams" : "local_streams").toArray();
      if (remote && (!connected || token.isEmpty()))
        list = {};
      (remote ? there : here)->setVisible(!list.empty());
      if (remote)
        there->setText(live["peer_name"].toString("Phone"));
      for (QJsonValue stream : list) {
        auto id = stream["id"];
        auto key =
            (remote ? token : "local") + ":" + QString::number(id.toInteger());
        present.insert(key);
        if (!rows.contains(key)) {
          auto row = new SourceRow;
          rows.insert(key, row);
          column->insertWidget(column->indexOf(remote ? empty : there), row);
          row->level.changed = [this, id, token, remote](int n) {
            QJsonObject action{{"id", id}, {"volume", n}};
            if (remote)
              action["session_id"] = token;
            dispatch(remote ? "SetRemoteStreamVolume" : "SetStreamVolume",
                     action);
          };
        }
        rows[key]->sync(stream);
      }
    }
    for (auto key : rows.keys())
      if (!present.contains(key))
        delete rows.take(key);
    empty->setVisible(rows.empty());
  }
};
