use crate::{
    catalog,
    config::{Config, Paths},
    queue,
    ui_model::{ClipRow, ClipStatus, PreviewState},
    uploader::DriveClient,
};
use anyhow::{bail, Context, Result};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;
use uuid::Uuid;

const MAX_VISIBLE: usize = 24;
const MAX_ACTIVE: usize = 2;
const RETRY_DELAY: Duration = Duration::from_secs(60);

/// Only a catalog row, never an arbitrary IPC path, can authorize thumbnail work.
/// A different remote link or local source stamp invalidates the displayed result.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Key {
    id: String,
    local: bool,
    link: Option<String>,
    bytes: u64,
    saved_at: i64,
}
impl Key {
    fn from_row(row: &ClipRow) -> Option<Self> {
        if row.cloud_staging
            || row.metadata_unverified
            || (!row.local && (row.status != ClipStatus::Uploaded || row.drive_link.is_none()))
        {
            return None;
        }
        Some(Self {
            id: row.id.clone(),
            local: row.local,
            link: row.drive_link.clone(),
            bytes: row.bytes,
            saved_at: row.saved_at,
        })
    }
}

enum Ready {
    Local(PathBuf),
    Cloud(PathBuf),
}

struct Running {
    key: Key,
    handle: JoinHandle<Result<Ready>>,
}

/// A dashboard-session-only scheduler. At most two visible requests are started,
/// with no background backlog. Cancellation drops network futures / FFmpeg
/// subprocess futures; the persistent cache contains images only.
#[derive(Default)]
pub(crate) struct PreviewJobs {
    visible: Vec<String>,
    running: HashMap<String, Running>,
    ready: HashMap<String, (Key, Ready)>,
    failed: HashMap<String, (Key, Instant)>,
    forced: HashSet<String>,
    session: Option<Uuid>,
    client: Option<DriveClient>,
}

impl PreviewJobs {
    pub(crate) fn set_visible(&mut self, ids: Vec<String>) -> bool {
        let mut seen = HashSet::new();
        let ids: Vec<_> = ids
            .into_iter()
            .filter(|id| !id.is_empty() && id.len() <= 235 && seen.insert(id.clone()))
            .take(MAX_VISIBLE)
            .collect();
        if self.visible == ids {
            return false;
        }
        self.visible = ids;
        let visible: HashSet<_> = self.visible.iter().cloned().collect();
        self.running.retain(|id, task| {
            let keep = visible.contains(id);
            if !keep {
                task.handle.abort();
            }
            keep
        });
        self.ready.retain(|id, _| visible.contains(id));
        self.failed.retain(|id, _| visible.contains(id));
        self.forced.retain(|id| visible.contains(id));
        true
    }

    pub(crate) fn retry(&mut self, id: &str) -> bool {
        if !self.visible.iter().any(|v| v == id) {
            return false;
        }
        if let Some(task) = self.running.remove(id) {
            task.handle.abort();
        }
        self.ready.remove(id);
        self.failed.remove(id);
        self.forced.insert(id.to_owned());
        true
    }

    pub(crate) fn reset_grant(&mut self, session: Option<Uuid>) {
        // Even a same-ID auth epoch change must clear the in-memory view.
        for (_, task) in self.running.drain() {
            task.handle.abort();
        }
        self.ready.clear();
        self.failed.clear();
        self.forced.clear();
        self.client = None;
        self.session = session;
    }

    pub(crate) fn set_session(&mut self, session: Option<Uuid>) -> bool {
        if self.session == session {
            return false;
        }
        self.reset_grant(session);
        true
    }

    #[cfg(test)]
    pub(crate) fn use_mock_client(&mut self, session: Uuid, client: DriveClient) {
        self.reset_grant(Some(session));
        self.client = Some(client);
    }

    pub(crate) fn close(&mut self) {
        self.reset_grant(None);
        self.visible.clear();
    }

