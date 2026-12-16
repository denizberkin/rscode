//! ipc.ts `IPCClient` and `ChannelClient` over a management connection: the client's context first, then requests
//! `[RequestType, id, channel, command]` and the server's answers `[ResponseType, id]`, each followed by its body.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::json;

use crate::connection::Connection;
use crate::ipc::{Reader, Value, message, serialize};

/// ipc.ts `RequestType`.
const PROMISE: u32 = 100;
const EVENT_LISTEN: u32 = 102;
const EVENT_DISPOSE: u32 = 103;
/// ipc.ts `ResponseType`.
const INITIALIZE: u32 = 200;
const PROMISE_SUCCESS: u32 = 201;
const PROMISE_ERROR: u32 = 202;
const PROMISE_ERROR_OBJ: u32 = 203;
const EVENT_FIRE: u32 = 204;

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(20);

type Pending = Arc<Mutex<HashMap<u32, Sender<anyhow::Result<Value>>>>>;
type Listener = Box<dyn Fn(Value) + Send>;
type Listeners = Arc<Mutex<HashMap<u32, Listener>>>;

pub struct ChannelClient {
    connection: Connection,
    next_id: Mutex<u32>,
    pending: Pending,
    listeners: Listeners,
    /// What the connection needs while it is used, such as its ssh tunnel; dropped after the connection said goodbye.
    kept: Mutex<Vec<Box<dyn Send>>>,
}

impl ChannelClient {
    /// remoteAgentConnection.ts `ManagementPersistentConnection`: `new Client(protocol, { remoteAuthority, clientId })`.
    pub fn new(connection: Connection, remote_authority: &str, client_id: &str) -> anyhow::Result<ChannelClient> {
        let mut context = Vec::new();
        serialize(&mut context, &Value::Object(json!({ "remoteAuthority": remote_authority, "clientId": client_id })));
        connection.send(context)?;
        // ChannelServer sends `[Initialize]` once it is listening; requests before it would wait in the server's queue.
        let messages = connection.take_messages().context("the connection's messages are read elsewhere")?;
        let first = messages.recv_timeout(INITIALIZE_TIMEOUT).context("the server did not initialize its channels")?;
        let mut reader = Reader::new(&first);
        let header = reader.value()?;
        if response_type(&header) != Some(INITIALIZE) {
            bail!("the server's first IPC message is not Initialize: {header:?}");
        }
        let pending: Pending = Arc::default();
        let listeners: Listeners = Arc::default();
        spawn_dispatcher(messages, pending.clone(), listeners.clone());
        Ok(ChannelClient { connection, next_id: Mutex::new(0), pending, listeners, kept: Mutex::default() })
    }

    fn id(&self) -> u32 {
        let mut next = self.next_id.lock().expect("ids");
        let id = *next;
        *next += 1;
        id
    }

    /// `ChannelClient.requestPromise`, waiting for its answer.
    pub fn call(&self, channel: &str, command: &str, arg: Value, timeout: Duration) -> anyhow::Result<Value> {
        let id = self.id();
        let (sender, receiver) = mpsc::channel();
        self.pending.lock().expect("pending").insert(id, sender);
        let header = Value::Array(vec![Value::Int(PROMISE), Value::Int(id), Value::str(channel), Value::str(command)]);
        if let Err(error) = self.connection.send(message(&header, &arg)) {
            self.pending.lock().expect("pending").remove(&id);
            return Err(error);
        }
        match receiver.recv_timeout(timeout) {
            Ok(result) => result,
            Err(_) => {
                self.pending.lock().expect("pending").remove(&id);
                bail!("{channel}.{command} got no answer in {} s", timeout.as_secs())
            }
        }
    }

    /// Keeps `thing` as long as the client lives.
    pub fn keep_alive(&self, thing: impl Send + 'static) {
        self.kept.lock().expect("kept").push(Box::new(thing));
    }

    /// A request whose answer nobody waits for (`$input`, `$acknowledgeDataEvent`): sent in order with the others,
    /// and safe to make from a listener, which runs on the thread that delivers the answers.
    pub fn send(&self, channel: &str, command: &str, arg: Value) -> anyhow::Result<()> {
        let id = self.id();
        let header = Value::Array(vec![Value::Int(PROMISE), Value::Int(id), Value::str(channel), Value::str(command)]);
        self.connection.send(message(&header, &arg))
    }

