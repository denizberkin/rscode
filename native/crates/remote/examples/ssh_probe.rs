//! Phase 1b check: resolve an `ssh-remote+<host>` authority (install, start, tunnel) and list a folder through it.
//!
//! cargo gc run -p remote --example ssh_probe -- <host> <folder>

use files::{FileSystem, Resource};
use remote::file_system::SCHEME;
use remote::resolver::Management;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [host, folder] = args.as_slice() else { anyhow::bail!("usage: ssh_probe <host> <folder>") };
    let authority = format!("ssh-remote+{host}");
    // Connect to Host...'s folder check: `~` expanded, a missing folder refused.
    let folder = &remote::ssh::resolve_folder(host, folder)?;
    println!("folder: {folder}; missing: {}", remote::ssh::resolve_folder(host, "~/no-such-folder").unwrap_err());
    let started = std::time::Instant::now();
    let management = Management::connect(&authority, &|message| println!("{:>6.1?} {message}", started.elapsed()))?;
    println!("{:>6.1?} connected: os {} arch {} home {}", started.elapsed(), management.environment["os"], management.environment["arch"], management.environment["userHome"]["path"]);
    let mut fs = management.file_system();
    let entries = fs.read_dir(&Resource { scheme: SCHEME.into(), authority, path: folder.clone(), query: String::new() }).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    println!("{folder}: {} entries", entries.len());
    Ok(())
}
