//! Starts an extension host on a server: connects the management connection, lists the server's extensions
//! (`remoteExtensionsScanner.scanExtensions`), opens an `ExtensionHost` connection and runs the Ready / init data /
//! Initialized handshake of remoteExtensionHost.ts, then prints what the host sends for a few seconds.
//! `cargo run -p remote --example exthost_probe -- ssh-remote+user@host`

use std::time::{Duration, Instant};

use remote::connection::{Connection, ConnectionType};
use remote::ipc::Value;
use remote::resolver::Management;
use serde_json::json;

fn main() -> anyhow::Result<()> {
    let authority = std::env::args().nth(1).expect("an authority");
    let started = Instant::now();
    let management = Management::connect(&authority, &|message: &str| eprintln!("[{:?}] {message}", started.elapsed()))?;
    let environment = &management.environment;
    eprintln!("[{:?}] connected: appRoot {} pid {}", started.elapsed(), environment["appRoot"]["path"], environment["pid"]);

    let args = Value::Array(vec![Value::str("en"), Value::Undefined, Value::Object(json!([])), Value::Undefined, Value::Undefined]);
    let extensions = management.client.call("remoteExtensionsScanner", "scanExtensions", args, Duration::from_secs(60))?.to_json();
    let extensions = extensions.as_array().cloned().unwrap_or_default();
    eprintln!("[{:?}] {} extensions on the server, e.g. {:?}", started.elapsed(), extensions.len(), extensions.iter().take(5).map(|extension| extension["identifier"]["value"].as_str().unwrap_or_default()).collect::<Vec<_>>());
    eprintln!("    first location: {}", extensions.first().map(|extension| extension["extensionLocation"].to_string()).unwrap_or_default());

    let start = json!({ "language": "en", "break": false, "env": {} });
    let connection = Connection::open_on(&management.endpoint, ConnectionType::ExtensionHost, Some(start))?;
    eprintln!("[{:?}] extension host connection: first message {}", started.elapsed(), connection.first_message);
    let messages = connection.take_messages().expect("one reader");
    let ready = messages.recv_timeout(Duration::from_secs(60))?;
    anyhow::ensure!(ready == [2], "expected Ready, got {ready:?}");
    eprintln!("[{:?}] Ready", started.elapsed());

    let ids: Vec<_> = extensions.iter().map(|extension| extension["identifier"].clone()).collect();
    let init = json!({
        "version": "1.150.0",
        "quality": null,
        "parentPid": environment["pid"],
        "environment": {
            "isExtensionDevelopmentDebug": false,
            "appName": "RSCode",
            "appHost": "desktop",
            "appRoot": environment["appRoot"],
            "appLanguage": "en",
            "isExtensionTelemetryLoggingOnly": false,
            "appUriScheme": "rscode",
            "globalStorageHome": environment["globalStorageHome"],
            "workspaceStorageHome": environment["workspaceStorageHome"],
            "extensionLogLevel": [],
        },
        "workspace": null,
        "extensions": { "versionId": 1, "allExtensions": extensions, "activationEvents": {}, "myExtensions": ids },
        "telemetryInfo": { "sessionId": "probe", "machineId": "probe", "sqmId": "", "devDeviceId": "", "firstSessionDate": "" },
        "logLevel": 3,
        "loggers": [],
        "logsLocation": environment["extensionHostLogsPath"],
        "autoStart": true,
        "remote": { "isRemote": true, "authority": authority, "connectionData": null },
        "consoleForward": { "includeStack": false, "logNative": false },
        "uiKind": 1,
    });
    connection.send(serde_json::to_vec(&init)?)?;
    let initialized = messages.recv_timeout(Duration::from_secs(60))?;
    anyhow::ensure!(initialized == [1], "expected Initialized, got {initialized:?}");
    eprintln!("[{:?}] Initialized", started.elapsed());

    let until = Instant::now() + Duration::from_secs(5);
    let mut count = 0;
    while let Ok(message) = messages.recv_timeout(until.saturating_duration_since(Instant::now())) {
        count += 1;
        if count <= 8 {
            let text: String = String::from_utf8_lossy(&message).chars().filter(|c| !c.is_control()).take(160).collect();
            eprintln!("    host message ({} bytes): {text}", message.len());
        }
    }
    eprintln!("[{:?}] {count} messages from the host in 5 s", started.elapsed());
    connection.send(vec![3])?;
    Ok(())
}
