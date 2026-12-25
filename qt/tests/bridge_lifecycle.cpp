// Synthetic local server only. No service, audio, network or real user state.
#include "../bridge.hpp"
#include <QLocalServer>
#include <cstdio>
#include <memory>

static QByteArray frame(QJsonObject obj) {
  const auto body = QJsonDocument(obj).toJson(QJsonDocument::Compact);
  QByteArray result("VOWA");result.resize(8);
  qToBigEndian<quint32>(body.size(), result.data()+4);
  return result + body;
}
static bool until(const std::function<bool()> &done) {
  QElapsedTimer clock;clock.start();
  while (!done() && clock.elapsed()<2500) { QCoreApplication::processEvents(); QThread::msleep(1); }
  return done();
}
int main(int argc, char **argv) {
  QCoreApplication app(argc, argv);
  QTemporaryDir privateDir(QDir::tempPath()+"/myvow-bridge-fixture.XXXXXX");
  if (!privateDir.isValid()) return 1;
  const auto endpoint = privateDir.filePath("fixture.sock");
  QLocalServer server;
  if (!server.listen(endpoint)) return 2;
  QStringList actions, errors;
  QList<int> completions;
  QPointer<QLocalSocket> waiting;
  QObject::connect(&server, &QLocalServer::newConnection, &server, [&] {
    while (auto *peer=server.nextPendingConnection()) {
      auto input=std::make_shared<QByteArray>();
      auto read=[&,peer,input] {
        *input+=peer->readAll();
        if(input->size()<8)return;
        const auto len=qFromBigEndian<quint32>(input->constData()+4);
        if(input->size()!=8+qsizetype(len))return;
        if(input->left(4)!="VOWA")return;
        const auto obj=QJsonDocument::fromJson(input->mid(8)).object();
        const auto action=obj.value("Action").toString();
        actions.append(action);input->clear();
        if(action=="lost" || action=="hold-queue") { waiting=peer; return; }
        const auto output=frame({{"State",QJsonObject{{"index",int(actions.size())}}}});
        peer->write(output.left(3));
        // Fragment the header and body on separate native turns. No sleeps
        // tied to the request's wall-clock timeout, and no real daemon.
        QTimer::singleShot(0,peer,[peer,output]{peer->write(output.mid(3,7));QTimer::singleShot(0,peer,[peer,output]{peer->write(output.mid(10));});});
      };
      QObject::connect(peer,&QLocalSocket::readyRead,peer,read);
      QObject::connect(peer,&QLocalSocket::disconnected,peer,&QObject::deleteLater);
      if(peer->bytesAvailable())read();
    }
  });
  Bridge bridge(endpoint);
  bridge.state=[&](QJsonObject state){
    completions.append(state.value("index").toInt());
    if(completions.size()==1) bridge.send("third"); // reentrant behind queued second
  };
  bridge.error=[&](QString error){errors.append(error);};
  bridge.send("first");bridge.send("second");
  // The client connect can complete asynchronously; the server's reads
  // cannot occur until the event loop starts.
  if(!until([&]{return completions.size()>=3||!errors.isEmpty();})||!errors.isEmpty()||
     actions!=QStringList{"first","second","third"}||completions!=QList<int>{1,2,3})return 3;
  bridge.send("lost");bridge.send("never-sent");
  if(!until([&]{return bool(waiting);}))return 4;
  waiting->write(QByteArray("VOWA\0\0\0\x20",8)+"{");waiting->disconnectFromServer();
  if(!until([&]{return !errors.isEmpty();})||errors.size()!=1||
     !errors.first().contains("Action result unknown")||!errors.first().contains("1 queued action(s) not sent")||
     actions!=QStringList{"first","second","third","lost"})return 5;
  bridge.send("deliberate");
  if(!until([&]{return completions.size()==4||errors.size()>1;})||errors.size()!=1||
     actions!=QStringList{"first","second","third","lost","deliberate"})return 6;
  const auto overhead = QJsonDocument(QJsonObject{{"Action",QString()}}).toJson(QJsonDocument::Compact).size();
  const QString limitAction(4096-overhead, QLatin1Char('a'));
  bridge.send(limitAction+QLatin1Char('x'));
  if(errors.size()!=2||!errors.last().contains("request limit")||actions.size()!=5)return 8;
  bridge.send(limitAction);
  if(!until([&]{return completions.size()==5||errors.size()>2;})||errors.size()!=2||actions.size()!=6||actions.last()!=limitAction)return 9;
  // A responsive but slower daemon may accept the first frame while many
  // subsequent UI actions arrive. Preserve FIFO for the 32 accepted pending
  // frames; every additional action must fail explicitly without reaching it.
  waiting.clear();
  const int actionsBefore = actions.size(), completionsBefore = completions.size(), errorsBefore = errors.size();
  bridge.send("hold-queue");
  if (!until([&]{return bool(waiting);}) || actions.size()!=actionsBefore+1) return 10;
  constexpr int offered=120, accepted=32;
  QStringList expected{"hold-queue"};
  for (int i=0;i<offered;++i) {
    QString command=QString("burst-%1").arg(i);
    bridge.send(command);
    if(i<accepted)expected.append(command);
  }
  if(actions.size()!=actionsBefore+1 || completions.size()!=completionsBefore ||
     errors.size()!=errorsBefore+offered-accepted)return 11;
  for(int i=errorsBefore;i<errors.size();++i)
    if(errors[i]!="Audio service action queue full (not sent)")return 12;
  waiting->write(frame({{"State",QJsonObject{{"index",int(actions.size())}}}}));
  if(!until([&]{return completions.size()>=completionsBefore+accepted+1||errors.size()!=errorsBefore+offered-accepted;})||
     errors.size()!=errorsBefore+offered-accepted||actions.mid(actionsBefore)!=expected||
     completions.size()!=completionsBefore+accepted+1)return 13;
  for(int i=0;i<accepted+1;++i)
    if(completions[completionsBefore+i]!=actionsBefore+i+1)return 14;
  // A later deliberate action is accepted once space exists; none of the
  // rejected burst is replayed by a freed slot or a status poll.
  bridge.send("burst-32"); // deliberate retry of the first rejected action
  if(!until([&]{return completions.size()==completionsBefore+accepted+2;})||
     actions.size()!=actionsBefore+accepted+2||actions.last()!="burst-32"||
     errors.size()!=errorsBefore+offered-accepted)return 15;
  std::fprintf(stderr,"VOW_BRIDGE_QUEUE_BOUND PASS accepted 32 pending, rejected 88 not sent, FIFO and deliberate retry\n");
  Bridge absent(privateDir.filePath("absent.sock"));QString missing;
  absent.error=[&](QString text){missing=text;};absent.send("unconnected");
  if(!until([&]{return !missing.isEmpty();})||!missing.contains("Action not sent"))return 7;
  std::fprintf(stderr,"VOW_BRIDGE_LIFECYCLE PASS framed async I/O, fragmented replies, ordered reentrant queue, incomplete reply uncertainty, no replay, exact request limit, missing service\n");
  return 0;
}
