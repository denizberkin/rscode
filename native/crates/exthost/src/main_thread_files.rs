//! MainThreadFileSystem and MainThreadFileSystemEventService (workbench/api/browser/mainThreadFileSystem.ts,
//! mainThreadFileSystemEventService.ts): `vscode.workspace.fs` over the disk and the providers extensions register,
//! and the changes of the workspace folder, of extension watchers and of extension providers (`$onFileEvent`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::configuration::Overrides;
use config::service::Settings;
use files::disk::Disk;
use files::operations::{FileOperation, SourceTarget, UndoInfo, WorkingCopyFiles};
use files::user_data::FileUserDataProvider;
use files::watcher::{Change, ChangeType, OnError, Watcher};
use files::{FileError, FileSystem, Mode, Resource, Stat};
use serde_json::{Value, json};

use crate::rpc::{Arg, Message, Reply};
use crate::{Waker, WakingSender};
use crate::scan::{ScannedExtension, file_uri};
use crate::session::{CallResult, Session};
use crate::settings_file_system;

/// The id of the first workspace folder's watch, the next folders count down; extension sessions are numbered by
/// the host from 0 up.
const WORKSPACE_WATCH: u64 = u64::MAX;

/// debug.ts `DEBUG_MEMORY_SCHEME`: the workbench's DebugMemoryFileSystemProvider.
pub const DEBUG_MEMORY_SCHEME: &str = "vscode-debug-memory";

/// The correlated session, if any, the scheme the changes are reported under, and the disk changes.
type Events = (Option<u64>, &'static str, Vec<Change>);

#[derive(Clone, Copy)]
struct ExtensionProvider {
    handle: u64,
    capabilities: u32,
}

pub struct MainThreadFiles {
    /// `None` when the system refused a watcher (inotify `max_user_instances`); the session goes on unwatched.
    watcher: Option<Watcher>,
    /// Correlated extension watchers and `vscode-userdata` watchers each get their own, so their events carry the
    /// session and the scheme.
    correlated: HashMap<u64, Watcher>,
    sender: WakingSender<Events>,
    receiver: Receiver<Events>,
    /// `RemoteFileSystemProvider`s by scheme.
    providers: HashMap<String, ExtensionProvider>,
    /// Providers of the app itself by scheme, with their capabilities: a remote window's `vscode-remote`
    /// (remoteFileSystemProviderClient.ts), which no extension provides.
    native: HashMap<String, (u32, Box<dyn FileSystem + Send>)>,
    /// Watch session -> handle of the extension provider that watches it.
    provider_watches: HashMap<u64, u64>,
    /// Schemes some extension activates on (`onFileSystem:<scheme>`), and those already requested
    /// (`ExtensionHostManager._cachedActivationEvents`).
    activation_schemes: HashSet<String>,
    activated_schemes: HashSet<String>,
    settings: Arc<Mutex<Settings>>,
    /// The workbench's fileService.ts `onDidWatchError`, which every watcher here reports to.
    on_error: OnError,
}

impl MainThreadFiles {
    /// `WorkspaceWatcher.watchWorkspace`: each folder recursively, minus its `files.watcherExclude` patterns set to true.
    pub fn new(folders: &[(PathBuf, Vec<String>)], extensions: &[ScannedExtension], settings: Arc<Mutex<Settings>>, waker: Waker, on_error: OnError) -> Self {
        let (sender, receiver) = channel();
        let sender = WakingSender::new(sender, waker);
        let workspace_sender = sender.clone();
        let watcher = Watcher::new(move |changes| {
            let _ = workspace_sender.send((None, "file", changes));
        });
        // workspaceWatcher.ts `onDidWatchError`: a refused folder or watcher does not end the session (issue 105); a
        // folder's error reaches the workbench.
        let mut watcher = match watcher {
            Ok(watcher) => {
                watcher.on_error(on_error.clone());
                Some(watcher)
            }
            Err(error) => {
                eprintln!("[File Watcher] {error}");
                None
            }
        };
        for (index, (folder, excludes)) in folders.iter().enumerate() {
            let Some(watcher) = &mut watcher else { break };
            if let Err(error) = watcher.watch(WORKSPACE_WATCH - index as u64, folder, true, excludes) {
                eprintln!("[File Watcher] {}: {error}", folder.display());
            }
        }
        let mut activation_schemes = HashSet::new();
        for extension in extensions {
            for event in extension.description["activationEvents"].as_array().into_iter().flatten() {
                if let Some(scheme) = event.as_str().and_then(|event| event.strip_prefix("onFileSystem:")) {
                    activation_schemes.insert(scheme.to_owned());
                }
            }
        }
        MainThreadFiles {
            watcher,
            correlated: HashMap::new(),
            sender,
            receiver,
            providers: HashMap::new(),
            native: HashMap::new(),
            provider_watches: HashMap::new(),
            activation_schemes,
            activated_schemes: HashSet::new(),
            settings,
            on_error,
        }
    }

    /// The `$onFileEvent` arguments of the disk changes seen since the last call.
    pub fn take_events(&mut self) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok((session, scheme, changes)) = self.receiver.try_recv() {
            let to_uri = |change: &Change| match scheme {
                files::user_data::SCHEME => uri(&files::user_data::to_user_data_resource(&Resource::from_fs_path(&change.path))),
                _ => file_uri(&change.path),
            };
            let uris = |kind| changes.iter().filter(|change| change.kind == kind).map(to_uri).collect::<Vec<_>>();
            let mut event = json!({ "created": uris(ChangeType::Added), "changed": uris(ChangeType::Updated), "deleted": uris(ChangeType::Deleted) });
            if let Some(session) = session {
                event["session"] = json!(session);
            }
            events.push(event);
        }
        events
    }
}

