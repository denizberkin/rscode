//! A remote window's extensions on its server (extensionsActions.ts `InstallInRemoteServerAction` and
//! `InstallLocalExtensionsInRemoteAction`): the window's extension host runs on the server with the extensions
//! installed there, so a local extension is installed on the server to run in the window. The server has no gallery of
//! its own: each extension is downloaded here for the server's platform, with the store's signature checks, and
//! installed on the server from that VSIX.

use exthost::scan::ScannedExtension;
use exthost::stores::{GalleryExtension, Operation, Stores};
use gpui::{Context, Window};
use serde_json::{Value, json};

use super::Workbench;
use crate::commands::Outcome;
use crate::notifications::{Action, Notification, Run, Severity};
use crate::quick_input::{Entry, Item, Kind, QuickInput};

/// `workbench.extensions.installLocalExtensions`: pick local extensions to install on the server.
pub const INSTALL_LOCAL_EXTENSIONS: &str = "workbench.extensions.installLocalExtensions";
/// The Install in `SSH: host` button of a local extension, its id the argument.
pub const INSTALL_IN_REMOTE: &str = "workbench.extensions.installInRemote";
const RESTART_EXTENSIONS: &str = "workbench.action.restartExtensionHost";

/// The user extensions installed here but not on the server, sorted by name.
pub(crate) fn install_candidates<'a>(installed: &'a [ScannedExtension], remote: &[String]) -> Vec<&'a ScannedExtension> {
    let mut candidates: Vec<&ScannedExtension> = installed.iter().filter(|extension| is_user(extension) && !remote.contains(&extension.id.to_lowercase())).collect();
    candidates.sort_by_key(|extension| display_name(extension).to_lowercase());
    candidates
}

fn is_user(extension: &ScannedExtension) -> bool {
    extension.description["isBuiltin"] != true
}

fn display_name(extension: &ScannedExtension) -> &str {
    extension.description["displayName"].as_str().filter(|name| !name.is_empty() && !name.starts_with('%')).unwrap_or(&extension.id)
}

/// `ids` with the dependencies and pack members their local manifests name, each before what needs it, without what
/// the server has (its own built-ins included: a built-in here is one there) or is a built-in here. Lowercase ids.
pub(crate) fn with_dependencies(ids: &[String], installed: &[ScannedExtension], remote: &[String]) -> Vec<String> {
    fn visit(id: &str, installed: &[ScannedExtension], remote: &[String], order: &mut Vec<String>, seen: &mut Vec<String>) {
        let id = id.to_lowercase();
        if seen.contains(&id) || remote.contains(&id) {
            return;
        }
        seen.push(id.clone());
        let local = installed.iter().find(|extension| extension.id.eq_ignore_ascii_case(&id));
        if local.is_some_and(|local| !is_user(local)) {
            return;
        }
        if let Some(local) = local {
            for key in ["extensionDependencies", "extensionPack"] {
                for other in local.description[key].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    visit(other, installed, remote, order, seen);
                }
            }
        }
        order.push(id);
    }
    let (mut order, mut seen) = (Vec::new(), Vec::new());
    for id in ids {
        visit(id, installed, remote, &mut order, &mut seen);
    }
    order
}

/// What the gallery says of an extension, kept on the server as `installFromGallery` keeps it (`IGalleryMetadata`).
fn gallery_metadata(gallery: &GalleryExtension) -> Value {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64);
    json!({
        "id": gallery.uuid,
        "publisherId": gallery.publisher_id,
        "publisherDisplayName": gallery.publisher_display_name,
        "isPreReleaseVersion": gallery.is_pre_release_version,
        "targetPlatform": gallery.target_platform,
        "source": "gallery",
        "installedTimestamp": now,
    })
}

/// One extension to install on the server: its id, whether the local one is a pre-release, its store.
struct Wanted {
    id: String,
    pre_release: bool,
    store: Option<String>,
}

/// What an install on the server needs, taken from the window on its thread.
struct Server {
    authority: String,
    label: String,
    home: String,
    platform: &'static str,
    client: std::sync::Arc<remote::channel::ChannelClient>,
}

/// Downloads `wanted` for the server's platform and installs it there; answers its id once installed.
fn install_one(server: &Server, stores: &Stores, downloads: &std::path::Path, verify_signature: bool, wanted: &Wanted) -> anyhow::Result<()> {
    let gallery = stores.installable_extension_for_platform(&wanted.id, wanted.pre_release, wanted.store.as_deref(), server.platform)?;
    let vsix = stores.download(&gallery, Operation::Install, downloads, verify_signature)?;
    let bytes = std::fs::read(&vsix);
    let _ = std::fs::remove_file(&vsix);
    let extensions = remote::extensions::RemoteExtensions::new(server.client.clone(), &server.authority);
    let local = extensions.install_vsix(&server.home, &bytes?)?;
    if let Err(error) = extensions.update_metadata(&local, gallery_metadata(&gallery)) {
        eprintln!("[remote] {}: could not keep the gallery metadata of {}: {error:#}", server.authority, wanted.id);
    }
    Ok(())
}

