//! A connection to a VS Code server: platform/remote/common/remoteAgentConnection.ts
//! `connectToRemoteExtensionHostAgent` over nodeSocketFactory.ts's raw socket (managedSocket.ts
//! `makeRawSocketHeaders`, `skipWebSocketFrames=true`), then ipc.net.ts `PersistentProtocol` frames, reconnected after a
//! lost link as `PersistentConnection` does.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use base64::Engine;
use exthost::frame::{Frame, FrameReader, FrameType, encode_frame};
use serde_json::{Value as Json, json};

use crate::endpoint::{Endpoint, Event};

/// remoteAgentConnection.ts `ConnectionType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionType {
    Management = 1,
    ExtensionHost = 2,
    Tunnel = 3,
}

impl ConnectionType {
    fn label(self) -> &'static str {
        match self {
            ConnectionType::Management => "Management",
            ConnectionType::ExtensionHost => "ExtensionHost",
            ConnectionType::Tunnel => "Tunnel",
        }
    }
}

/// Where the server listens, as a resolver's `ResolvedAuthority` gives it.
#[derive(Debug, Clone)]
pub struct Address {
    pub host: String,
    pub port: u16,
    /// `RemoteAuthorities.getServerRootPath()`: `/<quality>-<commit>`, or empty for a server built from source.
    pub server_root_path: String,
    /// The server's `--connection-token`; upstream sends twenty zeros without one.
    pub connection_token: Option<String>,
    /// The client's commit. The server refuses a different one only when both are set.
    pub commit: Option<String>,
}

/// ipc.net.ts `ProtocolConstants.KeepAliveSendTime`.
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// remoteAgentConnection.ts: the handshake answers within 10 s.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// ipc.net.ts `ProtocolConstants.TimeoutTime`: the server sends a keep-alive every 5 s, so a socket silent this long
/// lost its link.
const SILENCE: Duration = Duration::from_secs(20);
/// A write that cannot go out this long is a lost link too.
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);
/// remoteAgentConnection.ts `getReconnectionWait`'s `TIMES`, in seconds; the last one repeats.
const RECONNECTION_WAITS: [u64; 9] = [0, 5, 5, 10, 10, 10, 10, 10, 30];
/// ipc.net.ts `ProtocolConstants.ReconnectionGraceTime`: how long the server keeps a lost connection.
const RECONNECTION_GRACE: Duration = Duration::from_secs(3 * 60 * 60);

struct Writer {
    stream: TcpStream,
    outgoing_id: u32,
    incoming_id: u32,
    /// `_outgoingUnackMsg`: the regular messages the server has not acknowledged, sent again after a reconnection.
    unacked: VecDeque<Frame>,
    /// The last of `unacked` written to the current socket.
    written_id: u32,
    /// The server's `Pause` (an extension host's socket on its way to the host): regular messages wait for `Resume`.
    paused: bool,
    /// Dropped here or ended by the server; no reconnection follows.
    closed: bool,
}

impl Writer {
    fn write(&mut self, frame: &Frame) -> anyhow::Result<()> {
        let mut bytes = Vec::with_capacity(exthost::frame::HEADER_LENGTH + frame.data.len());
        encode_frame(frame, &mut bytes);
        self.stream.write_all(&bytes).context("writing to the remote socket")
    }