/// Answers a MainThreadFileSystem or MainThreadFileSystemEventService request; calls into extension providers
/// serve other host requests while they wait.
pub fn serve(session: &mut Session, req: u32, method: &str, args: &[Arg]) -> Message {
    match call(session, method, args) {
        Ok(value) => Message::ReplyOk { req, value },
        Err(err) => {
            let err = files::handle_error(err);
            let error = json!({ "$isError": true, "name": err.name, "message": err.message, "stack": format!("{}: {}", err.name, err.message) });
            Message::ReplyErr { req, error: Some(error) }
        }
    }
}

impl MainThreadFiles {
    /// `IFileService.registerProvider` for a provider of the app: it answers its scheme before any extension's.
    pub fn register_native(&mut self, scheme: &str, mut provider: Box<dyn FileSystem + Send>) {
        let capabilities = provider.capabilities(scheme).unwrap_or_default();
        self.native.insert(scheme.to_owned(), (capabilities, provider));
    }
}

fn files(session: &mut Session) -> &mut MainThreadFiles {
    session.files.as_mut().expect("main_thread_files::serve runs only with files")
}

fn call(session: &mut Session, method: &str, args: &[Arg]) -> Result<Reply, FileError> {
    let json = |index: usize| match args.get(index) {
        Some(Arg::Json(value)) => value.clone(),
        _ => Value::Null,
    };
    let fs = &mut Providers { session };
    match method {
        "$stat" => {
            let stat = files::stat(fs, &resource(&json(0)))?;
            Ok(Reply::Json(json!({ "type": stat.file_type, "ctime": stat.ctime, "mtime": stat.mtime, "size": stat.size, "permissions": stat.permissions })))
        }
        "$readdir" => Ok(Reply::Json(json!(files::read_dir(fs, &resource(&json(0)))?))),
        "$readFile" => Ok(Reply::Buffer(files::read_file(fs, &resource(&json(0)))?)),
        "$writeFile" => {
            let content: &[u8] = match args.get(1) {
                Some(Arg::Buffer(bytes)) => bytes,
                _ => &[],
            };
            files::write_file(fs, &resource(&json(0)), content)?;
            Ok(Reply::Empty)
        }
        "$rename" | "$copy" => {
            let mode = if method == "$rename" { Mode::Move } else { Mode::Copy };
            files::move_or_copy(fs, &resource(&json(0)), &resource(&json(1)), mode, json(2)["overwrite"] == true)?;
            Ok(Reply::Empty)
        }
        "$mkdir" => {
            files::create_folder(fs, &resource(&json(0)))?;
            Ok(Reply::Empty)
        }
        "$delete" => {
            let options = json(1);
            files::delete(fs, &resource(&json(0)), options["recursive"] == true, options["useTrash"] == true)?;
            Ok(Reply::Empty)
        }
        "$ensureActivation" => {
            fs.capabilities(json(0).as_str().unwrap_or_default());
            Ok(Reply::Empty)
        }
        "$registerFileSystemProvider" => {
            let (handle, scheme, capabilities) = (json(0).as_u64().unwrap_or_default(), json(1).as_str().unwrap_or_default().to_owned(), json(2).as_u64().unwrap_or_default() as u32);
            files(fs.session).providers.insert(scheme.clone(), ExtensionProvider { handle, capabilities });
            fs.session.notify("ExtHostFileSystemInfo", "$acceptProviderInfos", vec![json!({ "$mid": 1, "scheme": scheme, "path": "/dummy" }), json!(capabilities)]);
            _ = fs.session.ask_workbench("workbench", "fileSystemProviderChanged", vec![json!(scheme), json!(true), json!(capabilities & files::PROVIDER_READONLY != 0)]);
            Ok(Reply::Empty)
        }
        "$unregisterProvider" => {
            let handle = json(0).as_u64();
            let providers = &mut files(fs.session).providers;
            let schemes: Vec<String> = providers.iter().filter(|(_, provider)| Some(provider.handle) == handle).map(|(scheme, _)| scheme.clone()).collect();
            for scheme in schemes {
                files(fs.session).providers.remove(&scheme);
                fs.session.notify("ExtHostFileSystemInfo", "$acceptProviderInfos", vec![json!({ "$mid": 1, "scheme": scheme, "path": "/dummy" }), Value::Null]);
                _ = fs.session.ask_workbench("workbench", "fileSystemProviderChanged", vec![json!(scheme), json!(false)]);
            }
            Ok(Reply::Empty)
        }
        // `FileService.onDidFilesChange` of a provider's changes; `FileChangeType` UPDATED 0, ADDED 1, DELETED 2.
        "$onFileSystemChange" => {
            let changes = json(1);
            let of_type = |kind: u64| changes.as_array().into_iter().flatten().filter(|change| change["type"] == kind).map(|change| change["resource"].clone()).collect::<Vec<_>>();
            let event = json!({ "created": of_type(1), "changed": of_type(0), "deleted": of_type(2) });
            fs.session.notify("ExtHostFileSystemEventService", "$onFileEvent", vec![event]);
            _ = fs.session.ask_workbench("workbench", "providerFilesChanged", vec![changes]);
            Ok(Reply::Empty)
        }
        "$watch" => {
            watch(fs, json(1).as_u64().unwrap_or_default(), &json(2), &json(3), json(4) == true);
            Ok(Reply::Empty)
        }
        "$unwatch" => {
            let watch_session = json(0).as_u64().unwrap_or_default();
            let main_thread = files(fs.session);
            if let Some(watcher) = &mut main_thread.watcher {
                watcher.unwatch(watch_session);
            }
            main_thread.correlated.remove(&watch_session);
            if let Some(handle) = main_thread.provider_watches.remove(&watch_session) {
                fs.session.notify("ExtHostFileSystem", "$unwatch", vec![json!(handle), json!(watch_session)]);
            }
            Ok(Reply::Empty)
        }
        _ => Ok(Reply::Empty),
    }
}