    /// Returns (snapshot needs publishing, local catalog needs refresh).
    pub(crate) async fn tick(
        &mut self,
        paths: &Paths,
        cfg: &Config,
        rows: &[ClipRow],
    ) -> (bool, bool) {
        let visible: HashSet<_> = self.visible.iter().map(String::as_str).collect();
        let wanted: HashMap<_, _> = rows
            .iter()
            .filter(|r| visible.contains(r.id.as_str()))
            .filter_map(|row| Key::from_row(row).map(|key| (row.id.clone(), (key, row))))
            .collect();
        let mut dirty = false;
        let local_dirty = false;
        self.running.retain(|id, task| {
            let keep = wanted.get(id).is_some_and(|(key, _)| *key == task.key);
            if !keep {
                task.handle.abort();
                dirty = true;
            }
            keep
        });
        self.ready
            .retain(|id, (key, _)| wanted.get(id).is_some_and(|(wanted, _)| wanted == key));
        self.failed
            .retain(|id, (key, _)| wanted.get(id).is_some_and(|(wanted, _)| wanted == key));
        let finished: Vec<_> = self
            .running
            .iter()
            .filter_map(|(id, task)| task.handle.is_finished().then_some(id.clone()))
            .collect();
        for id in finished {
            if let Some(task) = self.running.remove(&id) {
                dirty = true;
                match task.handle.await {
                    Ok(Ok(ready)) => {
                        self.ready.insert(id, (task.key, ready));
                    }
                    _ => {
                        self.failed.insert(id, (task.key, Instant::now()));
                    }
                }
            }
        }
        for id in self.visible.clone() {
            if self.running.len() >= MAX_ACTIVE {
                break;
            }
            let Some((key, row)) = wanted.get(&id) else {
                continue;
            };
            if self.running.contains_key(&id) || self.ready.contains_key(&id) {
                continue;
            }
            let force = self.forced.contains(&id);
            if key.local && row.thumbnail.is_some() && !force {
                continue;
            }
            if self
                .failed
                .get(&id)
                .is_some_and(|(_, at)| at.elapsed() < RETRY_DELAY)
                && !force
            {
                continue;
            }
            if !key.local && self.session.is_none() {
                continue;
            }
            if !key.local && self.client.is_none() {
                let Some(session) = self.session else {
                    continue;
                };
                match queue::client(cfg, paths).and_then(|(_, d)| {
                    if d.session_id()? != Some(session) {
                        bail!("Drive authorization changed.");
                    }
                    d.bind_session(session)
                }) {
                    Ok(client) => {
                        self.client = Some(client);
                    }
                    Err(_) => {
                        self.failed.insert(id, (key.clone(), Instant::now()));
                        self.forced.remove(&key.id);
                        dirty = true;
                        continue;
                    }
                }
            }
            let task_key = key.clone();
            let task_paths = paths.clone();
            let task_cfg = cfg.clone();
            let session = self.session;
            let client = self.client.clone();
            let handle = tokio::spawn(async move {
                if task_key.local {
                    catalog::prepare_saved_thumbnail(&task_paths, &task_cfg, &task_key.id).await?;
                    let path = tokio::task::spawn_blocking(move || {
                        catalog::local_thumbnail(&task_paths, &task_cfg, &task_key.id)
                    })
                    .await?
                    .context("Local preview was not generated.")?;
                    return Ok(Ready::Local(path));
                }
                let session = session.context("Connect Google Drive to retrieve this preview.")?;
                let client = client.context("Connect Google Drive to retrieve this preview.")?;
                let p = task_paths.clone();
                let id = task_key.id.clone();
                let link = task_key.link.clone();
                let (meta, cached) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let meta = catalog::load_strict(&p, &id)?;
                    let remote = meta
                        .drive_file
                        .as_deref()
                        .context("Missing verified Drive file ID.")?;
                    let actual_link = meta
                        .link
                        .as_deref()
                        .context("Missing verified Drive link.")?;
                    if !meta.uploaded
                        || Some(actual_link) != link.as_deref()
                        || !queue::drive_link_matches(actual_link, remote)
                    {
                        bail!("The Drive preview no longer matches this clip.");
                    }
                    let cached = if force {
                        None
                    } else {
                        catalog::cloud_thumbnail(&p, &meta, session)
                    };
                    Ok((meta, cached))
                })
                .await??;
                if client.session_id()? != Some(session) {
                    bail!("Drive authorization changed.");
                }
                if let Some(path) = cached {
                    return Ok(Ready::Cloud(path));
                }
                let remote = meta
                    .drive_file
                    .as_deref()
                    .context("Missing verified Drive file ID.")?;
                let bytes = client
                    .fetch_video_thumbnail(remote)
                    .await?
                    .context("Google Drive has not provided a thumbnail yet.")?;
                if client.session_id()? != Some(session) {
                    bail!("Drive authorization changed.");
                }
                // Compare the durable receipt again after the network round trip.
                let freshest = catalog::load_strict(&task_paths, &task_key.id)?;
                if freshest.drive_file != meta.drive_file
                    || freshest.link != meta.link
                    || !freshest.uploaded
                {
                    bail!("The Drive preview no longer matches this clip.");
                }
                let path =
                    catalog::store_cloud_thumbnail(&task_paths, &freshest, session, bytes).await?;
                Ok(Ready::Cloud(path))
            });
            self.failed.remove(&id);
            self.forced.remove(&id);
            self.running.insert(
                id,
                Running {
                    key: key.clone(),
                    handle,
                },
            );
            dirty = true;
        }
        (dirty, local_dirty)
    }

    /// Never publish a legacy basename-only thumbnail for a cloud-only row.
    /// The current verified grant's image path is the only cloud preview.
    pub(crate) fn overlay(&self, rows: &mut [ClipRow]) {
        let visible: HashSet<_> = self.visible.iter().map(String::as_str).collect();
        for row in rows {
            row.preview_state = PreviewState::Missing;
            if !row.local {
                row.thumbnail = None;
                row.contact_sheet = None;
            }
            if !visible.contains(row.id.as_str()) {
                continue;
            }
            let Some(key) = Key::from_row(row) else {
                continue;
            };
            if !row.local && self.session.is_none() {
                row.preview_state = PreviewState::Failed;
                continue;
            }
            if let Some((current, Ready::Local(path))) = self.ready.get(&row.id) {
                if current == &key && row.local {
                    row.thumbnail = Some(path.clone());
                    continue;
                }
            }
            if let Some((current, Ready::Cloud(path))) = self.ready.get(&row.id) {
                if current == &key && self.session.is_some() {
                    row.thumbnail = Some(path.clone());
                    continue;
                }
            }
            if self.running.contains_key(&row.id) || self.forced.contains(&row.id) {
                row.thumbnail = None;
                row.preview_state = PreviewState::Loading;
            } else if self.failed.contains_key(&row.id) && row.thumbnail.is_none() {
                row.preview_state = PreviewState::Failed;
            } else if row.thumbnail.is_none() {
                row.preview_state = PreviewState::Loading;
            }
        }
    }
}

