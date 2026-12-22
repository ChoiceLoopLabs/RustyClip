//! Manual, read-only updater; never downloads or executes release assets.
use semver::Version;
use serde::Deserialize;
use std::{
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};

const MAX_RESPONSE: usize = 1024 * 1024;
const REPO: &str = "ChoiceLoopLabs/RustyClip";
const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, PartialEq, Eq)]
enum Status {
    Latest(String),
    AheadOfStable(String),
    Available { version: String, url: String },
    NotReleased,
}
#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    draft: bool,
    prerelease: bool,
}
fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    };
    matches!((parts.next(), parts.next(), parts.next()), (Some(a), Some(b), None) if valid(a) && valid(b))
}
fn interpret(repo: &str, current: &str, release: Release) -> Result<Status, &'static str> {
    if !valid_repo(repo) || release.draft || release.prerelease {
        return Err("GitHub did not return a stable release.");
    }
    let tag = release.tag_name.as_str();
    // Only canonical stable semver tags; no tag escapes or ambiguous URLs.
    let latest = Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .map_err(|_| "GitHub returned an invalid release version.")?;
    if !latest.pre.is_empty() || !latest.build.is_empty() {
        return Err("GitHub did not return a stable version tag.");
    }
    let expected = format!("https://github.com/{repo}/releases/tag/{tag}");
    if release.html_url != expected {
        return Err("GitHub returned an unexpected release link.");
    }
    let current = Version::parse(current).map_err(|_| "Installed version could not be read.")?;
    let version = latest.to_string();
    Ok(if latest > current {
        Status::Available {
            version,
            url: expected,
        }
    } else if latest < current {
        Status::AheadOfStable(version)
    } else {
        Status::Latest(version)
    })
}
async fn request(repo: &str) -> Result<Status, &'static str> {
    if !valid_repo(repo) {
        return Err("Update repository is not configured in this build.");
    }
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("RustyClip/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| "Could not initialize update check.")?;
    request_with_client(repo, client).await
}
async fn request_with_client(repo: &str, client: reqwest::Client) -> Result<Status, &'static str> {
    if !valid_repo(repo) {
        return Err("Update repository is not configured in this build.");
    }
    let mut response = client
        .get(format!(
            "https://api.github.com/repos/{repo}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|_| "Could not reach GitHub. Check your internet connection and retry.")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Status::NotReleased);
    }
    if !response.status().is_success() {
        return Err("GitHub could not complete the update check. Try again later.");
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE as u64)
    {
        return Err("GitHub response exceeded the size limit.");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "GitHub response was interrupted. Try again.")?
    {
        if chunk.len() > MAX_RESPONSE - body.len() {
            return Err("GitHub response exceeded the size limit.");
        }
        body.extend_from_slice(&chunk);
    }
    let release =
        serde_json::from_slice(&body).map_err(|_| "GitHub returned invalid release data.")?;
    interpret(repo, CURRENT, release)
}