/// `$watch`: a recursive request on a file becomes flat; a correlated flat one gets its own watcher; a resource of an
/// extension provider is watched by the provider (`RemoteFileSystemProvider.watch`).
fn watch(fs: &mut Providers, watch_session: u64, uri: &Value, options: &Value, correlate: bool) {
    let resource = resource(uri);
    if fs.capabilities(&resource.scheme).is_none() {
        eprintln!("MainThreadFileSystemEventService#$watch(): cannot watch resource as its scheme is not handled by the file service (path: {})", resource.for_error());
        return;
    }
    // The workbench sends the debug memory changes itself, as it sees the sessions change.
    if resource.scheme == DEBUG_MEMORY_SCHEME {
        return;
    }
    // A failed stat keeps the request recursive, as upstream ignores the error.
    let recursive = options["recursive"] == true && !files::stat(fs, &resource).is_ok_and(|stat| stat.file_type & files::DIRECTORY == 0);
    // settingsFilesystemProvider.ts `watch` is `Disposable.None`.
    if resource.scheme == "vscode" {
        return;
    }
    if resource.scheme != "file" && resource.scheme != files::user_data::SCHEME {
        // A native provider of another scheme (a remote window's `vscode-remote`) has no extension's watch to forward to.
        let Some(handle) = files(fs.session).providers.get(&resource.scheme).map(|provider| provider.handle) else { return };
        files(fs.session).provider_watches.insert(watch_session, handle);
        let mut options = options.clone();
        options["recursive"] = json!(recursive);
        fs.session.notify("ExtHostFileSystem", "$watch", vec![json!(handle), json!(watch_session), uri.clone(), options]);
        return;
    }
    let path = files::disk::fs_path(&resource);
    let excludes: Vec<String> = options["excludes"].as_array().into_iter().flatten().filter_map(|pattern| pattern.as_str().map(str::to_owned)).collect();
    let main_thread = files(fs.session);
    // FileUserDataProvider.watch: the disk changes reach the watcher as `vscode-userdata` changes.
    let scheme = if resource.scheme == files::user_data::SCHEME { files::user_data::SCHEME } else { "file" };
    let watched = if (correlate && !recursive) || scheme == files::user_data::SCHEME {
        let sender = main_thread.sender.clone();
        let session = correlate.then_some(watch_session);
        Watcher::new(move |changes| {
            let _ = sender.send((session, scheme, changes));
        })
        .and_then(|mut watcher| {
            watcher.on_error(main_thread.on_error.clone());
            watcher.watch(watch_session, &path, recursive, &excludes)?;
            main_thread.correlated.insert(watch_session, watcher);
            Ok(())
        })
    } else if let Some(watcher) = &mut main_thread.watcher {
        watcher.watch(watch_session, &path, recursive, &excludes)
    } else {
        return;
    };
    if let Err(err) = watched {
        eprintln!("[File Watcher] {}: {err}", path.display());
    }
}

