// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The control server: lets a UI (or a script) drive the recorder over a local socket.
//!
//! It listens on `127.0.0.1` on a port the OS picks, and publishes the port and a random
//! token in `control.json` under the user's local app data. Only processes that can read
//! that file (the same Windows user) can authenticate. The protocol is line-delimited JSON
//! (`feather_core::control`), which a web page cannot speak, so a browser on the same
//! machine cannot drive it either.
//!
//! The server only moves messages. Each call is handed to the supervisor as a [`Command`]
//! and answered with whatever the supervisor replies.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use feather_core::control::{
    Answer, Event, Failure, FailureCode, MAX_LINE_BYTES, Outcome, PROTOCOL_VERSION, Reply, Request,
    parse_call, to_line, tokens_match,
};
use parking_lot::Mutex;
use serde::Serialize;

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Time the supervisor has to answer a call before the client gets `busy`.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// Lines queued for one client. A client that falls this far behind is disconnected
/// rather than allowed to hold memory.
const CLIENT_QUEUE: usize = 256;

#[derive(Debug)]
pub(crate) struct Command {
    pub(crate) request: Request,
    pub(crate) reply: Sender<Result<Answer, Failure>>,
}

#[derive(Debug, Serialize)]
struct Published {
    port: u16,
    token: String,
    protocol: u32,
    pid: u32,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EventHub {
    subscribers: Arc<Mutex<Vec<Sender<String>>>>,
}

impl EventHub {
    /// Sends `event` to every subscriber. Subscribers that disconnected or fell too far
    /// behind are dropped.
    pub(crate) fn publish(&self, event: &Event) {
        let line = to_line(event);
        self.subscribers
            .lock()
            .retain(|subscriber| match subscriber.try_send(line.clone()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    tracing::warn!("a control client fell behind on events and was dropped");
                    false
                }
                Err(TrySendError::Disconnected(_)) => false,
            });
    }

    /// Waits (up to `limit`) until every subscriber's writer has taken its pending
    /// events, so a last event such as [`Event::Stopping`] goes out before the process
    /// exits.
    pub(crate) fn drain(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline && self.subscribers.lock().iter().any(|s| !s.is_empty()) {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Taken off the queue is not yet written to the socket: a moment for that.
        std::thread::sleep(Duration::from_millis(50));
    }

    fn subscribe(&self, client: Sender<String>) {
        self.subscribers.lock().push(client);
    }
}

#[derive(Debug)]
pub(crate) struct ControlServer {
    address: SocketAddr,
    published: Option<PathBuf>,
}

impl ControlServer {
    pub(crate) fn start(
        publish_dir: Option<&Path>,
        commands: Sender<Command>,
        events: EventHub,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let token = new_token()?;
        let published = match publish_dir {
            Some(dir) => Some(publish(dir, address.port(), &token)?),
            None => None,
        };
        let token: Arc<str> = token.into();
        std::thread::Builder::new()
            .name("control".into())
            .spawn(move || accept_loop(&listener, &token, &commands, &events))?;
        Ok(Self { address, published })
    }

    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        if let Some(path) = &self.published
            && let Err(error) = fs::remove_file(path)
        {
            tracing::debug!(%error, "removing control.json");
        }
    }
}

fn new_token() -> io::Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes
        .iter()
        .flat_map(|b| [HEX[usize::from(b >> 4)], HEX[usize::from(b & 0xf)]])
        .map(char::from)
        .collect())
}

fn publish(dir: &Path, port: u16, token: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let info = Published {
        port,
        token: token.to_owned(),
        protocol: PROTOCOL_VERSION,
        pid: std::process::id(),
    };
    let path = dir.join("control.json");
    let partial = dir.join("control.json.part");
    fs::write(
        &partial,
        serde_json::to_vec_pretty(&info).map_err(io::Error::other)?,
    )?;
    fs::rename(&partial, &path)?;
    Ok(path)
}

fn accept_loop(
    listener: &TcpListener,
    token: &Arc<str>,
    commands: &Sender<Command>,
    events: &EventHub,
) {
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                tracing::debug!(%error, "control accept");
                continue;
            }
        };
        let (token, commands, events) = (Arc::clone(token), commands.clone(), events.clone());
        let spawned = std::thread::Builder::new()
            .name("control-client".into())
            .spawn(move || {
                if let Err(error) = serve(&stream, &token, &commands, &events) {
                    tracing::debug!(%error, "control client ended");
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start a control client thread");
        }
    }
}

