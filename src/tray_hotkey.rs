//! Windows tray and hotkey frontend. All Win32 objects live on the calling thread.
use std::{
    io,
    ptr::{null, null_mut},
    sync::mpsc::{Receiver, TryRecvError},
};

use crate::{
    dashboard::Dashboard,
    ui_ipc::Bridge,
    ui_model::{AppEvent, SettingsData},
};
use anyhow::{anyhow, Context, Result};
use global_hotkey::{hotkey::HotKey, GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tokio::sync::mpsc::UnboundedSender;
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0},
    System::Threading::{CreateEventW, OpenEventW, SetEvent},
    UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
        MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, WM_QUIT,
    },
};

#[derive(Debug, Clone)]
pub enum Action {
    Clip,
    VoiceClip(crate::config::VoiceOptions, std::time::Instant),
    TestVoiceClip,
    ScanVoiceDevices,
    TogglePause,
    PickFolder,
    ConnectDrive,
    SwitchGoogleAccount,
    DisconnectGoogle,
    PickGoogleFolder,
    CreateRustyClipFolder,
    CancelDriveSignIn,
    OpenClips,
    OpenLastLink,
    OpenConfig,
    Reload,
    Quit,
    HotkeyRejected(String),
    ShowStudio,
    ShowLegacy,
    ApplyStudio(SettingsData),
    ApplyHotkey(String),
}

#[derive(Debug)]
pub enum Update {
    Status(String),
    Destination(String),
    Paused(bool),
    Hotkey(String),
    Buffer {
        seconds: u32,
        target_seconds: u32,
        recording: bool,
    },
    Drive(String),
    CheckHotkey(
        String,
        std::sync::mpsc::Sender<std::result::Result<(), String>>,
    ),
    ShowLegacy,
    Exit,
}

const OPEN_EVENT: &str = "Local\\RimfallClip.OpenDashboard.v2";