pub fn resource(uri: &Value) -> Resource {
    let part = |key: &str| uri[key].as_str().unwrap_or_default().to_owned();
    Resource { scheme: part("scheme"), authority: part("authority"), path: part("path"), query: part("query") }
}

fn uri(resource: &Resource) -> Value {
    json!({ "$mid": 1, "scheme": resource.scheme, "authority": resource.authority, "path": resource.path, "query": resource.query })
}

/// The file service's providers: the disk for `file`, FileUserDataProvider for `vscode-userdata`, the settings for
/// `vscode`, `ExtHostFileSystem` for the schemes extensions registered.
pub struct Providers<'a> {
    pub session: &'a mut Session,
}

impl Providers<'_> {
    /// `RemoteFileSystemProvider`: forwards the call with the provider's handle; the host's `FileSystemError` keeps its
    /// name (`EntryNotFound (FileSystemError)`).
    fn remote(&mut self, method: &str, resource: &Resource, mut args: Vec<Arg>) -> files::Result<Reply> {
        let handle = files(self.session).providers[&resource.scheme].handle;
        args.insert(0, Arg::Json(json!(handle)));
        args.insert(1, Arg::Json(uri(resource)));
        match self.session.request("ExtHostFileSystem", method, args, None) {
            Ok(CallResult::Ok(reply)) => Ok(reply),
            Ok(CallResult::Err(error)) => {
                let error = error.unwrap_or_default();
                let text = |key: &str| error[key].as_str().unwrap_or_default().to_owned();
                Err(FileError { name: text("name"), message: text("message"), operation: None })
            }
            Err(err) => Err(FileError { name: "Error".into(), message: err.to_string(), operation: None }),
        }
    }

    fn native(&mut self, scheme: &str) -> Option<&mut (dyn FileSystem + Send + 'static)> {
        files(self.session).native.get_mut(scheme).map(|(_, provider)| provider.as_mut())
    }

    fn setting(&mut self, key: &str, resource: Option<&Path>) -> Value {
        let settings = files(self.session).settings.lock().unwrap();
        settings.get_value(Some(key), &Overrides { resource, ..Overrides::default() }).unwrap_or(Value::Null)
    }

    fn remote_done(&mut self, method: &str, resource: &Resource, args: Vec<Arg>) -> files::Result<()> {
        self.remote(method, resource, args).map(|_| ())
    }

    /// `PreferencesService.getDefaultSettingsContent`, which the workbench answers.
    fn default_settings_content(&mut self, resource: &Resource) -> Option<String> {
        if resource.authority != "defaultsettings" {
            return None;
        }
        match self.session.ask_workbench("workbench", "defaultSettingsContent", vec![uri(resource)]) {
            Some(Ok(Value::String(content))) => Some(content),
            _ => None,
        }
    }

    fn user_data(&mut self) -> FileUserDataProvider {
        FileUserDataProvider::new(files(self.session).settings.lock().unwrap().user_home())
    }

    /// debugMemory.ts `DebugMemoryFileSystemProvider`, which the workbench answers with its debug sessions.
    fn debug_memory(&mut self, operation: &str, resource: &Resource, data: Option<&[u8]>) -> files::Result<Value> {
        let mut args = vec![json!(operation), uri(resource)];
        args.extend(data.map(|data| json!(data)));
        match self.session.ask_workbench("workbench", "debugMemory", args) {
            Some(Ok(value)) => Ok(value),
            Some(Err(error)) => Err(FileError { name: error["name"].as_str().unwrap_or("Error").to_owned(), message: error["message"].as_str().unwrap_or_default().to_owned(), operation: None }),
            None => Err(files::provider_error(files::UNAVAILABLE, "Debug session not found")),
        }
    }
}

