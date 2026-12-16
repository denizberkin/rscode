//! A terminal process on the server: remoteTerminalChannel.ts's client of the `remoteterminal` channel
//! (server/node/remoteTerminalChannel.ts), which runs the shell in the server's pty host. The process is created on a
//! thread so the window does not wait for the round trips; input and resizes made before it exists wait for it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value as Json, json};

use crate::channel::ChannelClient;
use crate::ipc::Value;

/// `REMOTE_TERMINAL_CHANNEL_NAME`.
pub const CHANNEL: &str = "remoteterminal";

/// `OperatingSystem.Linux`, the shell asked of `$getDefaultSystemShell`.
const LINUX: u64 = 3;

const CREATE_TIMEOUT: Duration = Duration::from_secs(60);

/// What the process reports.
pub enum Event {
    Data(Vec<u8>),
    /// The process exited, with its exit code; `None` when it is not known.
    Exit(Option<i32>),
    /// `onProcessReady`: the process id on the server.
    Ready { pid: i32 },
}

/// The process to start, as `IShellLaunchConfigDto`; no executable starts the server's default shell.
pub struct Launch {
    pub name: Option<String>,
    pub executable: Option<String>,
    pub args: Vec<String>,
    /// A path on the server; empty is the user's home (terminalEnvironment.ts `getCwd`).
    pub cwd: String,
    pub env: HashMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    /// `shellIntegrationNonce`; shell integration is injected by the server's pty host.
    pub nonce: String,
    pub shell_integration: bool,
}

#[derive(Default)]
struct State {
    /// Known once the process is created; its events are matched by it from then on.
    id: Option<u64>,
    /// Started, with the queue sent: requests go out as they are made.
    started: bool,
    /// Input and resizes made before the process started, in order.
    queued: Vec<(&'static str, Json)>,
    closed: bool,
    cwd: Option<String>,
    title: Option<String>,
    listeners: Vec<u32>,
}

pub struct RemoteProcess {
    client: Arc<ChannelClient>,
    state: Arc<Mutex<State>>,
}

/// The event's process id and payload: `{ id, event }`, or `{ id, property }` of `$onDidChangeProperty`.
fn event_of(value: &Value) -> (Option<u64>, Json) {
    let json = value.to_json();
    (json["id"].as_u64(), json)
}

impl RemoteProcess {
    pub fn spawn(client: Arc<ChannelClient>, launch: Launch, on_event: impl Fn(Event) + Send + Sync + 'static) -> RemoteProcess {
        let state: Arc<Mutex<State>> = Arc::default();
        let on_event = Arc::new(on_event);
        let process = RemoteProcess { client: client.clone(), state: state.clone() };
        process.listen(on_event.clone());
        std::thread::Builder::new()
            .name("remote-terminal".into())
            .spawn(move || {
                if let Err(error) = create(&client, &state, launch) {
                    on_event(Event::Data(format!("\x1b[31mThe terminal process failed to launch on the remote: {error:#}\x1b[0m\r\n").into_bytes()));
                    on_event(Event::Exit(Some(1)));
                }
            })
            .expect("spawn the remote terminal thread");
        process
    }

    /// The process's events: listened to before it is created, each matched by its id once it is known.
    fn listen(&self, on_event: Arc<dyn Fn(Event) + Send + Sync>) {
        let ours = |state: &Arc<Mutex<State>>, id: Option<u64>| id.is_some() && state.lock().expect("state").id == id;
        let mut listeners = Vec::new();
        {
            let (state, client, on_event) = (self.state.clone(), self.client.clone(), on_event.clone());
            listeners.push(self.client.listen_with(CHANNEL, "$onProcessDataEvent", Value::Undefined, move |value| {
                let (id, json) = event_of(&value);
                if !ours(&state, id) {
                    return;
                }
                let data = json["event"].as_str().or(json["event"]["data"].as_str()).unwrap_or_default();
                // flowControl: the pty host pauses past `HighWatermarkChars` unacknowledged, counted as JS string length.
                let _ = client.send(CHANNEL, "$acknowledgeDataEvent", Value::Object(json!([id, data.encode_utf16().count()])));
                on_event(Event::Data(data.as_bytes().to_vec()));
            }));
        }
        {
            let (state, on_event) = (self.state.clone(), on_event.clone());
            listeners.push(self.client.listen_with(CHANNEL, "$onProcessExitEvent", Value::Undefined, move |value| {
                let (id, json) = event_of(&value);
                if ours(&state, id) {
                    state.lock().expect("state").closed = true;
                    on_event(Event::Exit(json["event"].as_i64().map(|code| code as i32)));
                }
            }));
        }
        {
            let (state, on_event) = (self.state.clone(), on_event.clone());
            listeners.push(self.client.listen_with(CHANNEL, "$onProcessReadyEvent", Value::Undefined, move |value| {
                let (id, json) = event_of(&value);
                if !ours(&state, id) {
                    return;
                }
                if let Some(cwd) = json["event"]["cwd"].as_str() {
                    state.lock().expect("state").cwd = Some(cwd.to_owned());
                }
                on_event(Event::Ready { pid: json["event"]["pid"].as_i64().unwrap_or_default() as i32 });
            }));
        }
        {
            // `IProcessProperty`: the shell's cwd and title as the pty host tracks them.
            let state = self.state.clone();
            listeners.push(self.client.listen_with(CHANNEL, "$onDidChangeProperty", Value::Undefined, move |value| {
                let (id, json) = event_of(&value);
                if !ours(&state, id) {
                    return;
                }
                let property = &json["property"];
                let text = property["value"].as_str().map(str::to_owned);
                let mut state = state.lock().expect("state");
                match property["type"].as_str() {
                    Some("cwd") | Some("initialCwd") if text.is_some() => state.cwd = text,
                    Some("title") if text.as_deref().is_some_and(|title| !title.is_empty()) => state.title = text,
                    _ => {}
                }
            }));
        }
        self.state.lock().expect("state").listeners = listeners.into_iter().flatten().collect();
    }