impl Drop for PreviewJobs {
    fn drop(&mut self) {
        for (_, task) in self.running.drain() {
            task.handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cloud() -> ClipRow {
        ClipRow {
            id: "example.mp4".into(),
            status: ClipStatus::Uploaded,
            drive_link: Some("https://drive.google.com/file/d/example/view".into()),
            thumbnail: Some("legacy.jpg".into()),
            contact_sheet: Some("legacy-strip.jpg".into()),
            ..ClipRow::default()
        }
    }
    #[test]
    fn cloud_visibility_and_grant_isolation() {
        let mut manager = PreviewJobs::default();
        let mut rows = vec![cloud()];
        manager.overlay(&mut rows);
        assert!(rows[0].thumbnail.is_none() && rows[0].contact_sheet.is_none());
        manager.set_visible(vec!["example.mp4".into()]);
        manager.overlay(&mut rows);
        assert_eq!(rows[0].preview_state, PreviewState::Failed);
        manager.set_session(Some(Uuid::new_v4()));
        let key = Key::from_row(&rows[0]).unwrap();
        manager
            .ready
            .insert(key.id.clone(), (key, Ready::Cloud("current.jpg".into())));
        manager.overlay(&mut rows);
        assert_eq!(rows[0].thumbnail, Some("current.jpg".into()));
        manager.set_session(Some(Uuid::new_v4()));
        manager.overlay(&mut rows);
        assert!(rows[0].thumbnail.is_none());
        assert_eq!(rows[0].preview_state, PreviewState::Loading);
    }
    #[test]
    fn visible_work_is_bounded_and_retry_refuses_offscreen_ids() {
        let mut manager = PreviewJobs::default();
        manager.set_visible((0..100).map(|n| format!("{n}.mp4")).collect());
        assert_eq!(manager.visible.len(), MAX_VISIBLE);
        assert!(!manager.retry("99.mp4"));
        assert!(manager.retry("0.mp4"));
        manager.set_visible(vec!["1.mp4".into()]);
        assert!(manager.forced.is_empty());
    }
    #[tokio::test]
    async fn leaving_visible_scope_cancels_inflight_task() {
        let mut manager = PreviewJobs::default();
        manager.set_visible(vec!["example.mp4".into()]);
        let key = Key::from_row(&cloud()).unwrap();
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _retained = sender;
            std::future::pending::<()>().await;
            Ok(Ready::Cloud(PathBuf::from("never.jpg")))
        });
        manager
            .running
            .insert(key.id.clone(), Running { key, handle });
        tokio::task::yield_now().await;
        assert!(manager.set_visible(vec![]));
        assert!(manager.running.is_empty());
        assert!(tokio::time::timeout(Duration::from_secs(2), receiver)
            .await
            .unwrap()
            .is_err());
    }