impl Workbench {
    pub(super) fn register_remote_extensions_commands(&mut self) {
        self.commands.register(INSTALL_LOCAL_EXTENSIONS, |workbench, _, window, cx| {
            workbench.pick_local_extensions_to_install(window, cx);
            Outcome::done()
        });
        self.commands.register(INSTALL_IN_REMOTE, |workbench, args, window, cx| {
            if let Some(id) = args.first().and_then(Value::as_str) {
                workbench.install_in_remote(vec![id.to_owned()], window, cx);
            }
            Outcome::done()
        });
    }

    /// `remoteExtensionManagementServer.label`: `SSH: host` of a remote window.
    pub(crate) fn remote_server_label(&self) -> Option<String> {
        self.remote_folder().map(|(authority, _)| super::remote_ssh::remote_label(&authority))
    }

    /// The Install in `SSH: host` button of an installed local extension the server does not have, or Installing while
    /// it installs there.
    pub(super) fn install_in_remote_button(&self, extension: &crate::extensions_model::Extension) -> Option<super::extensions_list_view::ButtonSpec> {
        let local = extension.local.as_ref().filter(|local| is_user(local))?;
        let remote = self.extensions_viewlet.remote_installed.as_ref()?;
        let id = local.id.to_lowercase();
        if remote.contains(&id) {
            return None;
        }
        let label = match self.extensions_viewlet.remote_installing.contains(&id) {
            true => "Installing".to_owned(),
            false => format!("Install in {}", self.remote_server_label()?),
        };
        let command = if self.extensions_viewlet.remote_installing.contains(&id) { "" } else { INSTALL_IN_REMOTE };
        Some(super::extensions_list_view::ButtonSpec { label, prominent: true, command, args: vec![json!(local.id)], dropdown: Vec::new() })
    }

