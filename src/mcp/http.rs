//! The server for clients that reach it over HTTP. A client posts its messages to /mcp
//! and reads the answers as events, on the connection that it asked on.

use httparse::{Status, EMPTY_HEADER};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::options::Address;
use super::{is_message, Server, Session, Taken, ROUND, VERSIONS};
use crate::parallel::locked;
use crate::system::reason_of;

const PATH: &str = "/mcp";
const EVENTS: &str = "text/event-stream";
const JSON: &str = "application/json";

/// How much a request may hold: in its head, among the headers and in its body
const MOST_IN_HEAD: usize = 64 * 1024;
const MOST_HEADERS: usize = 100;
const MOST_IN_BODY: usize = 64 * 1024 * 1024;

/// How long a client may stop in the middle of a request
const PATIENCE: Duration = Duration::from_secs(60);

struct Limits {
    /// How long a session is remembered while its client has no request open, and an unused
    /// connection kept. A model often thinks for longer between two calls than a server
    /// usually waits, and a call is lost that goes out while its connection is closed.
    life: Duration,
    /// How often an open answer gives a sign of life. A client takes a stream that has been
    /// silent for long as dead: Claude Code does after five minutes, connects anew after the
    /// third time, and fails the call that it makes at that moment.
    sign: Duration,
}

const LIMITS: Limits = Limits {
    life: Duration::from_secs(30 * 60),
    sign: Duration::from_secs(60),
};

struct Http {
    server: Arc<Server>,
    limits: Limits,
    /// What a request can call this server, where only programs of this machine reach it. A
    /// page in a browser is none: it can have its own domain lead here, and then names that.
    names: Vec<String>,
    /// The sessions by their ids. A client that exits or connects anew seldom ends its own.
    sessions: Mutex<HashMap<String, Visit>>,
}

/// A session with what its client has open
struct Visit {
    session: Arc<Session>,
    /// How many requests are open, and since when there has been none
    open: usize,
    since: Instant,
    /// The connection on which the client listens for messages
    listener: Option<TcpStream>,
}

/// A session while a request of it is open
struct Held<'h> {
    http: &'h Http,
    id: String,
    session: Arc<Session>,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some(visit) = locked(&self.http.sessions).get_mut(&self.id) {
            visit.open -= 1;
            visit.since = Instant::now();
        }
    }
}

/// Why a request comes to nothing
#[derive(Debug)]
enum Failed {
    /// The client has gone
    Gone,
    Refused {
        status: u16,
        code: i32,
        reason: String,
    },
}

impl From<io::Error> for Failed {
    fn from(_: io::Error) -> Self {
        Failed::Gone
    }
}

fn refused<T>(status: u16, code: i32, reason: impl Into<String>) -> Result<T, Failed> {
    let reason = reason.into();
    Err(Failed::Refused {
        status,
        code,
        reason,
    })
}

/// What the codes of JSON-RPC and of the protocol stand for
const NO_JSON: i32 = -32700;
const NO_REQUEST: i32 = -32600;
const NO_SESSION: i32 = -32001;
const OTHER: i32 = -32000;

struct Request {
    method: String,
    target: String,
    /// By their names in small letters
    headers: HashMap<String, String>,
    body: Vec<u8>,
    /// Whether the client knows of answers in parts. For one that does not, an answer ends
    /// with the connection.
    in_parts: bool,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// Whether a header names something, such as a kind of content
    fn names(&self, header: &str, what: &str) -> bool {
        self.header(header).is_some_and(|it| it.contains(what))
    }

    /// Whether the connection ends with the answer
    fn is_last(&self) -> bool {
        let closes = |it: &str| it.to_lowercase().contains("close");
        !self.in_parts || self.header("connection").is_some_and(closes)
    }
}

struct Connection {
    socket: TcpStream,
    /// What has come in for the next requests
    unread: Vec<u8>,
}

