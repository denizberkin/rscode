//! One extension host start per window: the channels, the `HostSync` the workbench queues on, the `exthost-session`
//! thread and the loops of the window's thread that serve it. main.rs `open_window` starts a window's first host,
//! `workbench/extension_host_restart.rs` every later one.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};

use config::configuration::Overrides;
use config::service::Settings;
use config::workspace::{Workspace, WorkspaceFolder};
use exthost::extension_development::{ExtensionDevelopment, ExtensionHostDebug};
use exthost::extension_management::WindowExtensions;
use exthost::main_thread_configuration::MainThreadConfiguration;
use exthost::main_thread_files::MainThreadFiles;
use exthost::main_thread_secret_state::MainThreadSecretState;
use exthost::main_thread_storage::MainThreadStorage;
use exthost::main_thread_workspace::MainThreadWorkspace;
use exthost::rpc::Arg;
use exthost::scan::ScannedExtension;
use exthost::session::{ForwardedRequest, Session, SessionPaths, init_data, workspace_data};
use exthost::{ExtensionHost, HostOptions, Inbox, Runtime, WakingSender};
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use futures::channel::oneshot;
use gpui::{Context, Window};
use serde_json::{Value, json};
use storage::state::FileStorage;

use crate::host_sync::{HostMessage, HostSync};
use crate::languages::Languages;
use crate::main_thread::{HostRequest, WorkbenchMainThread};
use crate::theme::ThemeKind;
use crate::workbench::Workbench;
use crate::workbench::extension_host_restart::{serve_host_requests, serve_main_thread_requests};
use crate::{main_thread_commands, main_thread_status_bar, perf, product};

/// How a window's hosts run: set by `open_window`, the same for each restart.
#[derive(Clone)]
pub(crate) struct HostLaunch {
    pub process: HostProcess,
    /// `--user-data-dir`, whose `User` folder has the settings and the global storage.
    pub user_data: PathBuf,
}

#[derive(Clone)]
pub(crate) enum HostProcess {
    /// A Bun process (Node with `--node`) that runs the host bundle.
    Runtime(Runtime),
    /// `ExtensionHost::silent`: the test gets the init data and its end of the host's socket.
    #[cfg(test)]
    Silent(std::sync::mpsc::Sender<(Value, exthost::SilentPeer)>),
}

/// A host that does not run yet: what the workbench queues for it waits in `messages`.
pub(crate) struct HostStart {
    inbox: Inbox,
    messages: Receiver<HostMessage>,
}

impl HostStart {
    /// The `HostSync` of a new host, with the color theme and the language ids queued first.
    pub fn new(theme: ThemeKind, languages: &Languages) -> (HostStart, HostSync) {
        let (sender, messages) = channel();
        let inbox = Inbox::default();
        let host = HostSync::new(WakingSender::new(sender, inbox.waker()));
        host.send_color_theme(theme);
        host.send_language_ids(languages);
        (HostStart { inbox, messages }, host)
    }
}

