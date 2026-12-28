#pragma once
#include <QtWidgets>

// A button stays bound to the same player while held, even if the phone
// reorders its media sessions.
class PlayerRow final : public QWidget {
  QLabel name, title;
  QToolButton previous, toggle, next;
  QString caption, source;
  void resizeEvent(QResizeEvent *event) override {
    QWidget::resizeEvent(event);
    elide();
  }
  void elide() {
    title.setText(title.fontMetrics().elidedText(caption, Qt::ElideRight,
                                                 qMax(0, width() - 24)));
    name.setText(name.fontMetrics().elidedText(source, Qt::ElideRight,
                                               qMax(40, width() - 125)));
  }

public:
  explicit PlayerRow(std::function<void(QString)> invoke) {
    auto layout = new QGridLayout(this);
    layout->setContentsMargins(12, 6, 12, 6);
    layout->setSpacing(3);
    layout->setColumnStretch(0, 1);
    for (auto l : {&name, &title}) {
      l->setTextFormat(Qt::PlainText);
      l->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Fixed);
    }
    auto font = title.font();
    font.setWeight(QFont::DemiBold);
    title.setFont(font);
    layout->addWidget(&title, 0, 0, 1, 4);
    layout->addWidget(&name, 1, 0);
    int col = 1;
    for (auto b : {&previous, &toggle, &next}) {
      b->setAutoRaise(true);
      b->setFixedSize(30, 28);
      layout->addWidget(b, 1, col++);
      QString command = b == &previous ? "Previous"
                        : b == &next   ? "Next"
                                       : "PlayPause";
      connect(b, &QToolButton::clicked, this,
              [invoke, command] { invoke(command); });
    }
    previous.setIcon(QIcon::fromTheme("media-skip-backward"));
    previous.setToolTip("Previous");
    next.setIcon(QIcon::fromTheme("media-skip-forward"));
    next.setToolTip("Next");
    setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Fixed);
  }
  void refresh(const QJsonValue &p) {
    auto app = p["name"].toString();
    source = app.section('.', -1);
    if (!source.isEmpty())
      source[0] = source[0].toUpper();
    caption = p["title"].toString();
    auto artist = p["artist"].toString();
    if (caption.isEmpty()) {
      caption = source;
      source = artist;
    }
    name.setToolTip(app);
    title.setToolTip(caption + (artist.isEmpty() ? "" : " — " + artist));
    elide();
    bool playing = p["playback"] == "Playing";
    toggle.setToolTip(playing ? "Pause" : "Play");
    toggle.setIcon(QIcon::fromTheme(playing ? "media-playback-pause"
                                            : "media-playback-start"));
    toggle.setEnabled(p[playing ? "can_pause" : "can_play"].toBool());
    previous.setEnabled(p["can_previous"].toBool());
    next.setEnabled(p["can_next"].toBool());
  }
};
class Players final : public QScrollArea {
  QHash<qint64, PlayerRow *> rows;
  QString session;
  QVBoxLayout *layout;

public:
  std::function<void(QJsonObject)> dispatch;
  Players() {
    auto contents = new QWidget;
    layout = new QVBoxLayout(contents);
    layout->setContentsMargins(0, 0, 0, 0);
    layout->setSpacing(0);
    layout->setAlignment(Qt::AlignTop);
    layout->setSizeConstraint(QLayout::SetMinAndMaxSize);
    setWidget(contents);
    setWidgetResizable(true);
    setFrameShape(QFrame::NoFrame);
    setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    setObjectName("vowPlayers");
    setStyleSheet(
        "QScrollArea, QScrollArea > QWidget > QWidget "
        "{background:transparent;} "
        "QScrollBar:vertical{width:6px;background:transparent} "
        "QScrollBar::handle:vertical{background:palette(mid);min-height:22px} "
        "QScrollBar::add-line:vertical,QScrollBar::sub-line:vertical{height:0} "
        "QToolButton{border:0} "
        "QToolButton:hover,QToolButton:focus{background:palette(midlight)}");
  }
  void sync(const QJsonValue &live, bool selected) {
    const auto token = live["session_id"].toString();
    const auto list = live["media"]["players"].toArray();
    QSet<qint64> ids;
    for (QJsonValue p : list)
      ids.insert(p["id"].toInteger());
    for (auto id : rows.keys())
      if (session != token || !ids.contains(id))
        delete rows.take(id);
    session = token;
    for (QJsonValue p : list) {
      auto id = p["id"].toInteger();
      if (!rows.contains(id)) {
        auto row = new PlayerRow([this, id, token](QString verb) {
          if (session == token && rows.contains(id))
            dispatch(
                {{"session_id", token}, {"player_id", id}, {"action", verb}});
        });
        rows.insert(id, row);
        layout->addWidget(row);
      }
      rows[id]->refresh(p);
    }
    setVisible(selected && !rows.empty());
    if (!rows.empty())
      setFixedHeight(qMin(3, int(rows.size())) *
                     rows.constBegin().value()->sizeHint().height());
  }
};
