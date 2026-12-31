#include <QtWidgets>
#include <QLocalServer>
#include <QLocalSocket>
#include <QtEndian>
#include <cstdio>
#include <memory>
#include "../bridge.hpp"
#include "../live_presentation.hpp"

static void waitFor(int ms) {
  QEventLoop loop;
  QTimer::singleShot(ms, &loop, &QEventLoop::quit);
  loop.exec();
}
static bool until(std::function<bool()> ready, int ms = 1500) {
  QElapsedTimer time;
  time.start();
  while (!ready() && time.elapsed() < ms) waitFor(10);
  return ready();
}
static QByteArray frame(QJsonObject object) {
  const auto body = QJsonDocument(object).toJson(QJsonDocument::Compact);
  QByteArray output("VOWA"); output.resize(8);
  qToBigEndian<quint32>(body.size(), output.data() + 4);
  output += body;
  return output;
}
int main(int argc, char **argv) {
  QApplication app(argc, argv);
  QTemporaryDir directory;
  if (!directory.isValid()) return 1;
  QLocalServer server;
  if (!server.listen(directory.filePath("synthetic.sock"))) return 2;
  int status = 0, replies = 0, calls = 0, errors = 0;
  QStringList actions;
  QObject::connect(&server, &QLocalServer::newConnection, &server, [&] {
    while (auto peer = server.nextPendingConnection()) {
      auto buf = std::make_shared<QByteArray>();
      auto read = [&, peer, buf] {
        *buf += peer->readAll();
        if (buf->size() < 8) return;
        const auto n = qFromBigEndian<quint32>(buf->constData() + 4);
        if (buf->left(4) != "VOWA" || n > 4096 || buf->size() > 8 + qsizetype(n)) {
          ++errors; peer->abort(); return;
        }
        if (buf->size() != 8 + qsizetype(n)) return;
        const auto payload = buf->mid(8);
        if (payload == "\"Status\"") ++status;
        else actions.append(QJsonDocument::fromJson(payload).object()["Action"].toString());
        peer->write(frame({{"State", QJsonObject{{"reply", status + int(actions.size())}}}}));
        buf->clear();
      };
      QObject::connect(peer, &QLocalSocket::readyRead, peer, read);
      QObject::connect(peer, &QLocalSocket::disconnected, peer, &QObject::deleteLater);
      if (peer->bytesAvailable()) read();
    }
  });
  QWidget owner;
  Bridge bridge(directory.filePath("synthetic.sock"));
  bridge.state = [&](QJsonObject) { ++replies; };
  bridge.error = [&](QString) { ++errors; };
  VisibleStatusPoll presentation(owner, [&] { ++calls; bridge.poll(); });
  waitFor(500);
  if (calls || status || replies || errors) return 3;
  owner.show();
  if (!until([&] { return status >= 2 && replies >= 2; }) || errors) return 4;
  owner.hide();
  if (!until([&] { return replies == status; })) return 5;
  const int hiddenCalls = calls, hiddenStatus = status;
  waitFor(900);
  if (calls != hiddenCalls || status != hiddenStatus || errors) return 6;
  // Accepted actions remain live even with no periodic status refresh.
  bridge.send("hidden-action");
  if (!until([&] { return actions.size() == 1 && replies == status + 1; }) ||
      actions != QStringList{"hidden-action"} || errors || calls != hiddenCalls) return 7;
  waitFor(500);
  if (calls != hiddenCalls || status != hiddenStatus) return 8;
  owner.show();
  if (calls != hiddenCalls + 1 || !until([&] { return status > hiddenStatus; }) || errors) return 9;
  owner.showMinimized();
  if (!owner.isMinimized() || !until([&] { return replies == status + 1; })) return 10;
  const int minimizedCalls = calls, minimizedStatus = status;
  waitFor(900);
  if (calls != minimizedCalls || status != minimizedStatus || errors) return 11;
  owner.showNormal();
  if (owner.isMinimized() || calls != minimizedCalls + 1 ||
      !until([&] { return status > minimizedStatus; }) || errors) return 12;
  owner.hide();
  if (!until([&] { return replies == status + 1; }) || actions != QStringList{"hidden-action"}) return 13;
  const int last = calls;
  waitFor(500);
  if (calls != last || errors) return 14;
  std::fprintf(stderr,"VOW_VISIBLE_STATUS_POLL PASS initially hidden, shown cadence, hidden zero, hidden action, minimized zero, immediate restores, no duplicate action\n");
  return 0;
}