fn event_name() -> Vec<u16> {
    crate::config::instance_name(OPEN_EVENT)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

struct OpenSignal(HANDLE);
impl Drop for OpenSignal {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}
impl OpenSignal {
    fn create() -> Result<Self> {
        let name = event_name();
        let event = unsafe { CreateEventW(null(), 0, 0, name.as_ptr()) };
        if event.is_null() {
            return Err(io::Error::last_os_error()).context("create dashboard activation event");
        }
        Ok(Self(event))
    }
}
/// Reopen an existing tray instance without stopping or resetting its recorder.
pub fn signal_dashboard() -> bool {
    let name = event_name();
    const EVENT_MODIFY_STATE: u32 = 0x0002;
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if event.is_null() {
        return false;
    }
    let guard = OpenSignal(event);
    unsafe { SetEvent(guard.0) != 0 }
}

fn clip_icon() -> Result<Icon> {
    let rgba = include_bytes!("../assets/tray.rgba").to_vec();
    Icon::from_rgba(rgba, 32, 32).map_err(|e| anyhow!("create tray icon: {e}"))
}

// Respect Windows' tooltip capacity and prevent multiline/menu-control injection.
fn label(value: &str, max_units: usize) -> String {
    let mut units = 0;
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take_while(|c| {
            units += c.len_utf16();
            units <= max_units
        })
        .collect()
}

fn menu_label(value: &str, max_units: usize) -> String {
    label(value, max_units).replace('&', "&&")
}

fn swap_hotkey(
    manager: &GlobalHotKeyManager,
    current: &mut Option<HotKey>,
    request: &str,
) -> Result<()> {
    let wanted = request
        .trim()
        .parse::<HotKey>()
        .map_err(|e| anyhow!("invalid clip hotkey: {e}"))?;
    if current.as_ref() == Some(&wanted) {
        return Ok(());
    }

    // Register the replacement before releasing the working shortcut.
    manager
        .register(wanted)
        .map_err(|e| anyhow!("could not register {wanted}: {e}"))?;
    if let Some(old) = *current {
        if let Err(e) = manager.unregister(old) {
            if let Err(rollback) = manager.unregister(wanted) {
                tracing::warn!(%rollback, "could not release replacement clip hotkey");
            }
            return Err(anyhow!("could not replace {old}: {e}"));
        }
    }
    *current = Some(wanted);
    Ok(())
}

fn hotkey_feedback(
    error: anyhow::Error,
    current: Option<HotKey>,
    action_tx: &UnboundedSender<Action>,
    tray: &TrayIcon,
    status: &MenuItem,
) {
    let message = if let Some(hotkey) = current {
        format!("Hotkey unchanged ({hotkey}): {error}")
    } else {
        format!("Manual clip available; {error}")
    };
    status.set_text(menu_label(&message, 100));
    set_tooltip(tray, &message);
    tracing::warn!(%error, "clip hotkey configuration rejected");
    let _ = action_tx.send(Action::HotkeyRejected(message));
}

fn set_tooltip(tray: &TrayIcon, status: &str) {
    if let Err(error) = tray.set_tooltip(Some(format!("RustyClip - {}", label(status, 110)))) {
        tracing::warn!(%error, "could not update tray tooltip");
    }
}

/// Run on the main OS thread, not in tokio. No I/O-heavy work runs in this loop.
/// Action::Quit lets the worker shut down and save any pending queue separately.
pub fn run(
    config_hotkey: &str,
    action_tx: UnboundedSender<Action>,
    updates: Receiver<Update>,
) -> Result<()> {
    run_with_studio(config_hotkey, action_tx, updates, None)
}
pub fn run_with_studio(
    config_hotkey: &str,
    action_tx: UnboundedSender<Action>,
    updates: Receiver<Update>,
    studio: Option<std::sync::Arc<Bridge>>,
) -> Result<()> {
    let signal = OpenSignal::create()?;
    // Dashboard failure must not stop hotkeys or an ongoing capture.
    let dashboard = Dashboard::new(action_tx.clone())
        .map_err(|e| {
            tracing::warn!(error=%e, "native dashboard could not create window");
            e
        })
        .ok();
    let menu = Menu::new();
    let show = MenuItem::new(
        "Open RustyClip",
        dashboard.is_some() || studio.is_some(),
        None,
    );
    let status = MenuItem::new("Starting clip buffer...", false, None);
    let destination = MenuItem::new("Drive destination: not selected", false, None);
    let pause = MenuItem::new("Pause Buffer", true, None);
    let clip = MenuItem::new("Save replay", true, None);
    let connect = MenuItem::new("Connect Google Drive", true, None);
    let pick = MenuItem::new("Select Drive Destination Folder", true, None);
    let clips = MenuItem::new("Open Clips Folder", true, None);
    let last = MenuItem::new("Open Last Drive Link", true, None);
    let open_config = MenuItem::new("Open Config", true, None);
    let reload = MenuItem::new("Reload Config", true, None);
    let legacy = MenuItem::new("Basic dashboard", studio.is_some(), None);
    let quit = MenuItem::new("Quit", true, None);
    menu.append_items(&[
        &show,
        &PredefinedMenuItem::separator(),
        &status,
        &destination,
        &PredefinedMenuItem::separator(),
        &clip,
        &pause,
        &clips,
        &PredefinedMenuItem::separator(),
        &connect,
        &pick,
        &last,
        &PredefinedMenuItem::separator(),
        &open_config,
        &reload,
        &legacy,
        &quit,
    ])
    .map_err(|e| anyhow!("create tray menu: {e}"))?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("RustyClip - Starting")
        .with_icon(clip_icon()?)
        .with_menu_on_left_click(false)
        .build()
        .map_err(|e| anyhow!("create Windows tray icon: {e}"))?;

    let manager = GlobalHotKeyManager::new().context("create Windows hotkey manager")?;
    let mut current = None;
    match swap_hotkey(&manager, &mut current, config_hotkey) {
        Ok(()) => {
            clip.set_text(format!(
                "Save replay ({})",
                menu_label(config_hotkey.trim(), 48)
            ));
            if let Some(d) = &dashboard {
                d.hotkey(config_hotkey.trim());
            }
        }
        Err(error) => hotkey_feedback(error, current, &action_tx, &tray, &status),
    }
    if let Some(d) = &dashboard {
        if current.is_none() {
            d.hotkey("Not registered");
        }
        if studio.is_none() {
            d.show();
        }
    }
    if let Some(b) = &studio {
        if let Ok(mut live) = b.live.lock() {
            live.hotkey = if current.is_some() {
                config_hotkey.trim().to_owned()
            } else {
                "Not registered".into()
            };
        }
    }
    let show_dashboard = || {
        if studio.is_some() {
            let _ = action_tx.send(Action::ShowStudio);
        } else if let Some(d) = &dashboard {
            d.show();
        }
    };
    let bindings = [
        (&clip, Action::Clip),
        (&pause, Action::TogglePause),
        (&connect, Action::ConnectDrive),
        (&pick, Action::PickFolder),
        (&clips, Action::OpenClips),
        (&last, Action::OpenLastLink),
        (&open_config, Action::OpenConfig),
        (&reload, Action::Reload),
        (&legacy, Action::ShowLegacy),
        (&quit, Action::Quit),
    ];

    let result = 'pump: loop {
        // The zero value is a valid MSG output buffer; PeekMessage initializes it
        // before any field is inspected. HWND null means all of this thread's windows.
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        for _ in 0..128 {
            if unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } == 0 {
                break;
            }
            if msg.message == WM_QUIT {
                let _ = action_tx.send(Action::Quit);
                break 'pump Ok(());
            }
            if dashboard.as_ref().is_some_and(|d| d.dialog_message(&msg)) {
                continue;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        for e in TrayIconEvent::receiver().try_iter().take(128) {
            if let TrayIconEvent::Click {
                id,
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = e
            {
                if &id == tray.id() {
                    show_dashboard();
                }
            }
        }
        for e in MenuEvent::receiver().try_iter().take(128) {
            if show.id() == e.id() {
                show_dashboard();
                continue;
            }
            if let Some((_, action)) = bindings.iter().find(|(item, _)| item.id() == e.id()) {
                if action_tx.send(action.clone()).is_err() {
                    break 'pump Err(anyhow!("clip worker stopped"));
                }
                if matches!(action, Action::Quit) {
                    break 'pump Ok(());
                }
            }
        }

        for e in GlobalHotKeyEvent::receiver().try_iter().take(128) {
            if e.state() == HotKeyState::Pressed
                && current.is_some_and(|hotkey| hotkey.id() == e.id())
                && action_tx.send(Action::Clip).is_err()
            {
                break 'pump Err(anyhow!("clip worker stopped"));
            }
        }

        for _ in 0..128 {
            match updates.try_recv() {
                Ok(Update::Status(message)) => {
                    if let Some(b) = &studio {
                        if let Ok(mut l) = b.live.lock() {
                            l.status = message.clone();
                        }
                        if !message.starts_with("Buffer starting")
                            && !message.starts_with("Ready to save")
                        {
                            b.event(&AppEvent::Toast(message.clone()));
                        }
                    }
                    if let Some(d) = &dashboard {
                        d.status(&message);
                    }
                    status.set_text(menu_label(&message, 105));
                    set_tooltip(&tray, &message);
                }
                Ok(Update::Destination(name)) => {
                    let display = if name.is_empty() {
                        "not selected"
                    } else {
                        &name
                    };
                    if let Some(d) = &dashboard {
                        d.destination(display);
                    }
                    destination.set_text(format!("Drive destination: {}", menu_label(display, 85)));
                }
                Ok(Update::Paused(paused)) => {
                    if let Some(b) = &studio {
                        if let Ok(mut l) = b.live.lock() {
                            l.paused = paused;
                        }
                    }
                    if let Some(d) = &dashboard {
                        d.paused(paused);
                    }
                    pause.set_text(if paused {
                        "Resume Buffer"
                    } else {
                        "Pause Buffer"
                    });
                }
                Ok(Update::Buffer {
                    seconds,
                    target_seconds,
                    recording,
                }) => {
                    if let Some(b) = &studio {
                        if let Ok(mut l) = b.live.lock() {
                            l.seconds = u32::from(seconds);
                            l.recording = recording;
                        }
                    }
                    if let Some(d) = &dashboard {
                        d.buffer(seconds, target_seconds, recording);
                    }
                }
                Ok(Update::Drive(mode)) => {
                    if let Some(d) = &dashboard {
                        d.drive(&mode);
                    }
                }
                Ok(Update::Exit) => break 'pump Ok(()),
                Ok(Update::ShowLegacy) => {
                    if let Some(d) = &dashboard {
                        d.show();
                    }
                }
                Ok(Update::CheckHotkey(request, ack)) => {
                    let previous = current;
                    let result =
                        swap_hotkey(&manager, &mut current, &request).map_err(|e| e.to_string());
                    let applied = result.is_ok();
                    // A confirmation timeout must not leave the tray bound to a
                    // shortcut the settings worker will never persist.
                    if ack.send(result).is_err() && applied {
                        if let Some(old) = previous {
                            if let Err(error) =
                                swap_hotkey(&manager, &mut current, &old.to_string())
                            {
                                hotkey_feedback(error, current, &action_tx, &tray, &status);
                            }
                        } else if let Some(new) = current {
                            if manager.unregister(new).is_ok() {
                                current = None;
                            }
                        }
                    }
                    if applied
                        && current
                            .is_some_and(|key| request.trim().parse::<HotKey>().ok() == Some(key))
                    {
                        clip.set_text(format!("Save replay ({})", menu_label(request.trim(), 48)));
                        if let Some(d) = &dashboard {
                            d.hotkey(request.trim());
                        }
                        if let Some(b) = &studio {
                            if let Ok(mut l) = b.live.lock() {
                                l.hotkey = request.trim().to_owned();
                            }
                        }
                    }
                }
                Ok(Update::Hotkey(request)) => {
                    match swap_hotkey(&manager, &mut current, &request) {
                        Ok(()) => {
                            clip.set_text(format!(
                                "Save replay ({})",
                                menu_label(request.trim(), 48)
                            ));
                            if let Some(d) = &dashboard {
                                d.hotkey(request.trim());
                            }
                            if let Some(b) = &studio {
                                if let Ok(mut l) = b.live.lock() {
                                    l.hotkey = request.trim().to_owned();
                                }
                            }
                        }
                        Err(error) => hotkey_feedback(error, current, &action_tx, &tray, &status),
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    break 'pump Err(anyhow!("clip worker stopped"));
                }
            }
        }

        // Native messages wake immediately; the timeout only services quiet worker status updates.
        // Zero handles and a null handle-array pointer are valid Win32 parameters.
        let rc = unsafe {
            MsgWaitForMultipleObjectsEx(1, &signal.0, 100, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if rc == WAIT_OBJECT_0 {
            show_dashboard();
        }

        if rc == WAIT_FAILED {
            break 'pump Err(io::Error::last_os_error())
                .context("Windows tray message wait failed");
        }
    };

    if let Some(hotkey) = current {
        if let Err(error) = manager.unregister(hotkey) {
            tracing::warn!(%error, "could not release the registered clip hotkey");
        }
    }
    result
}

pub fn preview_dashboard() -> Result<()> {
    let (tx, mut actions) = tokio::sync::mpsc::unbounded_channel();
    let d = Dashboard::new(tx)?;
    d.status("Preview only Ã¢â‚¬Â¢ No recording or uploads");
    d.buffer(30, 30, true);
    d.paused(false);
    d.drive("Local only");
    d.destination("Not selected");
    d.hotkey("Alt+F10");
    d.show();
    use std::time::{Duration, Instant};
    let expiry = Instant::now() + Duration::from_secs(240);
    while Instant::now() < expiry {
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_QUIT {
                return Ok(());
            }
            if !d.dialog_message(&msg) {
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        while let Ok(a) = actions.try_recv() {
            match a {
                Action::Clip => d.status("Preview: clip saved locally"),
                Action::TogglePause => {
                    d.paused(true);
                    d.buffer(0, 30, false);
                    d.status("Preview: replay buffer paused")
                }
                Action::Quit => return Ok(()),
                _ => d.status("Preview: no underlying changes made"),
            }
        }
        unsafe { MsgWaitForMultipleObjectsEx(0, null(), 50, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{label, menu_label};

    #[test]
    fn windows_labels_respect_utf16_length_and_escape_mnemonics() {
        assert_eq!(label("a\u{1f600}", 2), "a");
        assert_eq!(label("a\u{1f600}", 3), "a\u{1f600}");
        assert_eq!(menu_label("Hoops & Courts\n", 32), "Hoops && Courts ");
    }

    #[test]
    fn supported_example_shortcuts_parse_without_repeat() {
        for input in ["F8", "Alt+F10"] {
            let key = input.parse::<global_hotkey::hotkey::HotKey>().expect(input);
            assert!(!key.repeat);
        }
    }
}

#[cfg(test)]
mod native_smoke {
    use super::*;
    use std::{sync::mpsc, time::Duration};
    use windows_sys::Win32::{
        System::Threading::GetCurrentThreadId, UI::WindowsAndMessaging::PostThreadMessageW,
    };

    #[test]
    #[ignore = "requires an interactive Windows desktop; temporarily shows a tray icon, no recording"]
    fn creates_native_tray_and_registers_hotkey() -> Result<()> {
        let tid = unsafe { GetCurrentThreadId() };
        let (actions, mut events) = tokio::sync::mpsc::unbounded_channel();
        let (tx, rx) = mpsc::channel();
        let signal = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(650));
            let _ = tx.send(Update::Status(
                "Local tray smoke test; not recording".into(),
            ));
            let posted = unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
            // Closing the update channel also causes the tray loop to stop on error.
            // Keep the channel alive until WM_QUIT is seen.
            std::thread::sleep(Duration::from_millis(150));
            posted
        });
        let result = run("Ctrl+Alt+Shift+F11", actions, rx);
        let posted = signal
            .join()
            .map_err(|_| anyhow!("could not join tray test timer"))?;
        result?;
        anyhow::ensure!(posted != 0, "could not post a Win32 shutdown message");
        let mut quit = false;
        while let Ok(event) = events.try_recv() {
            match event {
                Action::HotkeyRejected(e) => return Err(anyhow!("smoke-test binding failed: {e}")),
                Action::Quit => quit = true,
                _ => {}
            }
        }
        anyhow::ensure!(quit, "the Win32 message loop did not dispatch quit");
        Ok(())
    }
}