fn serve(
    stream: &TcpStream,
    token: &str,
    commands: &Sender<Command>,
    events: &EventHub,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    // Replies and events share one queue, drained by one writer, so lines never interleave.
    let (out, outgoing) = bounded::<String>(CLIENT_QUEUE);
    let writer = stream.try_clone()?;
    let writer_thread = std::thread::Builder::new()
        .name("control-writer".into())
        .spawn(move || write_loop(writer, &outgoing))?;

    let result = read_calls(stream, token, commands, events, &out);
    // Close gracefully: let the writer flush the last reply (often the reason for closing)
    // and send FIN, then discard anything the client still had in flight. Closing with
    // unread input would send a reset, which can destroy that last reply in transit.
    drop(out);
    let _ = writer_thread.join();
    discard_pending_input(stream);
    let _ = stream.shutdown(std::net::Shutdown::Both);
    result
}

fn read_calls(
    stream: &TcpStream,
    token: &str,
    commands: &Sender<Command>,
    events: &EventHub,
    out: &Sender<String>,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    stream.set_read_timeout(Some(HELLO_TIMEOUT))?;
    let Some(first) = read_line(&mut reader)? else {
        return Ok(());
    };
    match parse_call(&first) {
        Ok(call) => match call.request {
            Request::Hello {
                token: given,
                protocol,
            } if tokens_match(&given, token) => {
                if protocol != PROTOCOL_VERSION {
                    let failure = Failure::new(
                        FailureCode::UnsupportedProtocol,
                        format!("this recorder speaks protocol {PROTOCOL_VERSION}"),
                    );
                    send(out, call.id, Err(failure));
                    return Ok(());
                }
                let welcome = Answer::Welcome {
                    protocol: PROTOCOL_VERSION,
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                };
                send(out, call.id, Ok(welcome));
            }
            _ => {
                let failure =
                    Failure::new(FailureCode::Unauthorized, "send hello with the token first");
                send(out, call.id, Err(failure));
                return Ok(());
            }
        },
        Err((id, failure)) => {
            send(out, id.unwrap_or(0), Err(failure));
            return Ok(());
        }
    }
    stream.set_read_timeout(None)?;

    while let Some(line) = read_line(&mut reader)? {
        if line.trim().is_empty() {
            continue;
        }
        let call = match parse_call(&line) {
            Ok(call) => call,
            Err((id, failure)) => {
                send(out, id.unwrap_or(0), Err(failure));
                continue;
            }
        };
        let answer = match call.request {
            Request::Hello { .. } => Err(Failure::new(
                FailureCode::BadRequest,
                "already authenticated",
            )),
            Request::Subscribe => {
                events.subscribe(out.clone());
                Ok(Answer::Done)
            }
            request => ask_supervisor(commands, request),
        };
        send(out, call.id, answer);
    }
    Ok(())
}

fn ask_supervisor(commands: &Sender<Command>, request: Request) -> Result<Answer, Failure> {
    let (reply, answer) = bounded(1);
    commands
        .send(Command { request, reply })
        .map_err(|_| Failure::new(FailureCode::Internal, "the recorder is shutting down"))?;
    answer
        .recv_timeout(ANSWER_TIMEOUT)
        .map_err(|_| Failure::new(FailureCode::Busy, "the recorder did not answer in time"))?
}

fn send(out: &Sender<String>, id: u64, result: Result<Answer, Failure>) {
    let outcome = match result {
        Ok(answer) => Outcome::Ok(answer),
        Err(failure) => Outcome::Error(failure),
    };
    // A full queue means the client stopped reading; its writer ends it soon.
    let _ = out.try_send(to_line(&Reply { id, outcome }));
}

/// Reads one line of at most `MAX_LINE_BYTES`. `None` at end of stream; an over-long line
/// is an error that ends the connection.
fn read_line(reader: &mut BufReader<TcpStream>) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    let limit = u64::try_from(MAX_LINE_BYTES + 1).unwrap_or(u64::MAX);
    let read = reader.by_ref().take(limit).read_until(b'\n', &mut bytes)?;
    if read == 0 {
        return Ok(None);
    }
    if bytes.len() > MAX_LINE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "line is not UTF-8"))
}

fn discard_pending_input(mut stream: &TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut sink = [0_u8; 4096];
    let mut budget = MAX_LINE_BYTES;
    while budget > 0 {
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => budget = budget.saturating_sub(n),
        }
    }
}

