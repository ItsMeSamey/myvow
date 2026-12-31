use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, BorrowedFd},
        unix::{
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::mpsc::{self, SyncSender, TrySendError},
    thread,
    time::{Duration, Instant},
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::{
    app::{DaemonCommand, DaemonSnapshot, Engine},
    background_status::Presenter as BackgroundStatus,
    virtual_audio::VirtualOutput,
    wake::{ShutdownWake, Wake},
};

const FRAME_TAG: [u8; 4] = *b"VOWA";
pub(crate) const PROTOCOL_MISMATCH: &str =
    "The running VOW daemon uses a different protocol version.";
const SOCKET_NAME: &str = "control.sock";
const REQUEST_LIMIT: usize = 4 * 1024;
const RESPONSE_LIMIT: usize = 1024 * 1024;
const SERVER_TIMEOUT: Duration = Duration::from_millis(100);
const ENGINE_INTERVAL: Duration = Duration::from_millis(80);
const QUEUE_CAPACITY: usize = 16;

#[derive(Deserialize, Serialize)]
enum Request {
    Status,
    Action(DaemonCommand),
}

#[derive(Deserialize, Serialize)]
enum Response {
    State(Box<DaemonSnapshot>),
    Rejected(String),
}

pub fn run_daemon() -> io::Result<()> {
    let shutdown = ShutdownWake::new(&[libc::SIGINT, libc::SIGTERM])?;

    let socket = Listener::bind(&runtime_directory()?)?;
    let status_replies = start_status_writer();
    let (route_wake, mut route_input) = Wake::pair()?;
    let virtual_output = VirtualOutput::start_with_wake(Some(route_wake.clone()));
    let mut engine = Engine::new(route_wake);
    let mut background = BackgroundStatus::default();
    let result = (|| {
        let mut next_tick = Instant::now();
        let mut initial = true;
        while !shutdown.stopping() {
            let now = Instant::now();
            if initial || engine.idle_tick_deadline(now).unwrap_or(Some(next_tick))
                .is_some_and(|deadline| now >= deadline)
            {
                initial = false;
                engine.set_virtual_output(virtual_output.status());
                engine.tick();
                next_tick = now + ENGINE_INTERVAL;
            }
            background.update(engine.background_activity());
            let now = Instant::now();
            let timeout = engine.idle_tick_deadline(now).unwrap_or(Some(next_tick))
                .map(|deadline| deadline.saturating_duration_since(now));
            let (stopped, connection_ready, route_ready, media_ready) = wait_for_work_with_stop(
                &socket.listener,
                &mut route_input,
                engine.media_command_socket(),
                Some(shutdown.input.as_raw_fd()),
                timeout,
            )?;
            if stopped || shutdown.stopping() {
                break;
            }
            if route_ready {
                dispatch_route_wake(&mut engine, &mut next_tick, || virtual_output.status());
            }
            if connection_ready {
                match socket.listener.accept() {
                    Ok((stream, _)) => {
                        if !shutdown.stopping() {
                            let _ = serve(stream, &mut engine, &status_replies);
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                    Err(error) => return Err(error),
                }
            }
            if media_ready {
                // Route and IPC actions can retire a link. Always dispatch on its current session.
                engine.handle_media_commands();
            }
        }
        engine.flush_active_peer_write(Instant::now())
    })();
    drop(background);
    if !engine.shutdown_remote_presentation(Duration::from_secs(1)) {
        eprintln!("VOW media cleanup did not finish before shutdown.");
    }
    result
}

fn dispatch_route_wake(
    engine: &mut Engine,
    next_tick: &mut Instant,
    virtual_status: impl FnOnce() -> crate::virtual_audio::VirtualOutputStatus,
) {
    let now = Instant::now();
    if engine.idle_tick_deadline(now).is_some() {
        // Status clients ready in the same poll must see the new
        // authoritative idle inventory/virtual/discovery state.
        engine.refresh_idle_state(virtual_status());
        *next_tick = now + ENGINE_INTERVAL;
    } else {
        engine.handle_control_wake();
    }
}

struct StatusReply {
    connection: DeadlineStream,
    frame: Vec<u8>,
}

fn start_status_writer() -> SyncSender<StatusReply> {
    let (send, replies) = mpsc::sync_channel::<StatusReply>(QUEUE_CAPACITY);
    if let Err(error) = thread::Builder::new()
        .name("vow-status-replies".into())
        .spawn(move || {
            for mut reply in replies {
                let _ = reply.connection.write_all(&reply.frame);
            }
        })
    {
        eprintln!("Could not start the VOW status reply worker. {error}");
    }
    send
}

fn serve(
    stream: UnixStream,
    engine: &mut Engine,
    status_replies: &SyncSender<StatusReply>,
) -> io::Result<()> {
    let mut connection = DeadlineStream {
        stream,
        deadline: Instant::now() + SERVER_TIMEOUT,
    };
    let request: Request = read_frame(&mut connection, REQUEST_LIMIT)?;
    let response = match request {
        Request::Status => {
            let snapshot = Response::State(Box::new(engine.snapshot()));
            connection.deadline = Instant::now() + SERVER_TIMEOUT;
            let frame = encode_frame(&snapshot, RESPONSE_LIMIT)?;
            let reply = StatusReply { connection, frame };
            return match status_replies.try_send(reply) {
                Ok(()) => Ok(()),
                // When the writer is busy, a reader with available socket space
                // can still receive a complete snapshot without blocking the engine.
                Err(TrySendError::Full(mut reply) | TrySendError::Disconnected(mut reply)) => {
                    reply.connection.stream.set_nonblocking(true)?;
                    reply.connection.stream.write_all(&reply.frame)
                }
            };
        }
        Request::Action(command) => match engine.apply(command) {
            Ok(()) => Response::State(Box::new(engine.snapshot())),
            Err(error) => Response::Rejected(error.to_string()),
        },
    };
    connection.deadline = Instant::now() + SERVER_TIMEOUT;
    write_frame(&mut connection, &response, RESPONSE_LIMIT)
}

#[cfg(test)]
pub(crate) fn wait_for_work(
    listener: &UnixListener,
    route_input: &mut UnixStream,
    media: Option<BorrowedFd<'_>>,
    duration: Duration,
) -> io::Result<(bool, bool, bool)> {
    wait_for_work_with_stop(listener, route_input, media, None, Some(duration))
        .map(|(_, connection, route, media)| (connection, route, media))
}

fn wait_for_work_with_stop(
    listener: &UnixListener,
    route_input: &mut UnixStream,
    media: Option<BorrowedFd<'_>>,
    shutdown: Option<std::os::fd::RawFd>,
    timeout: Option<Duration>,
) -> io::Result<(bool, bool, bool, bool)> {
    let mut descriptors = [
        listener.as_raw_fd(),
        route_input.as_raw_fd(),
        media.map_or(-1, |fd| fd.as_raw_fd()),
        shutdown.unwrap_or(-1),
    ]
    .map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let milliseconds = timeout.map_or(-1, |duration|
        i32::try_from(duration.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
    );
    // All descriptors remain borrowed across the poll. A missing media helper uses fd -1.
    if unsafe {
        libc::poll(
            descriptors.as_mut_ptr(),
            descriptors.len() as _,
            milliseconds,
        )
    } < 0
    {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok((false, false, false, false));
        }
        return Err(error);
    }
    if descriptors[3].revents != 0 {
        return Ok((true, false, false, false));
    }
    if descriptors[..2]
        .iter()
        .any(|fd| fd.revents & (libc::POLLNVAL | libc::POLLERR | libc::POLLHUP) != 0)
    {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "VOW daemon event source closed",
        ));
    }
    let connection_ready = descriptors[0].revents & libc::POLLIN != 0;
    let route_ready = descriptors[1].revents & libc::POLLIN != 0;
    if route_ready {
        // One read coalesces notifications. Any further changes remain readable
        // across the peer-state check, and a busy client can still be served.
        match route_input.read(&mut [0; 1024]) {
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error),
        }
    }
    // A closed media helper is optional. Its reader handles EOF and retires the descriptor.
    Ok((false, connection_ready, route_ready, descriptors[2].revents != 0))
}