impl Workbench {
    /// Runs the host of `start` with the window's running extensions, settings, storage, trust and workspace as they
    /// are now. The receiver fires when its eager extensions activated.
    pub(crate) fn spawn_extension_host(&mut self, start: HostStart, launch: HostLaunch, development: Option<ExtensionDevelopment>, window: &mut Window, cx: &mut Context<Self>) -> oneshot::Receiver<()> {
        let HostStart { inbox, messages } = start;
        let (status, mut status_lines) = unbounded::<String>();
        let (request_sender, requests) = unbounded::<ForwardedRequest>();
        let (reply_sender, replies) = channel();
        let reply_sender = WakingSender::new(reply_sender, inbox.waker());
        let (main_thread_sender, main_thread_requests) = unbounded::<HostRequest>();
        let user = self.extensions_viewlet.user.as_ref().expect("the user extensions are set at startup").clone_for_profile();
        let extensions = WindowExtensions { builtins: self.extensions_viewlet.builtins.clone(), user, running: self.extensions.clone(), proposed_api: self.proposed_api.clone() };
        let main_thread = WorkbenchMainThread { requests: main_thread_sender, messages, waiting: Vec::new(), content_providers: Default::default(), extensions };
        let window_state = WindowState {
            launch,
            app_root: self.app_root.clone(),
            extensions: self.extensions.clone(),
            settings: self.settings.clone(),
            storage: MainThreadStorage { profile: self.profile_storage.clone(), workspace: self.workspace_storage.clone() },
            workspace_trusted: self.workspace_trust.is_trusted(),
            workspace: self.workspace().cloned(),
            development,
            host_debug: self.extension_host_debug.clone(),
            watch_errors: self.watch_errors.clone(),
        };
        let window_closed = Arc::new(AtomicBool::new(false));
        let (session_ended, ended) = oneshot::channel::<()>();
        self.watch_session_end(window_closed.clone(), inbox.waker(), ended, cx);
        let start = self.extension_host_started(cx);
        std::thread::Builder::new()
            .name("exthost-session".into())
            .spawn(move || {
                let runs_tests = window_state.development.as_ref().is_some_and(|development| development.tests_path.is_some());
                if let Err(error) = run_extension_host(window_state, main_thread, request_sender, replies, inbox, &status, &window_closed) {
                    if runs_tests {
                        eprintln!("{FAILED_PREFIX}{error:#}");
                        let _ = status.unbounded_send(format!("{TESTS_EXIT_PREFIX}1"));
                    } else {
                        let _ = status.unbounded_send(format!("{FAILED_PREFIX}{error:#}"));
                    }
                }
                let _ = session_ended.send(());
            })
            .expect("spawn exthost session thread");
        serve_host_requests(requests, reply_sender, window, cx);
        serve_main_thread_requests(main_thread_requests, window, cx);
        let (activated_sender, activated) = oneshot::channel();
        let mut activated_sender = Some(activated_sender);
        cx.spawn_in(window, async move |workbench, cx| {
            let mut handshake_done = false;
            while let Some(line) = status_lines.next().await {
                // A test run ends the app from the main thread: exit() elsewhere ran the atexit handlers and the X11,
                // GTK and Vulkan destructors under the main thread's loop, a SIGSEGV now and then (issue 181).
                if let Some(code) = line.strip_prefix(TESTS_EXIT_PREFIX) {
                    std::process::exit(code.parse().expect("an exit code"));
                }
                eprintln!("{line}");
                // A session that fails after the handshake has lost the host as an exit has (its drop kills the process).
                if line == EXITED_LINE || (handshake_done && line.starts_with(FAILED_PREFIX)) {
                    let _ = workbench.update_in(cx, |workbench, window, cx| workbench.extension_host_exited(start, window, cx));
                }
                if line.starts_with(HANDSHAKE_PREFIX) {
                    handshake_done = true;
                    let _ = workbench.update(cx, |workbench, _| {
                        workbench.host.installed_extensions_registered = true;
                        workbench.store_custom_editors_memento();
                    });
                    if start == 1 {
                        perf::mark("code/didLoadExtensions");
                    }
                }
                if line.starts_with(ACTIVATED_PREFIX) {
                    let _ = workbench.update(cx, |workbench, cx| workbench.extension_host_activated(start, cx));
                }
                if let Some(event) = line.strip_prefix(REMOTE_LINK_PREFIX).and_then(|event| serde_json::from_str::<Value>(event).ok()) {
                    let _ = workbench.update_in(cx, |workbench, window, cx| workbench.remote_link_event(event, window, cx));
                }
                if let Some(ids) = line.strip_prefix(REMOTE_EXTENSIONS_PREFIX) {
                    let ids: Vec<String> = serde_json::from_str(ids).unwrap_or_default();
                    let _ = workbench.update(cx, |workbench, cx| {
                        workbench.extensions_viewlet.remote_installed = Some(ids);
                        workbench.refresh_extensions_views(cx);
                    });
                }
                if let Some(error) = line.strip_prefix(REMOTE_FAILED_PREFIX) {
                    let message = error.to_owned();
                    let _ = workbench.update(cx, |workbench, cx| {
                        workbench.notify_error(message);
                        cx.notify();
                    });
                }
                if line.starts_with(ACTIVATED_PREFIX)
                    && let Some(sender) = activated_sender.take()
                {
                    let _ = sender.send(());
                }
            }
        })
        .detach();
        activated
    }
}