fn write_loop(mut stream: TcpStream, lines: &Receiver<String>) {
    for line in lines {
        if stream.write_all(line.as_bytes()).is_err() {
            break;
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};

    use feather_core::autostart::StartWithWindows;
    use feather_core::control::{Call, RecorderState, Status};

    use super::*;

    fn fake_supervisor() -> Sender<Command> {
        let (tx, rx) = bounded::<Command>(8);
        std::thread::spawn(move || {
            for command in rx {
                let answer = match command.request {
                    Request::GetStatus => Ok(Answer::Status(status())),
                    Request::SaveClip => Err(Failure::new(FailureCode::NothingRecorded, "no game")),
                    _ => Ok(Answer::Done),
                };
                let _ = command.reply.send(answer);
            }
        });
        tx
    }

    fn status() -> Status {
        Status {
            state: RecorderState::WaitingForGame,
            game: None,
            encoder: None,
            screenshot_hotkey: String::new(),
            processor: None,
            hardware_encoder: Some(true),
            resolution: None,
            fps: 60,
            buffered_seconds: 0,
            audio_tracks: vec![],
            hotkey: "F8".into(),
            clip_seconds: 30,
            clips_dir: PathBuf::from("clips"),
            disk_free_bytes: Some(100_000_000_000),
            disk_low: false,
            start_with_windows: StartWithWindows::Off,
            recording: None,
            record_hotkey: "F9".into(),
            bookmark_hotkey: "F10".into(),
            buffer: None,
        }
    }

    struct Client {
        reader: BufReader<TcpStream>,
        writer: TcpStream,
    }

    impl Client {
        fn connect(server: &ControlServer) -> Self {
            let stream = TcpStream::connect(server.address()).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            Self {
                reader: BufReader::new(stream.try_clone().expect("clone")),
                writer: stream,
            }
        }

        fn call(&mut self, id: u64, request: Request) -> serde_json::Value {
            self.writer
                .write_all(to_line(&Call { id, request }).as_bytes())
                .expect("write");
            self.line()
        }

        fn line(&mut self) -> serde_json::Value {
            let mut line = String::new();
            self.reader.read_line(&mut line).expect("read");
            serde_json::from_str(&line).expect("json")
        }
    }

    fn published_token(dir: &Path) -> String {
        let info: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("control.json")).expect("file"))
                .expect("json");
        info["token"].as_str().expect("token").to_owned()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("feather-control-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn full_session_hello_call_and_events() {
        let dir = scratch("session");
        let hub = EventHub::default();
        let server =
            ControlServer::start(Some(&dir), fake_supervisor(), hub.clone()).expect("start");
        let token = published_token(&dir);
        let mut client = Client::connect(&server);

        let welcome = client.call(
            1,
            Request::Hello {
                token,
                protocol: PROTOCOL_VERSION,
            },
        );
        assert_eq!(welcome["ok"]["kind"], "welcome");

        let status = client.call(2, Request::GetStatus);
        assert_eq!(status["id"], 2);
        assert_eq!(status["ok"]["data"]["state"], "waiting_for_game");

        let save = client.call(3, Request::SaveClip);
        assert_eq!(save["error"]["code"], "nothing_recorded");

        assert_eq!(client.call(4, Request::Subscribe)["ok"]["kind"], "done");
        hub.publish(&Event::ClipFailed {
            message: "disk full".into(),
        });
        let event = client.line();
        assert_eq!(event["event"], "clip_failed");

        hub.publish(&Event::Stopping);
        hub.drain(Duration::from_secs(2));
        assert_eq!(client.line()["event"], "stopping");

        drop(server);
        assert!(
            !dir.join("control.json").exists(),
            "connection file removed on drop"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn wrong_token_or_no_hello_is_refused_and_closed() {
        let dir = scratch("refused");
        let server = ControlServer::start(Some(&dir), fake_supervisor(), EventHub::default())
            .expect("start");

        let mut client = Client::connect(&server);
        let refused = client.call(
            1,
            Request::Hello {
                token: "nope".into(),
                protocol: PROTOCOL_VERSION,
            },
        );
        assert_eq!(refused["error"]["code"], "unauthorized");
        let mut rest = String::new();
        assert_eq!(
            client.reader.read_line(&mut rest).expect("read"),
            0,
            "closed after refusal"
        );

        let mut client = Client::connect(&server);
        let skipped = client.call(1, Request::GetStatus);
        assert_eq!(skipped["error"]["code"], "unauthorized");

        let mut browser = Client::connect(&server);
        browser
            .writer
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("write");
        assert_eq!(browser.line()["error"]["code"], "bad_request");

        drop(server);
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn tokens_are_long_and_unique() {
        let (a, b) = (new_token().expect("a"), new_token().expect("b"));
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