struct Listener {
    listener: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
    _lock: File,
}

impl Listener {
    fn bind(directory: &Path) -> io::Result<Self> {
        match DirBuilder::new().mode(0o700).create(directory) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
        check_private(directory, Object::Directory)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join("control.lock"))?;
        validate_private(&lock.metadata()?, Object::File)?;
        // flock keeps this file locked for the lifetime of the owning file descriptor.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::WouldBlock {
                Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "The VOW daemon is already running.",
                ))
            } else {
                Err(error)
            };
        }

        let path = directory.join(SOCKET_NAME);
        match check_private(&path, Object::Socket) {
            Ok(()) => fs::remove_file(&path)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        let bound = Self {
            listener,
            path,
            identity: (metadata.dev(), metadata.ino()),
            _lock: lock,
        };
        fs::set_permissions(&bound.path, Permissions::from_mode(0o600))?;
        bound.listener.set_nonblocking(true)?;
        Ok(bound)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path) {
            if (metadata.dev(), metadata.ino()) == self.identity {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

fn runtime_directory() -> io::Result<PathBuf> {
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is unavailable.")
        })?;
    if !runtime.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "XDG_RUNTIME_DIR must name a private absolute directory.",
        ));
    }
    check_private(&runtime, Object::Directory)?;
    Ok(runtime.join("vow"))
}

