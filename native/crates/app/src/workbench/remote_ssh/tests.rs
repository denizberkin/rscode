use std::path::Path;
use std::sync::mpsc;

use exthost::scan::scan_extension;
use gpui::TestAppContext;
use remote::askpass::{Prompt, PromptKind};

use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::theme::load_theme;
use crate::workbench::Workbench;

fn prompt(text: &str, kind: PromptKind, retry: bool) -> Prompt {
    Prompt { host: "box".into(), text: text.into(), kind, retry }
}

/// askpass.rs's questions in a window: a password typed hidden and accepted, a new host key continued with, and
/// Escape answering nothing.
#[gpui::test]
fn ssh_questions_are_answered_in_the_quick_input(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let dir = std::env::temp_dir().join(format!("code-gpui-ssh-prompts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (workbench, cx) = cx.add_window_view(|_, cx| {
        let mut workbench = Workbench::new(theme, app_root.clone(), None, Languages::new(&[]), crate::default_settings(), HostSync::new(mpsc::channel().0), cx);
        workbench.load_keybindings(crate::keybindings::default_keybindings(&[]), dir.join("keybindings.json"));
        workbench
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let shown = |cx: &mut gpui::VisualTestContext| {
        workbench.read_with(cx, |workbench, _| {
            let input = workbench.quick_inputs.current().expect("the question shows");
            (input.title.clone().unwrap_or_default(), input.password, input.validation_message.clone())
        })
    };

    let (reply, answer) = mpsc::channel();
    workbench.update_in(cx, |workbench, window, cx| workbench.show_ssh_prompt(prompt("me@box's password: ", PromptKind::Secret, false), reply, window, cx));
    assert_eq!(shown(cx), ("Enter password for me@box".into(), true, None));
    cx.simulate_input("hunter2");
    cx.simulate_keystrokes("enter");
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("hunter2"));
    assert!(answer.try_recv().is_err(), "one answer");

    let (reply, answer) = mpsc::channel();
    workbench.update_in(cx, |workbench, window, cx| workbench.show_ssh_prompt(prompt("me@box's password: ", PromptKind::Secret, true), reply, window, cx));
    assert_eq!(shown(cx).2.as_deref(), Some("Permission denied, please try again."));
    cx.simulate_keystrokes("escape");
    assert_eq!(answer.try_recv().unwrap(), None, "Escape answers nothing");

    let (reply, answer) = mpsc::channel();
    let host_key = "The authenticity of host 'box (10.0.0.2)' can't be established.\nED25519 key fingerprint is SHA256:abc.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ";
    workbench.update_in(cx, |workbench, window, cx| workbench.show_ssh_prompt(prompt(host_key, PromptKind::Confirm, false), reply, window, cx));
    assert_eq!(shown(cx).0, "\"box\" has fingerprint \"SHA256:abc\".");
    cx.simulate_keystrokes("enter");
    assert_eq!(answer.try_recv().unwrap().as_deref(), Some("yes"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_titles_are_remote_ssh_s() {
    assert_eq!(super::ssh_prompt_title("deniz@10.0.0.2's password: "), "Enter password for deniz@10.0.0.2");
    assert_eq!(super::ssh_prompt_title("Enter passphrase for key 'C:\\Users\\me/.ssh/id_ed25519': "), "Enter passphrase for ssh key \"C:\\Users\\me/.ssh/id_ed25519\"");
    assert_eq!(super::ssh_prompt_title("(me@box) Verification code: "), "(me@box) Verification code");
}
