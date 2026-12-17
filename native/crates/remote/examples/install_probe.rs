//! Installs a gallery extension on a server as a remote window's Install in `SSH: host` does: the server's platform
//! from its environment, the VSIX of that platform from Open VSX, written to the server and installed there, then the
//! gallery metadata.
//! `cargo run -p remote --example install_probe -- ssh-remote+user@host publisher.name`

use std::time::Instant;

use exthost::stores::{Operation, StoreSettings, Stores};
use remote::extensions::{RemoteExtensions, target_platform};
use remote::resolver::Management;
use serde_json::json;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let authority = args.next().expect("an authority");
    let id = args.next().expect("an extension id");
    let started = Instant::now();
    let management = Management::connect(&authority, &|message: &str| eprintln!("[{:?}] {message}", started.elapsed()))?;
    let environment = &management.environment;
    let platform = target_platform(environment).expect("a supported platform");
    eprintln!("[{:?}] connected, the server is {platform}", started.elapsed());

    let product = json!([{ "id": "open-vsx", "name": "Open VSX", "type": "vscode", "url": "https://open-vsx.org/vscode/gallery" }]);
    let (stores, _) = Stores::from_settings(&StoreSettings { product: Some(&product), ..StoreSettings::default() }, "1.150.0");
    let gallery = stores.installable_extension_for_platform(&id, false, None, platform)?;
    eprintln!("[{:?}] gallery: {} {} for {}", started.elapsed(), gallery.id, gallery.version, gallery.target_platform);
    let downloads = std::env::temp_dir().join(format!("rscode-install-probe-{}", std::process::id()));
    let vsix = stores.download(&gallery, Operation::Install, &downloads, true)?;
    let bytes = std::fs::read(&vsix)?;
    let _ = std::fs::remove_dir_all(&downloads);
    eprintln!("[{:?}] downloaded and verified {} KB", started.elapsed(), bytes.len() / 1024);

    let extensions = RemoteExtensions::new(management.client.clone(), &authority);
    let home = environment["userHome"]["path"].as_str().unwrap_or("/");
    let local = extensions.install_vsix(home, &bytes)?;
    eprintln!("[{:?}] installed at {}", started.elapsed(), local["location"]);
    let local = extensions.update_metadata(&local, json!({ "id": gallery.uuid, "publisherId": gallery.publisher_id, "publisherDisplayName": gallery.publisher_display_name, "targetPlatform": gallery.target_platform, "source": "gallery" }))?;
    eprintln!("[{:?}] metadata: {}", started.elapsed(), json!({ "identifier": local["identifier"], "targetPlatform": local["targetPlatform"], "source": local["source"] }));

    let scanned = management.scan_extensions("en")?;
    let found = scanned.iter().any(|extension| extension["identifier"]["value"].as_str().is_some_and(|found| found.eq_ignore_ascii_case(&id)));
    eprintln!("[{:?}] the server's scan has it: {found}", started.elapsed());
    Ok(())
}