/// debugMemory.ts's `mkdir`, `readdir`, `delete` and `rename`.
fn debug_memory_not_allowed() -> files::Result<()> {
    Err(files::provider_error(files::NO_PERMISSIONS, "Not allowed"))
}

impl FileSystem for Providers<'_> {
    /// `FileService.activateProvider`: asks the host to activate `onFileSystem:<scheme>` extensions once, and waits
    /// for them only while the scheme has no provider yet.
    fn capabilities(&mut self, scheme: &str) -> Option<u32> {
        let registered = |main_thread: &MainThreadFiles| match scheme {
            "file" | files::user_data::SCHEME => Some(files::disk::CAPABILITIES),
            "vscode" => Some(settings_file_system::CAPABILITIES),
            DEBUG_MEMORY_SCHEME => Some(files::PATH_CASE_SENSITIVE | files::FILE_OPEN_READ_WRITE_CLOSE),
            _ => main_thread.native.get(scheme).map(|(capabilities, _)| *capabilities).or_else(|| main_thread.providers.get(scheme).map(|provider| provider.capabilities)),
        };
        let main_thread = files(self.session);
        if main_thread.activation_schemes.contains(scheme) && main_thread.activated_schemes.insert(scheme.to_owned()) {
            let event = json!(format!("onFileSystem:{scheme}"));
            if registered(main_thread).is_some() {
                self.session.notify("ExtHostExtensionService", "$activateByEvent", vec![event, json!(0)]);
            } else if let Err(err) = self.session.request("ExtHostExtensionService", "$activateByEvent", vec![Arg::Json(event), Arg::Json(json!(0))], None) {
                eprintln!("[exthost] activating onFileSystem:{scheme} failed: {err}");
            }
        }
        registered(files(self.session))
    }

    fn stat(&mut self, resource: &Resource) -> files::Result<Stat> {
        if resource.scheme == "file" {
            return Disk.stat(resource);
        }
        if let Some(fs) = self.native(&resource.scheme) {
            return fs.stat(resource);
        }
        if resource.scheme == files::user_data::SCHEME {
            return self.user_data().stat(resource);
        }
        if resource.scheme == "vscode" {
            let default_settings = self.default_settings_content(resource);
            return settings_file_system::stat(&files(self.session).settings.lock().unwrap(), resource, default_settings);
        }
        if resource.scheme == DEBUG_MEMORY_SCHEME {
            let readonly = self.debug_memory("stat", resource, None)?["readonly"] == true;
            return Ok(Stat { file_type: files::FILE, ctime: 0, mtime: 0, size: 0, permissions: readonly.then_some(files::READONLY) });
        }
        let Reply::Json(stat) = self.remote("$stat", resource, vec![])? else { return Err(files::provider_error(files::UNKNOWN, "$stat answered no stat")) };
        let number = |key: &str| stat[key].as_u64().unwrap_or_default();
        Ok(Stat { file_type: number("type") as u32, ctime: number("ctime"), mtime: number("mtime"), size: number("size"), permissions: stat["permissions"].as_u64().map(|bits| bits as u32) })
    }

    fn read_dir(&mut self, resource: &Resource) -> files::Result<Vec<(String, u32)>> {
        if resource.scheme == "file" {
            return Disk.read_dir(resource);
        }
        if let Some(fs) = self.native(&resource.scheme) {
            return fs.read_dir(resource);
        }
        if resource.scheme == files::user_data::SCHEME {
            return self.user_data().read_dir(resource);
        }
        if resource.scheme == "vscode" {
            return Ok(Vec::new());
        }
        if resource.scheme == DEBUG_MEMORY_SCHEME {
            return debug_memory_not_allowed().map(|()| Vec::new());
        }
        let Reply::Json(entries) = self.remote("$readdir", resource, vec![])? else { return Ok(Vec::new()) };
        let mut children = Vec::new();
        for entry in entries.as_array().into_iter().flatten() {
            children.push((entry[0].as_str().unwrap_or_default().to_owned(), entry[1].as_u64().unwrap_or_default() as u32));
        }
        Ok(children)
    }

    fn read_file(&mut self, resource: &Resource, cancelled: &dyn Fn() -> bool) -> files::Result<Vec<u8>> {
        if resource.scheme == "file" {
            return Disk.read_file(resource, cancelled);
        }
        if let Some(fs) = self.native(&resource.scheme) {
            return fs.read_file(resource, cancelled);
        }
        if resource.scheme == files::user_data::SCHEME {
            return self.user_data().read_file(resource, cancelled);
        }
        if resource.scheme == "vscode" {
            let default_settings = self.default_settings_content(resource);
            return settings_file_system::read_file(&files(self.session).settings.lock().unwrap(), resource, default_settings);
        }
        if resource.scheme == DEBUG_MEMORY_SCHEME {
            let bytes = self.debug_memory("readFile", resource, None)?;
            return serde_json::from_value(bytes).map_err(|error| files::provider_error(files::UNKNOWN, error.to_string()));
        }
        match self.remote("$readFile", resource, vec![])? {
            Reply::Buffer(bytes) => Ok(bytes),
            Reply::JsonWithBuffers { mut buffers, .. } if !buffers.is_empty() => Ok(buffers.swap_remove(0)),
            _ => Ok(Vec::new()),
        }
    }

    fn write_file(&mut self, resource: &Resource, content: &[u8], create: bool, overwrite: bool) -> files::Result<()> {
        if resource.scheme == "file" {
            return Disk.write_file(resource, content, create, overwrite);
        }
        if let Some(fs) = self.native(&resource.scheme) {
            return fs.write_file(resource, content, create, overwrite);
        }
        if resource.scheme == files::user_data::SCHEME {
            return self.user_data().write_file(resource, content, create, overwrite);
        }
        if resource.scheme == DEBUG_MEMORY_SCHEME {
            return self.debug_memory("writeFile", resource, Some(content)).map(drop);
        }
        let options = json!({ "create": create, "overwrite": overwrite, "unlock": false, "atomic": false });
        self.remote_done("$writeFile", resource, vec![Arg::Buffer(content.to_vec()), Arg::Json(options)])
    }

    fn mkdir(&mut self, resource: &Resource) -> files::Result<()> {
        if resource.scheme == "file" {
            return Disk.mkdir(resource);
        }
        if let Some(fs) = self.native(&resource.scheme) {
            return fs.mkdir(resource);
        }
        if resource.scheme == files::user_data::SCHEME {
            return self.user_data().mkdir(resource);
        }
        if resource.scheme == DEBUG_MEMORY_SCHEME {
            return debug_memory_not_allowed();
        }
        self.remote_done("$mkdir", resource, vec![])
    }

    fn delete(&mut self, resource: &Resource, recursive: bool, use_trash: bool) -> files::Result<()> {
        if resource.scheme == "file" {
            return Disk.delete(resource, recursive, use_trash);
        }
        if let Some(fs) = self.native(&resource.scheme) {
            return fs.delete(resource, recursive, use_trash);
        }
        if resource.scheme == files::user_data::SCHEME {
            return self.user_data().delete(resource, recursive, use_trash);
        }
        if resource.scheme == DEBUG_MEMORY_SCHEME {
            return debug_memory_not_allowed();
        }
        self.remote_done("$delete", resource, vec![Arg::Json(json!({ "recursive": recursive, "useTrash": use_trash, "atomic": false }))])
    }

    fn rename(&mut self, from: &Resource, to: &Resource, overwrite: bool) -> files::Result<()> {
        if from.scheme == "file" {
            return Disk.rename(from, to, overwrite);
        }
        if let Some(fs) = self.native(&from.scheme) {
            return fs.rename(from, to, overwrite);
        }
        if from.scheme == files::user_data::SCHEME {
            return self.user_data().rename(from, to, overwrite);
        }
        if from.scheme == DEBUG_MEMORY_SCHEME {
            return debug_memory_not_allowed();
        }
        self.remote_done("$rename", from, vec![Arg::Json(uri(to)), Arg::Json(json!({ "overwrite": overwrite }))])
    }

    fn copy(&mut self, from: &Resource, to: &Resource, overwrite: bool) -> files::Result<()> {
        if from.scheme == "file" {
            return Disk.copy(from, to, overwrite);
        }
        if let Some(fs) = self.native(&from.scheme) {
            return fs.copy(from, to, overwrite);
        }
        if from.scheme == files::user_data::SCHEME {
            return self.user_data().copy(from, to, overwrite);
        }
        self.remote_done("$copy", from, vec![Arg::Json(uri(to)), Arg::Json(json!({ "overwrite": overwrite }))])
    }
}