/// What the session thread takes from the window, read when the host starts.
struct WindowState {
    launch: HostLaunch,
    app_root: PathBuf,
    extensions: Vec<ScannedExtension>,
    settings: Arc<Mutex<Settings>>,
    storage: MainThreadStorage,
    workspace_trusted: bool,
    workspace: Option<Workspace>,
    development: Option<ExtensionDevelopment>,
    host_debug: ExtensionHostDebug,
    /// fileService.ts `onDidWatchError`: the session's watchers report to the workbench's.
    watch_errors: files::watcher::OnError,
}

/// The extension host bundle: in the app files of RSCode.app, else port/tools/build-exthost's output in the checkout.
fn exthost_entry(app_root: &Path) -> PathBuf {
    let bundled = app_root.join("out-exthost/bootstrap-exthost.js");
    if bundled.is_file() {
        return bundled;
    }
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../out-exthost/bootstrap-exthost.js")).to_path_buf()
}

/// Owns the session for the life of the host: handshake, one call each way, then serves host requests and
/// forwards what the workbench tells the host.
fn run_extension_host(
    window_state: WindowState,
    main_thread: WorkbenchMainThread,
    workbench_requests: UnboundedSender<ForwardedRequest>,
    workbench_replies: Receiver<(u32, Result<Value, Value>)>,
    inbox: Inbox,
    status: &UnboundedSender<String>,
    window_closed: &AtomicBool,
) -> anyhow::Result<()> {
    let WindowState { launch, app_root, extensions, settings, mut storage, workspace_trusted, workspace, development, host_debug, watch_errors } = window_state;
    let user_data = launch.user_data;
    let paths = SessionPaths { app_root: &app_root, user_data: &user_data, workspace: workspace.as_ref() };
    let extension_tests = development.as_ref().is_some_and(|development| development.tests_path.is_some());
    let folders: Vec<WorkspaceFolder> = workspace.iter().flat_map(|workspace| workspace.folders.clone()).collect();
    // A remote window's extension host runs on its server, with the server's extensions; the window's files come from
    // the same connection. A window whose server cannot be reached keeps a local host.
    let remote = match remote_authorities(&folders).first() {
        Some(authority) if matches!(launch.process, HostProcess::Runtime(_)) => connect_remote(authority, &extensions, status),
        _ => None,
    };
    let host_extensions = remote.as_ref().map_or_else(|| extensions.clone(), |remote| remote.extensions.clone());
    let mut init = init_data(&paths, &host_extensions, &crate::VERSION);
    init["quality"] = json!(product::quality());
    // localProcessExtensionHost.ts: console stacks are forwarded unless a packaged (built) stable build runs.
    init["consoleForward"]["includeStack"] = json!(!(product::is_bundled(&app_root) && product::is_stable()));
    // StateService of main.ts: `storage.json` in the global storage folder.
    let global_storage = user_data.join("User/globalStorage");
    std::fs::create_dir_all(&global_storage)?;
    init["telemetryInfo"] = storage.telemetry_info(&mut FileStorage::open(&global_storage.join("storage.json")));
    if let Some(development) = &development {
        development.add_to_init_data(&mut init);
    }
    init["environment"]["isExtensionDevelopmentDebug"] = json!(host_debug.port.is_some());
    if let Some(remote) = &remote {
        remote.adapt_init_data(&mut init);
    }
    let waker = inbox.waker();
    let host = match launch.process {
        HostProcess::Runtime(_) if let Some(remote) = &remote => remote.start_host(inbox, &init)?,
        HostProcess::Runtime(runtime) => {
            let entry = exthost_entry(&app_root);
            let (runtime, extra_args) = match host_debug.port {
                Some(port) => (Runtime::Node, host_debug.node_args(port)),
                None => (runtime, Vec::new()),
            };
            ExtensionHost::start(HostOptions { runtime, entry: &entry, extra_env: host_debug.env.into_iter().chain(files::unc::utility_process_env()).collect(), extra_args, inbox }, &init)?
        }
        #[cfg(test)]
        HostProcess::Silent(opened) => {
            let (host, peer) = ExtensionHost::silent(inbox);
            opened.send((init.clone(), peer))?;
            host
        }
    };
    let _ = status.unbounded_send(format!("{HANDSHAKE_PREFIX}{}", host.pid().unwrap_or_default()));
    let mut session = Session::new(host);
    let watched = workspace_watches(&folders, &settings.lock().unwrap());
    session.files = Some(MainThreadFiles::new(&watched, &host_extensions, settings.clone(), waker.clone(), watch_errors));
    session.workspace = Some(MainThreadWorkspace::new(folders, settings.clone(), &app_root, waker));
    session.configuration = Some(MainThreadConfiguration::new(settings, development.is_some()));
    session.storage = Some(storage);
    session.workspace_trusted = workspace_trusted;
    // secrets.ts: without encryption the secret storage falls back to memory.
    session.secrets = Some(match extension_tests {
        true => MainThreadSecretState::in_memory(),
        false => MainThreadSecretState::keychain().unwrap_or_else(|error| {
            eprintln!("[secrets] the Keychain is unavailable, secrets stay in memory: {error}");
            MainThreadSecretState::in_memory()
        }),
    });
    session.forward(main_thread_commands::path, move |request| {
        let _ = workbench_requests.unbounded_send(request);
    }, workbench_replies);
    session.main_thread = Some(Box::new(main_thread));
    if let Some(remote) = &remote {
        remote.register_file_system(&mut session);
    }
    session.notify("ExtHostStatusBar", "$acceptStaticEntries", vec![json!(main_thread_status_bar::static_entry_dtos(&host_extensions))]);
    perf::mark("code/willStartExtensionHost");
    session.start(&host_extensions, workspace.as_ref().map(|workspace| workspace_data(&init, workspace)))?;
    perf::mark("code/didStartExtensionHost");
    // A copy of every manifest (3 MB for the built-ins); the loop below runs for the window's life.
    drop(init);
    // No timeout: a host paused in a debugger answers once it runs on.
    let reply = session.request("ExtHostExtensionService", "$test_latency", vec![Arg::Json(json!(7))], None)?;
    let _ = status.unbounded_send(format!("main -> host: $test_latency(7) = {reply:?}"));
    let _ = status.unbounded_send(format!("host -> main: {} requests so far", session.log.host_calls.values().sum::<u32>()));
    let _ = status.unbounded_send(format!("{ACTIVATED_PREFIX}{}", session.log.activated.join(", ")));
    if extension_tests {
        session.execute_extension_tests();
    }
    // Workbench changes, answers, file events and the window's close wake the wait (`exthost::Waker`).
    loop {
        // A closed window's host goes with its session (ExtensionHost's drop terminates it).
        if window_closed.load(Ordering::Relaxed) {
            return Ok(());
        }
        session.flush_main_thread();
        if !session.pump(session.idle_timeout())? {
            break;
        }
    }
    if let Some(code) = session.extension_tests_exit_code() {
        drop(session);
        let _ = status.unbounded_send(format!("{TESTS_EXIT_PREFIX}{code}"));
        return Ok(());
    }
    let _ = status.unbounded_send(EXITED_LINE.into());
    Ok(())
}

