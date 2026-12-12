// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! A blocking client for the control protocol, used by the CLI and the UI.
//!
//! One [`Client`] is one connection. Calls block until their reply; events that arrive
//! meanwhile (on a subscribed connection) are kept and handed out by
//! [`Client::next_event`]. A UI typically opens two: one subscribed connection read on a
//! background thread, and one for calls.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::control::{
    Answer, Call, Event, Failure, MAX_LINE_BYTES, Outcome, PROTOCOL_VERSION, Reply, Request,
    to_line,
};

const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Where the recorder publishes its connection details for the current Windows user:
/// `%LOCALAPPDATA%\Feather\control.json`. `None` if `LOCALAPPDATA` is not set.
#[must_use]
pub fn default_connection_file() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("Feather").join("control.json"))
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// No connection file: the recorder is not running (or never ran as this user).
    #[error("Feather is not running")]
    NotRunning,
    #[error("the connection file {path} is damaged: {reason}")]
    Damaged { path: PathBuf, reason: String },
    #[error("{}", .0.message)]
    Remote(Failure),
    #[error("unexpected message from Feather: {0}")]
    Protocol(String),
    #[error("Feather closed the connection")]
    Closed,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Deserialize)]
struct Published {
    port: u16,
    token: String,
}

/// A line from the recorder: a reply (has an id) or an event (has none).
#[derive(Deserialize)]
#[serde(untagged)]
enum Incoming {
    Reply(Reply),
    Event(Event),
}

#[derive(Debug)]
pub struct Client {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    next_id: u64,
    events: VecDeque<Event>,
}

