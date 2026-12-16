//! Runs `ssh <host> true` with key logins off, so ssh asks for a password through askpass.rs; every question is
//! printed and answered with a wrong password, and a second process checks the remembered answer is reused first.
//! `cargo run -p remote --example askpass_probe -- user@host`

use std::process::Command;

fn main() {
    if let Some(code) = remote::askpass::client_main() {
        std::process::exit(code);
    }
    let host = std::env::args().nth(1).expect("a host");
    remote::askpass::set_handler(|prompt, reply| {
        println!("asked ({:?}, retry {}): {:?}", prompt.kind, prompt.retry, prompt.text);
        let _ = reply.send(Some("not-the-password".into()));
    });
    for run in 1..=2 {
        let environment = remote::askpass::environment(&host).expect("a handler is set");
        let output = Command::new(r"C:\Windows\System32\OpenSSH\ssh.exe")
            .args(["-T", "-o", "PubkeyAuthentication=no", "-o", "PreferredAuthentications=password,keyboard-interactive", "-o", "NumberOfPasswordPrompts=2", "-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10", &host, "true"])
            .envs(environment)
            .output()
            .expect("run ssh");
        println!("run {run}: {} {}", output.status, String::from_utf8_lossy(&output.stderr).trim());
    }
}