impl Connection {
    /// Read on. An error where the client has closed its end.
    fn read(&mut self) -> io::Result<()> {
        let mut part = [0; 16 * 1024];
        match self.socket.read(&mut part)? {
            0 => Err(ErrorKind::UnexpectedEof.into()),
            length => {
                self.unread.extend_from_slice(&part[..length]);
                Ok(())
            }
        }
    }

    /// The next bytes, as many as that
    fn take(&mut self, length: usize) -> io::Result<Vec<u8>> {
        while self.unread.len() < length {
            self.read()?;
        }
        let rest = self.unread.split_off(length);
        Ok(std::mem::replace(&mut self.unread, rest))
    }

    /// Wait for the next request, as long as `life`
    fn request(&mut self, life: Duration) -> Result<Request, Failed> {
        self.socket.set_read_timeout(Some(life))?;
        if self.unread.is_empty() {
            self.read()?;
        }
        self.socket.set_read_timeout(Some(PATIENCE))?;
        let mut request = loop {
            let mut headers = [EMPTY_HEADER; MOST_HEADERS];
            let mut head = httparse::Request::new(&mut headers);
            match head.parse(&self.unread) {
                Ok(Status::Complete(length)) => {
                    let headers = head.headers.iter().map(|header| {
                        let value = String::from_utf8_lossy(header.value);
                        (header.name.to_lowercase(), value.trim().to_string())
                    });
                    let request = Request {
                        method: head.method.unwrap_or_default().to_string(),
                        target: head.path.unwrap_or_default().to_string(),
                        in_parts: head.version == Some(1),
                        headers: headers.collect(),
                        body: Vec::new(),
                    };
                    self.unread.drain(..length);
                    break request;
                }
                Ok(Status::Partial) if self.unread.len() < MOST_IN_HEAD => self.read()?,
                Ok(Status::Partial) | Err(httparse::Error::TooManyHeaders) => {
                    return refused(431, NO_REQUEST, "The head of the request is too long");
                }
                Err(error) => return refused(400, NO_REQUEST, format!("Not HTTP: {error}")),
            }
        };
        if request.names("expect", "100-continue") {
            self.socket.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        let length = request.header("content-length").map(str::parse::<usize>);
        request.body = match (request.header("transfer-encoding"), length) {
            (None, None) => Vec::new(),
            (None, Some(Ok(length))) if length <= MOST_IN_BODY => self.take(length)?,
            (None, Some(Ok(_))) => return too_long(),
            (Some(coding), None) if coding.eq_ignore_ascii_case("chunked") => self.parts()?,
            _ => return refused(400, NO_REQUEST, "The length of the body is not clear"),
        };
        Ok(request)
    }

    /// A body that comes in parts, each behind its length
    fn parts(&mut self) -> Result<Vec<u8>, Failed> {
        let mut body = Vec::new();
        loop {
            let (start, length) = loop {
                match httparse::parse_chunk_size(&self.unread) {
                    Ok(Status::Complete((start, length))) => break (start, length as usize),
                    Ok(Status::Partial) if self.unread.len() < MOST_IN_HEAD => self.read()?,
                    _ => return refused(400, NO_REQUEST, "The body is not in parts"),
                }
            };
            self.take(start)?;
            if length > MOST_IN_BODY - body.len() {
                return too_long();
            }
            if length == 0 {
                // Lines can follow that nobody needs, up to an empty one
                while !self.line()?.is_empty() {}
                return Ok(body);
            }
            body.extend(self.take(length)?);
            if !self.line()?.is_empty() {
                return refused(400, NO_REQUEST, "The body is not in parts");
            }
        }
    }

    fn line(&mut self) -> Result<Vec<u8>, Failed> {
        let end = loop {
            match self.unread.windows(2).position(|two| two == b"\r\n") {
                Some(end) => break end,
                None if self.unread.len() < MOST_IN_HEAD => self.read()?,
                None => return refused(400, NO_REQUEST, "A line of the body is too long"),
            }
        };
        let line = self.take(end)?;
        self.take(2)?;
        Ok(line)
    }

    /// Answer all at once
    fn answer(&mut self, status: u16, kind: &str, body: &str) -> io::Result<()> {
        let mut head = head(status);
        if status == 405 {
            head += "Allow: GET, POST, DELETE\r\n";
        }
        if !body.is_empty() {
            head += &format!("Content-Type: {kind}\r\n");
        }
        let length = body.len();
        let whole = format!("{head}Content-Length: {length}\r\n\r\n{body}");
        self.socket.write_all(whole.as_bytes())
    }

    /// Begin an answer that events make up
    fn begin(&mut self, request: &Request, session: &str) -> io::Result<()> {
        let mut head = head(200);
        // The last two are for proxies, which would hold events back to send them together
        for (name, value) in [
            ("Content-Type", EVENTS),
            ("Mcp-Session-Id", session),
            ("Cache-Control", "no-cache, no-transform"),
            ("X-Accel-Buffering", "no"),
        ] {
            head += &format!("{name}: {value}\r\n");
        }
        if request.in_parts {
            head += "Transfer-Encoding: chunked\r\n";
        }
        self.socket.write_all((head + "\r\n").as_bytes())
    }

    fn go_on(&mut self, request: &Request, text: &str) -> io::Result<()> {
        let part = match request.in_parts {
            true => format!("{:x}\r\n{text}\r\n", text.len()),
            false => text.to_string(),
        };
        self.socket.write_all(part.as_bytes())
    }

    /// A comment, which says nothing to the client but that the stream is alive
    fn give_sign(&mut self, request: &Request) -> io::Result<()> {
        self.go_on(request, ": keep-alive\n\n")
    }

    fn end(&mut self, request: &Request) -> io::Result<()> {
        let end: &[u8] = if request.in_parts { b"0\r\n\r\n" } else { b"" };
        self.socket.write_all(end)
    }

    /// Keep an answer open until the client goes, or `shutdown` ends the reading. The client
    /// has nothing more to say on this connection.
    fn stay(&mut self, request: &Request, sign: Duration) -> io::Result<()> {
        self.socket.set_read_timeout(Some(sign))?;
        loop {
            match self.read() {
                Ok(()) => self.unread.clear(),
                // The system tells either of the two, or that a signal came
                Err(error) => match error.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut => self.give_sign(request)?,
                    ErrorKind::Interrupted => {}
                    _ => return self.end(request),
                },
            }
        }
    }
}