const ACTIVATED_PREFIX: &str = "eager extensions activated: ";
const HANDSHAKE_PREFIX: &str = "handshake done, pid ";
const EXITED_LINE: &str = "extension host exited";
const FAILED_PREFIX: &str = "extension host failed: ";
const TESTS_EXIT_PREFIX: &str = "extension tests exit ";
/// A remote window's connection failed; the rest of the line is the notification's message.
const REMOTE_FAILED_PREFIX: &str = "remote connection failed: ";
/// The user extensions installed on a remote window's server: a JSON array of their lowercase ids.
const REMOTE_EXTENSIONS_PREFIX: &str = "remote user extensions: ";
/// A remote window's connection lost its link, reconnects, or cannot: `remote_link::event_json`.
const REMOTE_LINK_PREFIX: &str = "remote link: ";

/// The authorities of the window's `vscode-remote` folders, each once.
fn remote_authorities(folders: &[WorkspaceFolder]) -> Vec<String> {
    let mut authorities: Vec<String> = Vec::new();
    for uri in folders.iter().map(WorkspaceFolder::uri).filter(|uri| uri.scheme == remote::file_system::SCHEME) {
        if !authorities.contains(&uri.authority) {
            authorities.push(uri.authority.clone());
        }
    }
    authorities
}

