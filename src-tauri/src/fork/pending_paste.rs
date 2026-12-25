//! In-memory one-slot buffer for a transcript that could not be pasted, plus
//! the target-window handling around it (fork addition).
//!
//! When dictation finishes but the transcript cannot be typed into the field
//! it was aimed at (the target window is gone or focus could not be returned,
//! or the paste itself was refused), the text is kept here instead of being
//! lost. A dedicated global shortcut (binding `paste_pending`, default
//! Ctrl+Insert) types it into whichever window has focus at that moment,
//! without touching the system clipboard. The buffer lives only in this
//! process's memory: nothing is written to disk, and it is gone when Handy
//! exits. It is cleared as soon as the text has been pasted successfully.

use crate::actions::ShortcutAction;
use crate::managers::audio::AudioRecordingManager;
use crate::settings::ShortcutBinding;
use std::sync::{Arc, Mutex, MutexGuard};
use tauri::{AppHandle, Manager};

static PENDING: Mutex<Option<String>> = Mutex::new(None);

fn slot() -> MutexGuard<'static, Option<String>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Stores `text` as the pending transcript, replacing any earlier one.
pub fn save(text: &str) {
    *slot() = Some(text.to_string());
    log::info!(
        "Pending paste: saved {} characters in memory; press the paste-pending shortcut to insert them",
        text.chars().count()
    );
}

/// The pending transcript, if there is one. Does not remove it.
pub fn peek() -> Option<String> {
    slot().as_ref().filter(|t| !t.trim().is_empty()).cloned()
}

/// Removes the pending transcript.
pub fn clear() {
    if slot().take().is_some() {
        log::info!("Pending paste: buffer cleared");
    }
}

/// Default shortcut binding for inserting the pending transcript.
pub fn binding() -> (String, ShortcutBinding) {
    (
        "paste_pending".to_string(),
        ShortcutBinding {
            id: "paste_pending".to_string(),
            name: "Paste pending".to_string(),
            description: "Inserts the last transcript that could not be pasted.".to_string(),
            default_binding: "ctrl+insert".to_string(),
            current_binding: "ctrl+insert".to_string(),
        },
    )
}

/// Action-map entry for the paste-pending shortcut.
pub fn action() -> Arc<dyn ShortcutAction> {
    Arc::new(PastePendingAction)
}

struct PastePendingAction;