enum Object {
    Directory,
    File,
    Socket,
}

fn check_private(path: &Path, object: Object) -> io::Result<()> {
    validate_private(&fs::symlink_metadata(path)?, object)
}

fn validate_private(metadata: &fs::Metadata, object: Object) -> io::Result<()> {
    let file_type = metadata.file_type();
    let (valid_type, mode) = match object {
        Object::Directory => (file_type.is_dir(), 0o700),
        Object::File => (file_type.is_file(), 0o600),
        Object::Socket => (file_type.is_socket(), 0o600),
    };
    // geteuid takes no parameters and only reads the current process's effective UID.
    if !valid_type
        || metadata.mode() & 0o7777 != mode
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "VOW's runtime directory or socket has unsafe permissions.",
        ));
    }
    Ok(())
}

struct DeadlineStream {
    stream: UnixStream,
    deadline: Instant,
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "VOW's daemon did not respond in time.",
            )
        })
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(remaining(self.deadline)?))?;
        self.stream.read(buffer).map_err(socket_timeout)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(remaining(self.deadline)?))?;
        self.stream.write(buffer).map_err(socket_timeout)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn socket_timeout(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::WouldBlock {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "VOW's daemon did not respond in time.",
        )
    } else {
        error
    }
}

fn read_frame<T: DeserializeOwned>(reader: &mut impl Read, limit: usize) -> io::Result<T> {
    let mut header = [0; 8];
    reader.read_exact(&mut header)?;
    if header[..4] != FRAME_TAG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            PROTOCOL_MISMATCH,
        ));
    }
    let length = u32::from_be_bytes(header[4..].try_into().expect("four-byte frame size")) as usize;
    if length == 0 || length > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid VOW message size.",
        ));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_frame(writer: &mut impl Write, message: &impl Serialize, limit: usize) -> io::Result<()> {
    writer.write_all(&encode_frame(message, limit)?)
}