    /// Writes the unacknowledged messages not yet on this socket; a failed write ends the socket, whose reader then
    /// reconnects and sends them again.
    fn flush_unacked(&mut self) {
        if self.paused {
            return;
        }
        let mut bytes = Vec::new();
        for frame in self.unacked.iter().filter(|frame| frame.id > self.written_id) {
            encode_frame(frame, &mut bytes);
        }
        if let Some(last) = self.unacked.back() {
            self.written_id = self.written_id.max(last.id);
        }
        if !bytes.is_empty() && self.stream.write_all(&bytes).is_err() {
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// `_receiveMessage`: what the server acknowledges is no longer kept.
    fn acknowledged(&mut self, ack: u32) {
        while self.unacked.front().is_some_and(|frame| frame.id <= ack) {
            self.unacked.pop_front();
        }
    }
}

/// What a connection needs to reconnect.
struct Shared {
    writer: Mutex<Writer>,
    kind: ConnectionType,
    args: Option<Json>,
    reconnection_token: String,
    endpoint: Option<Arc<Endpoint>>,
}

impl Shared {
    fn closed(&self) -> bool {
        self.writer.lock().map_or(true, |writer| writer.closed)
    }

    fn close(&self) {
        if let Ok(mut writer) = self.writer.lock() {
            writer.closed = true;
        }
    }
}

/// An open `PersistentProtocol`: `send` writes regular messages, `take_messages` yields the server's, each acknowledged.
/// A connection of an endpoint survives a lost link: it reconnects with its token and resends what the server missed.
pub struct Connection {
    shared: Arc<Shared>,
    /// In a mutex so a connection can be shared between threads; its one reader takes it.
    messages: Mutex<Option<Receiver<Vec<u8>>>>,
    /// The server's first control message after the handshake (`{ type: 'ok' }`, or the extension host's `{ debugPort }`).
    pub first_message: Json,
    pub reconnection_token: String,
}

/// The server's answer to a reconnection it cannot take: the connection is gone for good.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// A socket after the handshake: the bytes read past it, the first message, and whether the server paused writing.
struct Handshaken {
    stream: TcpStream,
    reader: FrameReader,
    first_message: Json,
    paused: bool,
}

impl Connection {
    /// The server's regular messages, for the one reader of the connection.
    pub fn take_messages(&self) -> Option<Receiver<Vec<u8>>> {
        self.messages.lock().expect("messages").take()
    }

    /// A connection to `address` that ends with its socket.
    pub fn open(address: &Address, kind: ConnectionType, args: Option<Json>) -> anyhow::Result<Connection> {
        Connection::start(address, None, kind, args)
    }

    /// A connection to `endpoint`'s server that reconnects when its link is lost.
    pub fn open_on(endpoint: &Arc<Endpoint>, kind: ConnectionType, args: Option<Json>) -> anyhow::Result<Connection> {
        Connection::start(&endpoint.address().0, Some(endpoint.clone()), kind, args)
    }

    fn start(address: &Address, endpoint: Option<Arc<Endpoint>>, kind: ConnectionType, args: Option<Json>) -> anyhow::Result<Connection> {
        let reconnection_token = uuid();
        let Handshaken { stream, reader, first_message, paused } = handshake(address, kind, args.as_ref(), &reconnection_token, false)?;
        let writer = Writer { stream: stream.try_clone()?, outgoing_id: 0, incoming_id: 0, unacked: VecDeque::new(), written_id: 0, paused, closed: false };
        let shared = Arc::new(Shared { writer: Mutex::new(writer), kind, args, reconnection_token: reconnection_token.clone(), endpoint });
        let (sender, messages) = mpsc::channel();
        spawn_reader(stream, reader, shared.clone(), sender);
        spawn_keep_alive(shared.clone());
        Ok(Connection { shared, messages: Mutex::new(Some(messages)), first_message, reconnection_token })
    }

    /// `PersistentProtocol.send`: a regular message, acknowledging the last one received. Kept until the server
    /// acknowledges it; while the link is down it waits for the reconnection.
    pub fn send(&self, data: Vec<u8>) -> anyhow::Result<()> {
        let mut writer = self.shared.writer.lock().map_err(|_| anyhow::anyhow!("remote writer poisoned"))?;
        if writer.closed {
            bail!("the remote connection is closed");
        }
        writer.outgoing_id += 1;
        let frame = Frame { kind: FrameType::Regular, id: writer.outgoing_id, ack: writer.incoming_id, data };
        writer.unacked.push_back(frame);
        writer.flush_unacked();
        Ok(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Ok(mut writer) = self.shared.writer.lock() {
            if !writer.closed {
                let _ = writer.write(&Frame { kind: FrameType::Disconnect, id: 0, ack: 0, data: Vec::new() });
                let _ = writer.stream.shutdown(std::net::Shutdown::Both);
                writer.closed = true;
            }
        }
    }
}

/// remoteAgentConnection.ts `connectToRemoteExtensionHostAgent`'s handshake on a new socket: the upgrade, then
/// auth, sign and the connection type; a reconnection names the same token. A server's refusal is `Refused`.
fn handshake(address: &Address, kind: ConnectionType, args: Option<&Json>, reconnection_token: &str, reconnection: bool) -> anyhow::Result<Handshaken> {
    let mut stream = TcpStream::connect_timeout(&socket_address(address)?, HANDSHAKE_TIMEOUT).with_context(|| format!("connecting to {}:{}", address.host, address.port))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut reader = FrameReader::default();
    let mut paused = false;
    upgrade(&mut stream, address, reconnection_token, reconnection, &mut reader)?;
    let mut writer = stream.try_clone()?;

    // 3/6: AuthRequest.
    let data = uuid();
    send_control(&mut writer, &json!({ "type": "auth", "auth": address.connection_token.as_deref().unwrap_or("00000000000000000000"), "data": data }))?;
    // 4/6: SignRequest. Without vsda (a server built from source) there is nothing to validate, and `sign` gives the
    // data back as it is (abstractSignService.ts).
    let sign = read_control(&mut stream, &mut reader, &mut paused)?;
    if sign["type"] != "sign" || !sign["data"].is_string() {
        bail!("unexpected handshake message from the server: {sign}");
    }
    // 5/6: ConnectionTypeRequest.
    let mut request = json!({ "type": "connectionType", "signedData": sign["data"], "desiredConnectionType": kind as u8 });
    if let Some(commit) = &address.commit {
        request["commit"] = json!(commit);
    }
    if let Some(args) = args {
        request["args"] = args.clone();
    }
    send_control(&mut writer, &request)?;
    // 6/6: the first message, or the server's refusal.
    let first_message = read_control(&mut stream, &mut reader, &mut paused)?;
    if first_message["type"] == "error" {
        let reason = first_message["reason"].as_str().unwrap_or("no reason given");
        return Err(Refused(format!("the server refused the {} connection: {reason}", kind.label())).into());
    }
    stream.set_read_timeout(Some(SILENCE))?;
    Ok(Handshaken { stream, reader, first_message, paused })
}

fn socket_address(address: &Address) -> anyhow::Result<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    (address.host.as_str(), address.port).to_socket_addrs()?.next().with_context(|| format!("no address for {}", address.host))
}

/// nodeSocketFactory.ts `connect`: the raw headers, then everything up to the blank line is the server's answer.
fn upgrade(stream: &mut TcpStream, address: &Address, reconnection_token: &str, reconnection: bool, reader: &mut FrameReader) -> anyhow::Result<()> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|error| anyhow::anyhow!("no random bytes: {error}"))?;
    let nonce = base64::engine::general_purpose::STANDARD.encode(nonce);
    let path = if address.server_root_path.is_empty() { "/" } else { address.server_root_path.as_str() };
    let request = format!(
        "GET ws://localhost{path}?reconnectionToken={reconnection_token}&reconnection={reconnection}&skipWebSocketFrames=true HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: {nonce}\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        let read = stream.read(&mut chunk).context("reading the server's upgrade answer")?;
        if read == 0 {
            bail!("the server closed the socket during the upgrade");
        }
        response.extend_from_slice(&chunk[..read]);
        if let Some(end) = response.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
        if response.len() > 64 * 1024 {
            bail!("the server's upgrade answer has no end");
        }
    };
    let head = String::from_utf8_lossy(&response[..end]);
    let status = head.lines().next().unwrap_or_default();
    if !status.contains(" 101") {
        bail!("the server did not switch protocols: {status}");
    }
    reader.push(&response[end..]);
    Ok(())
}