/// A remote window's server (remoteAgentService.ts): its management connection and the extensions installed there.
/// One authority a window, like upstream: a window is local or on one remote.
struct RemoteWindow {
    authority: String,
    management: remote::resolver::Management,
    /// remoteExtensionsScanner.ts `scanExtensions`: what the window's extension host runs.
    extensions: Vec<ScannedExtension>,
}

/// Connects the window's server and lists its extensions; a failure is the window's error notification. The server's
/// built-ins run as the local ones do: those the port leaves out (scan.rs `REMOVED_BUILTINS`) stay out there too.
fn connect_remote(authority: &str, local: &[ScannedExtension], status: &UnboundedSender<String>) -> Option<RemoteWindow> {
    let started = std::time::Instant::now();
    let progress = |message: &str| {
        eprintln!("[remote] {authority}: {message}");
        let _ = status.unbounded_send(format!("remote {authority}: {message}"));
    };
    let host = authority.split_once('+').map_or(authority, |(_, host)| host);
    let connected = remote::resolver::Management::connect(authority, &progress).and_then(|management| {
        let extensions = management.scan_extensions(&exthost::language_packs::nls().language)?;
        Ok((management, extensions))
    });
    let (management, extensions) = match connected {
        Ok(connected) => connected,
        Err(error) => {
            let _ = status.unbounded_send(format!("{REMOTE_FAILED_PREFIX}Could not connect to {host}: {error:#}"));
            return None;
        }
    };
    let runs_locally = |id: &str| local.iter().any(|extension| extension.id.eq_ignore_ascii_case(id));
    let (extensions, left_out): (Vec<ScannedExtension>, Vec<ScannedExtension>) = extensions.into_iter().filter_map(remote_extension).partition(|extension| extension.description["isBuiltin"] != true || runs_locally(&extension.id));
    if !left_out.is_empty() {
        let ids: Vec<&str> = left_out.iter().map(|extension| extension.id.as_str()).collect();
        let _ = status.unbounded_send(format!("remote {authority}: built-ins the window does not run: {}", ids.join(", ")));
    }
    // remote.ts `RemoteAgentConnectionStatusListener`: the window hears its connections' losses and reconnections.
    let lines = status.clone();
    management.endpoint.set_listener(move |event| {
        let _ = lines.unbounded_send(format!("{REMOTE_LINK_PREFIX}{}", crate::workbench::remote_link::event_json(&event)));
    });
    let user: Vec<String> = extensions.iter().filter(|extension| extension.description["isBuiltin"] != true).map(|extension| extension.id.to_lowercase()).collect();
    let _ = status.unbounded_send(format!("{REMOTE_EXTENSIONS_PREFIX}{}", json!(user)));
    let environment = &management.environment;
    let _ = status.unbounded_send(format!("remote {authority}: connected in {:?}, os {} arch {}, {} extensions", started.elapsed(), environment["os"], environment["arch"], extensions.len()));
    Some(RemoteWindow { authority: authority.to_owned(), management, extensions })
}

