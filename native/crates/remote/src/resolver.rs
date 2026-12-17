//! The remote authority of a window (`vscode-remote://<authority>/<path>`) resolved to a server: upstream asks the
//! resolver extension the authority's prefix names (`ssh-remote` → Remote - SSH). Built in here:
//! - `ssh-remote+<host>`: the server installed, started and tunnelled over the system's `ssh` (ssh.rs);
//! - `direct+<host>:<port>`: a server already listening there, its connection token in `RSCODE_REMOTE_TOKEN`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value as Json, json};

use crate::channel::ChannelClient;
use crate::connection::{Address, Connection, ConnectionType, uuid};
use crate::endpoint::Endpoint;
use crate::file_system::RemoteFileSystem;
use crate::ipc::Value;
use crate::ssh;

/// The token variable of a `direct+` authority.
pub const TOKEN_VARIABLE: &str = "RSCODE_REMOTE_TOKEN";

/// remoteHosts.ts `getRemoteAuthorityPrefix`: the part before `+`.
pub fn prefix(authority: &str) -> &str {
    authority.split_once('+').map_or(authority, |(prefix, _)| prefix)
}

/// A resolved authority: where its server listens, and the tunnel that keeps it reachable.
pub struct Resolved {
    pub address: Address,
    pub tunnel: Option<ssh::Tunnel>,
}

pub fn resolve(authority: &str, progress: &dyn Fn(&str)) -> anyhow::Result<Resolved> {
    if let Some(("ssh-remote", target)) = authority.split_once('+') {
        let started = ssh::start(&ssh::host_of(target), progress)?;
        let address = Address { host: "127.0.0.1".into(), port: started.tunnel.local_port, server_root_path: String::new(), connection_token: Some(started.connection_token), commit: None };
        return Ok(Resolved { address, tunnel: Some(started.tunnel) });
    }
    Ok(Resolved { address: resolve_direct(authority)?, tunnel: None })
}

fn resolve_direct(authority: &str) -> anyhow::Result<Address> {
    match authority.split_once('+') {
        Some(("direct", target)) => {
            let (host, port) = target.rsplit_once(':').with_context(|| format!("`{authority}` names no port: direct+<host>:<port>"))?;
            let port = port.parse().with_context(|| format!("`{port}` is not a port"))?;
            Ok(Address { host: host.trim_start_matches('[').trim_end_matches(']').into(), port, server_root_path: String::new(), connection_token: std::env::var(TOKEN_VARIABLE).ok().filter(|token| !token.is_empty()), commit: None })
        }
        _ => bail!("no resolver for the remote authority `{authority}`"),
    }
}

/// A window's management connection: the channels and the remote environment it reports.
pub struct Management {
    pub client: Arc<ChannelClient>,
    /// Where the server listens: the window's other connections (its extension host) open there too, and each
    /// reconnects there after a lost link.
    pub endpoint: Arc<Endpoint>,
    /// remoteAgentEnvironmentChannel.ts `IRemoteAgentEnvironmentDTO`.
    pub environment: Json,
}

/// The management connections of the process's windows by authority, for what the workbench runs on the remote
/// (terminals); held weakly, a connection ends with the last window that uses it.
static CONNECTIONS: std::sync::Mutex<Vec<Registered>> = std::sync::Mutex::new(Vec::new());

struct Registered {
    authority: String,
    client: std::sync::Weak<ChannelClient>,
    /// `IRemoteAgentEnvironment.userHome`'s path.
    home: String,
    /// remoteAgentEnvironmentChannel.ts `IRemoteAgentEnvironmentDTO`.
    environment: Json,
    endpoint: Arc<Endpoint>,
}

fn register(authority: &str, client: &Arc<ChannelClient>, environment: &Json, endpoint: &Arc<Endpoint>) {
    let mut connections = CONNECTIONS.lock().expect("connections");
    connections.retain(|known| known.authority != authority && known.client.strong_count() > 0);
    let home = environment["userHome"]["path"].as_str().unwrap_or("/").to_owned();
    connections.push(Registered { authority: authority.to_owned(), client: Arc::downgrade(client), home, environment: environment.clone(), endpoint: endpoint.clone() });
}

