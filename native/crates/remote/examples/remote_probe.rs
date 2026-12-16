//! Phase 0 check against a running VS Code server: connect a management connection, read the remote environment and
//! list a folder through the `remoteFilesystem` channel.
//!
//! cargo gc run -p remote --example remote_probe -- <host> <port> <folder> [connection-token]

use std::time::Duration;

use remote::channel::ChannelClient;
use remote::connection::{Address, Connection, ConnectionType, uuid};
use remote::ipc::Value;
use serde_json::json;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [host, port, folder, rest @ ..] = args.as_slice() else {
        anyhow::bail!("usage: remote_probe <host> <port> <folder> [connection-token]");
    };
    let address = Address { host: host.clone(), port: port.parse()?, server_root_path: String::new(), connection_token: rest.first().cloned(), commit: None };
    let authority = format!("probe+{host}");

    let started = std::time::Instant::now();
    let connection = Connection::open(&address, ConnectionType::Management, None)?;
    println!("handshake: {} in {:?}", connection.first_message, started.elapsed());
    let client = ChannelClient::new(connection, &authority, &uuid())?;
    let timeout = Duration::from_secs(20);

    // remoteAgentEnvironmentChannel.ts `getEnvironmentData`.
    let environment = client.call("remoteextensionsenvironment", "getEnvironmentData", Value::Object(json!({ "remoteAuthority": authority, "profile": "default" })), timeout)?.to_json();
    println!("remote: os {} arch {} user home {}", environment["os"], environment["arch"], environment["userHome"]["path"]);

    // remoteFileSystemProviderServer.ts `readdir`: the URI in the client's scheme, which the server's URI transformer
    // turns into a `file` URI.
    let uri = json!({ "$mid": 1, "scheme": "vscode-remote", "authority": authority, "path": folder });
    let entries = client.call("remoteFilesystem", "readdir", Value::Array(vec![Value::Object(uri)]), timeout)?.to_json();
    let entries = entries.as_array().cloned().unwrap_or_default();
    println!("{folder}: {} entries", entries.len());
    for entry in entries.iter().take(20) {
        let kind = match entry[1].as_u64() {
            Some(2) => "dir ",
            Some(64) | Some(65) | Some(66) => "link",
            _ => "file",
        };
        println!("  {kind} {}", entry[0].as_str().unwrap_or("?"));
    }
    Ok(())
}