/// A server's `IExtensionDescription` as the session keeps extensions: its location is the path on the server.
fn remote_extension(description: Value) -> Option<ScannedExtension> {
    let id = description["identifier"]["value"].as_str()?.to_owned();
    let location = PathBuf::from(description["extensionLocation"]["path"].as_str()?);
    Some(ScannedExtension { id, location, description: Arc::new(description) })
}

impl RemoteWindow {
    /// remoteExtensionHost.ts `_createExtHostInitData`: the server's process, folders and logs; the `vscode-remote`
    /// URIs the server gave, which the host turns back into its own `file` ones.
    fn adapt_init_data(&self, init: &mut Value) {
        let environment = &self.management.environment;
        init["parentPid"] = environment["pid"].clone();
        for key in ["appRoot", "globalStorageHome", "workspaceStorageHome"] {
            init["environment"][key] = environment[key].clone();
        }
        init["logsLocation"] = environment["extensionHostLogsPath"].clone();
        init["remote"] = json!({ "isRemote": true, "authority": self.authority, "connectionData": null });
        init["consoleForward"]["includeStack"] = json!(false);
    }

    /// An extension host on the server, over its own connection, handshaken with `init`.
    fn start_host(&self, inbox: Inbox, init: &Value) -> anyhow::Result<ExtensionHost> {
        let connection = Arc::new(self.management.open_extension_host(&exthost::language_packs::nls().language)?);
        let messages = connection.take_messages().expect("a new connection has its messages");
        let sender = connection.clone();
        let send = move |data: Vec<u8>| {
            // A failed send is a lost connection; its reader reports the close.
            let _ = sender.send(data);
        };
        // The management client too: the ssh tunnel lives as long as it.
        let keep: Box<dyn std::any::Any + Send + Sync> = Box::new((connection, self.management.client.clone()));
        ExtensionHost::remote(send, messages, keep, inbox, init)
    }

    /// remoteFileSystemProviderClient.ts: the window's `vscode-remote` files come from the server over the management
    /// connection, as `IFileService`'s provider, which the workbench and the extensions see.
    fn register_file_system(&self, session: &mut Session) {
        let scheme = remote::file_system::SCHEME;
        let mut provider = self.management.file_system();
        let capabilities = files::FileSystem::capabilities(&mut provider, scheme).unwrap_or_default();
        session.files.as_mut().expect("the file service starts first").register_native(scheme, Box::new(provider));
        session.notify("ExtHostFileSystemInfo", "$acceptProviderInfos", vec![json!({ "$mid": 1, "scheme": scheme, "path": "/dummy" }), json!(capabilities)]);
        _ = session.ask_workbench("workbench", "fileSystemProviderChanged", vec![json!(scheme), json!(true), json!(capabilities & files::PROVIDER_READONLY != 0)]);
    }
}

/// workspaceWatcher.ts `watchWorkspace`: each folder with its `files.watcherExclude` patterns set to true. The watch
/// goes through `IFileService.watch`, which routes by scheme (fileService.ts `withProvider`), so a folder of another
/// scheme is never watched on the disk.
pub(crate) fn workspace_watches(folders: &[WorkspaceFolder], settings: &Settings) -> Vec<(PathBuf, Vec<String>)> {
    let mut watched = Vec::new();
    for folder in folders.iter().filter_map(WorkspaceFolder::local_path) {
        let excludes = settings.get_value(Some("files.watcherExclude"), &Overrides { resource: Some(folder), ..Overrides::default() });
        let excludes: Vec<String> = excludes.as_ref().and_then(|excludes| excludes.as_object()).into_iter().flatten().filter(|(_, on)| **on == true).map(|(pattern, _)| pattern.clone()).collect();
        watched.push((folder.to_path_buf(), excludes));
    }
    watched
}
