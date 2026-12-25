#pragma once
#include <QtCore>
#include <QLocalSocket>
#include <QtEndian>
#include <functional>
#include <utility>

// One request per connection. A failed action is never replayed: once the
// whole frame was accepted by Qt, daemon application is unknown until a
// complete reply arrives. Pending requests that never started are explicit.
class Bridge : public QObject {
  static constexpr qsizetype maxRequest = 4 * 1024; // daemon REQUEST_LIMIT
  static constexpr qsizetype maxReply = 1024 * 1024;
  // At most 32 pending frames plus the one admitted request. Combined
  // with maxRequest this bounds the pending payload to 128 KiB.
  static constexpr qsizetype maxQueuedActions = 32;
  QLocalSocket socket;
  QQueue<QByteArray> queue;
  QTimer timeout;
  QByteArray reply, frame;
  qsizetype accepted = 0;
  quint64 generation = 0;
  bool busy = false, actionInFlight = false, writing = false;
  bool callbackActive = false, repollRequested = false;
  const QString endpoint;

  void finish() {
    busy = false;
    timeout.stop();
    socket.abort();
    frame.clear();
    reply.clear();
    accepted = 0;
    actionInFlight = false;
    writing = false;
  }
  void completeCallback() {
    callbackActive = false;
    if (std::exchange(repollRequested, false) || !queue.empty())
      QTimer::singleShot(0, this, [this] { poll(); });
  }
  void fail(QString reason) {
    if (!busy) return;
    if (actionInFlight) {
      if (writing || accepted == frame.size()) reason += " · Action result unknown (not retried)";
      else if (accepted == 0) reason += " · Action not sent";
      else reason += " · Action frame incomplete (not retried)";
    }
    if (!queue.empty()) reason += QString(" · %1 queued action(s) not sent").arg(queue.size());
    queue.clear();
    finish();
    QPointer<Bridge> self(this); callbackActive = true;
    if (error) error(reason);
    if (self) completeCallback();
  }
  void writePending() {
    if (!busy || writing || socket.state() != QLocalSocket::ConnectedState || accepted == frame.size()) return;
    writing = true;
    const auto request = generation;
    QPointer<Bridge> self(this);
    const auto remaining = frame.size() - accepted;
    const auto outgoing = frame; // keep bytes alive through synchronous signals
    const auto n = socket.write(outgoing.constData() + accepted, remaining);
    if (!self || generation != request || !busy) return; // synchronous error retired it
    writing = false;
    if (n < 0 || n > remaining) { fail("Audio service write failed"); return; }
    accepted += n;
  }
  void readReply() {
    if (!busy) return;
    reply += socket.readAll();
    if (reply.size() < 8) return;
    const auto n = qFromBigEndian<quint32>(reply.constData() + 4);
    if (reply.left(4) != "VOWA" || n > maxReply || reply.size() > 8 + qsizetype(n)) {
      fail("Incompatible service"); return;
    }
    if (reply.size() < 8 + qsizetype(n)) return;
    if (accepted != frame.size()) { fail("Response before complete request"); return; }
    QJsonParseError parse;
    const auto doc = QJsonDocument::fromJson(reply.mid(8, n), &parse);
    if (parse.error != QJsonParseError::NoError || !doc.isObject()) {
      fail("Invalid service response"); return;
    }
    const auto res = doc.object();
    if (!res.value("State").isObject() && !res.value("Rejected").isString()) {
      fail("Invalid service response"); return;
    }
    finish();
    QPointer<Bridge> self(this); callbackActive = true;
    if (res.value("State").isObject()) { if (state) state(res["State"].toObject()); }
    else if (error) error(res["Rejected"].toString());
    // Reentrant sends queue work; reconnect only after the socket callback
    // has returned, not during the previous disconnected/error signal.
    if (self) completeCallback();
  }

public:
  std::function<void(QJsonObject)> state;
  std::function<void(QString)> error;
  explicit Bridge(QString path = QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation) + "/vow/control.sock")
      : endpoint(std::move(path)) {
    timeout.setSingleShot(true);
    socket.setReadBufferSize(maxReply + 8);
    connect(&timeout, &QTimer::timeout, this, [this] { fail("Audio service timed out"); });
    connect(&socket, &QLocalSocket::connected, this, [this] { writePending(); });
    connect(&socket, &QLocalSocket::bytesWritten, this, [this](qint64) { writePending(); });
    connect(&socket, &QLocalSocket::errorOccurred, this, [this](QLocalSocket::LocalSocketError e) {
      if (!busy) return;
      const auto request = generation; QPointer<Bridge> self(this);
      if (e == QLocalSocket::PeerClosedError && socket.bytesAvailable()) readReply();
      if (self && busy && generation == request) fail("Audio service unavailable");
    });
    connect(&socket, &QLocalSocket::disconnected, this, [this] {
      if (!busy) return;
      const auto request = generation; QPointer<Bridge> self(this);
      if (socket.bytesAvailable()) readReply();
      if (self && busy && generation == request) fail("Audio service disconnected before a complete response");
    });
    connect(&socket, &QLocalSocket::readyRead, this, [this] { readReply(); });
  }
  void send(QJsonValue action) {
    auto body = QJsonDocument(QJsonObject{{"Action", action}}).toJson(QJsonDocument::Compact);
    if (body.size() > maxRequest) {
      if (error) error("Action exceeds service request limit (not sent)");
      return;
    }
    if (queue.size() >= maxQueuedActions) {
      // Do not silently discard an accepted command, reorder it, or
      // automatically retry a rejected action. The caller can try again.
      if (error) error("Audio service action queue full (not sent)");
      return;
    }
    queue.enqueue(std::move(body));
    poll();
  }
  void poll() {
    if (callbackActive) { repollRequested = true; return; }
    if (busy) return;
    busy = true;
    const auto request = ++generation;
    QPointer<Bridge> self(this);
    reply.clear();
    accepted = 0;
    actionInFlight = !queue.empty();
    const QByteArray body = actionInFlight ? queue.dequeue() : QByteArray("\"Status\"");
    frame = "VOWA";
    frame.resize(8);
    qToBigEndian<quint32>(body.size(), frame.data() + 4);
    frame += body;
    timeout.start(1500);
    socket.connectToServer(endpoint);
    if (self && generation == request && busy) writePending(); // covers synchronous connection
  }
};