    #[tokio::test]
    #[ignore = "isolated scheduler performance fixture; no real media or Google access"]
    async fn benchmark_visible_scheduler_4000() {
        let temp = tempfile::tempdir().unwrap();
        let paths = Paths {
            config: temp.path().join("config.toml"),
            local: temp.path().into(),
        };
        let cfg = Config::default();
        let rows: Vec<_> = (0..4000)
            .map(|i| ClipRow {
                id: format!("fixture-{i}.mp4"),
                title: format!("Synthetic clip {i}"),
                status: ClipStatus::Uploaded,
                drive_link: Some(format!("https://drive.google.com/file/d/fixture-{i}/view")),
                ..ClipRow::default()
            })
            .collect();
        let mut manager = PreviewJobs::default();
        manager.set_visible(rows.iter().take(24).map(|r| r.id.clone()).collect());
        let mut elapsed = Vec::new();
        for _ in 0..21 {
            let mut work = rows.clone();
            let start = Instant::now();
            let _ = manager.tick(&paths, &cfg, &rows).await;
            manager.overlay(&mut work);
            elapsed.push(start.elapsed().as_secs_f64() * 1000.);
            assert_eq!(manager.running.len(), 0);
            assert_eq!(
                work.iter()
                    .filter(|r| r.preview_state == PreviewState::Failed)
                    .count(),
                24
            );
        }
        elapsed.sort_by(f64::total_cmp);
        println!("rows=4000 visible=24 network_requests=0 scheduler_overlay_median_ms={:.3} max_ms={:.3}",elapsed[10],elapsed[20]);
    }

    #[test]
    fn changed_receipt_does_not_inherit_ready_image() {
        let mut manager = PreviewJobs::default();
        manager.set_session(Some(Uuid::new_v4()));
        manager.set_visible(vec!["example.mp4".into()]);
        let mut row = cloud();
        let key = Key::from_row(&row).unwrap();
        manager
            .ready
            .insert(key.id.clone(), (key, Ready::Cloud("old.jpg".into())));
        row.drive_link = Some("https://drive.google.com/file/d/other/view".into());
        manager.overlay(std::slice::from_mut(&mut row));
        assert!(row.thumbnail.is_none());
    }
}
