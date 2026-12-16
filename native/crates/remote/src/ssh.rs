//! `ssh-remote+<host>`: what Remote - SSH does for a window, over the system's OpenSSH client. Installs the server on
//! the host from the archive beside the app the first time, starts it (or finds it running) on a random port of the
//! host's loopback with a fresh connection token, and forwards a local port to it (`ssh -L`), which the window's
//! connections then use like a server of their own machine.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::askpass;

/// The forwarded port and the `ssh -N -L` process that keeps it; the forward ends when this drops.
pub struct Tunnel {
    child: Child,
    pub local_port: u16,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A server running on the host, reached through a tunnel.
pub struct Started {
    pub tunnel: Tunnel,
    pub connection_token: String,
}

/// The variable naming the server archive, in place of `~/.rscode/server/rscode-server-linux-x64.tar.gz`.
pub const ARCHIVE_VARIABLE: &str = "RSCODE_SERVER_ARCHIVE";

/// remoteHosts.ts: the host of `ssh-remote+<host>`, which Remote - SSH writes hex-encoded as `{"hostName": …}` when
/// it has characters an authority cannot.
pub fn host_of(target: &str) -> String {
    let decoded = (target.len() % 2 == 0 && target.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| (0..target.len()).step_by(2).map(|index| u8::from_str_radix(&target[index..index + 2], 16)).collect::<Result<Vec<u8>, _>>().ok())
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|json| Some(json["hostName"].as_str()?.to_string()));
    decoded.unwrap_or_else(|| target.to_string())
}

/// The OpenSSH client: Windows' own before one on the PATH, as Remote - SSH looks for it.
fn ssh_program() -> PathBuf {
    if cfg!(windows)
        && let Some(root) = std::env::var_os("SystemRoot")
    {
        let system = Path::new(&root).join("System32/OpenSSH/ssh.exe");
        if system.is_file() {
            return system;
        }
    }
    PathBuf::from("ssh")
}