fn too_long<T>() -> Result<T, Failed> {
    refused(413, NO_REQUEST, "The body of the request is too long")
}

/// The first lines of an answer
fn head(status: u16) -> String {
    let meaning = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    };
    let life = LIMITS.life.as_secs();
    format!("HTTP/1.1 {status} {meaning}\r\nKeep-Alive: timeout={life}\r\n")
}

/// An id that nobody can guess
fn new_id() -> String {
    // The keys of these come from the system, for each thread
    let half = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", half(), half())
}

/// The messages in the body of a request
fn messages_in(request: &Request) -> Result<Vec<Value>, Failed> {
    if !request.names("accept", JSON) || !request.names("accept", EVENTS) {
        let both = "Not Acceptable: Client must accept both application/json and text/event-stream";
        return refused(406, OTHER, both);
    }
    // A page in a browser can post other kinds without asking first
    if !request.names("content-type", JSON) {
        let kind = "Unsupported Media Type: Content-Type must be application/json";
        return refused(415, OTHER, kind);
    }
    let messages = match serde_json::from_slice(&request.body) {
        Ok(Value::Array(messages)) => messages,
        Ok(message) => vec![message],
        Err(_) => return refused(400, NO_JSON, "Parse error: Invalid JSON"),
    };
    if messages.is_empty() || !messages.iter().all(is_message) {
        return refused(400, NO_JSON, "Parse error: Invalid JSON-RPC message");
    }
    let initializes = |message: &&Value| message["method"] == "initialize";
    if messages.len() > 1 && messages.iter().any(|message| initializes(&message)) {
        let one = "Invalid Request: Only one initialization request is allowed";
        return refused(400, NO_REQUEST, one);
    }
    Ok(messages)
}

