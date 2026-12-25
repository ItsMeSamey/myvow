#pragma once
#include <QtWidgets>

class Switch final : public QCheckBox {
  QVariantAnimation animation;
  double fraction = 0;

public:
  explicit Switch(const QString &text = {}) : QCheckBox(text) {
    setCursor(Qt::PointingHandCursor);
    setSizePolicy(QSizePolicy::Preferred, QSizePolicy::Fixed);
    animation.setDuration(145);
    animation.setEasingCurve(QEasingCurve::OutCubic);
    connect(&animation, &QVariantAnimation::valueChanged, this,
            [this](const QVariant &v) {
              fraction = v.toDouble();
              update();
            });
    connect(this, &QCheckBox::toggled, this, [this](bool on) {
      animation.stop();
      if (!isVisible()) {
        fraction = on ? 1 : 0;
        update();
        return;
      }
      animation.setStartValue(fraction);
      animation.setEndValue(on ? 1. : 0.);
      animation.start();
    });
  }
  QSize sizeHint() const override {
    return {text().isEmpty() ? 42
                             : fontMetrics().horizontalAdvance(text()) + 56,
            qMax(fontMetrics().height() + 8, 30)};
  }
  QSize minimumSizeHint() const override { return sizeHint(); }

protected:
  bool hitButton(const QPoint &p) const override { return rect().contains(p); }
  void paintEvent(QPaintEvent *) override {
    QPainter painter(this);
    auto pal = palette();
    QRect slot(width() - 40, (height() - 20) / 2, 38, 20);
    auto idle = pal.color(QPalette::Text),
         active = pal.color(QPalette::Highlight);
    idle.setAlpha(100);
    painter.fillRect(slot, idle);
    active.setAlphaF(fraction);
    painter.fillRect(slot, active);
    painter.fillRect(
        QRect(slot.x() + 3 + qRound(fraction * 18), slot.y() + 3, 14, 14),
        isChecked() ? pal.highlightedText() : pal.window());
    if (hasFocus() || underMouse()) {
      painter.setPen(pal.color(QPalette::Highlight));
      painter.drawRect(slot.adjusted(-2, -2, 1, 1));
    }
    painter.setPen(pal.color(QPalette::WindowText));
    painter.drawText(rect().adjusted(0, 0, -48, 0),
                     Qt::AlignLeft | Qt::AlignVCenter, text());
  }
};