    /// `ChannelClient.requestEvent`: the event's fires until `unlisten`.
    pub fn listen(&self, channel: &str, event: &str, arg: Value) -> anyhow::Result<(u32, Receiver<Value>)> {
        let (sender, receiver) = mpsc::channel();
        let id = self.listen_with(channel, event, arg, move |value| drop(sender.send(value)))?;
        Ok((id, receiver))
    }

    /// `listen` with each fire handed to `listener` on the dispatching thread, which must not wait for a `call`.
    pub fn listen_with(&self, channel: &str, event: &str, arg: Value, listener: impl Fn(Value) + Send + 'static) -> anyhow::Result<u32> {
        let id = self.id();
        self.listeners.lock().expect("listeners").insert(id, Box::new(listener));
        let header = Value::Array(vec![Value::Int(EVENT_LISTEN), Value::Int(id), Value::str(channel), Value::str(event)]);
        self.connection.send(message(&header, &arg))?;
        Ok(id)
    }

    pub fn unlisten(&self, id: u32) -> anyhow::Result<()> {
        self.listeners.lock().expect("listeners").remove(&id);
        self.connection.send(message(&Value::Array(vec![Value::Int(EVENT_DISPOSE), Value::Int(id)]), &Value::Undefined))
    }
}

fn response_type(header: &Value) -> Option<u32> {
    match header {
        Value::Array(items) => match items.first() {
            Some(Value::Int(kind)) => Some(*kind),
            _ => None,
        },
        _ => None,
    }
}

fn response_id(header: &Value) -> Option<u32> {
    match header {
        Value::Array(items) => match items.get(1) {
            Some(Value::Int(id)) => Some(*id),
            _ => None,
        },
        _ => None,
    }
}

/// A failed call: ipc.ts `PromiseError`'s body `{ message, name, stack }` (`PromiseErrorObj` sends the error object
/// as it is). The name keeps upstream's, such as `EntryNotFound (FileSystemError)`, which callers match on.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteError {
    pub name: String,
    pub message: String,
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.name.as_str() {
            "" | "Error" => write!(formatter, "{}", self.message),
            name => write!(formatter, "{} ({name})", self.message),
        }
    }
}

impl std::error::Error for RemoteError {}

fn remote_error(body: &Value) -> RemoteError {
    let json = body.to_json();
    match json["message"].as_str() {
        Some(message) => RemoteError { name: json["name"].as_str().unwrap_or_default().to_string(), message: message.to_string() },
        None => RemoteError { name: "Error".into(), message: json.to_string() },
    }
}

fn spawn_dispatcher(messages: Receiver<Vec<u8>>, pending: Pending, listeners: Listeners) {
    std::thread::Builder::new()
        .name("remote-ipc".into())
        .spawn(move || {
            for bytes in messages {
                let mut reader = Reader::new(&bytes);
                let (Ok(header), Ok(body)) = (reader.value(), reader.value()) else { continue };
                let (Some(kind), Some(id)) = (response_type(&header), response_id(&header)) else { continue };
                match kind {
                    PROMISE_SUCCESS => {
                        if let Some(sender) = pending.lock().expect("pending").remove(&id) {
                            let _ = sender.send(Ok(body));
                        }
                    }
                    PROMISE_ERROR | PROMISE_ERROR_OBJ => {
                        if let Some(sender) = pending.lock().expect("pending").remove(&id) {
                            let _ = sender.send(Err(anyhow::Error::new(remote_error(&body))));
                        }
                    }
                    EVENT_FIRE => {
                        if let Some(listener) = listeners.lock().expect("listeners").get(&id) {
                            listener(body);
                        }
                    }
                    _ => {}
                }
            }
            // The connection closed: every waiting call fails now instead of at its timeout.
            for (_, sender) in pending.lock().expect("pending").drain() {
                let _ = sender.send(Err(anyhow::anyhow!("the remote connection closed")));
            }
        })
        .expect("spawn the remote IPC thread");
}
