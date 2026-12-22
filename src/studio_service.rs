use crate::{
    catalog, clipboard,
    config::{Config, Paths},
    drive_folders, queue,
    tray_hotkey::Action,
    ui_ipc::Bridge,
    ui_model::{AppEvent, FolderPage, FolderRow, Snapshot, UiCommand},
};
use anyhow::{anyhow, bail, Context, Result};
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch, Semaphore};

fn say(b: &Bridge, s: impl Into<String>) {
    b.event(&AppEvent::Toast(s.into()));
}
fn json_status(
    paths: &Paths,
    cfg: &Config,
    bridge: &Bridge,
    account: &str,
    profile_safe: bool,
    destination_ready: bool,
    mut clips: Vec<crate::ui_model::ClipRow>,
) -> Snapshot {
    let items = queue::rows(paths);
    let mut statuses = std::collections::BTreeMap::new();
    for (id, row) in &items {
        statuses.insert(id.clone(), row);
    }
    for c in &mut clips {
        if let Some(q) = statuses.get(&c.id) {
            c.status = q.status;
            c.progress = (q.bytes_total > 0).then(|| {
                ((q.bytes_done as f64 / q.bytes_total as f64) * 100.).clamp(0., 100.) as u8
            });
        }
    }
    let live = bridge.live.lock().ok();
    Snapshot {
        hotkey: live
            .as_ref()
            .map(|l| l.hotkey.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| cfg.hotkey.clone()),
        buffered_seconds: live.as_ref().map(|l| l.seconds).unwrap_or_default(),
        buffer_seconds: cfg.recorder.buffer_seconds,
        recording: live.as_ref().is_some_and(|l| l.recording),
        paused: live.as_ref().is_some_and(|l| l.paused),
        status: live
            .as_ref()
            .map(|l| l.status.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Recorder startingâ€¦".into()),
        drive_name: cfg.drive.label(),
        drive_connected: profile_safe && !account.trim().is_empty(),
        drive_profile_safe: profile_safe,
        drive_account: account.to_owned(),
        production_client_ready: crate::config::production_client_ready(),
        production_picker_ready: profile_safe && cfg.drive.credentials().is_ok(),
        drive_destination_ready: profile_safe && destination_ready,
        preferred_drive_folder: paths.preferred_drive_folder(),
        game_id: live
            .as_ref()
            .map(|l| l.game.id.clone())
            .unwrap_or_else(|| "desktop".into()),
        game_title: live
            .as_ref()
            .map(|l| l.game.title.clone())
            .unwrap_or_else(|| "Desktop".into()),
        game_artwork: live.as_ref().and_then(|l| l.game_artwork.clone()),
        game_icon: live.as_ref().and_then(|l| l.game_icon.clone()),
        system_audio_level: live.as_ref().and_then(|l| l.system_audio_level),
        mic_audio_level: live.as_ref().and_then(|l| l.mic_audio_level),
        audio_outputs: live
            .as_ref()
            .map(|l| l.audio_outputs.clone())
            .unwrap_or_default(),
        drive_client_ready: profile_safe && cfg.drive.credentials().is_ok(),
        drive_auth_busy: live.as_ref().is_some_and(|l| l.auth_busy),
        drive_auth_can_cancel: live.as_ref().is_some_and(|l| l.auth_can_cancel),
        drive_auth_message: live
            .as_ref()
            .map(|l| l.auth_message.clone())
            .unwrap_or_default(),
        clips,
        uploads: items.into_iter().map(|(_, r)| r).collect(),
        settings: cfg.ui_settings(),
    }
}
fn local_open(paths: &Paths, cfg: &Config, id: &str) -> Result<()> {
    open::that_detached(catalog::local_file(paths, cfg, id)?)
        .context("Windows could not open this MP4")
}
fn cloud_open(paths: &Paths, id: &str) -> Result<()> {
    let m = catalog::load(paths, id);
    let rid = m.drive_file.context("This clip hasn't been uploaded.")?;
    if rid.is_empty()
        || !rid
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        bail!("Invalid Drive item ID")
    }
    open::that_detached(format!("https://drive.google.com/file/d/{rid}/view"))
        .context("Could not open Drive")
}
fn local_copy(b: &Bridge, paths: &Paths, id: &str) -> Result<()> {
    let link = catalog::load(paths, id)
        .link
        .context("No public share link for this clip.")?;
    if !queue::drive_view_link(&link) {
        bail!("Invalid Drive link")
    }
    clipboard::copy_text(&link)?;
    say(b, "Drive link copied.");
    Ok(())
}
async fn folders(
    paths: Paths,
    cfg: Config,
    parent: String,
    query: String,
    page_token: Option<String>,
    create: Option<String>,
    b: Arc<Bridge>,
) {
    let append = page_token.is_some();
    let page = async {
        let (_, client) = queue::client(&cfg, &paths)?;
        if !client.saved_credentials_present() {
            bail!("Connect Google Drive first.")
        }
        if let Some(name) = create.as_deref() {
            drive_folders::create_subfolder(&client, &parent, name).await?;
            say(&b, "Drive folder created.");
        }
        drive_folders::list_folder_page(&client, &parent, &query, page_token.as_deref()).await
    }
    .await;
    let result = match page {
        Ok(a) => FolderPage {
            parent,
            query,
            folders: a
                .folders
                .into_iter()
                .map(|f| FolderRow {
                    id: f.id,
                    name: f.name,
                })
                .collect(),
            next_page_token: a.next_page_token,
            error: None,
            append,
        },
        Err(e) => FolderPage {
            parent,
            query,
            folders: Vec::new(),
            next_page_token: None,
            error: Some(clean_error(e)),
            append,
        },
    };
    b.event(&AppEvent::Folders(result));
}
fn clean_error(e: anyhow::Error) -> String {
    let s = e.to_string();
    if s.contains("https://") || s.contains("http://") {
        "Drive request failed; check the account and destination permissions.".into()
    } else {
        s.chars().take(180).collect()
    }
}
async fn select_folder(
    paths: Paths,
    cfg: Config,
    input: String,
    tx: mpsc::UnboundedSender<Action>,
    b: Arc<Bridge>,
) {
    let result = async {
        let requested = drive_folders::parse_folder_id(&input)?;
        let (keys, client) = queue::client(&cfg, &paths)?;
        let session = client.session_id()?.context("Connect Drive first.")?;
        let metadata = drive_folders::folder_metadata(&client, &requested).await?;
        if b.live.lock().is_ok_and(|l| l.auth_busy)
            || paths.load()?.drive.credentials()?.profile != keys.profile
            || client.session_id()? != Some(session)
        {
            bail!("Google Drive authorization changed. Select the destination again.");
        }
        paths.save_destination(&metadata.id, &metadata.name, session)?;
        let _ = tx.send(Action::Reload);
        say(&b, "Drive destination updated.");
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(e) = result {
        say(&b, clean_error(e))
    }
}

pub async fn work(
    paths: Paths,
    cfg: watch::Receiver<Config>,
    mut stop: watch::Receiver<bool>,
    tx: mpsc::UnboundedSender<Action>,
    bridge: Arc<Bridge>,
) {
    let mut last_scan = Instant::now() - Duration::from_secs(5);
    let mut last_publish = Instant::now() - Duration::from_secs(5);
    let mut was_active = false;
    let mut clips = Vec::new();
    let mut pending = HashSet::new();
    let mut account = String::new();
    let mut cloud_profile_safe = false;
    let mut profile_check = Instant::now() - Duration::from_secs(5);
    let mut account_profile = None;
    let mut token_cache = None;
    let mut account_task = None;
    let media = Arc::new(Semaphore::new(1));
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<(String, bool)>();
    let drive_ops = Arc::new(Semaphore::new(3));
    let artwork_ops = Arc::new(Semaphore::new(1));
    loop {
        if *stop.borrow() {
            break;
        }
        let active = bridge.active();
        if active {
            let current = cfg.borrow().clone();
            let auth_epoch = bridge.live.lock().map(|l| l.auth_epoch).unwrap_or_default();
            if !was_active || profile_check.elapsed() >= Duration::from_secs(4) {
                cloud_profile_safe = crate::ui_ipc::require_private_cloud_profile(&paths).is_ok();
                profile_check = Instant::now();
                if !cloud_profile_safe {
                    token_cache = None;
                }
            }
            let auth = cloud_profile_safe
                .then(|| current.drive.credentials().ok())
                .flatten()
                .and_then(|c| {
                    let path = paths.auth(&c);
                    let changed = path.metadata().ok()?.modified().ok()?;
                    let key = (c.profile.clone(), changed);
                    if token_cache.as_ref().is_none_or(|(old, _)| old != &key) {
                        let session = queue::client(&current, &paths)
                            .ok()
                            .and_then(|(_, d)| d.session_id().ok().flatten());
                        token_cache = Some((key, session));
                    }
                    // A refresh rewrites the token file, but preserves the authorization grant.
                    // Do not start a new account request merely because its timestamp changed.
                    token_cache
                        .as_ref()
                        .map(|(_, session)| (c.profile, *session, auth_epoch))
                });
            if !was_active || auth != account_profile {
                account.clear();
                if let Some(task) = account_task.take() {
                    let task: tokio::task::JoinHandle<String> = task;
                    task.abort();
                }
                if auth.is_some() {
                    let opts = current.clone();
                    let paths = paths.clone();
                    account_task = Some(tokio::spawn(async move {
                        match queue::client(&opts, &paths) {
                            Ok((_, d)) => d.account_label().await.unwrap_or_default(),
                            Err(_) => String::new(),
                        }
                    }));
                }
                account_profile = auth;
            }
            if account_task.as_ref().is_some_and(|h| h.is_finished()) {
                if let Some(h) = account_task.take() {
                    account = h.await.unwrap_or_default();
                }
            }
            let mut dirty = !was_active;
            while let Ok((id, sheet)) = done_rx.try_recv() {
                pending.remove(&(id, sheet));
                dirty = true;
            }
            for cmd in bridge.commands() {
                let result = match cmd {
                    UiCommand::Clip => tx
                        .send(Action::Clip)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::TogglePause => tx
                        .send(Action::TogglePause)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::OpenClips => tx
                        .send(Action::OpenClips)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::OpenConfig => tx
                        .send(Action::OpenConfig)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::ShowLegacy => tx
                        .send(Action::ShowLegacy)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::OpenLogs => {
                        open::that_detached(paths.local.join("rimfall-clip.log"))
                            .context("Could not open the log")
                    }
                    UiCommand::Quit => tx
                        .send(Action::Quit)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    action @ (UiCommand::ChooseGameArtwork { .. }
                    | UiCommand::ClearGameArtwork { .. }) => {
                        let (game_id, choose) = match action {
                            UiCommand::ChooseGameArtwork { game_id } => (game_id, true),
                            UiCommand::ClearGameArtwork { game_id } => (game_id, false),
                            _ => unreachable!(),
                        };
                        // The menu identified a currently detected game. Do not let a stale
                        // menu or arbitrary IPC payload write artwork for any other ID.
                        if crate::game_artwork::manual_override_path(&game_id).is_none()
                            || !bridge.live.lock().is_ok_and(|live| live.game.id == game_id)
                        {
                            Err(anyhow!(
                                "The detected game changed. Open the artwork menu again."
                            ))
                        } else if let Ok(permit) = artwork_ops.clone().try_acquire_owned() {
                            let path = paths.local.clone();
                            let b = bridge.clone();
                            // Native file picker, validation, disk reads, image decode and the
                            // atomic selection write all remain off the capture and UI threads.
                            tokio::task::spawn_blocking(move || {
                                let _permit = permit;
                                let result = if choose {
                                    let Some(selected) = pick_artwork_file() else {
                                        say(&b, "Artwork selection cancelled. Nothing changed.");
                                        return;
                                    };
                                    crate::game_artwork::choose_manual_artwork(
                                        &path, &game_id, &selected,
                                    )
                                    .map(|_| {
                                        "Custom artwork selected. The banner will refresh shortly."
                                    })
                                } else {
                                    crate::game_artwork::clear_manual_artwork(&path, &game_id)
                                        .map(|_| "Using default artwork. Previous local artwork files were kept.")
                                };
                                match result {
                                    Ok(message) => say(&b, message),
                                    Err(error) => say(&b, clean_error(error)),
                                }
                            });
                            Ok(())
                        } else {
                            Err(anyhow!("An artwork selection is already open."))
                        }
                    }
                    UiCommand::ImportOAuth => {
                        let p = paths.clone();
                        let b = bridge.clone();
                        let t = tx.clone();
                        if let Err(error) = crate::config::developer_oauth_import_allowed() {
                            Err(error)
                        } else if !bridge.begin_auth(
                            false,
                            "Select the Desktop OAuth JSON downloaded from Google.",
                        ) {
                            Err(anyhow!("Drive setup is already open."))
                        } else if let Ok(permit) = drive_ops.clone().try_acquire_owned() {
                            tokio::task::spawn_blocking(move || {
                                let _g = permit;
                                if let Some(selected) = pick_oauth_file() {
                                    match p.import_oauth_desktop(&selected) {
                                        Ok(()) => {
                                            b.finish_auth(
                                                "Client imported. Starting Google sign-in in your default browser.",
                                            );
                                            let _ = t.send(Action::Reload);
                                            let _ = t.send(Action::ConnectDrive);
                                        }
                                        Err(e) => b.finish_auth(&clean_error(e)),
                                    }
                                } else {
                                    b.finish_auth("File selection cancelled. Your existing connection has not changed.");
                                }
                            });
                            Ok(())
                        } else {
                            bridge.finish_auth("Drive is busy; try again shortly.");
                            Err(anyhow!("Drive is busy; try again shortly."))
                        }
                    }
                    UiCommand::OpenDriveSetup => {
                        open::that_detached("https://console.cloud.google.com/auth/clients")
                            .context("Could not open Google Cloud setup")
                    }
                    UiCommand::CancelDriveSignIn => tx
                        .send(Action::CancelDriveSignIn)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::ConnectDrive => tx
                        .send(Action::ConnectDrive)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::SwitchGoogleAccount => tx
                        .send(Action::SwitchGoogleAccount)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::DisconnectGoogle => tx
                        .send(Action::DisconnectGoogle)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::PickGoogleFolder => tx
                        .send(Action::PickGoogleFolder)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::CreateRustyClipFolder => tx
                        .send(Action::CreateRustyClipFolder)
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::PlayClip(id) => local_open(&paths, &current, &id),
                    UiCommand::OpenClipDrive(id) => cloud_open(&paths, &id),
                    UiCommand::CopyClipLink(id) => local_copy(&bridge, &paths, &id),
                    UiCommand::RenameClip { id, title } => {
                        catalog::rename(&paths, &current, &id, &title).map(|_| {
                            dirty = true;
                            say(&bridge, "Clip renamed.");
                        })
                    }
                    UiCommand::DeleteClip(id) => {
                        if queue::pending_for(&paths, &id) {
                            Err(anyhow!(
                                "Wait for the pending upload before removing the local clip."
                            ))
                        } else {
                            catalog::recycle(&paths, &current, &id).map(|_| {
                                dirty = true;
                                say(&bridge, "Moved the local MP4 to the Recycle Bin.");
                            })
                        }
                    }
                    UiCommand::QueueClip(_) | UiCommand::RetryUpload(_)
                        if bridge.live.lock().is_ok_and(|l| l.auth_busy) =>
                    {
                        Err(anyhow!("Wait for Drive setup to finish."))
                    }
                    UiCommand::QueueClip(id) => catalog::local_file(&paths, &current, &id)
                        .and_then(|p| queue::enqueue_manual(&paths, &current, p))
                        .map(|new| {
                            dirty = true;
                            say(
                                &bridge,
                                if new {
                                    "Clip queued for Drive."
                                } else {
                                    "This clip is already queued or uploaded."
                                },
                            );
                        }),
                    UiCommand::RetryUpload(id) => queue::retry(&paths, &id).map(|_| {
                        dirty = true;
                        say(&bridge, "Upload queued for retry.");
                    }),
                    UiCommand::ClearCompleted => queue::clear_completed(&paths).map(|_| {
                        dirty = true;
                        say(
                            &bridge,
                            "Completed jobs cleared. Clips and Drive links were kept.",
                        );
                    }),
                    request @ (UiCommand::PrepareThumbnail(_) | UiCommand::PreparePreview(_)) => {
                        let sheet = matches!(&request, UiCommand::PreparePreview(_));
                        let (UiCommand::PrepareThumbnail(id) | UiCommand::PreparePreview(id)) =
                            request
                        else {
                            continue;
                        };
                        if pending.len() < 20 && pending.insert((id.clone(), sheet)) {
                            let media = media.clone();
                            let done = done_tx.clone();
                            let p = paths.clone();
                            let c = current.clone();
                            tokio::spawn(async move {
                                if let Ok(_guard) = media.acquire_owned().await {
                                    let _ = catalog::prepare(p, c, id.clone(), sheet).await;
                                }
                                let _ = done.send((id, sheet));
                            });
                        }
                        Ok(())
                    }
                    UiCommand::SaveSettings(next) => tx
                        .send(Action::ApplyStudio(next))
                        .map_err(|_| anyhow!("Recorder is closing.")),
                    UiCommand::ScanDevices => {
                        let b = bridge.clone();
                        let exe = current.recorder.ffmpeg_path.clone();
                        tokio::task::spawn_blocking(move || {
                            let dev = crate::buffer::list_audio_devices(&exe).unwrap_or_default();
                            b.event(&AppEvent::Devices(dev));
                        });
                        Ok(())
                    }
                    UiCommand::ListFolders {
                        parent,
                        query,
                        page_token,
                    } => {
                        let p = paths.clone();
                        let c = current.clone();
                        let b = bridge.clone();
                        match drive_ops.clone().try_acquire_owned() {
                            Ok(permit) => {
                                tokio::spawn(async move {
                                    let _g = permit;
                                    folders(p, c, parent, query, page_token, None, b).await;
                                });
                                Ok(())
                            }
                            Err(_) => {
                                bridge.event(&AppEvent::Folders(FolderPage {
                                    parent,
                                    query,
                                    append: page_token.is_some(),
                                    error: Some("Drive is busy; try again shortly.".into()),
                                    ..FolderPage::default()
                                }));
                                Ok(())
                            }
                        }
                    }
                    UiCommand::CreateFolder { parent, name } => {
                        let p = paths.clone();
                        let c = current.clone();
                        let b = bridge.clone();
                        match drive_ops.clone().try_acquire_owned() {
                            Ok(permit) => {
                                tokio::spawn(async move {
                                    let _g = permit;
                                    folders(p, c, parent, String::new(), None, Some(name), b).await;
                                });
                                Ok(())
                            }
                            Err(_) => {
                                bridge.event(&AppEvent::Folders(FolderPage {
                                    parent,
                                    error: Some("Drive is busy; try again shortly.".into()),
                                    ..FolderPage::default()
                                }));
                                Ok(())
                            }
                        }
                    }
                    UiCommand::SetFolder(input) => {
                        let p = paths.clone();
                        let c = current.clone();
                        let b = bridge.clone();
                        let t = tx.clone();
                        if let Ok(permit) = drive_ops.clone().try_acquire_owned() {
                            tokio::spawn(async move {
                                let _g = permit;
                                select_folder(p, c, input, t, b).await;
                            });
                            Ok(())
                        } else {
                            Err(anyhow!("Drive is busy; try again shortly."))
                        }
                    }
                };
                if let Err(e) = result {
                    say(&bridge, clean_error(e));
                }
            }
            if dirty || last_scan.elapsed() >= Duration::from_secs(4) {
                let p = paths.clone();
                let c = current.clone();
                if let Ok(rows) = tokio::task::spawn_blocking(move || catalog::index(&p, &c)).await
                {
                    clips = rows;
                }
                last_scan = Instant::now();
            }
            if dirty || last_publish.elapsed() >= Duration::from_millis(330) {
                bridge.snapshot(&json_status(
                    &paths,
                    &current,
                    &bridge,
                    &account,
                    cloud_profile_safe,
                    account_profile
                        .as_ref()
                        .and_then(|(_, session, _)| *session)
                        .and_then(|session| current.drive.destination_for_session(session).ok())
                        .is_some(),
                    clips.clone(),
                ));
                last_publish = Instant::now();
            }
        } else if was_active {
            clips.clear();
        }
        was_active = active;
        let wait = if active {
            Duration::from_millis(140)
        } else {
            Duration::from_millis(750)
        };
        tokio::select! {_=tokio::time::sleep(wait)=>{},r=stop.changed()=>{if r.is_err()||*stop.borrow(){break}}}
    }
}

fn pick_artwork_file() -> Option<std::path::PathBuf> {
    pick_local_file(
        "Picture artwork (PNG, JPEG)\0*.png;*.jpg;*.jpeg\0\0",
        "Choose a PNG or JPEG game banner\0",
        "Pictures",
    )
}

fn pick_oauth_file() -> Option<std::path::PathBuf> {
    pick_local_file(
        "Google Desktop OAuth client\0*.json\0\0",
        "Select your Google Desktop OAuth client JSON\0",
        "Downloads",
    )
}

fn pick_local_file(filter: &str, title: &str, initial_dir: &str) -> Option<std::path::PathBuf> {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
    };
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        OPENFILENAMEW,
    };
    let filter: Vec<u16> = filter.encode_utf16().collect();
    let title: Vec<u16> = title.encode_utf16().collect();
    let initial: Option<Vec<u16>> = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .map(|p| p.join(initial_dir))
        .filter(|p| p.is_dir())
        .map(|p| {
            p.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        });
    let mut path = vec![0u16; 32768];
    let mut data: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    data.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    data.lpstrFilter = filter.as_ptr();
    data.lpstrFile = path.as_mut_ptr();
    data.nMaxFile = path.len() as u32;
    data.lpstrTitle = title.as_ptr();
    if let Some(ref initial) = initial {
        data.lpstrInitialDir = initial.as_ptr();
    }
    data.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    if unsafe { GetOpenFileNameW(&mut data) } == 0 {
        return None;
    }
    let end = path.iter().position(|v| *v == 0)?;
    Some(std::path::PathBuf::from(OsString::from_wide(&path[..end])))
}
