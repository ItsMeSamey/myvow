#include "media.hpp"
#include "mixer.hpp"
#include "preferences.hpp"
#include "theme_watcher.hpp"
#include <QLocalSocket>
#include <QtEndian>
#include <QtWidgets>
using O = QJsonObject;
using J = QJsonValue;
class Bridge : public QObject {
  QLocalSocket socket;
  QQueue<QByteArray> queue;
  QTimer timeout;
  QByteArray reply;
  bool busy = false;
  void finish() {
    busy = false;
    timeout.stop();
    socket.abort();
  }
  void fail(QString e) {
    if (busy) {
      finish();
      queue.clear();
      error(e);
    }
  }

public:
  std::function<void(O)> state;
  std::function<void(QString)> error;
  Bridge() {
    timeout.setSingleShot(true);
    connect(&timeout, &QTimer::timeout, this,
            [this] { fail("Audio service timed out"); });
    connect(&socket, &QLocalSocket::errorOccurred, this,
            [this] { fail("Audio service unavailable"); });
    connect(&socket, &QLocalSocket::readyRead, this, [this] {
      reply += socket.readAll();
      if (reply.size() < 8)
        return;
      auto n = qFromBigEndian<quint32>(reply.constData() + 4);
      if (reply.left(4) != "VOWA" || n > 1024 * 1024)
        return fail("Incompatible service");
      if (reply.size() < 8 + n)
        return;
      auto res = QJsonDocument::fromJson(reply.mid(8, n)).object();
      finish();
      if (res.contains("State"))
        state(res["State"].toObject());
      else
        error(res["Rejected"].toString("Invalid response"));
      if (!queue.empty())
        QTimer::singleShot(0, this, [this] { poll(); });
    });
  }
  void send(J action) {
    queue.enqueue(
        QJsonDocument(O{{"Action", action}}).toJson(QJsonDocument::Compact));
    poll();
  }
  void poll() {
    if (busy)
      return;
    busy = true;
    reply.clear();
    timeout.start(1500);
    QByteArray body =
        queue.empty() ? QByteArray("\"Status\"") : queue.dequeue();
    QByteArray frame("VOWA");
    frame.resize(8);
    qToBigEndian<quint32>(body.size(), frame.data() + 4);
    socket.connectToServer(
        QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation) +
        "/vow/control.sock");
    if (busy)
      socket.write(frame + body);
  }
};
QLabel *label(QString text = "", int size = 0) {
  auto l = new QLabel(text);
  l->setTextFormat(Qt::PlainText);
  if (size) {
    auto f = l->font();
    f.setPointSize(size);
    f.setWeight(QFont::DemiBold);
    l->setFont(f);
  }
  l->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
  return l;
}
QPushButton *button(QString icon, QString title, bool compact = false) {
  auto b = new QPushButton(QIcon::fromTheme(icon), compact ? "" : title);
  b->setAccessibleName(title);
  b->setToolTip(title);
  if (compact)
    b->setFixedWidth(36);
  return b;
}
QComboBox *combo(QStringList items = {}) {
  auto b = new QComboBox;
  b->addItems(items);
  b->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Fixed);
  b->setMaxVisibleItems(10);
  return b;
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
  void record(QString key, J rtt) {
    if (key != session) {
      session = key;
      samples.clear();
      clock.invalidate();
    }
    if (clock.isValid() && clock.elapsed() < 350)
      return;
    clock.restart();
    samples.append(rtt.toDouble(-1));
    if (samples.size() > 90)
      samples.removeFirst();
    update();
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
class AppMark : public QLabel {
  void updateIcon() {
    QFile file(":/myvow.svg");
    if (!file.open(QIODevice::ReadOnly)) return;
    auto svg = file.readAll();
    const auto palette = qApp->palette();
    const auto accent = palette.color(QPalette::Active, QPalette::Accent);
    if (accent.isValid() && accent.alpha() == 255 && accent.lightness() > 70)
      svg.replace("white", accent.name().toLatin1());
    QPixmap image;
    if (!image.loadFromData(svg, "SVG")) return;
    const QIcon icon(image);
    qApp->setWindowIcon(icon);
    setPixmap(icon.pixmap(QSize(30, 30), devicePixelRatioF()));
  }

  bool event(QEvent *event) override {
    if (event->type() == QEvent::PaletteChange ||
        event->type() == QEvent::DevicePixelRatioChange)
      updateIcon();
    return QLabel::event(event);
  }

public:
  AppMark() { updateIcon(); }
};

class Window : public QWidget {
  LinkHistory *history = new LinkHistory;
  QLabel *loss = label(), *late = label(), *gaps = label();
  Players media;
  Bridge bridge;
  O data, link, prefs, profile;
  QString id, active;
  QListWidget peers;
  QWidget settings, request;
  QTabBar tabs;
  QStackedWidget pages;
  QLabel *title = label("", 16), *status = label(), *notice = label();
  QPushButton *join = button("network-connect", "Connect"),
              *forget = button("edit-delete", "Forget device", true);
  Switch send{"Send audio"}, receive{"Play peer audio"},
      phones{"Using headphones"};
  QComboBox *input = combo(), *output = combo(),
            *direction = combo({"Outgoing", "Incoming"}),
            *codec = combo({"LC3", "Opus", "FLAC", "LDAC"}),
            *rate = combo({"Adaptive", "32 kb/s", "64 kb/s", "96 kb/s",
                           "128 kb/s", "160 kb/s"}),
            *channels = combo({"Auto", "Stereo", "Mono"}),
            *signal = combo({"Music", "Voice", "Auto"});
  Level protection{0, 100};
  QString profilePeer;
  Preferences *options = new Preferences;
  QStackedWidget *views = new QStackedWidget;
  QPushButton *gear = button("configure", "Settings");
  QLabel *signalLabel = new QLabel("Opus signal");
  QLabel *hint = new QLabel;
  bool previousRequest = false;
  void openSettings(bool show) {
    if (views->currentIndex() == int(show))
      return;
    views->setCurrentIndex(show);
    gear->setChecked(show);
    if (show)
      options->refresh();
    fadePage(views);
  }
  void closeEvent(QCloseEvent *event) override {
    if (!isMaximized())
      options->saveSize(size());
    QWidget::closeEvent(event);
  }
  Level gain{100, 200};
  QString gainPeer;
  StreamMixer mixer;
  QLabel *prompt = label();
  QPushButton *yes = button("dialog-ok", "Accept"),
              *no = button("dialog-cancel", "Decline");
  QTimer poll;
  QElapsedTimer warning;
  void action(QString name, O fields) { bridge.send(O{{name, fields}}); }
  void edit(QString name, O fields) {
    fields["peer_id"] = id;
    action(name, fields);
  }
  void route(QString field, bool enabled) {
    if (active == id)
      edit("SetPeer" + field, {{"enabled", enabled}});
    else
      edit("SetSavedPeerAudio", {{"edit", O{{field, enabled}}}});
  }
  void respond(bool accept) {
    J c = data.value("capture_request");
    if (c.isObject())
      action("RespondCapture", {{"session_id", c["session_id"]},
                                {"request_id", c["request_id"]},
                                {"allow", accept},
                                {"with_headphones", phones.isChecked()}});
    else
      action("Respond", {{"offer_id", data.value("pending")["id"]},
                         {"decision", accept ? "Accept" : no->text()}});
  }
  const QStringList codecIds{"Lc3", "Opus", "Flac", "Ldac"};
  QString codecName(const J &value) const {
    const int index = codecIds.indexOf(value.toString());
    return index < 0 ? value.toString() : codec->itemText(index);
  }
  void saveCodec() {
    profile["codec"] = codecIds.at(codec->currentIndex());
    if (codec->currentIndex() < 2) {
      bool opus = codec->currentIndex() == 1;
      profile[opus ? "opus_bitrate_kbps" : "lc3_bitrate_kbps"] =
          rate->currentData().toInt();
      profile[opus ? "opus_channels" : "lc3_channels"] =
          channels->currentText();
      profile["opus_signal"] = signal->currentText();
    }
    edit("SetPeerCodecProfile", {{"owner", prefs.value("owner")},
                                 {"incoming", direction->currentIndex() == 1},
                                 {"preference", profile}});
  }
  void codecOptions() {
    int index = codec->currentIndex();
    bool fixed = index >= 2;
    rate->setEnabled(!fixed);
    channels->setEnabled(!fixed);
    signal->setVisible(index == 1);
    signalLabel->setVisible(index == 1);
    hint->setText(
        QStringList{"Low delay for everyday listening.",
                    "Select music, voice or automatic detection.",
                    "Lossless stereo at 48 kHz. Bitrate follows the audio.",
                    "High-quality stereo at 990 kb/s. Use a reliable network."}
            .value(index));
    if (rate->view()->isVisible()) return;
    rate->clear();
    if (fixed) {
      rate->addItem(index == 2 ? "Variable" : "990 kb/s");
      channels->setCurrentText("Stereo");
      return;
    }
    bool opus = index == 1;
    rate->addItem("Adaptive", 0);
    for (int n : {32, 64, 96, 128, 160, 192, 256, 320, 512})
      if (opus || n <= 160)
        rate->addItem(QString("%1 kb/s").arg(n), n);
    int target = profile[opus ? "opus_bitrate_kbps" : "lc3_bitrate_kbps"].toInt();
    rate->setCurrentIndex(qMax(0, rate->findData(target)));
    channels->setCurrentText(
        profile[opus ? "opus_channels" : "lc3_channels"].toString("Auto"));
    signal->setCurrentText(profile["opus_signal"].toString("Music"));
  }
  void showCodec() {
    int sender =
        prefs.value("local_sender").toInt() ^ direction->currentIndex();
    auto entry = prefs.value("desired")["codec_profiles"][sender];
    profile = entry["preference"].toObject();
    if (entry["revision"].toInteger() == 0)
      profile["opus_signal"] = "Auto";
    if (profile["codec"] == "Pcm16") profile["codec"] = "Flac";
    codec->setCurrentIndex(
        qMax(0, codecIds.indexOf(profile.value("codec").toString())));
    codecOptions();
  }
  void devices(QComboBox *box, QString key, J selected) {
    if (box->view()->isVisible())
      return;
    auto list = data.value("devices")[key].toArray();
    if (box->property("list").toJsonArray() != list || !box->count()) {
      box->setProperty("list", list);
      box->clear();
      box->addItem("Automatic", "");
      for (J d : list)
        box->addItem((d["kind"] == "Monitor" ? "Desktop · " : "") +
                         d["label"].toString(),
                     d["name"].toString());
    }
    box->setCurrentIndex(qMax(0, box->findData(selected.toString())));
    box->setToolTip(box->currentText());
  }
  void render() {
    J live = data.value("live"), pending = data.value("pending"),
      capture = data.value("capture_request");
    link = live.toObject();
    if (link.empty())
      link = data.value("recovering").toObject();
    if (link.empty())
      link = data.value("selected").toObject();
    auto previous = active;
    active = link.value("peer")["id"].toString();
    QMap<QString, QString> names;
    QSet<QString> saved, near;
    for (J p : data.value("known_peers").toArray()) {
      saved.insert(p["id"].toString());
      names[p["id"].toString()] = p["name"].toString();
    }
    for (J p : data.value("peers").toArray()) {
      near.insert(p["id"].toString());
      names[p["id"].toString()] = p["name"].toString();
    }
    if (!active.isEmpty())
      names[active] = link.value("peer")["name"].toString();
    if (!names.contains(id) || (!active.isEmpty() && active != previous))
      id = active.isEmpty() ? names.keys().value(0) : active;
    QSignalBlocker block(peers);
    int row = 0;
    for (auto key : names.keys()) {
      auto item = peers.item(row++);
      if (!item)
        item = new QListWidgetItem(&peers);
      item->setData(Qt::UserRole, key);
      item->setText(names[key]);
      QString icon = key == active        ? "network-connect"
                     : near.contains(key) ? "phone"
                                          : "network-offline";
      if (item->data(Qt::UserRole + 1) != icon) {
        item->setIcon(QIcon::fromTheme(icon));
        item->setData(Qt::UserRole + 1, icon);
      }
      if (key == id)
        peers.setCurrentItem(item);
    }
    while (peers.count() > row)
      delete peers.takeItem(row);
    bool connected = !id.isEmpty() && active == id;
    title->setText(id.isEmpty() ? "Looking for devices…" : names.value(id));
    title->setToolTip(title->text());
    join->setVisible(!id.isEmpty());
    join->setText(connected ? "Disconnect" : "Connect");
    join->setToolTip(join->text());
    join->setIcon(
        QIcon::fromTheme(connected ? "network-disconnect" : "network-connect"));
    join->setEnabled(!pending.isObject() &&
                     (connected || (near.contains(id) && active.isEmpty())));
    forget->setVisible(saved.contains(id) && !connected);
    J stats = live["stats"];
    QString line =
        connected
            ? (live.isObject()
                   ? (stats["peer"].isString() ? "Connected" : "Connecting…")
                   : "Reconnecting…")
        : near.contains(id) ? "Nearby"
        : id.isEmpty() ? "Open VOW on your phone on the same Wi-Fi network."
                       : "Offline";
    if (connected && stats["rtt_ms"].isDouble())
      line += QString("    %1 ms RTT").arg(qRound(stats["rtt_ms"].toDouble()));
    if (connected && stats["tx_audio_encoding"].isArray())
      line += QString("    ↑ %1 %2 kb/s")
                  .arg(codecName(stats["tx_audio_encoding"][0]))
                  .arg(stats["tx_audio_encoding"][1].toInt() / 1000);
    if (connected && stats["rx_audio_encoding"]["bitrate_bps"].isDouble())
      line +=
          QString("    ↓ %1 %2 kb/s")
              .arg(codecName(stats["rx_audio_encoding"]["codec"]))
              .arg(stats["rx_audio_encoding"]["bitrate_bps"].toInt() / 1000);
    status->setText(line);
    status->setToolTip(line);
    history->record(live["session_id"].toString(), stats["rtt_ms"]);
    for (QWidget *w : QList<QWidget *>{history, loss, late, gaps})
      w->setVisible(connected && live.isObject() &&
                    options->enabled("history"));
    loss->setText(QString("%1 lost").arg(stats["lost_packets"].toInteger()));
    late->setText(QString("%1 late").arg(stats["late_packets"].toInteger()));
    gaps->setText(
        QString("%1 underruns").arg(stats["playback_underruns"].toInteger()));
    bool ask = capture.isObject() || (pending["direction"] == "Incoming" &&
                                      !data.value("approved").toBool());
    request.setVisible(capture.isObject() || pending.isObject());
    yes->setVisible(ask);
    no->setText(ask ? "Decline" : "Cancel");
    prompt->setText(capture.isObject() ? "Allow audio capture?"
                                       : pending["device"]["name"].toString() +
                                             (ask ? " wants to connect"
                                                  : " · Waiting for approval"));
    bool configured = saved.contains(id) || connected;
    settings.setVisible(configured ||
                        !data.value("local_streams").toArray().empty());
    const bool newlyConfigured = configured && !tabs.isTabEnabled(0);
    tabs.setTabEnabled(0, configured);
    tabs.setTabEnabled(1, configured);
    if (newlyConfigured) tabs.setCurrentIndex(0);
    if (!configured && settings.isVisible())
      tabs.setCurrentIndex(2);
    J audio = data.value("saved_audio")[id];
    auto dir = (connected ? J(data.value("direction")) : audio["direction"])
                   .toString("Send");
    send.setChecked(dir == "Send" || dir == "Duplex");
    receive.setChecked(dir == "Receive" || dir == "Duplex");
    phones.setChecked(data.value("headphones").toBool());
    phones.setVisible(connected && dir == "Duplex");
    devices(input, "captures",
            audio[dir == "Duplex" ? "duplex_capture" : "capture"]);
    devices(output, "outputs", data.value("output"));
    input->setEnabled(send.isChecked());
    output->setEnabled(receive.isChecked());

    prefs = data.value("saved_preferences")[id].toObject();
    pages.widget(1)->setEnabled(!prefs.empty());
    gain.sync("Playback boost", audio["playback_gain_percent"].toInt(100),
              id != gainPeer);
    gainPeer = id;
    mixer.sync(data, connected);
    protection.sync("Playback protection",
                    prefs.value("desired")["protection"]["value"].toInt(100),
                    id != profilePeer);
    profilePeer = id;
    showCodec();
    media.sync(live, connected && options->enabled("players"));
    if (ask && views->currentIndex() == 1 && !previousRequest)
      openSettings(false);
    previousRequest = ask;
    if (!warning.isValid() || warning.elapsed() > 3500) {
      QString msg;
      if (connected && stats["peer"].isString() && codec->currentIndex() >= 2 &&
          !live["linear_codecs_supported"].toBool())
        msg = "Update both devices for FLAC and LDAC. Using LC3 for "
              "compatibility.";
      for (auto v :
           QList<J>{live["audio_error"], live["route_notice"],
                    data.value("notice")["Error"],
                    data.value("peer_notice")["message"]["Error"],
                    data.value("discovery_error"), data.value("scan_error")})
        if (v.isString()) {
          msg = v.toString();
          break;
        }
      notice->setText(msg);
      notice->setToolTip(msg);
    }
  }

public:
  Window() {
    setWindowTitle("myvow");
    setMinimumSize(710, 490);
    resize(options->initialSize().boundedTo(
        screen()->availableGeometry().size() * 0.94));
    setStyleSheet(
        "QPushButton,QComboBox,QSpinBox{border:1px solid "
        "palette(mid);border-radius:0;background:palette(button);padding:6px "
        "9px} "
        "QPushButton#settings{border:0;text-align:left;padding:10px "
        "14px;background:transparent}"
        "QPushButton#settings:hover,QPushButton#settings:checked{background:"
        "palette(midlight)}"
        "QPushButton:hover,QComboBox:hover,QSpinBox:hover,QPushButton:focus,"
        "QComboBox:focus{border-color:palette(highlight)} "
        "QPushButton:pressed,QPushButton#primary:enabled{background:palette("
        "highlight);color:palette(highlighted-text)} "
        "QPushButton#primary:hover{border-color:palette(text)} "
        "QListWidget{border:0;background:transparent;outline:none} "
        "QListWidget::item{padding:11px 12px} "
        "QListWidget::item:selected{background:palette(highlight);color:"
        "palette(highlighted-text)} QTabBar::tab{padding:9px "
        "18px;border-bottom:2px solid transparent} "
        "QTabBar::tab:selected{border-color:palette(highlight)} "
        "QTabBar::tab:hover{background:palette(alternate-base)} "
        "QTabBar::tab:disabled{color:palette(mid)} "
        "QCheckBox{spacing:8px;padding:4px 0px}");
    auto root = new QHBoxLayout(this);
    root->setSpacing(0);
    root->setContentsMargins(0, 0, 0, 0);
    auto side = new QWidget;
    side->setAutoFillBackground(true);
    side->setBackgroundRole(QPalette::AlternateBase);
    root->addWidget(side, 1);
    auto rail = new QVBoxLayout(side);
    rail->setContentsMargins(0, 12, 0, 0);
    auto head = new QHBoxLayout;
    head->setContentsMargins(14, 0, 10, 10);
    rail->addLayout(head);
    auto mark = new AppMark;

    head->addWidget(mark);
    head->addWidget(label("Devices", 12), 1);
    auto refresh = button("view-refresh", "Refresh devices and audio", true);
    head->addWidget(refresh);
    rail->addWidget(&peers);
    peers.setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    peers.setTextElideMode(Qt::ElideRight);
    auto devicePage = new QWidget;
    views->addWidget(devicePage);
    views->addWidget(options);
    root->addWidget(views, 2);
    auto body = new QVBoxLayout(devicePage);
    body->setContentsMargins(22, 18, 22, 12);
    body->setSpacing(10);

    auto top = new QHBoxLayout;
    body->addLayout(top);
    top->addWidget(title, 1);
    top->addWidget(forget);
    top->addWidget(join);
    join->setObjectName("primary");
    body->addWidget(status);
    auto req = new QHBoxLayout(&request);
    req->setContentsMargins(0, 0, 0, 0);
    req->addWidget(prompt, 1);
    req->addWidget(no);
    req->addWidget(yes);
    body->addWidget(&request);
    auto controls = new QVBoxLayout(&settings);
    controls->setContentsMargins(0, 0, 0, 0);
    body->addWidget(&settings);
    tabs.setExpanding(false);
    tabs.setDrawBase(false);
    tabs.addTab("Audio");
    tabs.addTab("Encoding");
    tabs.addTab("Mixer");
    controls->addWidget(&tabs);
    controls->addWidget(&pages);
    auto page = [&] {
      auto w = new QWidget;
      pages.addWidget(w);
      auto g = new QGridLayout(w);
      g->setContentsMargins(0, 10, 0, 0);
      g->setVerticalSpacing(12);
      g->setColumnStretch(1, 1);
      g->setHorizontalSpacing(16);

      return g;
    };
    codec->setItemData(2, "Lossless stereo · 48 kHz", Qt::ToolTipRole);
    codec->setItemData(3, "990 kb/s stereo · 48 kHz", Qt::ToolTipRole);
    auto grid = page();
    send.setToolTip("Share the selected source");
    receive.setToolTip("Play audio from this device");
    grid->addWidget(&send, 0, 0);
    grid->addWidget(input, 0, 1);
    grid->addWidget(&receive, 1, 0);
    grid->addWidget(output, 1, 1);
    grid->addWidget(new QLabel("Playback boost"), 2, 0);
    grid->addWidget(&gain, 2, 1);
    grid->addWidget(&phones, 3, 0, 1, 2);
    grid->setRowStretch(4, 1);
    grid->addWidget(history, 5, 0, 1, 2);
    auto metrics = new QHBoxLayout;
    late->setAlignment(Qt::AlignCenter);
    gaps->setAlignment(Qt::AlignRight | Qt::AlignVCenter);
    for (auto l : {loss, late, gaps})
      metrics->addWidget(l, 1);
    grid->addLayout(metrics, 6, 0, 1, 2);
    grid = page();
    grid->setVerticalSpacing(9);
    grid->addWidget(new QLabel("Stream"), 0, 0);
    grid->addWidget(direction, 0, 1);
    grid->addWidget(new QLabel("Codec"), 1, 0);
    grid->addWidget(codec, 1, 1);
    grid->addWidget(new QLabel("Bitrate"), 2, 0);
    grid->addWidget(rate, 2, 1);
    grid->addWidget(new QLabel("Channels"), 3, 0);
    grid->addWidget(channels, 3, 1);
    grid->addWidget(signalLabel, 4, 0);
    grid->addWidget(signal, 4, 1);
    grid->addWidget(new QLabel("Playback protection"), 5, 0);
    protection.setToolTip(
        "Higher protection trades some latency for smoother playback.");
    grid->addWidget(&protection, 5, 1);
    grid->setRowStretch(6, 1);
    hint->setWordWrap(true);
    grid->addWidget(hint, 7, 0, 1, 2);
    pages.addWidget(&mixer);
    mixer.dispatch = [this](QString command, O payload) {
      action(command, payload);
    };
    body->setStretchFactor(&settings, 1);
    media.dispatch = [this](O payload) { action("MediaAction", payload); };
    rail->addWidget(&media);
    body->addWidget(notice);
    rail->addWidget(gear);
    gear->setObjectName("settings");
    gear->setShortcut(QKeySequence("Ctrl+,"));
    gear->setCheckable(true);
    connect(gear, &QPushButton::clicked, this,
            [this](bool on) { openSettings(on); });
    options->back = [this] { openSettings(false); };
    options->changed = [this] { render(); };
    connect(&peers, &QListWidget::itemClicked, this,
            [this] { openSettings(false); });
    connect(&peers, &QListWidget::itemActivated, this,
            [this] { openSettings(false); });
    connect(&pages, &QStackedWidget::currentChanged, this, [this] {
      if (isVisible())
        fadePage(&pages);
    });
    connect(&peers, &QListWidget::currentItemChanged, this,
            [this](QListWidgetItem *item) {
              if (item) {
                id = item->data(Qt::UserRole).toString();
                render();
              }
            });
    connect(&tabs, &QTabBar::currentChanged, &pages,
            &QStackedWidget::setCurrentIndex);
    connect(refresh, &QPushButton::clicked, this, [this] {
      bridge.send("RefreshPeers");
      bridge.send("RefreshAudio");
    });
    connect(join, &QPushButton::clicked, this, [this] {
      if (id == active)
        action("Disconnect", {{"link_id", link.value("id")}});
      else
        edit("Connect", {});
    });
    connect(forget, &QPushButton::clicked, this, [this] {
      auto menu = new QMenu(this);
      menu->setAttribute(Qt::WA_DeleteOnClose);
      menu->addAction("Forget " + title->text(), this, [this, key = id] {
        action("Forget", {{"peer_id", key}});
      });
      menu->popup(forget->mapToGlobal(forget->rect().bottomLeft()));
    });
    connect(yes, &QPushButton::clicked, this, [this] { respond(true); });
    connect(no, &QPushButton::clicked, this, [this] { respond(false); });
    connect(&send, &QCheckBox::clicked, this,
            [this](bool on) { route("Send", on); });
    connect(&receive, &QCheckBox::clicked, this,
            [this](bool on) { route("Receive", on); });
    connect(&phones, &QCheckBox::clicked, this,
            [this](bool on) { bridge.send(O{{"SetHeadphones", on}}); });
    connect(input, &QComboBox::activated, this, [this](int index) {
      O o{{"name", index ? J(input->currentData().toString()) : J(J::Null)},
          {"duplex", receive.isChecked()}};
      if (id == active)
        edit("SetPeerInput", o);
      else
        edit("SetSavedPeerAudio", {{"edit", O{{"Source", o}}}});
    });
    connect(output, &QComboBox::activated, this, [this](int index) {
      bridge.send(O{{"SetOutput", index ? J(output->currentData().toString())
                                        : J(J::Null)}});
    });
    connect(direction, &QComboBox::activated, this, [this] { showCodec(); });
    for (auto c : {codec, rate, channels, signal})
      connect(c, &QComboBox::activated, this, [this, c] {
        if (c == codec)
          codecOptions();
        saveCodec();
      });
    gain.changed = [this](int n) {
      if (id == gainPeer)
        edit("SetPeerPlaybackGain", {{"percent", n}});
    };
    protection.changed = [this](int n) {
      if (id == profilePeer)
        edit("SetPeerAudioPreference", {{"field", "Protection"},
                                        {"owner", prefs.value("owner")},
                                        {"value", n}});
    };
    bridge.state = [this](O s) {
      data = s;
      render();
    };
    bridge.error = [this](QString e) {
      warning.restart();
      notice->setText(e);
      notice->setToolTip(e);
    };
    connect(&poll, &QTimer::timeout, this, [this] { bridge.poll(); });
    poll.start(400);
    render();
    bridge.poll();
  }
};
int main(int argc, char **argv) {
  // The user manager can start before the compositor imports its environment.
  if (argc > 1 && QByteArray(argv[1]) == "--login") {
    auto wayland = qEnvironmentVariable("WAYLAND_DISPLAY");
    if (qEnvironmentVariableIsEmpty("DISPLAY") &&
        (wayland.isEmpty() ||
         !QFileInfo::exists(
             QDir(qEnvironmentVariable("XDG_RUNTIME_DIR")).filePath(wayland))))
      return 75;
  }
  QApplication app(argc, argv);
  VowThemeWatcher theme;
  app.setApplicationVersion("0.1.0");
  app.setDesktopFileName("myvow");
  QProcess::startDetached("systemctl", {"--user", "start", "myvow.service"});
  Window window;
  theme.watchWindow(&window);
  window.show();
  return app.exec();
}