impl Client {
    pub fn connect(connection_file: &Path) -> Result<Self, ClientError> {
        let text = match std::fs::read_to_string(connection_file) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ClientError::NotRunning);
            }
            Err(error) => return Err(error.into()),
        };
        let published: Published =
            serde_json::from_str(&text).map_err(|error| ClientError::Damaged {
                path: connection_file.to_path_buf(),
                reason: error.to_string(),
            })?;
        let stream = match TcpStream::connect((Ipv4Addr::LOCALHOST, published.port)) {
            Ok(stream) => stream,
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                return Err(ClientError::NotRunning);
            }
            Err(error) => return Err(error.into()),
        };
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(CALL_TIMEOUT))?;
        let reader = BufReader::new(stream.try_clone()?);
        let mut client = Self {
            stream,
            reader,
            next_id: 1,
            events: VecDeque::new(),
        };
        client.call(Request::Hello {
            token: published.token,
            protocol: PROTOCOL_VERSION,
        })?;
        Ok(client)
    }

    pub fn call(&mut self, request: Request) -> Result<Answer, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        self.stream
            .write_all(to_line(&Call { id, request }).as_bytes())?;
        loop {
            match self.read()? {
                Incoming::Reply(reply) if reply.id == id => {
                    return match reply.outcome {
                        Outcome::Ok(answer) => Ok(answer),
                        Outcome::Error(failure) => Err(ClientError::Remote(failure)),
                    };
                }
                Incoming::Reply(reply) => {
                    return Err(ClientError::Protocol(format!(
                        "reply to call {} while waiting for {id}",
                        reply.id
                    )));
                }
                Incoming::Event(event) => self.events.push_back(event),
            }
        }
    }

    pub fn subscribe(&mut self) -> Result<(), ClientError> {
        self.call(Request::Subscribe).map(|_| ())
    }

    /// The next event, waiting at most `timeout` (`None` waits forever). `Ok(None)` when the
    /// wait timed out.
    pub fn next_event(&mut self, timeout: Option<Duration>) -> Result<Option<Event>, ClientError> {
        if let Some(event) = self.events.pop_front() {
            return Ok(Some(event));
        }
        self.stream.set_read_timeout(timeout)?;
        let incoming = self.read();
        self.stream.set_read_timeout(Some(CALL_TIMEOUT))?;
        match incoming {
            Ok(Incoming::Event(event)) => Ok(Some(event)),
            Ok(Incoming::Reply(reply)) => Err(ClientError::Protocol(format!(
                "unexpected reply to call {}",
                reply.id
            ))),
            Err(ClientError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn read(&mut self) -> Result<Incoming, ClientError> {
        let mut line = Vec::new();
        let limit = u64::try_from(MAX_LINE_BYTES + 1).unwrap_or(u64::MAX);
        let read = Read::take(&mut self.reader, limit).read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(ClientError::Closed);
        }
        serde_json::from_slice(&line).map_err(|error| ClientError::Protocol(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use super::*;
    use crate::control::FailureCode;

    /// A scripted recorder: checks each call's method and answers with the given line.
    fn fake_recorder(
        script: Vec<(&'static str, String)>,
    ) -> (PathBuf, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let dir =
            std::env::temp_dir().join(format!("feather-core-client-{}-{port}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let file = dir.join("control.json");
        std::fs::write(
            &file,
            format!(r#"{{"port":{port},"token":"secret","protocol":1,"pid":1}}"#),
        )
        .expect("file");
        let thread = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut writer = stream;
            for (method, answer) in script {
                let mut line = String::new();
                reader.read_line(&mut line).expect("read");
                let call: serde_json::Value = serde_json::from_str(&line).expect("json");
                assert_eq!(call["method"], method);
                if method == "hello" {
                    assert_eq!(call["params"]["token"], "secret");
                }
                writer
                    .write_all(answer.replace("ID", &call["id"].to_string()).as_bytes())
                    .expect("write");
            }
        });
        (file, thread)
    }

    #[test]
    fn calls_return_typed_answers_and_keep_interleaved_events() {
        let (file, server) = fake_recorder(vec![
            ("hello", "{\"id\":ID,\"ok\":{\"kind\":\"welcome\",\"data\":{\"protocol\":1,\"version\":\"0\"}}}\n".into()),
            ("subscribe", "{\"id\":ID,\"ok\":{\"kind\":\"done\"}}\n".into()),
            (
                "save_clip",
                "{\"event\":\"clip_failed\",\"data\":{\"message\":\"disk full\"}}\n{\"id\":ID,\"error\":{\"code\":\"busy\",\"message\":\"wait\"}}\n".into(),
            ),
        ]);
        let mut client = Client::connect(&file).expect("connect");
        client.subscribe().expect("subscribe");
        match client.call(Request::SaveClip) {
            Err(ClientError::Remote(failure)) => assert_eq!(failure.code, FailureCode::Busy),
            other => panic!("expected busy, got {other:?}"),
        }
        assert_eq!(
            client
                .next_event(Some(Duration::from_millis(10)))
                .expect("event"),
            Some(Event::ClipFailed {
                message: "disk full".into()
            })
        );
        server.join().expect("server");
        assert!(matches!(
            client.next_event(Some(Duration::from_millis(50))),
            Err(ClientError::Closed)
        ));
        let _ = std::fs::remove_dir_all(file.parent().expect("dir"));
    }

    #[test]
    fn missing_or_stale_connection_file_means_not_running() {
        let dir =
            std::env::temp_dir().join(format!("feather-core-client-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        assert!(matches!(
            Client::connect(&dir.join("absent.json")),
            Err(ClientError::NotRunning)
        ));

        // A port nothing listens on: bind, note the port, close.
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port();
        let stale = dir.join("control.json");
        std::fs::write(&stale, format!(r#"{{"port":{port},"token":"x"}}"#)).expect("file");
        assert!(matches!(
            Client::connect(&stale),
            Err(ClientError::NotRunning)
        ));

        std::fs::write(&stale, "not json").expect("file");
        assert!(matches!(
            Client::connect(&stale),
            Err(ClientError::Damaged { .. })
        ));
        let _ = std::fs::remove_dir_all(dir);
    }
}
