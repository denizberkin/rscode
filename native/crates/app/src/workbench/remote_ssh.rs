//! Remote - SSH's Connect to Host...: a host of the ssh config (or one typed as `user@host`), then a folder on it,
//! opened as `vscode-remote://ssh-remote+<host><folder>`. Upstream opens an empty remote window and asks for the
//! folder in it; the folder is asked here first, so the window opens on it.

use gpui::{Context, Window};
use serde_json::json;

use super::Workbench;
use crate::commands::Outcome;
use crate::main_thread_quick_open::Owner;
use crate::quick_input::{Entry, Event, Item, Kind, QuickInput, Severity};

/// Remote - SSH's command ids, so keybindings made for it carry over.
pub const CONNECT_NEW_WINDOW: &str = "opensshremotes.openEmptyWindow";
pub const CONNECT_CURRENT_WINDOW: &str = "opensshremotes.openEmptyWindowInCurrentWindow";

/// The command palette's entries of the commands.
pub const PALETTE: [(&str, &str); 2] = [(CONNECT_NEW_WINDOW, "Connect to Host..."), (CONNECT_CURRENT_WINDOW, "Connect Current Window to Host...")];
pub const CATEGORY: &str = "Remote-SSH";

pub struct HostPick {
    hosts: Vec<String>,
    new_window: bool,
}

pub struct FolderInput {
    host: String,
    new_window: bool,
}

impl Workbench {
    pub(super) fn register_remote_ssh_commands(&mut self) {
        self.commands.register(CONNECT_NEW_WINDOW, |workbench, _, window, cx| {
            workbench.pick_ssh_host(true, window, cx);
            Outcome::done()
        });
        self.commands.register(CONNECT_CURRENT_WINDOW, |workbench, _, window, cx| {
            workbench.pick_ssh_host(false, window, cx);
            Outcome::done()
        });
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
                            if let Some(input) = workbench.quick_inputs.get_mut(id) {
                                input.busy = false;
                                input.enabled = true;
                                input.validation_message = Some(format!("{error:#}"));
                            }
                            workbench.flush_quick_input_events(window, cx);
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
