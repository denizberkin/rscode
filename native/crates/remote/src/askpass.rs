//! ssh's questions (a password, a key's passphrase, a host key seen for the first time) answered in the app, as
//! Remote - SSH answers them: ssh runs the program `SSH_ASKPASS` names with the question as its argument and reads the
//! answer from its output. That program is the app itself ([`client_main`]), which hands the question over a socket
//! on the loopback to the running app; the app's handler ([`set_handler`]) asks the user in a window.
//!
//! A window's connection runs several `ssh` processes (the server's start, its install, the tunnel). Windows' OpenSSH
//! has no `ControlMaster` to share one login, so an answered secret is remembered for its host while the app runs:
//! the next process gets it without asking. A process that asks the same question again was refused that answer, and
//! the question goes to the user.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock, mpsc};
use std::time::Duration;

use anyhow::Context;
use serde_json::{Value as Json, json};

/// The app's port and token, set for the askpass program.
const ADDRESS_VARIABLE: &str = "RSCODE_ASKPASS";
/// Which `ssh` process asks: a question asked twice by one process had its answer refused.
const INVOCATION_VARIABLE: &str = "RSCODE_ASKPASS_INVOCATION";
const HOST_VARIABLE: &str = "RSCODE_ASKPASS_HOST";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    /// A password or passphrase, typed hidden.
    Secret,
    /// A yes or no question: a host key ssh does not know yet.
    Confirm,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    /// The host as the window names it (`user@host` or a config `Host`).
    pub host: String,
    /// The question as ssh wrote it.
    pub text: String,
    pub kind: PromptKind,
    /// ssh refused the answer it got before and asks again.
    pub retry: bool,
}

impl Prompt {
    /// The fingerprint line's key, for a host key question.
    pub fn fingerprint(&self) -> Option<&str> {
        self.text.lines().find_map(|line| line.split_once("fingerprint is ").map(|(_, fingerprint)| fingerprint.trim().trim_end_matches('.')))
    }
}

type Handler = Box<dyn Fn(Prompt, mpsc::Sender<Option<String>>) + Send + Sync>;

static HANDLER: OnceLock<Handler> = OnceLock::new();
static SERVER: OnceLock<Option<(u16, String)>> = OnceLock::new();
static NEXT_INVOCATION: AtomicU64 = AtomicU64::new(1);
/// The questions waiting for the user, during which the `ssh` waits do not time out.
static OPEN_PROMPTS: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct Answers {
    /// The last accepted-looking secret by host and question.
    remembered: HashMap<(String, String), String>,
    /// The questions each `ssh` process asked so far.
    asked: HashSet<(String, String)>,
}

static ANSWERS: LazyLock<Mutex<Answers>> = LazyLock::new(Mutex::default);

/// The app's question handler: it shows `Prompt` and sends the answer, `None` when the user cancels. Without one, the
/// `ssh` processes run with `BatchMode` (keys and agents only), as the probes and tests do.
pub fn set_handler(handler: impl Fn(Prompt, mpsc::Sender<Option<String>>) + Send + Sync + 'static) {
    let _ = HANDLER.set(Box::new(handler));
}

/// Whether a question waits for the user.
pub fn prompting() -> bool {
    OPEN_PROMPTS.load(Ordering::SeqCst) > 0
}

/// The environment of an `ssh` process whose questions come to the handler, or `None` without a handler.
pub fn environment(host: &str) -> Option<Vec<(&'static str, String)>> {
    HANDLER.get()?;
    let (port, token) = SERVER.get_or_init(start_server).as_ref()?;
    let program = std::env::current_exe().ok()?;
    let invocation = NEXT_INVOCATION.fetch_add(1, Ordering::Relaxed);
    Some(vec![
        ("SSH_ASKPASS", program.display().to_string()),
        // OpenSSH 8.4: the program also without a display, and in place of a terminal the app's ssh has not.
        ("SSH_ASKPASS_REQUIRE", "force".into()),
        (ADDRESS_VARIABLE, format!("{port} {token}")),
        (INVOCATION_VARIABLE, invocation.to_string()),
        (HOST_VARIABLE, host.to_string()),
    ])
}

fn start_server() -> Option<(u16, String)> {
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let port = listener.local_addr().ok()?.port();
    let token = crate::connection::uuid();
    let expected = token.clone();
    std::thread::Builder::new()
        .name("ssh-askpass".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let expected = expected.clone();
                std::thread::spawn(move || {
                    if let Err(error) = serve(stream, &expected) {
                        eprintln!("[remote] askpass: {error:#}");
                    }
                });
            }
        })
        .ok()?;
    Some((port, token))
}

