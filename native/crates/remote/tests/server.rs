//! Against a running VS Code server, so ignored by default:
//! RSCODE_REMOTE_TEST=<host>:<port>:<token>:<scratch folder on the server> cargo gc test -p remote --test server -- --ignored

use std::sync::Arc;

use files::{FileSystem, Resource};
use remote::channel::ChannelClient;
use remote::connection::{Address, Connection, ConnectionType, uuid};
use remote::file_system::{RemoteFileSystem, SCHEME};

const AUTHORITY: &str = "test+server";

fn connect() -> (RemoteFileSystem, String) {
    let target = std::env::var("RSCODE_REMOTE_TEST").expect("RSCODE_REMOTE_TEST=<host>:<port>:<token>:<scratch folder>");
    let mut parts = target.splitn(4, ':');
    let (host, port, token, folder) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap());
    let address = Address { host: host.into(), port: port.parse().unwrap(), server_root_path: String::new(), connection_token: Some(token.into()), commit: None };
    let connection = Connection::open(&address, ConnectionType::Management, None).unwrap();
    let client = ChannelClient::new(connection, AUTHORITY, &uuid()).unwrap();
    (RemoteFileSystem::new(Arc::new(client), true), format!("{}/rscode-remote-test-{}", folder.trim_end_matches('/'), uuid()))
}

fn resource(path: &str) -> Resource {
    Resource { scheme: SCHEME.into(), authority: AUTHORITY.into(), path: path.into(), query: String::new() }
}

#[test]
#[ignore = "needs a VS Code server: RSCODE_REMOTE_TEST"]
fn files_round_trip_through_a_server() {
    let (mut fs, root) = connect();
    fs.mkdir(&resource(&root)).unwrap();
    let file = resource(&format!("{root}/a.txt"));
    fs.write_file(&file, b"hello remote", true, false).unwrap();
    assert_eq!(fs.read_file(&file, &|| false).unwrap(), b"hello remote");
    let stat = fs.stat(&file).unwrap();
    assert_eq!((stat.file_type, stat.size), (files::FILE, 12));
    // Writing over it without `overwrite` is refused with upstream's error name.
    let error = fs.write_file(&file, b"again", true, false).unwrap_err();
    assert_eq!(error.name, "EntryExists (FileSystemError)", "{error:?}");
    let renamed = resource(&format!("{root}/b.txt"));
    fs.rename(&file, &renamed, false).unwrap();
    assert_eq!(fs.read_dir(&resource(&root)).unwrap(), vec![("b.txt".to_string(), files::FILE)]);
    assert_eq!(fs.stat(&file).unwrap_err().name, "EntryNotFound (FileSystemError)");
    fs.delete(&resource(&root), true, false).unwrap();
    assert!(fs.stat(&resource(&root)).is_err());
}
