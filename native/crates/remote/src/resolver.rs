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
    /// remoteAgentEnvironmentChannel.ts `IRemoteAgentEnvironmentDTO`.
    pub environment: Json,
}

/// The management connections of the process's windows by authority, for what the workbench runs on the remote
/// (terminals); held weakly, a connection ends with the last window that uses it.
static CONNECTIONS: std::sync::Mutex<Vec<(String, std::sync::Weak<ChannelClient>)>> = std::sync::Mutex::new(Vec::new());

fn register(authority: &str, client: &Arc<ChannelClient>) {
    let mut connections = CONNECTIONS.lock().expect("connections");
    connections.retain(|(known, client)| known != authority && client.strong_count() > 0);
    connections.push((authority.to_owned(), Arc::downgrade(client)));
}

/// The open management connection of `authority`.
pub fn connection(authority: &str) -> Option<Arc<ChannelClient>> {
    CONNECTIONS.lock().expect("connections").iter().rev().find(|(known, _)| known == authority).and_then(|(_, client)| client.upgrade())
}

/// `OperatingSystem.Linux` of platform.ts.
const LINUX: u64 = 3;

impl Management {
    pub fn connect(authority: &str, progress: &dyn Fn(&str)) -> anyhow::Result<Management> {
        let Resolved { address, tunnel } = resolve(authority, progress)?;
        let connection = Connection::open(&address, ConnectionType::Management, None).with_context(|| format!("connect to {}:{}", address.host, address.port))?;
        let client = Arc::new(ChannelClient::new(connection, authority, &uuid())?);
        // The tunnel lives as long as the client: the file provider and the terminals keep it.
        if let Some(tunnel) = tunnel {
            client.keep_alive(tunnel);
        }
        let arg = Value::Object(json!({ "remoteAuthority": authority, "profile": "default" }));
        let environment = client.call("remoteextensionsenvironment", "getEnvironmentData", arg, Duration::from_secs(30))?.to_json();
        register(authority, &client);
        Ok(Management { client, environment })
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