/// No console window for the `ssh` children of a windowed app, and a dead link noticed within a minute. In the app
/// ssh's questions (passwords, passphrases, a new host's key) go to the user through askpass.rs; without it (the probes)
/// keys and agents only, a host seen for the first time trusted on first use.
fn ssh(host: &str) -> Command {
    let mut command = Command::new(ssh_program());
    command.args(["-T", "-o", "ConnectTimeout=20", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=4"]);
    match askpass::environment(host) {
        Some(environment) => {
            command.envs(environment);
        }
        None => {
            command.args(["-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new"]);
        }
    }
    command.arg(host);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn default_archive() -> anyhow::Result<PathBuf> {
    if let Some(archive) = std::env::var_os(ARCHIVE_VARIABLE) {
        return Ok(PathBuf::from(archive));
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).context("no home folder")?;
    Ok(Path::new(&home).join(".rscode/server/rscode-server-linux-x64.tar.gz"))
}

/// The install folder's name: the archive's size and time, so a rebuilt archive installs beside the old one.
fn archive_key(archive: &Path) -> anyhow::Result<String> {
    let metadata = std::fs::metadata(archive).with_context(|| format!("no server archive at {}", archive.display()))?;
    let modified = metadata.modified()?.duration_since(std::time::UNIX_EPOCH)?.as_secs();
    Ok(format!("{:x}-{:x}", metadata.len(), modified))
}

/// Runs the host's `sh` with the script on its stdin; the script's output, or the error with what ssh said.
fn run_script(host: &str, script: &str, timeout: Duration) -> anyhow::Result<String> {
    let mut child = ssh(host).args(["sh", "-s"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("start ssh")?;
    child.stdin.take().expect("piped").write_all(script.as_bytes())?;
    let output = wait_with_timeout(child, timeout)?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        bail!("ssh {host} failed ({}): {}", output.status, String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(stdout)
}

fn wait_with_timeout(mut child: Child, timeout: Duration) -> anyhow::Result<std::process::Output> {
    // Read both pipes on threads so a chatty child cannot block on a full pipe while it is waited for.
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = std::thread::spawn(move || read_all(stdout.as_mut()));
    let err = std::thread::spawn(move || read_all(stderr.as_mut()));
    let mut started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        // The time the user takes to answer a question does not count.
        if askpass::prompting() {
            started = Instant::now();
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("ssh did not finish in {} s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    Ok(std::process::Output { status, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

fn read_all(pipe: Option<&mut impl Read>) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(pipe) = pipe {
        let _ = pipe.read_to_end(&mut bytes);
    }
    bytes
}

/// Checks for the server, starts it if it is not running; prints `RSCODE_PORT=` and `RSCODE_TOKEN=`, or
/// `RSCODE_NEEDS_SERVER`, `RSCODE_UNSUPPORTED=<os arch>`, `RSCODE_FAILED` and the end of the server's log.
fn start_script(key: &str) -> String {
    format!(
        r#"ROOT="$HOME/.rscode-server"
KEY="{key}"
SERVER="$ROOT/bin/$KEY"
RUN="$ROOT/run-$KEY"
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64|Linux-amd64) ;;
  *) echo "RSCODE_UNSUPPORTED=$(uname -s) $(uname -m)"; exit 0 ;;
esac
if [ ! -x "$SERVER/bin/code-server-oss" ]; then echo RSCODE_NEEDS_SERVER; exit 0; fi
if [ -f "$RUN.pid" ] && [ -f "$RUN.port" ] && kill -0 "$(cat "$RUN.pid")" 2>/dev/null; then
  echo "RSCODE_PORT=$(cat "$RUN.port")"; echo "RSCODE_TOKEN=$(cat "$RUN.token")"; exit 0
fi
umask 077
TOKEN=$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')
printf %s "$TOKEN" > "$RUN.token"
rm -f "$RUN.port"
if command -v setsid >/dev/null 2>&1; then DETACH=setsid; else DETACH=; fi
$DETACH nohup "$SERVER/bin/code-server-oss" --host 127.0.0.1 --port 0 --connection-token-file "$RUN.token" --accept-server-license-terms --server-data-dir "$ROOT" > "$RUN.log" 2>&1 < /dev/null &
echo $! > "$RUN.pid"
i=0
while [ $i -lt 300 ]; do
  PORT=$(sed -n 's/^Extension host agent listening on \([0-9][0-9]*\).*/\1/p' "$RUN.log" | head -n 1)
  if [ -n "$PORT" ]; then echo "$PORT" > "$RUN.port"; echo "RSCODE_PORT=$PORT"; echo "RSCODE_TOKEN=$TOKEN"; exit 0; fi
  if ! kill -0 "$(cat "$RUN.pid")" 2>/dev/null; then break; fi
  sleep 0.1 2>/dev/null || sleep 1
  i=$((i + 1))
done
echo RSCODE_FAILED
tail -n 30 "$RUN.log"
"#
    )
}

/// Unpacks the archive, sent on ssh's stdin, into the install folder, all or nothing.
fn upload(host: &str, key: &str, archive: &Path, progress: &dyn Fn(&str)) -> anyhow::Result<()> {
    let size = std::fs::metadata(archive)?.len();
    progress(&format!("installing the server on {host} ({} MB)", size / 1_000_000));
    let script = format!(r#"ROOT="$HOME/.rscode-server/bin"; mkdir -p "$ROOT" && rm -rf "$ROOT/{key}.part" && mkdir "$ROOT/{key}.part" && tar -xzf - -C "$ROOT/{key}.part" && rm -rf "$ROOT/{key}" && mv "$ROOT/{key}.part" "$ROOT/{key}""#);
    let mut child = ssh(host).arg(script).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().context("start ssh")?;
    let mut stdin = child.stdin.take().expect("piped");
    let mut file = std::fs::File::open(archive)?;
    let copied = std::io::copy(&mut file, &mut stdin);
    drop(stdin);
    let output = wait_with_timeout(child, Duration::from_secs(1800))?;
    if !output.status.success() {
        bail!("installing the server on {host} failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    copied.context("sending the server archive")?;
    Ok(())
}

fn field<'a>(output: &'a str, name: &str) -> Option<&'a str> {
    output.lines().find_map(|line| line.strip_prefix(name)).map(str::trim)
}

/// Installs and starts the server on `host` as needed and forwards a local port to it.
pub fn start(host: &str, progress: &dyn Fn(&str)) -> anyhow::Result<Started> {
    let archive = default_archive()?;
    let key = archive_key(&archive)?;
    progress(&format!("connecting to {host}"));
    let mut output = run_script(host, &start_script(&key), Duration::from_secs(90))?;
    if output.lines().any(|line| line == "RSCODE_NEEDS_SERVER") {
        upload(host, &key, &archive, progress)?;
        progress(&format!("starting the server on {host}"));
        output = run_script(host, &start_script(&key), Duration::from_secs(90))?;
    }
    if let Some(platform) = field(&output, "RSCODE_UNSUPPORTED=") {
        bail!("{host} runs {platform}; the server is built for Linux x64 so far");
    }
    let (Some(port), Some(token)) = (field(&output, "RSCODE_PORT="), field(&output, "RSCODE_TOKEN=")) else {
        bail!("the server on {host} did not start:\n{}", output.trim());
    };
    let remote_port: u16 = port.parse().with_context(|| format!("the server's port `{port}`"))?;
    let tunnel = forward(host, remote_port)?;
    Ok(Started { tunnel, connection_token: token.to_string() })
}

/// `ssh -N -L`: a free local port forwarded to the server's, ready once a connection to it is accepted.
fn forward(host: &str, remote_port: u16) -> anyhow::Result<Tunnel> {
    let local_port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let mut child = ssh(host)
        .args(["-N", "-o", "ExitOnForwardFailure=yes", "-L", &format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("start the ssh tunnel")?;
    let mut started = Instant::now();
    loop {
        if askpass::prompting() {
            started = Instant::now();
        }
        if let Some(status) = child.try_wait()? {
            let stderr = read_all(child.stderr.as_mut());
            bail!("the ssh tunnel to {host} closed ({status}): {}", String::from_utf8_lossy(&stderr).trim());
        }
        if TcpStream::connect_timeout(&([127, 0, 0, 1], local_port).into(), Duration::from_millis(200)).is_ok() {
            return Ok(Tunnel { child, local_port });
        }
        if started.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            bail!("the ssh tunnel to {host} did not open in 30 s");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The hosts Remote - SSH offers: each `Host` pattern of the user's ssh config without wildcards or negation.
pub fn configured_hosts() -> Vec<String> {
    let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) else { return Vec::new() };
    std::fs::read_to_string(Path::new(&home).join(".ssh/config")).map(|text| hosts_in_config(&text)).unwrap_or_default()
}

fn hosts_in_config(text: &str) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some((keyword, rest)) = line.split_once(|c: char| c.is_whitespace() || c == '=') else { continue };
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        for pattern in rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=').split_whitespace() {
            let pattern = pattern.trim_matches('"');
            if pattern.is_empty() || pattern.contains(['*', '?', '!']) || hosts.iter().any(|host| host == pattern) {
                continue;
            }
            hosts.push(pattern.to_string());
        }
    }
    hosts
}

/// The absolute path of a folder on `host`, `~` its home; an error when it is not a folder there.
pub fn resolve_folder(host: &str, path: &str) -> anyhow::Result<String> {
    let path = path.trim();
    let quoted = |text: &str| format!("'{}'", text.replace('\'', r"'\''"));
    let target = match path.strip_prefix('~') {
        Some(rest) => format!("\"$HOME\"{}", quoted(rest)),
        None => quoted(path),
    };
    let output = run_script(host, &format!("cd -- {target} 2>/dev/null && pwd || echo RSCODE_NO_FOLDER\n"), Duration::from_secs(60))?;
    match output.lines().map(str::trim).find(|line| !line.is_empty()) {
        Some(folder) if folder.starts_with('/') => Ok(folder.to_string()),
        _ => bail!("{path} is not a folder on {host}"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hosts_come_from_the_config_without_patterns() {
        let config = "Host box\n  HostName 10.0.0.2\nHost web db \"lab\"\nhost=other\nHost *.internal !bad\nMatch host x\nHost box\n";
        assert_eq!(super::hosts_in_config(config), ["box", "web", "db", "lab", "other"]);
    }

    use super::*;

    #[test]
    fn a_host_reads_plain_or_hex_encoded() {
        assert_eq!(host_of("my-box"), "my-box");
        assert_eq!(host_of("user@10.0.0.2"), "user@10.0.0.2");
        let encoded: String = br#"{"hostName":"box.local"}"#.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(host_of(&encoded), "box.local");
        // Hex that is not the JSON form stays as it is: a host may be named `cafe`.
        assert_eq!(host_of("cafe"), "cafe");
    }

    #[test]
    fn the_script_reports_its_fields() {
        let output = "noise\nRSCODE_PORT=40123\nRSCODE_TOKEN=abc\n";
        assert_eq!((field(output, "RSCODE_PORT="), field(output, "RSCODE_TOKEN=")), (Some("40123"), Some("abc")));
        assert!(start_script("k").contains(r#"KEY="k""#));
    }
}
