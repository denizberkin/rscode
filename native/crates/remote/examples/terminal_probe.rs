//! Phase 2 check: a shell on the host through the server's pty host; runs a command and prints what came back.
//!
//! cargo gc run -p remote --example terminal_probe -- <ssh host>

use std::sync::mpsc;
use std::time::{Duration, Instant};

use remote::resolver::Management;
use remote::terminal::{Event, Launch, RemoteProcess};

fn main() -> anyhow::Result<()> {
    let host = std::env::args().nth(1).ok_or_else(|| anyhow::anyhow!("usage: terminal_probe <ssh host>"))?;
    let management = Management::connect(&format!("ssh-remote+{host}"), &|message| println!("{message}"))?;
    let (sender, events) = mpsc::channel();
    let launch = Launch { name: None, executable: None, args: Vec::new(), cwd: String::new(), env: Default::default(), cols: 100, rows: 30, nonce: "probe".into(), shell_integration: true };
    let started = Instant::now();
    let process = RemoteProcess::spawn(management.client.clone(), launch, move |event| drop(sender.send(event)));
    // Typed before the process exists: queued, then sent in order.
    process.write(b"echo \"pwd=$(pwd) shell=$0\"; exit 7\n");
    process.resize(120, 40);
    let mut output = String::new();
    loop {
        match events.recv_timeout(Duration::from_secs(20))? {
            Event::Ready { pid } => println!("{:>6.1?} ready, pid {pid}, cwd {:?}", started.elapsed(), process.cwd()),
            Event::Data(data) => output.push_str(&String::from_utf8_lossy(&data)),
            Event::Exit(code) => {
                println!("{:>6.1?} exit {code:?}", started.elapsed());
                break;
            }
        }
    }
    let line = output.lines().find(|line| line.contains("pwd=/")).unwrap_or("(no output line)");
    println!("output line: {}", line.trim());
    Ok(())
}
