//! The `vscode-remote` scheme over a management connection: platform/files/common/diskFileSystemProviderClient.ts
//! `DiskFileSystemProviderClient`, calling diskFileSystemProviderServer.ts on the `remoteFilesystem` channel.

use std::sync::Arc;
use std::time::Duration;

use files::{FileError, FileSystem, Resource, Stat};
use serde_json::{Value as Json, json};

use crate::channel::{ChannelClient, RemoteError};
use crate::ipc::Value;

/// `REMOTE_FILE_SYSTEM_CHANNEL_NAME`.
pub const CHANNEL: &str = "remoteFilesystem";
/// `Schemas.vscodeRemote`.
pub const SCHEME: &str = "vscode-remote";

/// A file read or write over a slow link can take a while; a stat or a listing should not.
const SHORT: Duration = Duration::from_secs(30);
const LONG: Duration = Duration::from_secs(300);

pub struct RemoteFileSystem {
    client: Arc<ChannelClient>,
    capabilities: u32,
}

impl RemoteFileSystem {
    /// remoteFileSystemProviderClient.ts: the disk's capabilities, case-sensitive paths on a Linux server.
    /// No Trash: a remote delete is permanent unless the server's OS has one, which upstream asks of the server.
    pub fn new(client: Arc<ChannelClient>, remote_os_is_linux: bool) -> RemoteFileSystem {
        let mut capabilities = files::disk::CAPABILITIES & !files::TRASH;
        if remote_os_is_linux {
            capabilities |= files::PATH_CASE_SENSITIVE;
        }
        RemoteFileSystem { client, capabilities }
    }

    fn call(&self, command: &str, args: Vec<Value>, timeout: Duration) -> files::Result<Value> {
        self.client.call(CHANNEL, command, Value::Array(args), timeout).map_err(file_error)
    }
}

/// The URI as `UriComponents`; the server's URI transformer turns `vscode-remote` into `file`.
fn uri(resource: &Resource) -> Value {
    Value::Object(json!({ "$mid": 1, "scheme": resource.scheme, "authority": resource.authority, "path": resource.path, "query": resource.query }))
}

/// The server's error keeps its name (`EntryNotFound (FileSystemError)`); a lost connection is `Unavailable`.
fn file_error(error: anyhow::Error) -> FileError {
    match error.downcast::<RemoteError>() {
        Ok(remote) => FileError { name: remote.name, message: remote.message, operation: None },
        Err(other) => files::provider_error(files::UNAVAILABLE, other.to_string()),
    }
}

fn number(json: &Json, key: &str) -> u64 {
    json[key].as_f64().map_or(0, |value| value.max(0.0) as u64)
}

impl FileSystem for RemoteFileSystem {
    fn capabilities(&mut self, scheme: &str) -> Option<u32> {
        (scheme == SCHEME).then_some(self.capabilities)
    }

    fn stat(&mut self, resource: &Resource) -> files::Result<Stat> {
        let stat = self.call("stat", vec![uri(resource)], SHORT)?.to_json();
        Ok(Stat { file_type: number(&stat, "type") as u32, ctime: number(&stat, "ctime"), mtime: number(&stat, "mtime"), size: number(&stat, "size"), permissions: stat["permissions"].as_u64().map(|bits| bits as u32) })
    }

    fn read_dir(&mut self, resource: &Resource) -> files::Result<Vec<(String, u32)>> {
        let entries = self.call("readdir", vec![uri(resource)], SHORT)?.to_json();
        Ok(entries.as_array().into_iter().flatten().filter_map(|entry| Some((entry[0].as_str()?.to_string(), entry[1].as_u64()? as u32))).collect())
    }

    /// `readFile` with `{ atomic: false }`; the call is not cancelled midway, a named pipe on a server is rare.
    fn read_file(&mut self, resource: &Resource, _cancelled: &dyn Fn() -> bool) -> files::Result<Vec<u8>> {
        match self.call("readFile", vec![uri(resource), Value::Object(json!({ "atomic": false }))], LONG)? {
            Value::Buffer(bytes) => Ok(bytes),
            other => Err(files::provider_error(files::UNKNOWN, format!("readFile answered {other:?}"))),
        }
    }

    fn write_file(&mut self, resource: &Resource, content: &[u8], create: bool, overwrite: bool) -> files::Result<()> {
        let options = json!({ "create": create, "overwrite": overwrite, "unlock": false, "atomic": false });
        self.call("writeFile", vec![uri(resource), Value::Buffer(content.to_vec()), Value::Object(options)], LONG).map(drop)
    }

    fn mkdir(&mut self, resource: &Resource) -> files::Result<()> {
        self.call("mkdir", vec![uri(resource)], SHORT).map(drop)
    }

    fn delete(&mut self, resource: &Resource, recursive: bool, _use_trash: bool) -> files::Result<()> {
        self.call("delete", vec![uri(resource), Value::Object(json!({ "recursive": recursive, "useTrash": false, "atomic": false }))], LONG).map(drop)
    }

    fn rename(&mut self, from: &Resource, to: &Resource, overwrite: bool) -> files::Result<()> {
        self.call("rename", vec![uri(from), uri(to), Value::Object(json!({ "overwrite": overwrite }))], LONG).map(drop)
    }

    fn copy(&mut self, from: &Resource, to: &Resource, overwrite: bool) -> files::Result<()> {
        self.call("copy", vec![uri(from), uri(to), Value::Object(json!({ "overwrite": overwrite }))], LONG).map(drop)
    }
}