    /// `InstallLocalExtensionsInRemoteAction`: the local extensions the server does not have, picked many at once.
    fn pick_local_extensions_to_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(label) = self.remote_server_label() else { return };
        let Some(remote) = self.extensions_viewlet.remote_installed.clone() else {
            self.notify(Notification::new(Severity::Info, format!("Wait for the connection to '{label}'.")));
            return cx.notify();
        };
        let candidates: Vec<(String, String, String)> = install_candidates(&self.extensions_viewlet.installed, &remote)
            .into_iter()
            .map(|extension| (extension.id.clone(), display_name(extension).to_owned(), extension.description["version"].as_str().unwrap_or_default().to_owned()))
            .collect();
        if candidates.is_empty() {
            self.notify(Notification::new(Severity::Info, "There are no extensions to install."));
            return cx.notify();
        }
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.title = Some(format!("Install Local Extensions in '{label}'"));
        input.placeholder = Some("Select extensions to install".into());
        input.can_select_many = true;
        let items = candidates.iter().enumerate().map(|(handle, (_, name, version))| Entry::Item(Item { handle: handle as i64, label: name.clone(), description: Some(version.clone()), pickable: true, ..Item::default() })).collect();
        input.set_items(items);
        let picked = self.choose(input, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            let Some(Ok(Value::Array(handles))) = picked.await.ok() else { return };
            let ids: Vec<String> = handles.iter().filter_map(Value::as_u64).filter_map(|handle| candidates.get(handle as usize)).map(|(id, _, _)| id.clone()).collect();
            if !ids.is_empty() {
                let _ = workbench.update_in(cx, |workbench, window, cx| workbench.install_in_remote(ids, window, cx));
            }
        })
        .detach();
    }

    /// `extensionsWorkbenchService.installInServer` of each of `ids` and the dependencies the server lacks, one at a
    /// time with the progress in a notification. What installed runs once the extensions restart.
    pub(crate) fn install_in_remote(&mut self, ids: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some((authority, _)) = self.remote_folder() else { return };
        let label = super::remote_ssh::remote_label(&authority);
        let environment = remote::resolver::environment(&authority);
        let (Some(client), Some(environment)) = (remote::resolver::connection(&authority), environment) else {
            self.notify_error(format!("Not connected to '{label}'."));
            return cx.notify();
        };
        let Some(platform) = remote::extensions::target_platform(&environment) else {
            self.notify_error(format!("Cannot install extensions in '{label}': its platform ({} {}) is not supported.", environment["os"], environment["arch"]));
            return cx.notify();
        };
        let home = environment["userHome"]["path"].as_str().unwrap_or("/").to_owned();
        let remote = self.extensions_viewlet.remote_installed.clone().unwrap_or_default();
        let installed = &self.extensions_viewlet.installed;
        let order: Vec<String> = with_dependencies(&ids, installed, &remote).into_iter().filter(|id| !self.extensions_viewlet.remote_installing.contains(id)).collect();
        if order.is_empty() {
            return;
        }
        let wanted: Vec<Wanted> = order
            .iter()
            .map(|id| {
                let local = installed.iter().find(|extension| extension.id.eq_ignore_ascii_case(id));
                let pre_release = local.is_some_and(|local| local.description["preRelease"] == true || local.description["isPreReleaseVersion"] == true);
                let store = local.and_then(|local| match self.stores.installed_store(local) {
                    exthost::stores::InstalledStore::Enabled(store) => Some(store.id.clone()),
                    _ => None,
                });
                Wanted { id: id.clone(), pre_release, store }
            })
            .collect();
        self.extensions_viewlet.remote_installing.extend(order.iter().cloned());
        self.refresh_extensions_views(cx);
        let (downloads, verify_signature) = self.download_settings();
        let stores = self.stores.clone();
        let server = Server { authority, label: label.clone(), home, platform, client };
        let names: Vec<String> = wanted.iter().map(|wanted| self.find_extension(&wanted.id).map_or(wanted.id.clone(), |extension| extension.display_name().to_owned())).collect();
        let mut progress = Notification::new(Severity::Info, format!("Installing {} in '{label}'...", names.join(", ")));
        progress.progress = Some(crate::notifications::Progress { infinite: true, ..Default::default() });
        let key = self.notify(progress);
        cx.notify();
        let task = cx.background_executor().spawn(async move {
            let results: Vec<(String, anyhow::Result<()>)> = wanted.iter().map(|wanted| (wanted.id.clone(), install_one(&server, &stores, &downloads, verify_signature, wanted))).collect();
            (server.label, results)
        });
        cx.spawn_in(window, async move |workbench, cx| {
            let (label, results) = task.await;
            let _ = workbench.update_in(cx, |workbench, window, cx| {
                if let Some(key) = key {
                    workbench.close_notification(key, window, cx);
                }
                let viewlet = &mut workbench.extensions_viewlet;
                viewlet.remote_installing.retain(|id| !results.iter().any(|(done, _)| done == id));
                let mut installed = 0;
                for (id, result) in results {
                    match result {
                        Ok(()) => {
                            installed += 1;
                            workbench.extensions_viewlet.remote_installed.get_or_insert_with(Vec::new).push(id);
                        }
                        Err(error) => workbench.notify_error(format!("Could not install '{id}' in '{label}': {error:#}")),
                    }
                }
                if installed > 0 {
                    let mut done = Notification::new(Severity::Info, format!("Successfully installed extensions in '{label}'. Restart the extensions to start them."));
                    done.primary.push(Action { id: RESTART_EXTENSIONS.into(), label: "Restart Extensions".into(), run: Run::Command(RESTART_EXTENSIONS.into(), Vec::new()) });
                    workbench.notify(done);
                }
                workbench.refresh_extensions_views(cx);
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn extension(id: &str, builtin: bool, manifest: Value) -> ScannedExtension {
        let mut description = manifest;
        description["isBuiltin"] = json!(builtin);
        description["displayName"] = json!(id.split('.').next_back().unwrap_or(id).to_uppercase());
        ScannedExtension { id: id.into(), location: PathBuf::from(id), description: Arc::new(description) }
    }

    #[test]
    fn candidates_are_the_user_extensions_the_server_lacks() {
        let installed = [extension("vscode.git", true, json!({})), extension("Anthropic.claude-code", false, json!({})), extension("ms-python.python", false, json!({}))];
        let ids: Vec<&str> = install_candidates(&installed, &["ms-python.python".into()]).iter().map(|extension| extension.id.as_str()).collect();
        assert_eq!(ids, ["Anthropic.claude-code"]);
    }

    #[test]
    fn dependencies_install_first_unless_the_server_has_them() {
        let installed = [
            extension("a.main", false, json!({ "extensionDependencies": ["b.dep", "vscode.git"], "extensionPack": ["c.member"] })),
            extension("b.dep", false, json!({ "extensionDependencies": ["d.deep"] })),
            extension("c.member", false, json!({})),
            extension("d.deep", false, json!({})),
            extension("vscode.git", true, json!({})),
        ];
        assert_eq!(with_dependencies(&["A.Main".into()], &installed, &[]), ["d.deep", "b.dep", "c.member", "a.main"]);
        assert_eq!(with_dependencies(&["a.main".into()], &installed, &["b.dep".into()]), ["c.member", "a.main"]);
        assert_eq!(with_dependencies(&["a.main".into(), "c.member".into()], &installed, &["a.main".into()]), ["c.member"]);
    }
}