fn send_control(stream: &mut TcpStream, message: &Json) -> anyhow::Result<()> {
    let mut bytes = Vec::new();
    encode_frame(&Frame { kind: FrameType::Control, id: 0, ack: 0, data: message.to_string().into_bytes() }, &mut bytes);
    stream.write_all(&bytes).context("writing to the remote socket")
}

/// `readOneControlMessage`: control frames carry the handshake; anything else before it is skipped, but for the
/// server's `Pause` and `Resume`.
fn read_control(stream: &mut TcpStream, reader: &mut FrameReader, paused: &mut bool) -> anyhow::Result<Json> {
    let mut chunk = [0u8; 4096];
    loop {
        while let Some(frame) = reader.next_frame()? {
            match frame.kind {
                FrameType::Control => return serde_json::from_slice(&frame.data).context("a malformed handshake message"),
                FrameType::Pause => *paused = true,
                FrameType::Resume => *paused = false,
                _ => {}
            }
        }
        let read = stream.read(&mut chunk).context("waiting for the server's handshake answer")?;
        if read == 0 {
            bail!("the server closed the socket during the handshake");
        }
        reader.push(&chunk[..read]);
    }
}

/// Why a socket's reading ended.
enum Ended {
    /// The server said goodbye, the connection was dropped here, or no one reads its messages.
    Closed,
    /// The link: an error, the end of the socket, or a silence.
    Lost(String),
}