/// The extension host's file operation participant (mainThreadFileSystemEventService.ts) and the working copy
/// file service's settings.
impl WorkingCopyFiles for Providers<'_> {
    /// `WorkingCopyFileOperationParticipant.participate` with `files.participants.timeout`, then the participant of
    /// mainThreadFileSystemEventService.ts: the host's `onWill*` edits, cancelled after the timeout.
    fn participate(&mut self, operation: FileOperation, files: &[SourceTarget], undo: UndoInfo) {
        let timeout = self.setting("files.participants.timeout", None).as_f64().unwrap_or_default();
        if timeout <= 0.0 {
            return;
        }
        let args = vec![json!(operation as u8), source_targets(files), json!(timeout)];
        let reply = self.session.request_cancellable("ExtHostFileSystemEventService", "$onWillRunFileOperation", args, Duration::from_millis(timeout as u64));
        let data = match reply {
            Some(CallResult::Ok(Reply::Json(data))) => data,
            Some(CallResult::Err(error)) => {
                eprintln!("[file participants] {}", error.unwrap_or_default());
                return;
            }
            _ => return,
        };
        let Some(edits) = data["edit"]["edits"].as_array().filter(|edits| !edits.is_empty()) else { return };
        let needs_confirmation = edits.iter().any(|edit| edit["metadata"]["needsConfirmation"] == true);
        // Extension tests show no dialog and no preview.
        let mut edit = data["edit"].clone();
        if !self.session.runs_extension_tests() {
            let args = vec![json!(operation as u8), data["extensionNames"].clone(), json!(needs_confirmation)];
            // The workbench's answer: `showPreview`, or null when the changes are skipped.
            let show_preview = match self.session.ask_workbench("MainThreadFileSystemEventService", "$confirmParticipantEdits", args) {
                Some(Ok(Value::Bool(show_preview))) => show_preview,
                _ => return,
            };
            // bulkEditService.ts: a preview, or an edit that needs confirmation, goes through the Refactor Preview.
            if show_preview || needs_confirmation {
                edit = crate::main_thread_bulk_edits::preview(self.session, &edit);
            }
        }
        eprintln!("[onWill-handler] applying additional workspace edit from extensions {}", data["extensionNames"]);
        if let Err(error) = crate::main_thread_bulk_edits::apply(self, &edit, undo.undo_redo_group_id, crate::main_thread_bulk_edits::UndoStops::BOTH) {
            eprintln!("[file participants] {error}");
        }
    }

    fn did_run(&mut self, operation: FileOperation, files: &[SourceTarget]) {
        // TextFileEditorModelManager listens first: a moved model continues at its target, a created or copied file's model
        // reverts to its new contents, which the session reads since the GPUI thread cannot call a provider.
        let mut pairs = source_targets(files);
        if matches!(operation, FileOperation::Create | FileOperation::Copy) {
            for (pair, file) in pairs.as_array_mut().expect("source_targets is an array").iter_mut().zip(files) {
                if let Ok(bytes) = files::read_file(self, &file.target) {
                    pair["bytes"] = json!(bytes);
                }
            }
        }
        _ = self.session.ask_workbench("workbench", "didRunFileOperation", vec![json!(operation as u8), pairs]);
        self.session.notify("ExtHostFileSystemEventService", "$onDidRunFileOperation", vec![json!(operation as u8), source_targets(files)]);
    }

    fn enable_trash(&mut self) -> bool {
        self.setting("files.enableTrash", None) != false
    }

    /// `TextFileService.getEncodedReadable` of empty text: the BOM `getWriteEncoding` enforces for the encoding.
    fn empty_file(&mut self, resource: &Resource) -> Vec<u8> {
        let path = (resource.scheme == "file").then(|| Path::new(&resource.path));
        match self.setting("files.encoding", path).as_str() {
            Some("utf8bom") => vec![0xEF, 0xBB, 0xBF],
            Some("utf16be") => vec![0xFE, 0xFF],
            Some("utf16le") => vec![0xFF, 0xFE],
            _ => Vec::new(),
        }
    }
}