#[derive(Default)]
pub struct UpdateView {
    pending: Option<Receiver<Result<Status, &'static str>>>,
    result: Option<Result<Status, &'static str>>,
}
impl UpdateView {
    fn start(&mut self, ctx: eframe::egui::Context) {
        if self.pending.is_some() {
            return;
        }
        let repo = REPO;
        if !valid_repo(repo) {
            self.result = Some(Err("Update repository is not configured in this build."));
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.result = None;
        match std::thread::Builder::new()
            .name("release-check".into())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| "Could not start update check.")
                    .and_then(|rt| rt.block_on(request(repo)));
                let _ = tx.send(result);
                ctx.request_repaint();
            }) {
            Ok(_) => self.pending = Some(rx),
            Err(_) => self.result = Some(Err("Could not start update check.")),
        }
    }
    pub fn show(&mut self, ui: &mut eframe::egui::Ui) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.result = Some(result);
                    self.pending = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.result = Some(Err("Update check stopped. Try again."));
                    self.pending = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        ui.label(format!("Installed version: {CURRENT}"));
        ui.label("Checks the public GitHub release only when requested. No automatic downloads or installation.");
        if ui
            .add_enabled(
                self.pending.is_none(),
                eframe::egui::Button::new("Check for updates"),
            )
            .clicked()
        {
            self.start(ui.ctx().clone());
        }
        if self.pending.is_some() {
            ui.spinner();
            ui.label("Checking GitHub...");
        }
        match &self.result {
            Some(Ok(Status::Latest(v))) => {
                ui.label(format!("You are up to date (latest stable release: {v})."));
            }
            Some(Ok(Status::AheadOfStable(v))) => {
                ui.label(format!("This build is newer than the latest stable release ({v}). Pre-releases are not checked."));
            }
            Some(Ok(Status::Available { version, url })) => {
                ui.label(format!("Update available: {version}"));
                if ui.button("Open GitHub release").clicked() {
                    ui.ctx().open_url(eframe::egui::OpenUrl::new_tab(url));
                }
            }
            Some(Ok(Status::NotReleased)) => {
                ui.label("No public stable release found.");
            }
            Some(Err(msg)) => {
                ui.label(*msg);
            }
            None => {}
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn release(tag: &str) -> Release {
        Release {
            tag_name: tag.into(),
            html_url: format!("https://github.com/rusty/clip/releases/tag/{tag}"),
            draft: false,
            prerelease: false,
        }
    }
    #[test]
    fn semantic_versions() {
        assert!(matches!(
            interpret("rusty/clip", "0.9.9", release("v0.10.0")),
            Ok(Status::Available { .. })
        ));
        assert!(matches!(
            interpret("rusty/clip", "0.10.0", release("0.10.0")),
            Ok(Status::Latest(_))
        ));
        assert!(matches!(
            interpret("rusty/clip", "1.0.0", release("v0.10.0")),
            Ok(Status::AheadOfStable(_))
        ));
        for tag in [
            "v0.10",
            "v0.010.0",
            "v1.0.0-alpha",
            "v1.0.0+build",
            "v1.0.0/../test",
        ] {
            assert!(
                interpret("rusty/clip", "0.9.0", release(tag)).is_err(),
                "{tag}"
            );
        }
    }
    #[test]
    fn reject_untrusted_release() {
        for url in [
            "https://evil.example/",
            "https://github.com.evil.example/rusty/clip",
            "https://github.com/rusty/other/releases/tag/v1.0.0",
            "https://github.com@evil.example/",
            "http://github.com/rusty/clip/releases/tag/v1.0.0",
            "https://github.com/rusty/clip/releases/tag/v1.0.0?x=y",
        ] {
            let mut r = release("v1.0.0");
            r.html_url = url.into();
            assert!(interpret("rusty/clip", "0.9.0", r).is_err());
        }
        let mut r = release("v1.0.0");
        r.draft = true;
        assert!(interpret("rusty/clip", "0.9.0", r).is_err());
        let mut r = release("v1.0.0");
        r.prerelease = true;
        assert!(interpret("rusty/clip", "0.9.0", r).is_err());
        for repo in [
            "",
            "../clip",
            "https://github.com/rusty/clip",
            "rusty/clip/other",
            "rusty/clip?x=1",
        ] {
            assert!(!valid_repo(repo));
        }
    }
    #[test]
    fn worker_disconnect_is_recoverable() {
        let mut view = UpdateView::default();
        let (tx, rx) = mpsc::channel();
        view.pending = Some(rx);
        drop(tx);
        let ctx = eframe::egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            eframe::egui::CentralPanel::default().show(ctx, |ui| view.show(ui));
        });
        assert!(view.pending.is_none());
        assert!(view.result.unwrap().is_err());
    }
    #[tokio::test]
    async fn network_failure_is_reported() {
        let client = reqwest::Client::builder()
            .no_proxy()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(2))
            .resolve("api.github.com", "127.0.0.1:0".parse().unwrap())
            .build()
            .unwrap();
        assert_eq!(
            request_with_client("rusty/clip", client).await,
            Err("Could not reach GitHub. Check your internet connection and retry.")
        );
    }
    #[tokio::test]
    #[ignore = "requires outbound network"]
    async fn live_missing_repo() {
        assert_eq!(
            request("rustyclip-test-nonexistent-404-fixture/z78f40e0b").await,
            Ok(Status::NotReleased)
        );
    }
}