impl ShortcutAction for PastePendingAction {
    fn start(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        let audio_manager = app.state::<Arc<AudioRecordingManager>>();
        if audio_manager.is_recording() {
            log::debug!(
                "PastePendingAction '{}': ignored while a recording is active",
                binding_id
            );
            return;
        }
        // Debug builds can seed the buffer for tests; release builds only use
        // the real in-memory buffer filled by a failed paste.
        #[cfg(debug_assertions)]
        let pending = peek().or_else(|| {
            std::env::var("HANDY_TEST_PENDING_TEXT")
                .ok()
                .filter(|t| !t.trim().is_empty())
        });
        #[cfg(not(debug_assertions))]
        let pending = peek();
        let Some(text) = pending else {
            log::info!("Pending paste: buffer is empty");
            return;
        };
        let app_handle = app.clone();
        let spawned = std::thread::Builder::new()
            .name("pending-paste".into())
            .spawn(move || {
                // The hotkey keys are still held when this runs; typing while
                // Ctrl/Alt are down makes the focused app treat the injected
                // characters as shortcuts (a terminal drops spaces and
                // punctuation), so wait until they are released first.
                wait_for_hotkey_release();
                match crate::utils::paste(text.clone(), app_handle.clone()) {
                    Ok(crate::utils::PasteOutcome::Pasted) => {
                        log::info!(
                            "Pending paste: inserted {} characters",
                            text.chars().count()
                        );
                        clear();
                    }
                    Ok(crate::utils::PasteOutcome::Blocked) => {
                        log::warn!(
                            "Pending paste: the focused window is elevated; text kept in the buffer"
                        );
                    }
                    Err(e) => {
                        log::warn!("Pending paste failed ({}); text kept in the buffer", e);
                    }
                }
            });
        if let Err(e) = spawned {
            log::error!("Failed to start the pending paste thread: {}", e);
        }
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {}
}

/// Waits until the paste-pending hotkey and its modifiers (Ctrl, Alt, Shift,
/// Win, Insert) are no longer held, plus a short settle delay so the focused
/// app has processed the releases before the characters arrive.
#[cfg(target_os = "windows")]
fn wait_for_hotkey_release() {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetAsyncKeyState(vk: i32) -> i16;
    }
    const KEYS: [i32; 11] = [
        0x11, 0xA2, 0xA3, // VK_CONTROL, L/R
        0x12, 0xA4, 0xA5, // VK_MENU (Alt), L/R
        0xA0, 0xA1, // VK_LSHIFT, VK_RSHIFT
        0x5B, 0x5C, // VK_LWIN, VK_RWIN
        0x2D, // VK_INSERT
    ];
    let down = |vk: i32| unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    while std::time::Instant::now() < deadline {
        if !KEYS.iter().any(|&vk| down(vk)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(8));
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
}

#[cfg(not(target_os = "windows"))]
fn wait_for_hotkey_release() {}

/// Records the window focused at the start of a dictation.
pub fn capture_target() {
    #[cfg(target_os = "windows")]
    target_window::capture();
}

/// Returns focus to the window captured at dictation start. Returns `true`
/// when the target is gone or focus could not be restored: the paste must be
/// skipped so the transcript never lands in an unknown window.
pub fn restore_target_before_paste() -> bool {
    #[cfg(target_os = "windows")]
    {
        match target_window::restore() {
            target_window::RestoreOutcome::Focused { switched } => {
                if switched {
                    std::thread::sleep(std::time::Duration::from_millis(60));
                }
                false
            }
            target_window::RestoreOutcome::NoTarget => false,
            target_window::RestoreOutcome::Failed => true,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Keeps dictation aimed at the window that had focus when it started: the
/// target is captured on the hotkey and focus is handed back to it just
/// before the transcript is typed, so a stray window (or our own overlay)
/// can't swallow the text.
#[cfg(target_os = "windows")]
mod target_window {
    use std::sync::atomic::{AtomicIsize, Ordering};

    static TARGET: AtomicIsize = AtomicIsize::new(0);

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> isize;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn IsWindow(hwnd: isize) -> i32;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
        fn AttachThreadInput(id_attach: u32, id_attach_to: u32, attach: i32) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }

    /// Result of handing focus back before pasting.
    pub(super) enum RestoreOutcome {
        /// Focus is on the captured target; `switched` is true when it had to
        /// be brought back from another window.
        Focused { switched: bool },
        /// No usable target was captured when dictation started.
        NoTarget,
        /// A target was captured but is gone or could not be focused again.
        Failed,
    }

    /// Records the current foreground window as the dictation target. Any
    /// previous target is cleared first, so a failed capture never leaves a
    /// stale window behind.
    pub(super) fn capture() {
        TARGET.store(0, Ordering::Release);
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd != 0 && unsafe { IsWindow(hwnd) } != 0 {
            TARGET.store(hwnd, Ordering::Release);
            log::debug!("Dictation target window: 0x{:x}", hwnd);
        } else {
            log::warn!("Dictation target window could not be captured");
        }
    }

    /// Brings the captured target back to the foreground.
    pub(super) fn restore() -> RestoreOutcome {
        let hwnd = TARGET.load(Ordering::Acquire);
        if hwnd == 0 {
            return RestoreOutcome::NoTarget;
        }
        if unsafe { IsWindow(hwnd) } == 0 {
            log::warn!("Dictation target window 0x{:x} no longer exists", hwnd);
            return RestoreOutcome::Failed;
        }
        if unsafe { GetForegroundWindow() } == hwnd {
            return RestoreOutcome::Focused { switched: false };
        }
        unsafe {
            // The foreground lock only lets the foreground thread (or one
            // sharing its input queue) hand focus over, so attach our thread
            // to the current foreground thread for the call.
            let mut fg_pid = 0u32;
            let mut target_pid = 0u32;
            let fg = GetForegroundWindow();
            let fg_thread = if fg != 0 {
                GetWindowThreadProcessId(fg, &mut fg_pid)
            } else {
                0
            };
            GetWindowThreadProcessId(hwnd, &mut target_pid);
            let cur = GetCurrentThreadId();
            let attached =
                fg_thread != 0 && fg_thread != cur && AttachThreadInput(cur, fg_thread, 1) != 0;
            SetForegroundWindow(hwnd);
            if attached {
                AttachThreadInput(cur, fg_thread, 0);
            }
            if GetForegroundWindow() == hwnd {
                log::info!("Returned focus to dictation target window 0x{:x}", hwnd);
                RestoreOutcome::Focused { switched: true }
            } else {
                log::warn!(
                    "Could not return focus to dictation target window 0x{:x} (foreground stays 0x{:x}); not pasting",
                    hwnd,
                    GetForegroundWindow()
                );
                RestoreOutcome::Failed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes tests that touch the process-global `PENDING` slot.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn roundtrip_save_peek_clear() {
        let _guard = serial();
        clear();
        assert!(peek().is_none());
        save("Привет, мир! 123 — ёлка. 😀");
        assert_eq!(peek().as_deref(), Some("Привет, мир! 123 — ёлка. 😀"));
        // peek is non-destructive
        assert_eq!(peek().as_deref(), Some("Привет, мир! 123 — ёлка. 😀"));
        // a newer transcript replaces the older one
        save("второй");
        assert_eq!(peek().as_deref(), Some("второй"));
        clear();
        assert!(peek().is_none());
    }

    #[test]
    fn blank_or_empty_saves_are_not_pending() {
        let _guard = serial();
        clear();
        save("");
        assert!(peek().is_none());
        save("  \n\t ");
        assert!(peek().is_none());
        clear();
    }

    #[test]
    fn binding_defaults_to_ctrl_insert() {
        let _guard = serial();
        let (id, binding) = binding();
        assert_eq!(id, "paste_pending");
        assert_eq!(binding.id, "paste_pending");
        assert_eq!(binding.default_binding, "ctrl+insert");
        assert_eq!(binding.current_binding, "ctrl+insert");
    }
}
