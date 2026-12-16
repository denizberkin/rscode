//! A connection to a VS Code server: platform/remote/common/remoteAgentConnection.ts
//! `connectToRemoteExtensionHostAgent` over nodeSocketFactory.ts's raw socket (managedSocket.ts
//! `makeRawSocketHeaders`, `skipWebSocketFrames=true`), then ipc.net.ts `PersistentProtocol` frames.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use exthost::frame::{Frame, FrameReader, FrameType, encode_frame};
use serde_json::{Value as Json, json};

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

struct Writer {
    stream: TcpStream,
    outgoing_id: u32,
    incoming_id: u32,
    closed: bool,
}

impl Writer {
    fn write(&mut self, frame: &Frame) -> anyhow::Result<()> {
        let mut bytes = Vec::with_capacity(exthost::frame::HEADER_LENGTH + frame.data.len());
        encode_frame(frame, &mut bytes);
        self.stream.write_all(&bytes).context("writing to the remote socket")
    }
}

/// An open `PersistentProtocol`: `send` writes regular messages, `take_messages` yields the server's, each acknowledged.
pub struct Connection {
    writer: Arc<Mutex<Writer>>,
    /// In a mutex so a connection can be shared between threads; its one reader takes it.
    messages: Mutex<Option<Receiver<Vec<u8>>>>,
    /// The server's first control message after the handshake (`{ type: 'ok' }`, or the extension host's `{ debugPort }`).
    pub first_message: Json,
    pub reconnection_token: String,
}

impl Connection {
    /// The server's regular messages, for the one reader of the connection.
    pub fn take_messages(&self) -> Option<Receiver<Vec<u8>>> {
        self.messages.lock().expect("messages").take()
    }

    pub fn open(address: &Address, kind: ConnectionType, args: Option<Json>) -> anyhow::Result<Connection> {
        let reconnection_token = uuid();
        let mut stream = TcpStream::connect((address.host.as_str(), address.port)).with_context(|| format!("connecting to {}:{}", address.host, address.port))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let mut reader = FrameReader::default();
        upgrade(&mut stream, address, &reconnection_token, &mut reader)?;
        let mut writer = Writer { stream: stream.try_clone()?, outgoing_id: 0, incoming_id: 0, closed: false };

        // 3/6: AuthRequest.
        let data = uuid();
        send_control(&mut writer, &json!({ "type": "auth", "auth": address.connection_token.as_deref().unwrap_or("00000000000000000000"), "data": data }))?;
        // 4/6: SignRequest. Without vsda (a server built from source) there is nothing to validate, and `sign` gives the
        // data back as it is (abstractSignService.ts).
        let sign = read_control(&mut stream, &mut reader)?;
        if sign["type"] != "sign" || !sign["data"].is_string() {
            bail!("unexpected handshake message from the server: {sign}");
        }
        // 5/6: ConnectionTypeRequest.
        let mut request = json!({ "type": "connectionType", "signedData": sign["data"], "desiredConnectionType": kind as u8 });
        if let Some(commit) = &address.commit {
            request["commit"] = json!(commit);
        }
        if let Some(args) = args {
            request["args"] = args;
        }
        send_control(&mut writer, &request)?;
        // 6/6: the first message, or the server's refusal.
        let first_message = read_control(&mut stream, &mut reader)?;
        if first_message["type"] == "error" {
            bail!("the server refused the {} connection: {}", kind.label(), first_message["reason"].as_str().unwrap_or("no reason given"));
        }
        stream.set_read_timeout(None)?;

        let writer = Arc::new(Mutex::new(writer));
        let (sender, messages) = mpsc::channel();
        spawn_reader(stream, reader, writer.clone(), sender, kind);
        spawn_keep_alive(writer.clone());
        Ok(Connection { writer, messages: Mutex::new(Some(messages)), first_message, reconnection_token })
    }

