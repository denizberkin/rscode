//! Electron's globalShortcut on Windows: Chromium's GlobalAcceleratorListenerWin registers each accelerator with
//! RegisterHotKey on a hidden window of the main thread, which GPUI's message loop serves WM_HOTKEY to.

use std::collections::HashMap;

use futures::channel::mpsc::UnboundedSender;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, HWND_MESSAGE, RegisterClassW, SetWindowLongPtrW, WM_HOTKEY, WNDCLASSW};
use windows_sys::w;

use super::{Candidate, ShortcutRegistry};
use crate::keybindings;

/// The hot keys registered on a message-only window; a press sends its id to the receiver `HotKeys::new` was given.
/// Each workbench window has its own, the sender kept in the message window's user data.
pub struct HotKeys {
    pub(super) window: HWND,
    presses: *mut UnboundedSender<u32>,
    hot_keys: HashMap<String, u32>,
    next_id: u32,
}

impl HotKeys {
    /// Makes the message window on this thread, GPUI's main one, until the `HotKeys` drops.
    pub fn new(presses: UnboundedSender<u32>) -> HotKeys {
        let class = w!("RSCodeGlobalShortcuts");
        let presses = Box::into_raw(Box::new(presses));
        // SAFETY: registering the class again fails harmlessly with ERROR_CLASS_ALREADY_EXISTS; the window's user data
        // is the sender, freed in `drop` after the window is destroyed.
        let window = unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: instance, lpszClassName: class, ..std::mem::zeroed() });
            let window = CreateWindowExW(0, class, std::ptr::null(), 0, 0, 0, 0, 0, HWND_MESSAGE, std::ptr::null_mut(), instance, std::ptr::null());
            if !window.is_null() {
                SetWindowLongPtrW(window, GWLP_USERDATA, presses as isize);
            }
            window
        };
        HotKeys { window, presses, hot_keys: HashMap::new(), next_id: 1 }
    }

    pub fn accelerator(&self, id: u32) -> Option<&str> {
        self.hot_keys.iter().find(|(_, hot_key_id)| **hot_key_id == id).map(|(accelerator, _)| accelerator.as_str())
    }
}

impl ShortcutRegistry for HotKeys {
    fn register(&mut self, binding: &Candidate) -> bool {
        let chord = &binding.chord;
        let Some(virtual_key) = keybindings::windows_virtual_key(chord.key) else { return false };
        let modifiers = [(chord.ctrl, MOD_CONTROL), (chord.shift, MOD_SHIFT), (chord.alt, MOD_ALT), (chord.meta, MOD_WIN)];
        let modifiers = modifiers.iter().filter(|(pressed, _)| *pressed).fold(0, |all, (_, modifier)| all | modifier);
        let id = self.next_id;
        self.next_id += 1;
        // SAFETY: `window` is this thread's window made in `new`; the other arguments are values.
        if self.window.is_null() || unsafe { RegisterHotKey(self.window, id as i32, modifiers, u32::from(virtual_key)) } == 0 {
            return false;
        }
        self.hot_keys.insert(binding.accelerator.clone(), id);
        true
    }

    fn unregister(&mut self, accelerator: &str) {
        if let Some(id) = self.hot_keys.remove(accelerator) {
            // SAFETY: the id was registered on `window` and leaves the map here, so it is unregistered once.
            unsafe { UnregisterHotKey(self.window, id as i32) };
        }
    }
}

impl Drop for HotKeys {
    fn drop(&mut self) {
        // SAFETY: the ids were registered on `window`, which is destroyed before its sender is freed, once.
        unsafe {
            for id in self.hot_keys.values() {
                UnregisterHotKey(self.window, *id as i32);
            }
            if !self.window.is_null() {
                DestroyWindow(self.window);
            }
            drop(Box::from_raw(self.presses));
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_HOTKEY {
        // SAFETY: the user data is null or the sender of the `HotKeys` that owns the window and outlives it.
        let presses = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const UnboundedSender<u32>;
        if let Some(presses) = unsafe { presses.as_ref() } {
            let _ = presses.unbounded_send(wparam as u32);
            return 0;
        }
    }
    // SAFETY: the arguments Windows passed this window procedure.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}