impl Http {
    fn answer(&self, connection: &mut Connection, request: &Request) -> Result<(), Failed> {
        if request.target.split('?').next() != Some(PATH) {
            return refused(404, OTHER, "Not found");
        }
        self.check_names(request)?;
        match request.method.as_str() {
            "POST" => self.take_messages(connection, request),
            "GET" => self.listen(connection, request),
            "DELETE" => self.end_session(connection, request),
            _ => refused(405, OTHER, "Method Not Allowed"),
        }
    }

    /// Check that a request is addressed to this machine, where only that can be meant
    fn check_names(&self, request: &Request) -> Result<(), Failed> {
        let host = request.header("host").unwrap_or_default();
        if self.names.is_empty() {
            return Ok(());
        }
        if !self.names.iter().any(|name| name == host) {
            return refused(403, OTHER, format!("Invalid Host header: {host}"));
        }
        let of_page = |origin: &&str| {
            let name = origin.strip_prefix("http://");
            !self.names.iter().any(|known| Some(known.as_str()) == name)
        };
        match request.header("origin").filter(of_page) {
            Some(origin) => refused(403, OTHER, format!("Invalid Origin header: {origin}")),
            None => Ok(()),
        }
    }

    fn take_messages(&self, connection: &mut Connection, request: &Request) -> Result<(), Failed> {
        let messages = messages_in(request)?;
        let held = match messages[0]["method"] == "initialize" {
            true => self.begin_session(),
            false => self.session_of(request)?,
        };
        let _running = self.server.running.begin();
        let (send, answers) = channel();
        for message in &messages {
            match self.server.take(&held.session, message) {
                Taken::Noted => {}
                Taken::Answer(answer) => drop(send.send(answer)),
                Taken::Call(call) => {
                    let send = send.clone();
                    call.start(move |answer| drop(send.send(answer)));
                }
            }
        }
        drop(send);
        let asks = |message: &Value| message.get("method").and(message.get("id")).is_some();
        if !messages.iter().any(asks) {
            return Ok(connection.answer(202, "", "")?);
        }
        connection.begin(request, &held.id)?;
        loop {
            match answers.recv_timeout(self.limits.sign) {
                Ok(answer) => {
                    let event = format!("event: message\ndata: {answer}\n\n");
                    connection.go_on(request, &event)?;
                }
                Err(RecvTimeoutError::Timeout) => connection.give_sign(request)?,
                Err(RecvTimeoutError::Disconnected) => return Ok(connection.end(request)?),
            }
        }
    }

    /// Hold a stream open for messages that the client did not ask for. There are none, but
    /// one that listens keeps its session.
    fn listen(&self, connection: &mut Connection, request: &Request) -> Result<(), Failed> {
        if !request.names("accept", EVENTS) {
            let kind = "Not Acceptable: Client must accept text/event-stream";
            return refused(406, OTHER, kind);
        }
        let held = self.session_of(request)?;
        let listener = connection.socket.try_clone()?;
        match locked(&self.sessions).get_mut(&held.id) {
            Some(visit) if visit.listener.is_some() => {
                let one = "Conflict: Only one SSE stream is allowed per session";
                return refused(409, OTHER, one);
            }
            Some(visit) => visit.listener = Some(listener),
            // Its client has left meanwhile
            None => return refused(404, NO_SESSION, "Session not found"),
        }
        let stayed = connection.begin(request, &held.id);
        let stayed = stayed.and_then(|()| connection.stay(request, self.limits.sign));
        if let Some(visit) = locked(&self.sessions).get_mut(&held.id) {
            visit.listener = None;
        }
        // This connection was for the stream alone
        stayed?;
        Err(Failed::Gone)
    }

    /// End the session of a client that leaves. Nobody waits for its calls any more.
    fn end_session(&self, connection: &mut Connection, request: &Request) -> Result<(), Failed> {
        let held = self.session_of(request)?;
        let visit = locked(&self.sessions).remove(&held.id);
        for call in locked(&held.session.calls).values() {
            call.cancel();
        }
        if let Some(listener) = visit.and_then(|visit| visit.listener) {
            let _ = listener.shutdown(Shutdown::Read);
        }
        Ok(connection.answer(200, "", "")?)
    }