/// The open management connection of `authority`.
pub fn connection(authority: &str) -> Option<Arc<ChannelClient>> {
    CONNECTIONS.lock().expect("connections").iter().rev().find(|known| known.authority == authority).and_then(|known| known.client.upgrade())
}

/// The user's home folder on the server of `authority`, while connected.
pub fn home(authority: &str) -> Option<String> {
    let connections = CONNECTIONS.lock().expect("connections");
    connections.iter().rev().find(|known| known.authority == authority && known.client.strong_count() > 0).map(|known| known.home.clone())
}

/// The environment the server of `authority` reported, while connected.
pub fn environment(authority: &str) -> Option<Json> {
    let connections = CONNECTIONS.lock().expect("connections");
    connections.iter().rev().find(|known| known.authority == authority && known.client.strong_count() > 0).map(|known| known.environment.clone())
}

/// Where the server of `authority` is reached, while connected: its Reconnect Now.
pub fn endpoint(authority: &str) -> Option<Arc<Endpoint>> {
    let connections = CONNECTIONS.lock().expect("connections");
    connections.iter().rev().find(|known| known.authority == authority && known.client.strong_count() > 0).map(|known| known.endpoint.clone())
}

/// `OperatingSystem.Linux` of platform.ts.
const LINUX: u64 = 3;

impl Management {
    pub fn connect(authority: &str, progress: &dyn Fn(&str)) -> anyhow::Result<Management> {
        // The endpoint keeps the ssh tunnel; its connections keep the endpoint.
        let endpoint = Endpoint::resolve(authority, progress)?;
        let address = endpoint.address().0;
        let connection = Connection::open_on(&endpoint, ConnectionType::Management, None).with_context(|| format!("connect to {}:{}", address.host, address.port))?;
        let client = Arc::new(ChannelClient::new(connection, authority, &uuid())?);
        let arg = Value::Object(json!({ "remoteAuthority": authority, "profile": "default" }));
        let environment = client.call("remoteextensionsenvironment", "getEnvironmentData", arg, Duration::from_secs(30))?.to_json();
        register(authority, &client, &environment, &endpoint);
        Ok(Management { client, endpoint, environment })
    }

    /// remoteExtensionsScanner.ts `scanExtensions`: the extensions installed on the server (its built-ins and the
    /// user's), as `IExtensionDescription`s whose locations are `vscode-remote` URIs.
    pub fn scan_extensions(&self, language: &str) -> anyhow::Result<Vec<Json>> {
        let args = Value::Array(vec![Value::str(language), Value::Undefined, Value::Object(json!([])), Value::Undefined, Value::Undefined]);
        let extensions = self.client.call("remoteExtensionsScanner", "scanExtensions", args, Duration::from_secs(120))?.to_json();
        Ok(extensions.as_array().cloned().unwrap_or_default())
    }

    /// remoteExtensionHost.ts `start`: an `ExtensionHost` connection, for which the server starts an extension host.
    /// Its first messages are that host's handshake.
    pub fn open_extension_host(&self, language: &str) -> anyhow::Result<Connection> {
        let start = json!({ "language": language, "break": false, "env": {} });
        Connection::open_on(&self.endpoint, ConnectionType::ExtensionHost, Some(start)).context("open the extension host connection")
    }

    pub fn is_linux(&self) -> bool {
        self.environment["os"].as_u64() == Some(LINUX)
    }

    pub fn file_system(&self) -> RemoteFileSystem {
        RemoteFileSystem::new(self.client.clone(), self.is_linux())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_direct_authority_names_its_server() {
        let address = resolve_direct("direct+127.0.0.1:8123").unwrap();
        assert_eq!((address.host.as_str(), address.port), ("127.0.0.1", 8123));
        assert_eq!(resolve_direct("direct+[::1]:9000").unwrap().host, "::1");
        assert!(resolve_direct("direct+nohost").is_err());
        assert!(resolve_direct("dev-container+abc").is_err());
        assert_eq!(prefix("ssh-remote+box"), "ssh-remote");
    }
}