fn spawn_reader(stream: TcpStream, reader: FrameReader, shared: Arc<Shared>, sender: Sender<Vec<u8>>) {
    std::thread::Builder::new()
        .name(format!("remote-{}", shared.kind.label().to_lowercase()))
        .spawn(move || {
            let (mut stream, mut reader) = (stream, reader);
            loop {
                let lost = match read_socket(&mut stream, &mut reader, &shared, &sender) {
                    Ended::Closed => return shared.close(),
                    Ended::Lost(why) => why,
                };
                let _ = stream.shutdown(std::net::Shutdown::Both);
                let Some(endpoint) = shared.endpoint.clone() else { return shared.close() };
                if shared.closed() {
                    return;
                }
                eprintln!("[remote] the {} connection lost its link: {lost}", shared.kind.label());
                match reconnect(&shared, &endpoint) {
                    Some((new_stream, new_reader)) => (stream, reader) = (new_stream, new_reader),
                    None => return shared.close(),
                }
            }
        })
        .expect("spawn the remote reader thread");
}

/// Reads the socket's frames until it ends: regular messages go to `sender`, each acknowledged.
fn read_socket(stream: &mut TcpStream, reader: &mut FrameReader, shared: &Shared, sender: &Sender<Vec<u8>>) -> Ended {
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        loop {
            let frame = match reader.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => return Ended::Lost(format!("a malformed frame: {error}")),
            };
            let Ok(mut state) = shared.writer.lock() else { return Ended::Closed };
            if state.closed {
                return Ended::Closed;
            }
            state.acknowledged(frame.ack);
            match frame.kind {
                FrameType::Regular => {
                    // A replayed message after a reconnection comes again with an id already seen.
                    if frame.id <= state.incoming_id {
                        continue;
                    }
                    state.incoming_id = frame.id;
                    let ack = Frame { kind: FrameType::Ack, id: 0, ack: state.incoming_id, data: Vec::new() };
                    let _ = state.write(&ack);
                    drop(state);
                    if sender.send(frame.data).is_err() {
                        return Ended::Closed;
                    }
                }
                FrameType::Pause => state.paused = true,
                FrameType::Resume => {
                    state.paused = false;
                    state.flush_unacked();
                }
                FrameType::ReplayRequest => {
                    state.written_id = 0;
                    state.flush_unacked();
                }
                FrameType::Disconnect => return Ended::Closed,
                _ => {}
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Ended::Lost("the socket closed".into()),
            Ok(read) => reader.push(&chunk[..read]),
            Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => return Ended::Lost(format!("nothing came for {} s", SILENCE.as_secs())),
            Err(error) => return Ended::Lost(error.to_string()),
        }
    }
}