fn serve(stream: TcpStream, token: &str) -> anyhow::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut line = String::new();
    BufReader::new(stream.try_clone()?).read_line(&mut line)?;
    let request: Json = serde_json::from_str(&line).context("an askpass request")?;
    if request["token"].as_str() != Some(token) {
        anyhow::bail!("an askpass request without the token");
    }
    let field = |name: &str| request[name].as_str().unwrap_or_default().to_owned();
    let answer = answer(field("host"), &field("invocation"), field("prompt"));
    let mut stream = stream;
    writeln!(stream, "{}", json!({ "answer": answer }))?;
    Ok(())
}

fn kind_of(text: &str) -> PromptKind {
    if text.contains("(yes/no") { PromptKind::Confirm } else { PromptKind::Secret }
}

fn answer(host: String, invocation: &str, text: String) -> Option<String> {
    let kind = kind_of(&text);
    let key = (host.clone(), text.clone());
    let first = {
        let mut answers = ANSWERS.lock().expect("askpass answers");
        let first = answers.asked.insert((invocation.to_owned(), text.clone()));
        if kind == PromptKind::Secret
            && first
            && let Some(remembered) = answers.remembered.get(&key)
        {
            return Some(remembered.clone());
        }
        first
    };
    let handler = HANDLER.get()?;
    let (sender, receiver) = mpsc::channel();
    OPEN_PROMPTS.fetch_add(1, Ordering::SeqCst);
    handler(Prompt { host, text, kind, retry: !first }, sender);
    // No time limit: ssh waits as long as the user takes; a dropped sender is a cancel.
    let answer = receiver.recv().ok().flatten();
    OPEN_PROMPTS.fetch_sub(1, Ordering::SeqCst);
    if kind == PromptKind::Secret {
        let mut answers = ANSWERS.lock().expect("askpass answers");
        match &answer {
            Some(secret) => answers.remembered.insert(key, secret.clone()),
            None => answers.remembered.remove(&key),
        };
    }
    answer
}

/// The askpass program: when ssh started this process for a question, it asks the app and exits with the code to
/// exit with (the answer printed, or 1 for a cancel); `None` for any other start.
pub fn client_main() -> Option<i32> {
    let address = std::env::var(ADDRESS_VARIABLE).ok()?;
    let mut args = std::env::args().skip(1);
    let (Some(prompt), None) = (args.next(), args.next()) else { return None };
    Some(match ask(&address, &prompt) {
        Ok(Some(answer)) => {
            println!("{answer}");
            0
        }
        Ok(None) => 1,
        Err(error) => {
            eprintln!("rscode askpass: {error:#}");
            1
        }
    })
}

fn ask(address: &str, prompt: &str) -> anyhow::Result<Option<String>> {
    let (port, token) = address.split_once(' ').context("the askpass address")?;
    let mut stream = TcpStream::connect(("127.0.0.1", port.parse::<u16>()?)).context("reach the app")?;
    let variable = |name: &str| std::env::var(name).unwrap_or_default();
    let request = json!({ "token": token, "invocation": variable(INVOCATION_VARIABLE), "host": variable(HOST_VARIABLE), "prompt": prompt });
    writeln!(stream, "{request}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let reply: Json = serde_json::from_str(&line).context("the app's answer")?;
    Ok(reply["answer"].as_str().map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_is_a_secret_or_a_host_key_confirmation() {
        assert_eq!(kind_of("deniz@10.0.0.2's password: "), PromptKind::Secret);
        assert_eq!(kind_of("Enter passphrase for key 'C:\\Users\\me/.ssh/id_ed25519': "), PromptKind::Secret);
        let host_key = "The authenticity of host 'box (10.0.0.2)' can't be established.\nED25519 key fingerprint is SHA256:abc/def.\nThis key is not known by any other names.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ";
        assert_eq!(kind_of(host_key), PromptKind::Confirm);
        let prompt = Prompt { host: "box".into(), text: host_key.into(), kind: PromptKind::Confirm, retry: false };
        assert_eq!(prompt.fingerprint(), Some("SHA256:abc/def"));
    }

    #[test]
    fn a_secret_is_remembered_for_the_next_process_and_asked_again_when_refused() {
        let asked = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        set_handler(move |prompt, reply| {
            seen.lock().unwrap().push(prompt.retry);
            let _ = reply.send(Some(format!("secret{}", seen.lock().unwrap().len())));
        });
        let host = "remember-test-host".to_string();
        let question = "me@remember-test-host's password: ".to_string();
        // The first process asks the user; the next one gets the remembered answer without asking.
        assert_eq!(answer(host.clone(), "a", question.clone()).as_deref(), Some("secret1"));
        assert_eq!(answer(host.clone(), "b", question.clone()).as_deref(), Some("secret1"));
        assert_eq!(*asked.lock().unwrap(), [false]);
        // The same process asking again was refused it: the user is asked, told it is a retry.
        assert_eq!(answer(host.clone(), "b", question.clone()).as_deref(), Some("secret2"));
        assert_eq!(*asked.lock().unwrap(), [false, true]);
        assert_eq!(answer(host, "c", question).as_deref(), Some("secret2"));
    }
}
