//! Remote - SSH's Connect to Host...: a host of the ssh config (or one typed as `user@host`), then a folder on it,
//! opened as `vscode-remote://ssh-remote+<host><folder>`. Upstream opens an empty remote window and asks for the
//! folder in it; the folder is asked here first, so the window opens on it.

use gpui::{Context, Window};
use serde_json::json;

use super::Workbench;
use crate::commands::Outcome;
use crate::main_thread_quick_open::Owner;
use crate::quick_input::{Entry, Event, Item, Kind, QuickInput, Severity};
use crate::file_dialog::FileDialog;
use super::file_dialogs::Pick;
use std::path::PathBuf;

/// Whether `path` on the server of `authority` is a folder.
fn remote_is_folder(authority: &str, path: &str) -> bool {
    use files::FileSystem;
    let Some(client) = remote::resolver::connection(authority) else { return false };
    let resource = files::Resource { scheme: remote::file_system::SCHEME.into(), authority: authority.into(), path: path.into(), query: String::new() };
    remote::file_system::RemoteFileSystem::new(client, true).stat(&resource).is_ok_and(|stat| stat.file_type & files::DIRECTORY != 0)
}

/// Remote - SSH's command ids, so keybindings made for it carry over.
pub const CONNECT_NEW_WINDOW: &str = "opensshremotes.openEmptyWindow";
pub const CONNECT_CURRENT_WINDOW: &str = "opensshremotes.openEmptyWindowInCurrentWindow";

/// remote.contribution.ts and remoteIndicator.ts: the indicator's menu, and leaving a remote window.
pub const SHOW_MENU: &str = "workbench.action.remote.showMenu";
pub const CLOSE_REMOTE: &str = "workbench.action.remote.close";

/// The command palette's entries of the commands: id, category, title.
pub const PALETTE: [(&str, &str, &str); 4] = [
    (CONNECT_NEW_WINDOW, "Remote-SSH", "Connect to Host..."),
    (CONNECT_CURRENT_WINDOW, "Remote-SSH", "Connect Current Window to Host..."),
    (SHOW_MENU, "Remote", "Show Remote Menu"),
    (CLOSE_REMOTE, "Remote", "Close Remote Connection"),
];

/// remoteIndicator.ts's label of an authority: `SSH: host`.
pub fn remote_label(authority: &str) -> String {
    match authority.split_once('+') {
        Some(("ssh-remote", host)) => format!("SSH: {}", remote::ssh::host_of(host)),
        Some((_, host)) => format!("Remote: {host}"),
        None => authority.to_owned(),
    }
}

/// The remote menu's items: label, description, command.
fn remote_menu_items(remote: bool) -> Vec<(&'static str, Option<&'static str>, &'static str)> {
    let mut items = vec![
        ("Connect to Host...", Some("Remote-SSH"), CONNECT_NEW_WINDOW),
        ("Connect Current Window to Host...", None, CONNECT_CURRENT_WINDOW),
    ];
    if remote {
        items.push(("Close Remote Connection", None, CLOSE_REMOTE));
    }
    items
}