    fn begin_session(&self) -> Held<'_> {
        let (id, session) = (new_id(), Arc::new(Session::new()));
        let visit = Visit {
            session: Arc::clone(&session),
            open: 1,
            since: Instant::now(),
            listener: None,
        };
        locked(&self.sessions).insert(id.clone(), visit);
        let http = self;
        Held { http, id, session }
    }

    /// The session that a request names. A client starts a new one when it reads a 404.
    fn session_of(&self, request: &Request) -> Result<Held<'_>, Failed> {
        let Some(id) = request.header("mcp-session-id") else {
            let missing = "Bad Request: Mcp-Session-Id header is required";
            return refused(400, OTHER, missing);
        };
        let version = request.header("mcp-protocol-version");
        if let Some(version) = version.filter(|version| !VERSIONS.contains(version)) {
            let known = VERSIONS.join(", ");
            return refused(
                400,
                OTHER,
                format!("Bad Request: Unsupported protocol version: {version} (supported versions: {known})"),
            );
        }
        let mut sessions = locked(&self.sessions);
        let Some(visit) = sessions.get_mut(id) else {
            return refused(404, NO_SESSION, "Session not found");
        };
        visit.open += 1;
        Ok(Held {
            http: self,
            id: id.to_string(),
            session: Arc::clone(&visit.session),
        })
    }

    /// Forget the sessions whose clients seem to be gone
    fn forget(&self) {
        let is_kept = |visit: &Visit| visit.open > 0 || visit.since.elapsed() < self.limits.life;
        locked(&self.sessions).retain(|_, visit| is_kept(visit));
    }

    /// Answer the requests of one connection until it ends
    fn converse(&self, socket: TcpStream) {
        // An answer goes out as it is, rather than wait for more to go with it
        let _ = socket.set_nodelay(true);
        let _ = socket.set_write_timeout(Some(self.limits.life));
        let unread = Vec::new();
        let mut connection = Connection { socket, unread };
        loop {
            let request = connection.request(self.limits.life);
            let is_last = request.as_ref().map_or(true, Request::is_last);
            let is_seen = request.as_ref().map_or(true, |it| it.method != "HEAD");
            let done = request.and_then(|request| self.answer(&mut connection, &request));
            let done = match done {
                Err(Failed::Refused {
                    status,
                    code,
                    reason,
                }) => {
                    let error = json!({ "code": code, "message": reason });
                    let body = json!({ "jsonrpc": "2.0", "error": error, "id": null }).to_string();
                    let body = if is_seen { body.as_str() } else { "" };
                    connection.answer(status, JSON, body).is_ok()
                }
                Err(Failed::Gone) => false,
                Ok(()) => true,
            };
            if is_last || !done {
                return;
            }
        }
    }

    fn accept(self: &Arc<Self>, listener: &TcpListener) -> ! {
        loop {
            let started = listener.accept().and_then(|(socket, _)| {
                let http = Arc::clone(self);
                thread::Builder::new().spawn(move || http.converse(socket))
            });
            if started.is_err() {
                // Out of files or threads, which others give back
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn in_url(host: &str) -> String {
    match host.contains(':') {
        true => format!("[{host}]"),
        false => host.to_string(),
    }
}

/// What a request can call a server that listens at `ip`. Nothing is asked of one that
/// others reach.
fn names_of(host: &str, ip: IpAddr, port: u16) -> Vec<String> {
    if !ip.to_canonical().is_loopback() {
        return Vec::new();
    }
    let names = ["127.0.0.1", "localhost", "[::1]"].map(str::to_string);
    let names = names
        .into_iter()
        .chain([in_url(host), in_url(&ip.to_string())]);
    names
        .map(|name| match port {
            80 => name,
            _ => format!("{name}:{port}"),
        })
        .collect()
}

/// Serve for as long as the program runs. Returns why it cannot.
pub(super) fn serve(server: &Arc<Server>, Address { host, port }: &Address) -> String {
    let listener = TcpListener::bind((host.as_str(), *port));
    let bound = listener.and_then(|it| it.local_addr().map(|address| (it, address)));
    let (listener, address) = match bound {
        Ok(bound) => bound,
        Err(error) => return format!("Cannot listen on {host}:{port}: {}", reason_of(&error)),
    };
    let http = Arc::new(Http {
        server: Arc::clone(server),
        limits: LIMITS,
        names: names_of(host, address.ip(), *port),
        sessions: Mutex::default(),
    });
    let looked_after = Arc::clone(&http);
    thread::spawn(move || loop {
        thread::sleep(ROUND);
        looked_after.forget();
        looked_after.server.tidy();
    });
    println!(
        "MCP HTTP server listening on http://{}:{port}{PATH}",
        in_url(host)
    );
    http.accept(&listener)
}

#[cfg(test)]
mod tests {
    use super::super::options::Options;
    use super::*;
    use std::net::SocketAddr;

    /// A server that listens, and where
    fn started(limits: Limits) -> (Arc<Http>, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let http = Arc::new(Http {
            server: Arc::new(Server::new(&Options::default())),
            limits,
            names: names_of("127.0.0.1", address.ip(), address.port()),
            sessions: Mutex::default(),
        });
        let served = Arc::clone(&http);
        thread::spawn(move || served.accept(&listener));
        (http, address)
    }

    /// A client that reads what the server writes
    struct Reader(Connection);

    impl Reader {
        fn new(address: SocketAddr) -> Self {
            let socket = TcpStream::connect(address).unwrap();
            socket.set_read_timeout(Some(PATIENCE)).unwrap();
            let unread = Vec::new();
            Self(Connection { socket, unread })
        }

        fn send(&mut self, text: &str) {
            self.0.socket.write_all(text.as_bytes()).unwrap();
        }

        fn line(&mut self) -> String {
            String::from_utf8(self.0.line().unwrap()).unwrap()
        }

        /// The status and the headers of the next answer
        fn head(&mut self) -> (u16, HashMap<String, String>) {
            let status = self.line().split(' ').nth(1).unwrap().parse().unwrap();
            let mut headers = HashMap::new();
            loop {
                let line = self.line();
                let Some((name, value)) = line.split_once(": ") else {
                    return (status, headers);
                };
                headers.insert(name.to_lowercase(), value.to_string());
            }
        }

        /// The next part of an answer that comes in parts
        fn part(&mut self) -> String {
            let length = usize::from_str_radix(&self.line(), 16).unwrap();
            let part = self.0.take(length).unwrap();
            assert_eq!(self.line(), "");
            String::from_utf8(part).unwrap()
        }

        /// The next answer to its end
        fn answer(&mut self) -> (u16, HashMap<String, String>, String) {
            let (status, headers) = self.head();
            let body = match headers.get("content-length") {
                Some(length) => {
                    let body = self.0.take(length.parse().unwrap()).unwrap();
                    String::from_utf8(body).unwrap()
                }
                None => std::iter::repeat_with(|| self.part())
                    .take_while(|part| !part.is_empty())
                    .collect(),
            };
            (status, headers, body)
        }
    }

    /// The text of a request, with the headers that each one has and some more
    fn request(address: SocketAddr, method: &str, more: &str, body: &str) -> String {
        let length = body.len();
        format!("{method} /mcp HTTP/1.1\r\nHost: {address}\r\nAccept: {JSON}, {EVENTS}\r\nContent-Type: {JSON}\r\nContent-Length: {length}\r\n{more}\r\n{body}")
    }

    const HELLO: &str = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;
    const LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    const NOTE: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

    /// A session that has begun, as a header names it
    fn begun(address: SocketAddr) -> String {
        let mut client = Reader::new(address);
        client.send(&request(address, "POST", "", HELLO));
        let (status, headers, body) = client.answer();
        assert_eq!((status, headers["content-type"].as_str()), (200, EVENTS));
        assert!(body.starts_with("event: message\ndata: {"), "{body}");
        assert!(body.contains(r#""protocolVersion":"2025-06-18""#), "{body}");
        format!("Mcp-Session-Id: {}\r\n", headers["mcp-session-id"])
    }

    #[test]
    fn a_session_goes_from_its_first_message_to_its_end() {
        let (http, address) = started(LIMITS);
        let session = begun(address);
        assert_ne!(session, begun(address));
        // All on one connection, two of them before the first answer
        let mut client = Reader::new(address);
        client.send(&request(address, "POST", &session, NOTE));
        client.send(&request(address, "POST", &session, LIST));
        assert_eq!(client.answer().0, 202);
        let (status, _, body) = client.answer();
        assert!(status == 200 && body.contains("elm_rename"), "{body}");
        let both = format!("[{NOTE},{LIST},{}]", LIST.replace('1', "\"b\""));
        client.send(&request(address, "POST", &session, &both));
        let (_, _, body) = client.answer();
        assert_eq!(body.matches("event: message\n").count(), 2);
        assert!(body.contains(r#""id":1,"#) && body.contains(r#""id":"b","#));

        let mut listening = Reader::new(address);
        listening.send(&request(address, "GET", &session, ""));
        assert_eq!(listening.head().0, 200);
        client.send(&request(address, "GET", &session, ""));
        let (status, _, body) = client.answer();
        assert_eq!(status, 409);
        assert!(body.contains("Only one SSE stream"), "{body}");

        client.send(&request(address, "DELETE", &session, ""));
        assert_eq!(client.answer().0, 200);
        // On Windows a stream that waits only ends with its next sign of life
        #[cfg(unix)]
        assert_eq!(listening.part(), "");
        client.send(&request(address, "POST", &session, LIST));
        let (status, _, body) = client.answer();
        assert_eq!(status, 404);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({ "jsonrpc": "2.0", "error": { "code": -32001, "message": "Session not found" }, "id": null })
        );
        assert_eq!(locked(&http.sessions).len(), 1);
    }

    #[test]
    fn a_request_that_is_not_for_this_server_is_refused() {
        let (_, address) = started(LIMITS);
        let session = begun(address);
        let good = request(address, "POST", &session, LIST);
        let without = |header: &str| {
            let lines = good
                .split_inclusive("\r\n")
                .filter(|line| !line.starts_with(header));
            lines.collect::<String>()
        };
        let named =
            |host: &str| good.replace(&format!("Host: {address}"), &format!("Host: {host}"));
        let with = |header: &str| request(address, "POST", &format!("{session}{header}\r\n"), LIST);
        let evil = format!("evil.example:{}", address.port());
        for (text, status, reason) in [
            (good.clone(), 200, "elm_rename"),
            (
                named(&format!("localhost:{}", address.port())),
                200,
                "elm_rename",
            ),
            (
                with(&format!("Origin: http://{address}")),
                200,
                "elm_rename",
            ),
            (named(&evil), 403, "Invalid Host header: evil.example:"),
            (without("Host"), 403, "Invalid Host header: "),
            (
                with("Origin: http://evil.example"),
                403,
                "Invalid Origin header: http://evil.example",
            ),
            (without("Accept"), 406, "Client must accept both"),
            (without("Content-Type"), 415, "Content-Type must be"),
            (
                without("Mcp-Session-Id"),
                400,
                "Mcp-Session-Id header is required",
            ),
            (
                with("Mcp-Protocol-Version: 1999-01-01"),
                400,
                "Unsupported protocol version: 1999-01-01 (supported versions: 2025-11-25, ",
            ),
            (
                request(address, "POST", &session, "{"),
                400,
                "Parse error: Invalid JSON\"",
            ),
            (
                request(address, "POST", &session, "[]"),
                400,
                "Invalid JSON-RPC message",
            ),
            (
                request(address, "POST", &session, "{\"id\":1}"),
                400,
                "Invalid JSON-RPC message",
            ),
            (
                request(address, "POST", "", &format!("[{HELLO},{LIST}]")),
                400,
                "Only one initialization request",
            ),
            (
                request(address, "PUT", &session, ""),
                405,
                "Method Not Allowed",
            ),
            (request(address, "HEAD", &session, ""), 405, ""),
            (good.replace("/mcp", "/other"), 404, "Not found"),
            (good.replace("/mcp", "/mcp?a=b"), 200, "elm_rename"),
        ] {
            let mut client = Reader::new(address);
            client.send(&text);
            let (told, _, body) = client.answer();
            assert!(
                told == status && body.contains(reason),
                "{text}\n{told} {body}"
            );
        }
    }

    #[test]
    fn a_request_is_read_however_it_is_sent() {
        let (_, address) = started(LIMITS);
        let session = begun(address);
        let mut client = Reader::new(address);
        let whole = request(address, "POST", &session, LIST);
        let (head, _) = whole.split_once("\r\n\r\n").unwrap();
        let length = format!("Content-Length: {}", LIST.len());

        client.send(&format!("{head}\r\nExpect: 100-continue\r\n\r\n"));
        assert_eq!(client.line(), "HTTP/1.1 100 Continue");
        assert_eq!(client.line(), "");
        client.send(LIST);
        assert!(client.answer().2.contains("elm_rename"));

        let (one, two) = LIST.split_at(20);
        let in_parts = head.replace(&length, "Transfer-Encoding: chunked");
        client.send(&format!("{in_parts}\r\n\r\n14;a=b\r\n{one}\r\n"));
        client.send(&format!(
            "{:X}\r\n{two}\r\n0\r\nTrailer: a\r\n\r\n",
            two.len()
        ));
        assert!(client.answer().2.contains("elm_rename"));

        for (text, status) in [
            (format!("{head}\r\nTransfer-Encoding: chunked\r\n\r\n"), 400),
            (
                format!(
                    "{}\r\n\r\n",
                    head.replace(&length, "Content-Length: 99999999999")
                ),
                413,
            ),
            (
                format!("{}\r\n\r\n", head.replace(&length, &"A: b\r\n".repeat(200))),
                431,
            ),
            ("What is this\r\n\r\n".to_string(), 400),
        ] {
            let mut client = Reader::new(address);
            client.send(&text);
            assert_eq!(client.answer().0, status);
            assert_eq!(client.0.socket.read(&mut [0]).unwrap(), 0);
        }

        // One that knows nothing of parts reads to the end of the connection
        let mut client = Reader::new(address);
        client.send(&whole.replace("HTTP/1.1", "HTTP/1.0"));
        let (status, headers) = client.head();
        assert!(status == 200 && !headers.contains_key("transfer-encoding"));
        let mut rest = client.0.unread;
        client.0.socket.read_to_end(&mut rest).unwrap();
        assert!(rest.starts_with(b"event: message\ndata: {") && rest.ends_with(b"}\n\n"));
    }

    #[test]
    fn a_session_lives_as_long_as_its_client_listens() {
        let (http, address) = started(Limits {
            life: Duration::from_millis(400),
            sign: Duration::from_millis(20),
        });
        let (listens, gone) = (begun(address), begun(address));
        let mut listening = Reader::new(address);
        listening.send(&request(address, "GET", &listens, ""));
        assert_eq!(listening.head().0, 200);
        http.forget();
        assert_eq!(locked(&http.sessions).len(), 2);
        thread::sleep(Duration::from_millis(500));
        for _ in 0..3 {
            assert_eq!(listening.part(), ": keep-alive\n\n");
        }
        http.forget();
        let statuses = [listens, gone].map(|session| {
            let mut client = Reader::new(address);
            client.send(&request(address, "POST", &session, LIST));
            client.answer().0
        });
        assert_eq!(statuses, [200, 404]);
        // One that goes without a word is noticed all the same
        drop(listening);
        let until = Instant::now() + PATIENCE;
        while locked(&http.sessions).values().any(|visit| visit.open > 0) {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(5));
        }
    }
}