    /// Sends now, or once the process exists.
    fn request(&self, command: &'static str, args: impl FnOnce(u64) -> Json + 'static) {
        let mut state = self.state.lock().expect("state");
        if state.closed {
            return;
        }
        match state.id.filter(|_| state.started) {
            Some(id) => drop(self.client.send(CHANNEL, command, Value::Object(args(id)))),
            // The id is filled in when the queue is sent.
            None => state.queued.push((command, args(u64::MAX))),
        }
    }

    pub fn write(&self, data: &[u8]) {
        let data = String::from_utf8_lossy(data).into_owned();
        self.request("$input", move |id| json!([id, data]));
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        self.request("$resize", move |id| json!([id, cols, rows]));
    }

    /// `sendSignal`, by the signal's name.
    pub fn send_signal(&self, signal: &'static str) {
        self.request("$sendSignal", move |id| json!([id, signal]));
    }

    pub fn cwd(&self) -> Option<String> {
        self.state.lock().expect("state").cwd.clone()
    }

    pub fn title(&self) -> Option<String> {
        self.state.lock().expect("state").title.clone()
    }
}

impl Drop for RemoteProcess {
    /// `shutdown(immediate)`: the shell ends with the terminal.
    fn drop(&mut self) {
        let mut state = self.state.lock().expect("state");
        if let Some(id) = state.id.filter(|_| !state.closed) {
            let _ = self.client.send(CHANNEL, "$shutdown", Value::Object(json!([id, true])));
        }
        state.closed = true;
        for listener in std::mem::take(&mut state.listeners) {
            let _ = self.client.unlisten(listener);
        }
    }
}

fn create(client: &ChannelClient, state: &Arc<Mutex<State>>, launch: Launch) -> anyhow::Result<()> {
    let executable = match launch.executable {
        Some(executable) => executable,
        None => client.call(CHANNEL, "$getDefaultSystemShell", Value::Object(json!([LINUX])), CREATE_TIMEOUT)?.to_json().as_str().unwrap_or("/bin/sh").to_owned(),
    };
    let configuration = json!({
        "terminal.integrated.env.windows": {},
        "terminal.integrated.env.osx": {},
        "terminal.integrated.env.linux": {},
        "terminal.integrated.cwd": "",
        "terminal.integrated.detectLocale": "auto",
    });
    let args = json!({
        "configuration": configuration,
        "resolvedVariables": {},
        "envVariableCollections": [],
        "shellLaunchConfig": { "name": launch.name, "executable": executable, "args": launch.args, "cwd": launch.cwd, "env": launch.env },
        "workspaceId": "",
        "workspaceName": "",
        "workspaceFolders": [],
        "activeWorkspaceFolder": null,
        "shouldPersistTerminal": false,
        "options": {
            "shellIntegration": { "enabled": launch.shell_integration, "suggestEnabled": false, "nonce": launch.nonce },
            "windowsUseConptyDll": false,
            "isScreenReaderOptimized": false,
        },
        "cols": launch.cols,
        "rows": launch.rows,
        "unicodeVersion": "11",
        "resolverEnv": {},
    });
    let created = client.call(CHANNEL, "$createProcess", Value::Object(args), CREATE_TIMEOUT)?.to_json();
    let id = created["persistentTerminalId"].as_u64().ok_or_else(|| anyhow::anyhow!("$createProcess answered {created}"))?;
    {
        let mut state = state.lock().expect("state");
        if state.closed {
            // The terminal closed while the process was made.
            let _ = client.send(CHANNEL, "$shutdown", Value::Object(json!([id, true])));
            return Ok(());
        }
        state.id = Some(id);
        state.cwd = created["resolvedShellLaunchConfig"]["cwd"].as_str().map(str::to_owned);
    }
    // `$start` answers a launch error (`ITerminalLaunchError`) or nothing.
    let started = client.call(CHANNEL, "$start", Value::Object(json!([id])), CREATE_TIMEOUT)?.to_json();
    if let Some(message) = started["message"].as_str() {
        anyhow::bail!("{message}");
    }
    let mut state = state.lock().expect("state");
    for (command, mut args) in std::mem::take(&mut state.queued) {
        args[0] = json!(id);
        let _ = client.send(CHANNEL, command, Value::Object(args));
    }
    state.started = true;
    Ok(())
}