/// remoteAgentConnection.ts `_runReconnectingLoop`: waits, then reconnects with the connection's token, the address
/// resolved again when the last one fails; the waits grow to 30 s. Gives up when the server refuses the token or the
/// grace time passed. On success the socket is the writer's, and what the server missed is sent again.
fn reconnect(shared: &Shared, endpoint: &Endpoint) -> Option<(TcpStream, FrameReader)> {
    let kind = shared.kind;
    let started = Instant::now();
    let mut attempt = 0u32;
    loop {
        let retry_in = Duration::from_secs(RECONNECTION_WAITS[(attempt as usize).min(RECONNECTION_WAITS.len() - 1)]);
        endpoint.emit(Event::Lost { kind, attempt, retry_in });
        endpoint.wait(retry_in, &|| shared.closed());
        if shared.closed() {
            return None;
        }
        endpoint.emit(Event::Reconnecting { kind, attempt });
        let handshaken = {
            let (address, generation) = endpoint.address();
            let reconnect = |address: &Address| handshake(address, kind, shared.args.as_ref(), &shared.reconnection_token, true);
            match reconnect(&address) {
                Err(error) if error.downcast_ref::<Refused>().is_none() => endpoint.refresh(generation).and_then(|(address, _)| reconnect(&address)),
                result => result,
            }
        };
        match handshaken {
            Ok(Handshaken { stream, reader, paused, .. }) => {
                let Ok(mut writer) = shared.writer.lock() else { return None };
                if writer.closed {
                    return None;
                }
                let Ok(clone) = stream.try_clone() else { continue };
                writer.stream = clone;
                writer.paused = paused;
                writer.written_id = 0;
                // `endAcceptReconnection`: acknowledge again what came, then send again what the server has not.
                let ack = Frame { kind: FrameType::Ack, id: 0, ack: writer.incoming_id, data: Vec::new() };
                let _ = writer.write(&ack);
                writer.flush_unacked();
                drop(writer);
                eprintln!("[remote] the {} connection reconnected after {:?}", kind.label(), started.elapsed());
                endpoint.emit(Event::Reconnected { kind });
                return Some((stream, reader));
            }
            Err(error) if error.downcast_ref::<Refused>().is_some() => {
                endpoint.emit(Event::Failed { kind, reason: error.to_string() });
                return None;
            }
            Err(error) => {
                eprintln!("[remote] reconnecting the {} connection failed: {error:#}", kind.label());
                attempt += 1;
                if started.elapsed() > RECONNECTION_GRACE {
                    endpoint.emit(Event::Failed { kind, reason: format!("no reconnection in {} hours", RECONNECTION_GRACE.as_secs() / 3600) });
                    return None;
                }
            }
        }
    }
}

/// ipc.net.ts `_sendKeepAlive`: an empty frame every 5 s keeps the server's timeout check from firing while it waits.
/// A failed write ends the socket, which its reader reconnects.
fn spawn_keep_alive(shared: Arc<Shared>) {
    std::thread::Builder::new()
        .name("remote-keep-alive".into())
        .spawn(move || {
            loop {
                std::thread::sleep(KEEP_ALIVE);
                let Ok(mut state) = shared.writer.lock() else { return };
                if state.closed {
                    return;
                }
                if state.paused {
                    continue;
                }
                let frame = Frame { kind: FrameType::KeepAlive, id: 0, ack: state.incoming_id, data: Vec::new() };
                if state.write(&frame).is_err() {
                    let _ = state.stream.shutdown(std::net::Shutdown::Both);
                }
            }
        })
        .expect("spawn the remote keep-alive thread");
}