    /// `PersistentProtocol.send`: a regular message, acknowledging the last one received.
    pub fn send(&self, data: Vec<u8>) -> anyhow::Result<()> {
        let mut writer = self.writer.lock().map_err(|_| anyhow::anyhow!("remote writer poisoned"))?;
        if writer.closed {
            bail!("the remote connection is closed");
        }
        writer.outgoing_id += 1;
        let frame = Frame { kind: FrameType::Regular, id: writer.outgoing_id, ack: writer.incoming_id, data };
        writer.write(&frame)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Ok(mut writer) = self.writer.lock() {
            if !writer.closed {
                let _ = writer.write(&Frame { kind: FrameType::Disconnect, id: 0, ack: 0, data: Vec::new() });
                let _ = writer.stream.shutdown(std::net::Shutdown::Both);
                writer.closed = true;
            }
        }
    }
}

/// nodeSocketFactory.ts `connect`: the raw headers, then everything up to the blank line is the server's answer.
fn upgrade(stream: &mut TcpStream, address: &Address, reconnection_token: &str, reader: &mut FrameReader) -> anyhow::Result<()> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|error| anyhow::anyhow!("no random bytes: {error}"))?;
    let nonce = base64::engine::general_purpose::STANDARD.encode(nonce);
    let path = if address.server_root_path.is_empty() { "/" } else { address.server_root_path.as_str() };
    let request = format!(
        "GET ws://localhost{path}?reconnectionToken={reconnection_token}&reconnection=false&skipWebSocketFrames=true HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: {nonce}\r\n\r\n"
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

fn send_control(writer: &mut Writer, message: &Json) -> anyhow::Result<()> {
    writer.write(&Frame { kind: FrameType::Control, id: 0, ack: 0, data: message.to_string().into_bytes() })
}

/// `readOneControlMessage`: control frames carry the handshake; anything else before it is skipped.
fn read_control(stream: &mut TcpStream, reader: &mut FrameReader) -> anyhow::Result<Json> {
    let mut chunk = [0u8; 4096];
    loop {
        while let Some(frame) = reader.next_frame()? {
            if frame.kind == FrameType::Control {
                return serde_json::from_slice(&frame.data).context("a malformed handshake message");
            }
        }
        let read = stream.read(&mut chunk).context("waiting for the server's handshake answer")?;
        if read == 0 {
            bail!("the server closed the socket during the handshake");
        }
        reader.push(&chunk[..read]);
    }
}

fn spawn_reader(mut stream: TcpStream, mut reader: FrameReader, writer: Arc<Mutex<Writer>>, sender: Sender<Vec<u8>>, kind: ConnectionType) {
    std::thread::Builder::new()
        .name(format!("remote-{}", kind.label().to_lowercase()))
        .spawn(move || {
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                loop {
                    let frame = match reader.next_frame() {
                        Ok(Some(frame)) => frame,
                        Ok(None) => break,
                        Err(_) => return close(&writer),
                    };
                    match frame.kind {
                        FrameType::Regular => {
                            let Ok(mut state) = writer.lock() else { return };
                            // A replayed message after a reconnection comes again with an id already seen.
                            if frame.id <= state.incoming_id {
                                continue;
                            }
                            state.incoming_id = frame.id;
                            let ack = Frame { kind: FrameType::Ack, id: 0, ack: state.incoming_id, data: Vec::new() };
                            let _ = state.write(&ack);
                            drop(state);
                            if sender.send(frame.data).is_err() {
                                return close(&writer);
                            }
                        }
                        FrameType::Disconnect => return close(&writer),
                        _ => {}
                    }
                }
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return close(&writer),
                    Ok(read) => reader.push(&chunk[..read]),
                }
            }
        })
        .expect("spawn the remote reader thread");
}

fn close(writer: &Arc<Mutex<Writer>>) {
    if let Ok(mut writer) = writer.lock() {
        writer.closed = true;
    }
}

/// ipc.net.ts `_sendKeepAlive`: an empty frame every 5 s keeps the server's timeout check from firing while it waits.
fn spawn_keep_alive(writer: Arc<Mutex<Writer>>) {
    std::thread::Builder::new()
        .name("remote-keep-alive".into())
        .spawn(move || {
            loop {
                std::thread::sleep(KEEP_ALIVE);
                let Ok(mut state) = writer.lock() else { return };
                if state.closed {
                    return;
                }
                let frame = Frame { kind: FrameType::KeepAlive, id: 0, ack: state.incoming_id, data: Vec::new() };
                if state.write(&frame).is_err() {
                    state.closed = true;
                    return;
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