fn encode_frame(message: &impl Serialize, limit: usize) -> io::Result<Vec<u8>> {
    let mut frame = Vec::with_capacity(128);
    frame.extend_from_slice(&FRAME_TAG);
    frame.extend_from_slice(&[0; 4]);
    serde_json::to_writer(&mut frame, message).map_err(io::Error::other)?;
    let length = frame.len() - 8;
    if length > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "VOW message is too large.",
        ));
    }
    let length = u32::try_from(length).map_err(io::Error::other)?;
    frame[4..8].copy_from_slice(&length.to_be_bytes());
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Cursor, sync::{Arc, atomic::{AtomicUsize, Ordering}}};

    static DIRECTORY_ID: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn simultaneous_idle_inventory_and_status_use_new_serialized_snapshot() {
        use crate::virtual_audio::VirtualOutputStatus;
        let directory = TestDirectory::new();
        let socket = Listener::bind(&directory.0).unwrap();
        let (wake, mut input) = Wake::pair().unwrap();
        let (mut engine, mut publish) = Engine::idle_inventory_fixture(wake);
        let (send, replies) = mpsc::sync_channel(1);
        let row = airbridge_core::Stream {
            id: 61, app: "Synthetic".into(), title: "Fixture".into(), volume: Some(19), muted: false,
        };
        let mut next_tick = Instant::now();
        for (rows, status) in [
            (vec![row], VirtualOutputStatus::Unavailable("fixture".into())),
            (vec![], VirtualOutputStatus::Starting),
        ] {
            assert_eq!(engine.idle_tick_deadline(Instant::now()), Some(None));
            publish(rows.clone());
            let mut client = UnixStream::connect(&socket.path).unwrap();
            write_frame(&mut client, &Request::Status, REQUEST_LIMIT).unwrap();
            assert_eq!(wait_for_work_with_stop(&socket.listener, &mut input, None,
                None, None).unwrap(), (false, true, true, false));
            // Same helper and order as the real daemon loop; a stale cached
            // status reply cannot race ahead of a coalesced worker wake.
            dispatch_route_wake(&mut engine, &mut next_tick, || status.clone());
            let (server, _) = socket.listener.accept().unwrap();
            serve(server, &mut engine, &send).unwrap();
            let mut reply = replies.try_recv().unwrap();
            reply.connection.write_all(&reply.frame).unwrap();
            let Response::State(snapshot) = read_frame::<Response>(&mut client, RESPONSE_LIMIT).unwrap()
                else { panic!("missing status snapshot"); };
            assert_eq!(snapshot.local_streams, rows);
            assert_eq!(snapshot.virtual_output, status);
        }
    }

    #[test]
    fn indefinite_idle_poll_wakes_for_worker_and_shutdown_from_other_thread() {
        let directory = TestDirectory::new();
        let server = Listener::bind(&directory.0).unwrap();
        let (wake, mut input) = Wake::pair().unwrap();
        let shutdown = ShutdownWake::new(&[libc::SIGUSR2]).unwrap();
        let notifier = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            wake.notify();
            wake
        });
        assert_eq!(wait_for_work_with_stop(&server.listener, &mut input, None,
            Some(shutdown.input.as_raw_fd()), None).unwrap(), (false, false, true, false));
        let wake = notifier.join().unwrap();
        // A later signal delivered on another worker must wake the indefinite
        // poll, even when no listener/media/route descriptor is ready.
        let signal = thread::spawn(|| {
            thread::sleep(Duration::from_millis(40));
            signal_hook::low_level::raise(libc::SIGUSR2).unwrap();
        });
        assert_eq!(wait_for_work_with_stop(&server.listener, &mut input, None,
            Some(shutdown.input.as_raw_fd()), None).unwrap(), (true, false, false, false));
        signal.join().unwrap();
        assert!(shutdown.stopping());
        // Stop stays authoritative and wins over simultaneous IPC/route work.
        wake.notify();
        let _client = UnixStream::connect(&server.path).unwrap();
        assert_eq!(wait_for_work_with_stop(&server.listener, &mut input, None,
            Some(shutdown.input.as_raw_fd()), None).unwrap(), (true, false, false, false));
    }


    #[test]
    fn route_notifications_wake_alongside_clients_and_leave_an_idle_poll_quiet() {
        let directory = TestDirectory::new();
        let server = Listener::bind(&directory.0).unwrap();
        let listener = &server.listener;
        let (wake, mut input) = Wake::pair().unwrap();
        assert_eq!(
            wait_for_work(listener, &mut input, None, Duration::ZERO).unwrap(),
            (false, false, false)
        );
        wake.notify();
        wake.notify();
        let _client = UnixStream::connect(&server.path).unwrap();
        assert_eq!(
            wait_for_work(listener, &mut input, None, Duration::ZERO).unwrap(),
            (true, true, false)
        );
        listener.accept().unwrap();
        assert_eq!(
            wait_for_work(listener, &mut input, None, Duration::ZERO).unwrap(),
            (false, false, false)
        );
        drop(wake);
        assert_eq!(
            wait_for_work(listener, &mut input, None, Duration::ZERO)
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn media_packets_and_peer_closure_wake_only_the_media_handler() {
        use std::os::fd::AsFd;
        let dir = TestDirectory::new();
        let server = Listener::bind(&dir.0).unwrap();
        let (_wake, mut route) = Wake::pair().unwrap();
        let (sink, source) = UnixStream::pair().unwrap();
        let listener = &server.listener;
        let wait = |route: &mut UnixStream, timeout| {
            wait_for_work(listener, route, Some(sink.as_fd()), timeout).unwrap()
        };
        assert_eq!(wait(&mut route, Duration::ZERO), (false, false, false));
        let writer = thread::spawn(move || {
            use std::io::Write;
            let mut source = source;
            thread::sleep(Duration::from_millis(10));
            source.write_all(b"Next").unwrap();
        });
        assert_eq!(
            wait(&mut route, Duration::from_secs(2)),
            (false, false, true)
        );
        writer.join().unwrap();
        let mut command = [0; 4];
        (&sink).read_exact(&mut command).unwrap();
        assert_eq!(&command, b"Next");
        assert_eq!(wait(&mut route, Duration::ZERO), (false, false, true));
        assert_eq!((&sink).read(&mut command).unwrap(), 0);
        assert_eq!(
            wait_for_work(listener, &mut route, None, Duration::ZERO).unwrap(),
            (false, false, false)
        );
    }

    #[test]
    fn status_reply_completes_while_remote_artwork_cache_is_blocked() {
        use crate::media::remote_artwork::{ArtworkCache, Source};
        use airbridge_core::MediaPlayer;

        let (entered, started) = mpsc::channel();
        let (release, blocked) = mpsc::channel::<()>();
        let (finished, completed) = mpsc::channel();
        let daemon = thread::spawn(move || {
            let mut engine = Engine::default();
            engine.remote_artwork = ArtworkCache::with_cache(move |_| {
                entered.send(()).unwrap();
                let _ = blocked.recv();
                None
            });
            let player: MediaPlayer = serde_json::from_value(serde_json::json!({
                "id": 1, "name": "Fixture", "title": "Track", "artist": null,
                "playback": "Playing", "can_play": false, "can_pause": true,
                "can_previous": false, "can_next": false, "can_seek_backward": false,
                "can_seek_forward": false, "can_rewind": false, "can_fast_forward": false,
                "position_ms": null, "duration_ms": null, "seek_token": null
            })).unwrap();
            engine.remote_artwork.update(vec![Source::new(1, &player, Arc::from([1u8]))], Vec::new());
            started.recv_timeout(Duration::from_secs(5)).unwrap();

            // The normal loop ticks before serving a poll. Retiring the item
            // here must not join the cache operation still held by the test.
            engine.tick();
            let (send, replies) = mpsc::sync_channel(1);
            let (mut status, server) = UnixStream::pair().unwrap();
            write_frame(&mut status, &Request::Status, REQUEST_LIMIT).unwrap();
            serve(server, &mut engine, &send).unwrap();
            let mut reply = replies.try_recv().unwrap();
            reply.connection.write_all(&reply.frame).unwrap();
            assert!(matches!(read_frame::<Response>(&mut status, RESPONSE_LIMIT).unwrap(), Response::State(_)));
            finished.send(()).unwrap();
        });
        let response = completed.recv_timeout(Duration::from_secs(5));
        // Always release the fixture before joining, including a failed check.
        // Unlike a sleeping cache, this gate cannot expire and falsely pass.
        drop(release);
        daemon.join().unwrap();
        response.expect("status waited for artwork cache work");
    }

    #[test]
    fn status_reply_completes_while_remote_helper_startup_is_blocked() {
        use crate::media::remote_helper::HelperLifecycle;

        let (entered, started) = mpsc::channel();
        let (release, blocked) = mpsc::channel::<()>();
        let (finished, completed) = mpsc::channel();
        let daemon = thread::spawn(move || {
            let mut engine = Engine::default();
            engine.remote_helper = HelperLifecycle::with_start(move || {
                entered.send(()).unwrap();
                let _ = blocked.recv();
                Err(io::Error::other("injected helper startup failure"))
            });
            assert!(engine.remote_helper.request(Some(1)).is_none());
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            // The absent link retires the request during the normal tick,
            // without waiting for the outstanding process startup operation.
            engine.tick();
            let (send, replies) = mpsc::sync_channel(1);
            let (mut status, server) = UnixStream::pair().unwrap();
            write_frame(&mut status, &Request::Status, REQUEST_LIMIT).unwrap();
            serve(server, &mut engine, &send).unwrap();
            let mut reply = replies.try_recv().unwrap();
            reply.connection.write_all(&reply.frame).unwrap();
            assert!(matches!(read_frame::<Response>(&mut status, RESPONSE_LIMIT).unwrap(), Response::State(_)));
            finished.send(()).unwrap();
        });
        let response = completed.recv_timeout(Duration::from_secs(5));
        drop(release);
        daemon.join().unwrap();
        response.expect("status waited for helper startup");
    }

    #[test]
    fn ready_action_completes_while_a_status_reply_is_held_for_writing() {
        let mut engine = Engine::default();
        let (send, writer) = mpsc::sync_channel(1);
        let (mut status, server) = UnixStream::pair().unwrap();
        write_frame(&mut status, &Request::Status, REQUEST_LIMIT).unwrap();
        serve(server, &mut engine, &send).unwrap();
        let held = writer.try_recv().unwrap();

        let (mut action, server) = UnixStream::pair().unwrap();
        write_frame(
            &mut action,
            &Request::Action(DaemonCommand::SetOutput(None)),
            REQUEST_LIMIT,
        )
        .unwrap();
        serve(server, &mut engine, &send).unwrap();
        assert!(matches!(
            read_frame::<Response>(&mut action, RESPONSE_LIMIT).unwrap(),
            Response::State(_)
        ));

        // The writer owns the complete earlier snapshot independently of the engine.
        let mut stream = held.connection.stream;
        stream.write_all(&held.frame).unwrap();
        assert!(matches!(
            read_frame::<Response>(&mut status, RESPONSE_LIMIT).unwrap(),
            Response::State(_)
        ));
    }

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let id = DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("vow-ipc-test-{}-{id}", std::process::id()));
            DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn listener_cleans_stale_socket_and_does_not_replace_a_live_one() {
        let directory = TestDirectory::new();
        let path = directory.0.join(SOCKET_NAME);
        let original = Listener::bind(&directory.0).unwrap();
        check_private(&path, Object::Socket).unwrap();
        let active = Listener::bind(&directory.0).err().unwrap();
        assert_eq!(active.kind(), io::ErrorKind::AddrInUse);
        assert!(UnixStream::connect(&path).is_ok());
        drop(original);
        assert!(!path.exists());

        drop(UnixListener::bind(&path).unwrap());
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        let recovered = Listener::bind(&directory.0).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
        drop(recovered);
        assert!(!path.exists());
    }

    #[test]
    fn listener_leaves_a_non_socket_in_place() {
        let directory = TestDirectory::new();
        let path = directory.0.join(SOCKET_NAME);
        fs::write(&path, b"keep this file").unwrap();
        let blocked = Listener::bind(&directory.0).err().unwrap();
        assert_eq!(blocked.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(path).unwrap(), b"keep this file");
    }

    #[test]
    fn frame_verifies_version_and_length_before_reading_a_body() {
        let mut frame = Vec::new();
        write_frame(&mut frame, &"status", REQUEST_LIMIT).unwrap();
        let value: String = read_frame(&mut Cursor::new(&frame), REQUEST_LIMIT).unwrap();
        assert_eq!(value, "status");

        let error = read_frame::<String>(&mut Cursor::new(&frame[..8]), 2).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        frame[..4].copy_from_slice(b"VOW6");
        let error = read_frame::<String>(&mut Cursor::new(&frame[..8]), REQUEST_LIMIT).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
