//! The server's extensions: extensionManagementIpc.ts `ExtensionManagementChannelClient` on the management
//! connection's `extensions` channel. The server has no gallery of its own, so an extension comes to it as a VSIX the
//! client downloaded, written next to its extensions and installed from there (its `downloadVsix` takes a `file` URI
//! as it is).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use files::{FileSystem, Resource};
use serde_json::{Value as Json, json};

use crate::channel::ChannelClient;
use crate::connection::uuid;
use crate::file_system::{RemoteFileSystem, SCHEME};
use crate::ipc::Value;

pub const CHANNEL: &str = "extensions";

/// An install extracts and scans the extension on the server, which for a large one takes a while.
const INSTALL: Duration = Duration::from_secs(300);
const SHORT: Duration = Duration::from_secs(60);

/// `OperatingSystem` of the environment's `os` and its `arch`, as the gallery's `TargetPlatform`
/// (extensionManagementUtil.ts `getTargetPlatform`).
pub fn target_platform(environment: &Json) -> Option<&'static str> {
    let arch = environment["arch"].as_str()?;
    Some(match (environment["os"].as_u64()?, arch) {
        (3, "x64") => "linux-x64",
        (3, "arm64") => "linux-arm64",
        (3, "arm") => "linux-armhf",
        (2, "x64") => "darwin-x64",
        (2, "arm64") => "darwin-arm64",
        (1, "x64") => "win32-x64",
        (1, "arm64") => "win32-arm64",
        _ => return None,
    })
}

/// The server's extensions in a window of `authority`.
pub struct RemoteExtensions {
    client: Arc<ChannelClient>,
    authority: String,
}

impl RemoteExtensions {
    pub fn new(client: Arc<ChannelClient>, authority: &str) -> RemoteExtensions {
        RemoteExtensions { client, authority: authority.to_owned() }
    }

    /// `install(vsix)` of the VSIX's bytes: written to the server's `CachedExtensionVSIXs` beside `home`'s server data,
    /// installed without its dependencies (the client installs those, the server cannot look them up), then removed.
    /// Answers the installed `ILocalExtension`, its URIs the window's (the channel's `install` sends the server's own).
    pub fn install_vsix(&self, home: &str, vsix: &[u8]) -> anyhow::Result<Json> {
        let mut file_system = RemoteFileSystem::new(self.client.clone(), true);
        let folder = self.resource(&format!("{}/.rscode-server/data/CachedExtensionVSIXs", home.trim_end_matches('/')));
        if file_system.stat(&folder).is_err() {
            mkdir_all(&mut file_system, &folder)?;
        }
        let file = self.resource(&format!("{}/{}.vsix", folder.path, uuid()));
        file_system.write_file(&file, vsix, true, true).map_err(|error| anyhow::anyhow!("{}", error.message)).context("copy the VSIX to the server")?;
        let options = json!({ "donotIncludePackAndDependencies": true, "installGivenVersion": true });
        let installed = self.client.call(CHANNEL, "install", Value::Array(vec![uri(&file), Value::Object(options)]), INSTALL);
        let _ = file_system.delete(&file, false, false);
        let mut local = installed?.to_json();
        to_remote_uris(&mut local, &self.authority);
        Ok(local)
    }

    /// `updateMetadata(local, metadata, profileLocation)`: what the gallery says of an extension installed from a
    /// VSIX, as `installFromGallery` would have kept it; the profile is the default one's `extensions.json` beside it.
    pub fn update_metadata(&self, local: &Json, metadata: Json) -> anyhow::Result<Json> {
        let location = local["location"]["path"].as_str().context("the installed extension has no location")?;
        let folder = location.rsplit_once('/').map_or("", |(folder, _)| folder);
        let profile = self.resource(&format!("{folder}/extensions.json"));
        let args = Value::Array(vec![Value::Object(local.clone()), Value::Object(metadata), uri(&profile)]);
        Ok(self.client.call(CHANNEL, "updateMetadata", args, SHORT)?.to_json())
    }

    fn resource(&self, path: &str) -> Resource {
        Resource { scheme: SCHEME.into(), authority: self.authority.clone(), path: path.into(), query: String::new() }
    }
}

fn uri(resource: &Resource) -> Value {
    Value::Object(json!({ "$mid": 1, "scheme": resource.scheme, "authority": resource.authority, "path": resource.path, "query": resource.query }))
}

/// The server's `file` URIs in `value` as the window's `vscode-remote` ones of `authority`: the server's URI transformer
/// reads an incoming `file` URI as one of the client's machine.
fn to_remote_uris(value: &mut Json, authority: &str) {
    match value {
        Json::Object(object) if object.get("$mid") == Some(&json!(1)) && object.get("scheme") == Some(&json!("file")) => {
            let path = object.get("path").cloned().unwrap_or_default();
            *value = json!({ "$mid": 1, "scheme": SCHEME, "authority": authority, "path": path, "query": "" });
        }
        Json::Object(object) => object.values_mut().for_each(|value| to_remote_uris(value, authority)),
        Json::Array(items) => items.iter_mut().for_each(|value| to_remote_uris(value, authority)),
        _ => {}
    }
}

fn mkdir_all(file_system: &mut RemoteFileSystem, folder: &Resource) -> anyhow::Result<()> {
    let mut path = String::new();
    for part in folder.path.split('/').filter(|part| !part.is_empty()) {
        path.push('/');
        path.push_str(part);
        let resource = Resource { path: path.clone(), ..folder.clone() };
        if file_system.stat(&resource).is_err() {
            file_system.mkdir(&resource).map_err(|error| anyhow::anyhow!("{}", error.message)).with_context(|| format!("create {path} on the server"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_target_platform_comes_from_the_os_and_arch() {
        assert_eq!(target_platform(&json!({ "os": 3, "arch": "x64" })), Some("linux-x64"));
        assert_eq!(target_platform(&json!({ "os": 3, "arch": "arm64" })), Some("linux-arm64"));
        assert_eq!(target_platform(&json!({ "os": 3, "arch": "s390x" })), None);
        assert_eq!(target_platform(&json!({})), None);
    }

    #[test]
    fn the_servers_file_uris_become_remote_ones() {
        let mut local = json!({ "location": { "$mid": 1, "scheme": "file", "path": "/home/u/x", "fsPath": "/home/u/x", "external": "file:///home/u/x" }, "manifest": { "name": "x" }, "readmeUrl": null });
        to_remote_uris(&mut local, "ssh-remote+h");
        assert_eq!(local, json!({ "location": { "$mid": 1, "scheme": "vscode-remote", "authority": "ssh-remote+h", "path": "/home/u/x", "query": "" }, "manifest": { "name": "x" }, "readmeUrl": null }));
    }
}