/// `SourceTargetPair[]` as the host revives them; a create or delete has no `source`.
fn source_targets(files: &[SourceTarget]) -> Value {
    let mut pairs = Vec::new();
    for pair in files {
        let mut value = json!({ "target": uri(&pair.target) });
        if let Some(source) = &pair.source {
            value["source"] = uri(source);
        }
        pairs.push(value);
    }
    Value::Array(pairs)
}

#[cfg(test)]
mod tests {
    use config::registry::Registry;

    use super::*;

    /// fileUserDataProvider.test.ts 'file added change event': a disk change under a watched user data resource
    /// reaches the extensions as a `vscode-userdata` change.
    #[test]
    fn user_data_watch_events_keep_their_scheme() {
        let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), PathBuf::from("/nonexistent/User"), None)));
        let mut main_thread = MainThreadFiles::new(&[], &[], settings, crate::Inbox::default().waker(), Arc::new(|_: &_| {}));
        let path = PathBuf::from("/nonexistent/User/settings.json");
        main_thread.sender.send((Some(7), files::user_data::SCHEME, vec![Change { path: path.clone(), kind: ChangeType::Added }])).unwrap();
        main_thread.sender.send((None, "file", vec![Change { path: path.clone(), kind: ChangeType::Updated }])).unwrap();
        let events = main_thread.take_events();
        assert_eq!(events[0]["created"][0]["scheme"], "vscode-userdata");
        assert_eq!(events[0]["created"][0]["path"], "/nonexistent/User/settings.json");
        assert_eq!(events[0]["session"], 7);
        assert_eq!(events[1]["changed"][0], file_uri(&path));
    }

    /// workspaceWatcher.ts `onDidWatchError`: a workspace folder the watcher refuses leaves the session running and
    /// reaches the workbench's `onDidWatchError`.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_watched_does_not_end_the_session() {
        use std::os::unix::fs::PermissionsExt;
        let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), PathBuf::from("/nonexistent/User"), None)));
        let watched = std::env::temp_dir().join(format!("watch-error-{}", std::process::id()));
        let denied = std::env::temp_dir().join(format!("watch-error-denied-{}", std::process::id()));
        std::fs::create_dir_all(&watched).unwrap();
        std::fs::create_dir_all(&denied).unwrap();
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000)).unwrap();
        // A path it cannot stat (a NUL byte) or a missing one is suspended without an error (parcelWatcher.ts
        // `isPathValid`); inotify refuses a folder without read permission.
        let folders = [(PathBuf::from("/nonexistent/fol\0der"), Vec::new()), (denied.clone(), Vec::new()), (watched.clone(), Vec::new())];
        let (errors, reported) = channel();
        let on_error: OnError = Arc::new(move |error: &_| errors.send(error.to_string()).unwrap());
        let mut main_thread = MainThreadFiles::new(&folders, &[], settings, crate::Inbox::default().waker(), on_error);
        let readable = std::fs::read_dir(&denied).is_ok();
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir(&denied).unwrap();
        // The refused folder reaches the workbench's `onDidWatchError` (FSEvents, and root, watch it).
        if cfg!(target_os = "linux") && !readable {
            assert_eq!(reported.try_iter().count(), 1);
        }
        // The folder after the refused one is still watched.
        let file = watched.join("a.txt");
        let mut seen = false;
        for _ in 0..100 {
            std::fs::write(&file, "x").unwrap();
            std::thread::sleep(Duration::from_millis(50));
            if main_thread.take_events().iter().any(|event| event.to_string().contains("a.txt")) {
                seen = true;
                break;
            }
        }
        std::fs::remove_dir_all(&watched).unwrap();
        assert!(seen);
    }

    /// A correlated watch of a path the watcher refuses (a NUL byte; a missing one is suspended) reaches the
    /// workbench's `onDidWatchError` too.
    #[test]
    fn a_correlated_watch_that_fails_reaches_on_error() {
        let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), PathBuf::from("/nonexistent/User"), None)));
        let (errors, reported) = channel();
        let on_error: OnError = Arc::new(move |error: &_| errors.send(error.to_string()).unwrap());
        let main_thread = MainThreadFiles::new(&[], &[], settings, crate::Inbox::default().waker(), on_error);
        let (host, _peer) = crate::ExtensionHost::silent(crate::Inbox::default());
        let mut session = Session::new(host);
        session.files = Some(main_thread);
        let args = [json!("ext.id"), json!(3), file_uri(Path::new("/nonexistent/fol\0der")), json!({ "recursive": false }), json!(true)].map(Arg::Json);
        assert!(matches!(serve(&mut session, 1, "$watch", &args), Message::ReplyOk { .. }));
        assert_eq!(reported.try_iter().count(), 1);
    }
}