pub struct RemoteMenu(Vec<&'static str>);

pub struct HostPick {
    hosts: Vec<String>,
    new_window: bool,
}

/// An ssh question shown in a window (askpass.rs); the answer goes back to the `ssh` waiting for it.
pub struct SshPrompt {
    /// Taken by the answer: one per question.
    reply: Option<std::sync::mpsc::Sender<Option<String>>>,
    confirm: bool,
}

/// The app's askpass handler: each question shows in the window connected to its host, else in the front window.
pub(crate) fn serve_ssh_prompts(cx: &mut gpui::App) {
    let (sender, mut prompts) = futures::channel::mpsc::unbounded::<(remote::askpass::Prompt, std::sync::mpsc::Sender<Option<String>>)>();
    remote::askpass::set_handler(move |prompt, reply| {
        if let Err(error) = sender.unbounded_send((prompt, reply)) {
            let _ = error.into_inner().1.send(None);
        }
    });
    cx.spawn(async move |cx| {
        while let Some((prompt, reply)) = futures::StreamExt::next(&mut prompts).await {
            let _ = cx.update(|cx| show_ssh_prompt_in_a_window(prompt, reply, cx));
        }
    })
    .detach();
}

fn show_ssh_prompt_in_a_window(prompt: remote::askpass::Prompt, reply: std::sync::mpsc::Sender<Option<String>>, cx: &mut gpui::App) {
    let windows: Vec<gpui::WindowHandle<Workbench>> = cx.window_stack().unwrap_or_else(|| cx.windows()).into_iter().filter_map(|handle| handle.downcast::<Workbench>()).collect();
    let connected = windows.iter().find(|handle| handle.read(cx).is_ok_and(|workbench| workbench.remote_ssh_host().as_deref() == Some(prompt.host.as_str())));
    // A failed update drops the reply, which ssh takes as a cancel.
    match connected.or(windows.first()).copied() {
        Some(handle) => drop(handle.update(cx, |workbench, window, cx| {
            window.activate_window();
            workbench.show_ssh_prompt(prompt, reply, window, cx);
        })),
        None => drop(reply.send(None)),
    }
}

/// Remote - SSH's titles: `Enter password for user@host`, `Enter passphrase for ssh key "…"`, else ssh's own words.
fn ssh_prompt_title(text: &str) -> String {
    let text = text.trim().trim_end_matches(':').trim();
    if let Some(user_host) = text.strip_suffix("'s password") {
        return format!("Enter password for {user_host}");
    }
    if let Some(key) = text.strip_prefix("Enter passphrase for key ") {
        return format!("Enter passphrase for ssh key \"{}\"", key.trim_matches('\''));
    }
    text.to_owned()
}

pub struct FolderInput {
    host: String,
    new_window: bool,
}

impl Workbench {
    /// remoteIndicator.ts `status.host`: the first entry on the left, `$(remote)` with the connection's label in a
    /// remote window; it shows the remote menu.
    pub(super) fn remote_indicator_entry(&self) -> crate::main_thread_status_bar::StatusEntry {
        use super::remote_link::LinkState;
        let state = self.remote_link.state;
        let (text, tooltip) = match self.remote_folder() {
            // `renderRemoteStatusIndicator`: Reconnecting shows its progress, Disconnected an alert.
            Some((authority, _)) => match state {
                LinkState::Connected => (format!("$(remote) {}", remote_label(&authority)), format!("Editing on {}", remote_label(&authority))),
                LinkState::Reconnecting => (format!("Reconnecting to {}...", remote_label(&authority)), format!("Reconnecting to {}...", remote_label(&authority))),
                LinkState::Disconnected => (format!("$(alert) Disconnected from {}", remote_label(&authority)), format!("Disconnected from {}", remote_label(&authority))),
            },
            None => ("$(remote)".to_owned(), "Open a Remote Window".to_owned()),
        };
        crate::main_thread_status_bar::StatusEntry {
            entry_id: "status.host".into(),
            extension_id: None,
            id: "status.host".into(),
            name: "Remote Host".into(),
            text,
            tooltip: Some(tooltip),
            command: Some(json!(SHOW_MENU)),
            color: None,
            background_color: None,
            kind: Some("remote"),
            align_left: true,
            priority: f64::MAX,
            secondary: 0,
            show_progress: state == LinkState::Reconnecting && self.remote_folder().is_some(),
        }
    }

    fn show_remote_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = remote_menu_items(self.remote_folder().is_some());
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some("Select an option to open a Remote Window".into());
        let entries = items.iter().enumerate().map(|(handle, (label, description, _))| Entry::Item(Item { handle: handle as i64, label: (*label).into(), description: description.map(str::to_owned), pickable: true, ..Item::default() })).collect();
        input.set_items(entries);
        input.set_active_items(&[0]);
        let id = self.quick_inputs.add(input, Owner::RemoteMenu(RemoteMenu(items.into_iter().map(|(_, _, command)| command).collect())));
        self.show_quick_input(id, window, cx);
        self.flush_quick_input_events(window, cx);
    }

    pub(crate) fn remote_menu_event(&mut self, id: i64, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Owner::RemoteMenu(RemoteMenu(commands))) = self.quick_inputs.owner(id) else { return };
        match event {
            Event::Accept(_) => {
                let Some(&handle) = self.quick_inputs.get(id).and_then(|input| input.selected_handles().first().copied()).as_ref() else { return };
                let Some(command) = commands.get(handle as usize).copied() else { return };
                self.hide_quick_input_by_id(id, window, cx);
                drop(self.execute_command(command, Vec::new(), window, cx));
            }
            Event::Hide => self.quick_inputs.remove(id),
            _ => {}
        }
    }

    pub(super) fn register_remote_ssh_commands(&mut self) {
        self.commands.register(SHOW_MENU, |workbench, _, window, cx| {
            workbench.show_remote_menu(window, cx);
            Outcome::done()
        });
        // Close Remote Connection: the window goes on as an empty local one.
        self.commands.register(CLOSE_REMOTE, |workbench, _, window, cx| match workbench.remote_folder() {
            Some(_) => workbench.execute_command("workbench.action.closeFolder", Vec::new(), window, cx),
            None => Outcome::done(),
        });
        self.commands.register(CONNECT_NEW_WINDOW, |workbench, _, window, cx| {
            workbench.pick_ssh_host(true, window, cx);
            Outcome::done()
        });
        self.commands.register(CONNECT_CURRENT_WINDOW, |workbench, _, window, cx| {
            workbench.pick_ssh_host(false, window, cx);
            Outcome::done()
        });
    }

    /// The ssh host of a remote window, as its authority names it.
    pub(crate) fn remote_ssh_host(&self) -> Option<String> {
        let (authority, _) = self.remote_folder()?;
        Some(remote::ssh::host_of(authority.strip_prefix("ssh-remote+")?))
    }

    /// An ssh question: a password or passphrase typed hidden, or a new host key to continue with or not. Escape (or
    /// closing the window) answers nothing, which ends ssh's try with that method.
    pub(crate) fn show_ssh_prompt(&mut self, prompt: remote::askpass::Prompt, reply: std::sync::mpsc::Sender<Option<String>>, window: &mut Window, cx: &mut Context<Self>) {
        let confirm = prompt.kind == remote::askpass::PromptKind::Confirm;
        let mut input = if confirm {
            let mut input = QuickInput::new(0, Kind::QuickPick);
            input.title = Some(match prompt.fingerprint() {
                Some(fingerprint) => format!("\"{}\" has fingerprint \"{fingerprint}\".", prompt.host),
                None => prompt.text.lines().next().unwrap_or_default().to_owned(),
            });
            input.placeholder = Some("Are you sure you want to continue?".into());
            let items = ["Continue", "Cancel"].iter().enumerate().map(|(handle, label)| Entry::Item(Item { handle: handle as i64, label: (*label).into(), pickable: true, ..Item::default() })).collect();
            input.set_items(items);
            input.set_active_items(&[0]);
            input
        } else {
            let mut input = QuickInput::new(0, Kind::InputBox);
            input.title = Some(ssh_prompt_title(&prompt.text));
            input.password = true;
            if prompt.retry {
                input.severity = Severity::Error;
                input.validation_message = Some("Permission denied, please try again.".into());
            }
            input
        };
        input.ignore_focus_out = true;
        let id = self.quick_inputs.add(input, Owner::SshPrompt(SshPrompt { reply: Some(reply), confirm }));
        self.show_quick_input(id, window, cx);
        self.flush_quick_input_events(window, cx);
    }

    pub(crate) fn ssh_prompt_event(&mut self, id: i64, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Owner::SshPrompt(prompt)) = self.quick_inputs.owner_mut(id) else { return };
        let confirm = prompt.confirm;
        match event {
            Event::Accept(_) => {
                let reply = prompt.reply.take();
                let Some(input) = self.quick_inputs.get(id) else { return };
                let answer = match confirm {
                    true => if input.selected_handles().first() == Some(&0) { "yes" } else { "no" }.to_owned(),
                    false => input.input_box.value.clone(),
                };
                if let Some(reply) = reply {
                    let _ = reply.send(Some(answer));
                }
                self.hide_quick_input_by_id(id, window, cx);
            }
            Event::Hide => {
                if let Some(reply) = prompt.reply.take() {
                    let _ = reply.send(None);
                }
                self.quick_inputs.remove(id);
            }
            _ => {}
        }
    }

    /// The remote window's authority and folder path (its first `vscode-remote` folder).
    pub(super) fn remote_folder(&self) -> Option<(String, String)> {
        let folder = self.workspace()?.folders.iter().find(|folder| folder.uri().scheme == remote::file_system::SCHEME)?;
        Some((folder.uri().authority.clone(), folder.uri().path.clone()))
    }

    /// Open File, Open Folder and Open... in a remote window: the simple dialog over the server's folders. A folder
    /// opens in this window (or a new one), a file in an editor; Show Local goes back to the local dialog.
    pub(super) fn pick_and_open_remote(&mut self, pick: Pick, force_new_window: bool, authority: String, folder: String, window: &mut Window, cx: &mut Context<Self>) {
        let title = match pick {
            Pick::File => "Open File",
            Pick::Folder => "Open Folder",
            _ => "Open File or Folder",
        };
        let dialog = FileDialog { title: Some(title.into()), default_path: Some(PathBuf::from(&folder)), files: pick != Pick::Folder, folders: matches!(pick, Pick::FileFolder | Pick::Folder), ..FileDialog::default() };
        let (picked, local) = self.remote_simple_file_dialog(dialog, authority.clone(), cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let paths = picked.await.unwrap_or_default();
            let Some(path) = paths.first().map(|path| path.to_string_lossy().replace('\\', "/")) else {
                if local.await.is_ok() {
                    let _ = workbench.update_in(cx, |workbench, window, cx| drop(workbench.pick_and_open_local(pick, force_new_window, window, cx)));
                }
                return;
            };
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                let uri = json!({ "$mid": 1, "scheme": remote::file_system::SCHEME, "authority": authority, "path": path });
                let is_folder = match pick {
                    Pick::Folder => true,
                    Pick::File => false,
                    _ => remote_is_folder(&authority, &path),
                };
                let outcome = match is_folder {
                    true => workbench.execute_command("vscode.openFolder", vec![uri, json!({ "forceNewWindow": force_new_window, "forceReuseWindow": !force_new_window })], window, cx),
                    false => workbench.execute_command("vscode.open", vec![uri], window, cx),
                };
                drop(outcome);
            });
        })
        .detach();
    }

    /// remoteTerminalBackend.ts: in a remote window the terminal runs on the server, in the remote folder (or the
    /// folder under it the launch asks for), with the server's default shell unless the launch names a POSIX path;
    /// shell integration is the server's to inject. Returns whether the window is remote.
    pub(super) fn remote_terminal_launch(&self, launch: &mut crate::terminal::ShellLaunchConfig) -> bool {
        let Some(folder) = self.workspace().and_then(|workspace| workspace.folders.iter().find(|folder| folder.uri().scheme == remote::file_system::SCHEME)) else { return false };
        let root = folder.uri().path.clone();
        // A cwd under the folder comes as the remote path read as a local one (`\home\me\src` on Windows).
        let asked = launch.cwd.to_string_lossy().replace('\\', "/");
        let cwd = if asked.starts_with(&root) { asked } else { root };
        let executable = launch.executable.to_string_lossy().into_owned();
        let executable = executable.starts_with('/').then_some(executable);
        if executable.is_none() {
            // The tab shows the shell's title once the server reports it.
            launch.executable = std::path::PathBuf::new();
        }
        let shell_integration = self.setting("terminal.integrated.shellIntegration.enabled") == true && !launch.is_feature_terminal;
        launch.remote = Some(crate::terminal::RemoteLaunch { authority: folder.uri().authority.clone(), cwd, executable, shell_integration });
        true
    }

    fn pick_ssh_host(&mut self, new_window: bool, window: &mut Window, cx: &mut Context<Self>) {
        let hosts = remote::ssh::configured_hosts();
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some("Select configured SSH host or enter user@host".into());
        let items = hosts.iter().enumerate().map(|(handle, host)| Entry::Item(Item { handle: handle as i64, label: host.clone(), icon: Some("remote".into()), pickable: true, ..Item::default() })).collect();
        input.set_items(items);
        let id = self.quick_inputs.add(input, Owner::SshHosts(HostPick { hosts, new_window }));
        self.show_quick_input(id, window, cx);
        self.flush_quick_input_events(window, cx);
    }

    pub(crate) fn ssh_host_event(&mut self, id: i64, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Owner::SshHosts(pick)) = self.quick_inputs.owner(id) else { return };
        let new_window = pick.new_window;
        match event {
            Event::Accept(_) => {
                let Some(input) = self.quick_inputs.get(id) else { return };
                // A picked host, else what was typed: `user@host`, a name ssh resolves.
                let host = match input.selected_handles().first() {
                    Some(&handle) => pick.hosts.get(handle as usize).cloned(),
                    None => Some(input.input_box.value.trim().to_owned()).filter(|value| !value.is_empty()),
                };
                let Some(host) = host else { return };
                self.hide_quick_input_by_id(id, window, cx);
                self.input_ssh_folder(host, new_window, window, cx);
            }
            Event::Hide => self.quick_inputs.remove(id),
            _ => {}
        }
    }

    fn input_ssh_folder(&mut self, host: String, new_window: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mut input = QuickInput::new(0, Kind::InputBox);
        input.title = Some(format!("Open Folder on {host}"));
        input.prompt = Some("The folder to open; ~ is your home folder on the host".into());
        input.severity = Severity::Error;
        input.ignore_focus_out = true;
        input.set_value("~".into());
        let id = self.quick_inputs.add(input, Owner::SshFolder(FolderInput { host, new_window }));
        self.show_quick_input(id, window, cx);
        self.flush_quick_input_events(window, cx);
    }

    pub(crate) fn ssh_folder_event(&mut self, id: i64, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Owner::SshFolder(folder)) = self.quick_inputs.owner(id) else { return };
        let (host, new_window) = (folder.host.clone(), folder.new_window);
        match event {
            Event::ChangeValue(_) => {
                if let Some(input) = self.quick_inputs.get_mut(id) {
                    input.validation_message = None;
                }
                self.flush_quick_input_events(window, cx);
            }
            Event::Accept(_) => {
                let Some(input) = self.quick_inputs.get_mut(id) else { return };
                if input.busy {
                    return;
                }
                let path = input.input_box.value.trim().to_owned();
                // The folder is checked (and `~` expanded) over ssh, which also tells a host that cannot be reached.
                input.busy = true;
                input.enabled = false;
                input.validation_message = None;
                self.flush_quick_input_events(window, cx);
                cx.spawn_in(window, async move |workbench, cx| {
                    let target = host.clone();
                    let resolved = cx.background_executor().spawn(async move { remote::ssh::resolve_folder(&target, if path.is_empty() { "~" } else { &path }) }).await;
                    let _ = workbench.update_in(cx, |workbench, window, cx| match resolved {
                        Ok(folder) => {
                            workbench.hide_quick_input_by_id(id, window, cx);
                            let authority = format!("ssh-remote+{host}");
                            let uri = json!({ "$mid": 1, "scheme": remote::file_system::SCHEME, "authority": authority, "path": folder });
                            let options = json!({ "forceNewWindow": new_window, "forceReuseWindow": !new_window });
                            drop(workbench.execute_command("vscode.openFolder", vec![uri, options], window, cx));
                        }
                        Err(error) => {
                            // A password question took the input's place: the error shows as a notification.
                            match workbench.quick_inputs.get_mut(id) {
                                Some(input) => {
                                    input.busy = false;
                                    input.enabled = true;
                                    input.validation_message = Some(format!("{error:#}"));
                                }
                                None => workbench.notify_error(format!("Could not open a folder on {host}: {error:#}")),
                            }
                            workbench.flush_quick_input_events(window, cx);
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            Event::Hide => self.quick_inputs.remove(id),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