/// `generateUuid`: a random version 4 UUID.
pub fn uuid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("random bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// One socket of a fake server: the upgrade request's query, then its frames.
    struct ServerSocket {
        stream: TcpStream,
        reader: FrameReader,
        query: String,
    }

    impl ServerSocket {
        /// Accepts a socket and answers its upgrade, auth and connection type with `answer`.
        fn accept(listener: &TcpListener, answer: Json) -> ServerSocket {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            let query = head.split_whitespace().nth(1).unwrap().split_once('?').unwrap().1.to_owned();
            stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n").unwrap();
            let mut socket = ServerSocket { stream, reader: FrameReader::default(), query };
            assert_eq!(socket.frame().kind, FrameType::Control);
            socket.write(FrameType::Control, 0, 0, json!({ "type": "sign", "data": "x" }).to_string().into_bytes());
            assert_eq!(socket.frame().kind, FrameType::Control);
            socket.write(FrameType::Control, 0, 0, answer.to_string().into_bytes());
            socket
        }

        fn frame(&mut self) -> Frame {
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(frame) = self.reader.next_frame().unwrap() {
                    return frame;
                }
                let read = self.stream.read(&mut chunk).unwrap();
                assert!(read > 0, "the client closed the socket");
                self.reader.push(&chunk[..read]);
            }
        }

        /// The next regular frame, past acks and keep-alives.
        fn regular(&mut self) -> Frame {
            loop {
                let frame = self.frame();
                if frame.kind == FrameType::Regular {
                    return frame;
                }
            }
        }

        fn write(&mut self, kind: FrameType, id: u32, ack: u32, data: Vec<u8>) {
            let mut bytes = Vec::new();
            encode_frame(&Frame { kind, id, ack, data }, &mut bytes);
            self.stream.write_all(&bytes).unwrap();
        }
    }

    fn listening() -> (TcpListener, Address) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = Address { host: "127.0.0.1".into(), port: listener.local_addr().unwrap().port(), server_root_path: String::new(), connection_token: None, commit: None };
        (listener, address)
    }

    fn query_value<'a>(query: &'a str, key: &str) -> &'a str {
        query.split('&').find_map(|pair| pair.strip_prefix(key)?.strip_prefix('=')).unwrap()
    }

    #[test]
    fn a_lost_link_reconnects_with_the_token_and_sends_what_the_server_missed() {
        let (listener, address) = listening();
        let endpoint = Endpoint::fixed(address);
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = events.clone();
        endpoint.set_listener(move |event| recorded.lock().unwrap().push(event));
        let server = std::thread::spawn(move || {
            let mut first = ServerSocket::accept(&listener, json!({ "type": "ok" }));
            assert_eq!(query_value(&first.query, "reconnection"), "false");
            let token = query_value(&first.query, "reconnectionToken").to_owned();
            // The first message arrives, then the link drops before the server acknowledges it.
            assert_eq!(first.regular().data, b"one");
            drop(first);
            let mut second = ServerSocket::accept(&listener, json!({ "type": "ok" }));
            assert_eq!(query_value(&second.query, "reconnection"), "true");
            assert_eq!(query_value(&second.query, "reconnectionToken"), token);
            let resent = second.regular();
            assert_eq!((resent.id, resent.data.as_slice()), (1, b"one".as_slice()));
            second.write(FrameType::Regular, 1, 1, b"answer".to_vec());
            let next = second.regular();
            assert_eq!((next.id, next.data.as_slice()), (2, b"two".as_slice()));
            second
        });
        let connection = Connection::open_on(&endpoint, ConnectionType::Management, None).unwrap();
        let messages = connection.take_messages().unwrap();
        connection.send(b"one".to_vec()).unwrap();
        assert_eq!(messages.recv_timeout(Duration::from_secs(10)).unwrap(), b"answer");
        connection.send(b"two".to_vec()).unwrap();
        let _second = server.join().unwrap();
        let kind = ConnectionType::Management;
        assert_eq!(*events.lock().unwrap(), [Event::Lost { kind, attempt: 0, retry_in: Duration::ZERO }, Event::Reconnecting { kind, attempt: 0 }, Event::Reconnected { kind }]);
    }

    #[test]
    fn a_refused_reconnection_closes_the_connection_for_good() {
        let (listener, address) = listening();
        let endpoint = Endpoint::fixed(address);
        let (sender, events) = mpsc::channel();
        endpoint.set_listener(move |event| drop(sender.send(event)));
        let server = std::thread::spawn(move || {
            drop(ServerSocket::accept(&listener, json!({ "type": "ok" })));
            ServerSocket::accept(&listener, json!({ "type": "error", "reason": "Unknown reconnection token (seen before)" }))
        });
        let connection = Connection::open_on(&endpoint, ConnectionType::ExtensionHost, None).unwrap();
        let messages = connection.take_messages().unwrap();
        let _refused = server.join().unwrap();
        let failed = loop {
            match events.recv_timeout(Duration::from_secs(10)).unwrap() {
                Event::Failed { reason, .. } => break reason,
                _ => continue,
            }
        };
        assert!(failed.contains("Unknown reconnection token"), "{failed}");
        assert!(messages.recv_timeout(Duration::from_secs(10)).is_err());
        assert!(connection.send(b"late".to_vec()).is_err());
    }
}