// Use the enabled unit files as the source of truth even when another tool
// changes login behavior while the window is open.
class LoginSettings final : public QObject {
  QProcess command;
  QTimer deadline;
  Switch *background, *window;
  QLabel *error;
  bool reading = false;
  bool busy = false;
  void run(QStringList args) {
    busy = true;
    background->setEnabled(false);
    window->setEnabled(false);
    args.prepend("--user");
    deadline.start(6500);
    command.start("systemctl", args);
  }
  void failure(QString reason) {
    busy = false;
    deadline.stop();
    error->setText(reason);
    error->setVisible(true);
  }
  void change(bool on, QStringList units) {
    if (busy)
      return;
    error->hide();
    units.prepend(on ? "enable" : "disable");
    reading = false;
    run(units);
  }

public:
  LoginSettings(Switch *service, Switch *gui, QLabel *message)
      : background(service), window(gui), error(message) {
    deadline.setSingleShot(true);
    connect(&deadline, &QTimer::timeout, this, [this] { command.kill(); });
    connect(&command, &QProcess::errorOccurred, this,
            [this](QProcess::ProcessError e) {
              if (e == QProcess::FailedToStart)
                failure("Could not start systemctl.");
            });
    connect(
        &command, &QProcess::finished, this,
        [this](int code, QProcess::ExitStatus status) {
          deadline.stop();
          busy = false;
          auto lines = QString::fromUtf8(command.readAllStandardOutput())
                           .trimmed()
                           .split('\n');
          auto reason =
              QString::fromUtf8(command.readAllStandardError()).trimmed();
          if (!reading) {
            if (code != 0 || status != QProcess::NormalExit)
              failure(reason.isEmpty() ? "Could not change login settings."
                                       : reason);
            refresh();
            return;
          }
          if (lines.size() != 2 || status != QProcess::NormalExit ||
              !std::all_of(lines.begin(), lines.end(), [](const QString &s) {
                return s == "disabled" || s == "enabled";
              })) {
            failure(reason.isEmpty() ? "Check the myvow user services."
                                     : reason);
            return;
          }
          window->setChecked(lines[1] == "enabled");
          background->setChecked(lines[0] == "enabled" || window->isChecked());
          background->setEnabled(true);
          window->setEnabled(background->isChecked());
        });
    connect(background, &QCheckBox::clicked, this, [this](bool on) {
      QStringList units{"myvow.service"};
      if (!on)
        units << "myvow-window.service";
      change(on, units);
    });
    connect(window, &QCheckBox::clicked, this, [this](bool on) {
      QStringList units{"myvow-window.service"};
      if (on)
        units << "myvow.service";
      change(on, units);
    });
  }
  void refresh() {
    if (busy)
      return;
    reading = true;
    run({"is-enabled", "myvow.service", "myvow-window.service"});
  }
};
class Preferences final : public QWidget {
  QSettings store{"ItsMeSamey", "myvow"};
  QVBoxLayout *rows;
  LoginSettings *login;
  void heading(const QString &name) {
    auto text = new QLabel(name);
    auto f = text->font();
    f.setWeight(QFont::DemiBold);
    f.setPointSizeF(f.pointSizeF() + 1);
    text->setFont(f);
    rows->addWidget(text);
  }
  Switch *add(QString icon, QString title) {
    auto row = new QHBoxLayout;
    auto image = new QLabel;
    image->setProperty("vowThemeIcon", icon);
    image->setPixmap(QIcon::fromTheme(icon).pixmap(18));
    image->setFixedWidth(24);
    row->addWidget(image);
    auto control = new Switch(title);
    row->addWidget(control, 1);
    rows->addLayout(row);
    return control;
  }
  void local(QString key, QString icon, QString text) {
    auto toggle = add(icon, text);
    toggle->setChecked(enabled(key));
    connect(toggle, &Switch::clicked, this, [this, key](bool on) {
      store.setValue(key, on);
      store.sync();
      if (changed)
        changed();
    });
  }

public:
  std::function<void()> changed;
  std::function<void()> back;
  bool enabled(const QString &key) const {
    return store.value(key, true).toBool();
  }
  QSize initialSize() const {
    QSize standard(824, 510);
    return enabled("restoreSize") ? store.value("windowSize", standard).toSize()
                                  : standard;
  }
  void saveSize(QSize size) {
    if (enabled("restoreSize"))
      store.setValue("windowSize", size);
    else
      store.remove("windowSize");
  }
  void refresh() { login->refresh(); }
  Preferences() {
    rows = new QVBoxLayout(this);
    rows->setContentsMargins(22, 18, 24, 16);
    rows->setSpacing(9);
    auto head = new QHBoxLayout;
    auto title = new QLabel("Settings");
    auto font = title->font();
    font.setPointSize(16);
    font.setWeight(QFont::DemiBold);
    title->setFont(font);
    head->addWidget(title, 1);
    auto close = new QPushButton(QIcon::fromTheme("go-previous"), "Back");
    close->setShortcut(QKeySequence(Qt::Key_Escape));
    connect(close, &QPushButton::clicked, this, [this] { back(); });
    head->addWidget(close);
    rows->addLayout(head);
    rows->addSpacing(10);
    heading("Startup");
    auto service = add("system-run", "Start the audio service at login");
    auto gui = add("window-new", "Open the window at login");
    auto error = new QLabel;
    error->setTextFormat(Qt::PlainText);
    error->setWordWrap(true);
    error->hide();
    rows->addWidget(error);
    login = new LoginSettings(service, gui, error);
    login->setParent(this);
    rows->addSpacing(10);
    heading("Window");
    local("restoreSize", "view-restore", "Remember window size");
    local("players", "media-playback-start", "Show media controls");
    local("history", "network-wireless", "Show connection history");
    rows->addStretch(1);
    auto help = new QLabel("Closing the window keeps audio running.");
    help->setWordWrap(true);
    rows->addWidget(help);
  }
};

inline void fadePage(QStackedWidget *stack) {
  auto effect = new QGraphicsOpacityEffect(stack);
  stack->setGraphicsEffect(effect);
  auto fade = new QPropertyAnimation(effect, "opacity", effect);
  fade->setDuration(145);
  fade->setStartValue(0.35);
  fade->setEndValue(1.);
  fade->setEasingCurve(QEasingCurve::OutCubic);
  QObject::connect(fade, &QPropertyAnimation::finished, stack,
                   [effect] { effect->setEnabled(false); });
  fade->start(QAbstractAnimation::DeleteWhenStopped);
}
