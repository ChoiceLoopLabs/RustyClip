//! Google Desktop OAuth and durable, idempotent Drive v3 uploads.
use anyhow::{anyhow, bail, ensure, Context, Result};
use oauth2::{CsrfToken, PkceCodeChallenge};
use reqwest::{header, redirect, Client, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
    time::{sleep, timeout},
};
use url::Url;

const API: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD: &str = "https://www.googleapis.com/upload/drive/v3/files";
const AUTH: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const CHUNK: u64 = 8 * 1024 * 1024;
const MAX_ATTEMPTS: u32 = 6;
const FILE_FIELDS: &str = "id,parents,trashed,size,webViewLink,sha256Checksum,mimeType";

const THUMBNAIL_FIELDS: &str = "id,mimeType,trashed,hasThumbnail,thumbnailLink";
const MAX_THUMBNAIL_METADATA: usize = 64 * 1024;
// Drive documents a 2 MB limit for provided thumbnail images. Use the same
// conservative bound for fetched images, and bound total metadata + image time.
const MAX_THUMBNAIL_BYTES: usize = 2_000_000;
const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(30);

static TOKEN_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Clone)]
pub struct DriveClient(Arc<Inner>);

struct Inner {
    http: Client,
    client_id: String,
    client_secret: Option<String>,
    scope: String,
    token_path: PathBuf,
    access: Mutex<Option<Access>>,
    bound_session: Option<uuid::Uuid>,
    #[cfg(test)]
    test_origin: Option<Url>,
}

struct Access {
    secret: String,
    expires_at: Instant,
    session: Option<uuid::Uuid>,
}

#[derive(Deserialize, Serialize)]
struct StoredToken {
    client_id: String,
    scope: String,
    refresh_token: String,
    #[serde(default)]
    session: Option<uuid::Uuid>,
}

#[derive(Deserialize)]
struct GoogleToken {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
    scope: Option<String>,
}

enum TokenOutcome {
    Issued(GoogleToken),
    GrantExpired,
}

/// Private, persisted queue data; never log the resumable session URL.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UploadState {
    pub file_id: Option<String>,
    pub session_url: Option<String>,
    pub uploaded: bool,
    #[serde(default)]
    pub bytes_done: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFile {
    id: String,
    #[serde(default)]
    parents: Vec<String>,
    #[serde(default)]
    trashed: Option<bool>,
    size: Option<String>,
    web_view_link: Option<String>,
    sha256_checksum: Option<String>,
    mime_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoThumbnailMetadata {
    id: String,
    mime_type: String,
    trashed: bool,
    has_thumbnail: bool,
    thumbnail_link: Option<String>,
}

#[derive(Deserialize)]
struct GeneratedIds {
    ids: Vec<String>,
}

impl DriveClient {
    pub fn new(
        client_id: &str,
        client_secret: Option<&str>,
        scope: &str,
        token_path: PathBuf,
    ) -> Result<Self> {
        let client_id = client_id.trim();
        ensure!(
            !client_id.is_empty(),
            "Set the Google Desktop OAuth client ID first."
        );
        let scope = match scope.trim() {
            "drive.file" | "https://www.googleapis.com/auth/drive.file" => {
                "https://www.googleapis.com/auth/drive.file"
            }
            _ => bail!("RustyClip uses only the drive.file scope."),
        };
        let http = Client::builder()
            .redirect(redirect::Policy::none())
            .connect_timeout(Duration::from_secs(12))
            .timeout(Duration::from_secs(150))
            .build()?;
        Ok(Self(Arc::new(Inner {
            http,
            client_id: client_id.to_owned(),
            client_secret: client_secret
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            scope: scope.to_owned(),
            token_path,
            access: Mutex::new(None),
            bound_session: None,
            #[cfg(test)]
            test_origin: None,
        })))
    }

    pub fn saved_credentials_present(&self) -> bool {
        self.0.token_path.is_file()
    }

    /// Queue jobs are tied to the interactive grant that existed when queued.
    /// A re-login can select another Google account; never silently send old clips there.
    pub fn session_id(&self) -> Result<Option<uuid::Uuid>> {
        Self::session_id_from_file(&self.0.token_path, &self.0.client_id, &self.0.scope)
    }

    pub fn session_id_from_file(
        path: &Path,
        client_id: &str,
        scope: &str,
    ) -> Result<Option<uuid::Uuid>> {
        let scope = scope
            .strip_prefix("https://www.googleapis.com/auth/")
            .unwrap_or(scope);
        Ok(read_token(path)?
            .filter(|t| {
                t.client_id == client_id
                    && t.scope
                        .strip_prefix("https://www.googleapis.com/auth/")
                        .unwrap_or(&t.scope)
                        == scope
            })
            .and_then(|t| t.session))
    }

    pub fn bind_session(mut self, session: uuid::Uuid) -> Result<Self> {
        Arc::get_mut(&mut self.0)
            .context("Drive client unexpectedly shared")?
            .bound_session = Some(session);
        Ok(self)
    }

    /// May open the OAuth consent flow. Call only in response to an explicit user action.
    pub async fn sign_in(&self) -> Result<()> {
        self.token(true).await.map(|_| ())
    }

    /// Explicit account switch: old grant remains untouched until fresh PKCE exchange succeeds.
    pub async fn switch_account(&self) -> Result<()> {
        ensure!(
            self.0.bound_session.is_none(),
            "Cannot switch a queued upload account."
        );
        let mut current = self.0.access.lock().await;
        let (token, _) = self
            .authorize_flow(false)
            .await?
            .context("Google Drive sign-in cancelled.")?;
        let access = self.accept_token(token, None, None)?;
        *current = Some(access);
        Ok(())
    }

    /// Disconnect locally first; do not retain credentials solely to retry a revocation.
    /// The caller must also clear the destination and disable automatic uploads.
    pub async fn disconnect(&self) -> Result<()> {
        ensure!(
            self.0.bound_session.is_none(),
            "Cannot disconnect a queued upload account."
        );
        let mut current = self.0.access.lock().await;
        let token = {
            let _guard = TOKEN_WRITE_LOCK
                .lock()
                .map_err(|_| anyhow!("Drive token lock unavailable"))?;
            let stored = read_token(&self.0.token_path);
            match std::fs::remove_file(&self.0.token_path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e).context("Could not remove local Drive authorization"),
            }
            *current = None;
            stored
        };
        let stored = token.context("Disconnected locally, but the prior credential could not be read for Google revocation.")?;
        if let Some(stored) = stored {
            ensure!(stored.client_id == self.0.client_id && stored.scope == self.0.scope,
                "Disconnected locally but the old grant did not match this app; revoke it from your Google Account.");
            let response = self.0.http.post("https://oauth2.googleapis.com/revoke")
                .form(&[("token", stored.refresh_token.as_str())]).send().await
                .map_err(|_| anyhow!("Disconnected locally; Google revocation failed. Revoke RustyClip from your Google Account if needed."))?;
            ensure!(response.status().is_success(),
                "Disconnected locally; Google revocation did not succeed. Revoke RustyClip from your Google Account if needed.");
        }
        Ok(())
    }

    async fn account_permission_id(&self, access: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct About {
            user: Account,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Account {
            permission_id: String,
        }
        let response = self
            .request(reqwest::Method::GET, "about")
            .query(&[("fields", "user(permissionId)")])
            .bearer_auth(access)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let about: About = checked(response, "verify Google account identity")?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            !about.user.permission_id.is_empty() && about.user.permission_id.len() <= 256,
            "Google Drive did not return a stable account identity."
        );
        Ok(about.user.permission_id)
    }

    /// Official desktop Picker. Verify that the new authorization is for the same
    /// Drive account and that the picked ID refers to a writable folder before
    /// replacing any local authorization state. A new account requires Switch Account.
    pub(crate) async fn pick_folder(&self) -> Result<Option<crate::drive_folders::DriveFolder>> {
        ensure!(
            self.0.bound_session.is_none(),
            "Cannot pick a folder for a queued upload."
        );
        let expected = self
            .session_id()?
            .context("Connect Drive before picking a folder.")?;
        let prior_access = self.token(false).await?;
        let mut current = self.0.access.lock().await;
        let stored =
            read_token(&self.0.token_path)?.context("Connect Drive before picking a folder.")?;
        let session = stored
            .session
            .context("Connect Drive before picking a folder.")?;
        ensure!(
            session == expected,
            "Google Drive authorization changed before folder selection."
        );
        let prior_id = self.account_permission_id(&prior_access).await?;
        let Some((token, picked)) = self.authorize_flow(true).await? else {
            return Ok(None);
        };
        let id = picked.context("Google Picker did not return a folder.")?;
        ensure!(
            token
                .scope
                .as_deref()
                .is_some_and(|s| s.trim() == self.0.scope),
            "Google Picker did not grant exactly drive.file."
        );
        ensure!(
            !token.access_token.is_empty(),
            "Google Picker returned no access token."
        );
        let new_id = self.account_permission_id(&token.access_token).await?;
        ensure!(new_id == prior_id,
            "Google Picker selected a different account. Use Switch Account explicitly, then choose a folder.");
        let response = self
            .request(reqwest::Method::GET, &format!("files/{id}"))
            .query(&[(
                "fields",
                "id,name,mimeType,trashed,capabilities(canAddChildren)",
            )])
            .bearer_auth(&token.access_token)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let folder = crate::drive_folders::decode_folder_metadata(response, &id).await?;
        ensure!(
            self.session_id()? == Some(session),
            "Google Drive authorization changed during folder selection."
        );
        let accepted = self.accept_token(token, Some(&stored.refresh_token), Some(session))?;
        ensure!(
            self.session_id()? == Some(session),
            "Google Drive authorization changed during folder selection."
        );
        *current = Some(accepted);
        Ok(Some(folder))
    }

    async fn token(&self, interactive: bool) -> Result<String> {
        let mut current = self.0.access.lock().await;
        if let Some(expected) = self.0.bound_session {
            ensure!(
                self.session_id()? == Some(expected),
                "Google Drive authorization changed; old clips remain local."
            );
        }
        if let Some(cached) = current.as_ref() {
            let session_matches =
                cached.session.is_some() && self.session_id().ok().flatten() == cached.session;
            #[cfg(test)]
            let session_matches =
                session_matches || (cached.session.is_none() && self.0.test_origin.is_some());
            if session_matches
                && cached.expires_at.saturating_duration_since(Instant::now())
                    > Duration::from_secs(30)
            {
                return Ok(cached.secret.clone());
            }
        }
        *current = None;
        let stored = match read_token(&self.0.token_path) {
            Ok(stored) => stored,
            // Corrupt or copied DPAPI credentials must not permanently block explicit sign-in.
            // Keep the old file until a fresh authorization has been successfully protected.
            Err(_) if interactive && self.0.bound_session.is_none() => None,
            Err(error) => return Err(error),
        };
        let stored = stored.filter(|t| t.client_id == self.0.client_id && t.scope == self.0.scope);
        if let Some(stored) = stored {
            if let Some(expected) = self.0.bound_session {
                ensure!(
                    stored.session == Some(expected),
                    "Google Drive authorization changed."
                );
            }
            match self
                .exchange(vec![
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &stored.refresh_token),
                ])
                .await?
            {
                TokenOutcome::Issued(next) => {
                    let access =
                        self.accept_token(next, Some(&stored.refresh_token), stored.session)?;
                    let secret = access.secret.clone();
                    *current = Some(access);
                    return Ok(secret);
                }
                TokenOutcome::GrantExpired => {}
            }
        }
        ensure!(
            interactive,
            "Google Drive needs sign-in. Use the tray's Drive folder picker."
        );
        let (next, _) = self
            .authorize_flow(false)
            .await?
            .context("Google Drive sign-in cancelled.")?;
        let access = self.accept_token(next, None, None)?;
        let result = access.secret.clone();
        *current = Some(access);
        Ok(result)
    }

    fn accept_token(
        &self,
        token: GoogleToken,
        previous: Option<&str>,
        session: Option<uuid::Uuid>,
    ) -> Result<Access> {
        ensure!(
            previous.is_some() || token.scope.is_some(),
            "Google did not confirm the requested drive.file scope."
        );
        if let Some(scope) = &token.scope {
            ensure!(
                scope.split_whitespace().count() == 1 && scope.trim() == self.0.scope,
                "Google consent did not grant the configured Drive scope."
            );
        }
        ensure!(
            !token.access_token.is_empty(),
            "Google returned an empty access token."
        );
        let expires_at = Instant::now()
            .checked_add(Duration::from_secs(token.expires_in))
            .context("Invalid Google OAuth token lifespan")?;
        let refresh = token.refresh_token.as_deref().or(previous).context(
            "Google returned no offline refresh token. Revoke the app's consent and sign in again.",
        )?;
        ensure!(
            !refresh.is_empty(),
            "Google returned an empty refresh token."
        );
        let accepted_session = session.unwrap_or_else(uuid::Uuid::new_v4);
        if previous != Some(refresh) || session.is_none() {
            // Protect against concurrent refresh/interactive login across client instances.
            let _guard = TOKEN_WRITE_LOCK
                .lock()
                .map_err(|_| anyhow!("Drive token lock unavailable"))?;
            if let Some(previous) = previous {
                let latest = read_token(&self.0.token_path)?
                    .context("Drive authorization disappeared during refresh.")?;
                ensure!(
                    latest.session == session && latest.refresh_token == previous,
                    "Drive authorization changed during refresh. Try again."
                );
            }
            if let Some(bound) = self.0.bound_session {
                // Refuse to overwrite a newer interactive grant with a stale refresh result.
                ensure!(
                    self.session_id()? == Some(bound),
                    "Google Drive authorization changed."
                );
            }
            save_token(
                &self.0.token_path,
                &StoredToken {
                    client_id: self.0.client_id.clone(),
                    scope: self.0.scope.clone(),
                    refresh_token: refresh.to_owned(),
                    session: Some(accepted_session),
                },
            )?;
        }
        Ok(Access {
            secret: token.access_token,
            expires_at,
            session: Some(accepted_session),
        })
    }

    async fn exchange(&self, mut form: Vec<(&str, &str)>) -> Result<TokenOutcome> {
        form.push(("client_id", &self.0.client_id));
        if let Some(secret) = &self.0.client_secret {
            form.push(("client_secret", secret));
        }
        let response = self
            .0
            .http
            .post(TOKEN)
            .form(&form)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = response.status();
        if status.is_success() {
            return Ok(TokenOutcome::Issued(
                response.json().await.map_err(reqwest::Error::without_url)?,
            ));
        }
        if status == StatusCode::BAD_REQUEST {
            #[derive(Deserialize)]
            struct OAuthError {
                error: String,
            }
            if matches!(response.json::<OAuthError>().await, Ok(error) if error.error == "invalid_grant")
            {
                return Ok(TokenOutcome::GrantExpired);
            }
        }
        bail!("Google OAuth token exchange failed ({status}). Check Desktop client ID, secret and app consent.")
    }

    async fn authorize_flow(&self, picker: bool) -> Result<Option<(GoogleToken, Option<String>)>> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .context("Could not start the local Google sign-in callback")?;
        let port = listener.local_addr()?.port();
        let callback = format!("http://127.0.0.1:{port}/oauth2callback");
        let state = CsrfToken::new_random();
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut auth = Url::parse(AUTH)?;
        auth.query_pairs_mut().extend_pairs([
            ("client_id", self.0.client_id.as_str()),
            ("redirect_uri", &callback),
            ("response_type", "code"),
            ("scope", self.0.scope.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", challenge.method().as_str()),
            ("state", state.secret()),
            ("access_type", "offline"),
            (
                "prompt",
                if picker {
                    "consent"
                } else {
                    "select_account consent"
                },
            ),
        ]);
        if picker {
            auth.query_pairs_mut().extend_pairs([
                ("trigger_onepick", "true"),
                ("allow_folder_selection", "true"),
                ("mimetypes", "application/vnd.google-apps.folder"),
            ]);
        }
        open_browser_for_auth(&auth)
            .map_err(|_| anyhow!("Could not open default browser for Google sign-in."))?;
        let result = timeout(Duration::from_secs(300), async {
            loop {
                let (mut client, _) = listener.accept().await?;
                let outcome = timeout(
                    Duration::from_secs(4),
                    callback_request(&mut client, port, state.secret()),
                )
                .await;
                match outcome {
                    Ok(Ok(Callback::Code(code, picked))) => return Ok(Some((code, picked))),
                    Ok(Ok(Callback::Denied)) => return Ok::<_, anyhow::Error>(None),
                    Ok(Ok(Callback::Ignore)) | Ok(Err(_)) | Err(_) => {}
                }
            }
        })
        .await
        .context("Google sign-in expired after 5 minutes")??;
        let Some((code, picked)) = result else {
            return Ok(None);
        };
        let picked = if picker {
            Some(picked.context("Google Picker did not return a folder.")?)
        } else {
            ensure!(picked.is_none(), "Unexpected Google Picker callback.");
            None
        };
        match self
            .exchange(vec![
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &callback),
                ("code_verifier", verifier.secret()),
            ])
            .await?
        {
            TokenOutcome::Issued(token) => Ok(Some((token, picked))),
            TokenOutcome::GrantExpired => {
                bail!("Google rejected the authorization code. Start sign-in again.")
            }
        }
    }

    pub(crate) fn request(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        #[cfg(test)]
        if let Some(origin) = &self.0.test_origin {
            return self
                .0
                .http
                .request(method, format!("{}drive/v3/{path}", origin.as_str()));
        }
        self.0.http.request(method, format!("{API}/{path}"))
    }

    fn upload_endpoint(&self) -> String {
        #[cfg(test)]
        if let Some(origin) = &self.0.test_origin {
            return format!("{}upload/drive/v3/files", origin.as_str());
        }
        UPLOAD.to_owned()
    }

    fn session(&self, raw: &str) -> Result<Url> {
        #[cfg(test)]
        if let Some(origin) = &self.0.test_origin {
            let url = Url::parse(raw)?;
            ensure!(
                url.origin() == origin.origin() && url.path() == "/upload/drive/v3/files",
                "Invalid test-only session URL"
            );
            return Ok(url);
        }
        validate_session(raw)
    }

    pub(crate) async fn authorized(&self, req: RequestBuilder) -> Result<Response> {
        self.send_inner(req).await.map_err(|e| match e {
            SendFailure::Auth(err) => err,
            SendFailure::Transport(err) => err.into(),
        })
    }

    async fn send_inner(&self, req: RequestBuilder) -> std::result::Result<Response, SendFailure> {
        let access = self.token(false).await.map_err(SendFailure::Auth)?;
        let duplicate = req.try_clone();
        let response = req
            .bearer_auth(&access)
            .send()
            .await
            .map_err(|e| SendFailure::Transport(e.without_url()))?;
        if response.status() == StatusCode::UNAUTHORIZED {
            let req = duplicate
                .ok_or_else(|| SendFailure::Auth(anyhow!("Cannot retry this Drive request.")))?;
            {
                let mut guard = self.0.access.lock().await;
                if guard.as_ref().is_some_and(|cached| cached.secret == access) {
                    *guard = None;
                }
            }
            let renewed = self.token(false).await.map_err(SendFailure::Auth)?;
            return req
                .bearer_auth(renewed)
                .send()
                .await
                .map_err(|e| SendFailure::Transport(e.without_url()));
        }
        Ok(response)
    }

    async fn file(&self, id: &str) -> Result<Option<DriveFile>> {
        ensure!(valid_id(id), "Invalid Google Drive file ID.");
        let response = self
            .authorized(
                self.request(reqwest::Method::GET, &format!("files/{id}"))
                    .query(&[("fields", FILE_FIELDS)]),
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(
            checked(response, "read file metadata")?
                .json()
                .await
                .map_err(reqwest::Error::without_url)?,
        ))
    }

    // Only the already verified active grant may retrieve private thumbnails or
    // update a newly uploaded video's metadata. No interactive consent here.
    fn thumbnail_session(&self) -> Result<uuid::Uuid> {
        let expected = self
            .0
            .bound_session
            .context("Drive thumbnail access requires a verified authorization grant.")?;
        ensure!(
            self.session_id()? == Some(expected),
            "Google Drive authorization changed; thumbnail access was refused."
        );
        Ok(expected)
    }

    async fn video_thumbnail_metadata(&self, file_id: &str) -> Result<VideoThumbnailMetadata> {
        ensure!(valid_id(file_id), "Invalid Google Drive file ID.");
        self.thumbnail_session()?;
        let response = self
            .authorized(
                self.request(reqwest::Method::GET, &format!("files/{file_id}"))
                    .query(&[("fields", THUMBNAIL_FIELDS), ("supportsAllDrives", "true")])
                    .header(header::CACHE_CONTROL, "no-cache")
                    .header(header::ACCEPT, "application/json"),
            )
            .await?;
        decode_video_thumbnail_metadata(response, file_id).await
    }

    /// Read a short-lived Drive-native thumbnail, not video media. The caller
    /// must bind its DriveClient to the verified clip owner's current grant.
    /// Google documents that private thumbnailLink URLs require credentials:
    /// https://developers.google.com/workspace/drive/api/guides/file-metadata
    /// The URL is held only in this operation and never returned, stored or logged.
    pub async fn fetch_video_thumbnail(&self, file_id: &str) -> Result<Option<Vec<u8>>> {
        ensure!(valid_id(file_id), "Invalid Google Drive file ID.");
        self.thumbnail_session()?;
        timeout(THUMBNAIL_TIMEOUT, self.fetch_video_thumbnail_inner(file_id))
            .await
            .context("Google Drive thumbnail request timed out.")?
    }

    async fn fetch_video_thumbnail_inner(&self, file_id: &str) -> Result<Option<Vec<u8>>> {
        for attempt in 0..2 {
            let metadata = self.video_thumbnail_metadata(file_id).await?;
            self.thumbnail_session()?;
            if !metadata.has_thumbnail {
                return Ok(None);
            }
            // hasThumbnail may be true even if this app cannot fetch its
            // thumbnailLink. Don't try a guessed URL or media download.
            let Some(link) = metadata.thumbnail_link else {
                return Ok(None);
            };
            let url = validate_thumbnail_url(&link, file_id)?;
            let response = self.fetch_thumbnail_response(url, file_id).await?;
            let status = response.status();
            if matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::GONE | StatusCode::FORBIDDEN
            ) && attempt == 0
            {
                // A stale signed thumbnail can expire. Re-read file metadata;
                // do not reuse the previous URL or broaden allowed origins.
                continue;
            }
            if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
                self.thumbnail_session()?;
                return Ok(None);
            }
            let response = checked(response, "read the thumbnail")?;
            let format = thumbnail_response_format(&response)?;
            let bytes = read_thumbnail_response(response, MAX_THUMBNAIL_BYTES).await?;
            let bytes = tokio::task::spawn_blocking(move || -> Result<_> {
                validate_thumbnail_image(&bytes, format, 1)?;
                Ok(bytes)
            })
            .await
            .context("Thumbnail image worker failed.")??;
            self.thumbnail_session()?;
            return Ok(Some(bytes));
        }
        // The loop always returns on its final iteration.
        Ok(None)
    }

    async fn fetch_thumbnail_response(&self, mut url: Url, file_id: &str) -> Result<Response> {
        // reqwest never follows redirects automatically. A provider URL may
        // legitimately redirect to another approved Google thumbnail endpoint;
        // every hop is explicitly checked before any bearer can be sent.
        for hop in 0..=1 {
            self.thumbnail_session()?;
            let validated = validate_thumbnail_url(url.as_str(), file_id)?;
            #[cfg(test)]
            let validated = if let Some(origin) = &self.0.test_origin {
                let mut local = origin.clone();
                local.set_path(validated.path());
                local.set_query(validated.query());
                local
            } else {
                validated
            };
            let response = self
                .authorized(
                    self.0
                        .http
                        .get(validated)
                        .header(header::ACCEPT, "image/jpeg, image/png")
                        .header(header::CACHE_CONTROL, "no-cache"),
                )
                .await
                .map_err(|_| {
                    anyhow!(
                        "Google Drive could not fetch the thumbnail with the active authorization."
                    )
                })?;
            if !response.status().is_redirection() {
                return Ok(response);
            }
            ensure!(hop == 0, "Google Drive thumbnail redirect limit exceeded.");
            let next = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("Google Drive returned an invalid thumbnail redirect.")?;
            url = validate_thumbnail_url(next, file_id)?;
        }
        bail!("Google Drive thumbnail redirect limit exceeded.")
    }

    /// Best-effort thumbnail hint for a newly successfully verified upload ONLY.
    /// Do not call as a migration or for arbitrary remote files. Native Drive
    /// thumbnails take precedence over a hint, per Google's file metadata guide.
    /// This PATCH changes only the same file's contentHints.thumbnail fields;
    /// it never sends video media, permissions, a second file or a new revision.
    pub async fn ensure_video_thumbnail_hint(&self, file_id: &str, jpeg: &[u8]) -> Result<()> {
        ensure!(valid_id(file_id), "Invalid Google Drive file ID.");
        self.thumbnail_session()?;
        timeout(
            THUMBNAIL_TIMEOUT,
            self.ensure_video_thumbnail_hint_inner(file_id, jpeg),
        )
        .await
        .context("Google Drive thumbnail metadata request timed out.")?
    }

    async fn ensure_video_thumbnail_hint_inner(&self, file_id: &str, jpeg: &[u8]) -> Result<()> {
        use base64::{engine::general_purpose::URL_SAFE, Engine as _};
        let metadata = self.video_thumbnail_metadata(file_id).await?;
        self.thumbnail_session()?;
        if metadata.has_thumbnail {
            // Preserve a native thumbnail or a prior hint. Do not patch twice.
            return Ok(());
        }
        // Drive requires 220px minimum width and an image of at most 2 MB.
        validate_thumbnail_image(jpeg, image::ImageFormat::Jpeg, 220)?;
        self.thumbnail_session()?;
        let response = self
            .authorized(
                self.request(reqwest::Method::PATCH, &format!("files/{file_id}"))
                    .query(&[("fields", THUMBNAIL_FIELDS), ("supportsAllDrives", "true")])
                    .header(header::ACCEPT, "application/json")
                    .json(&json!({
                        "contentHints": {
                            "thumbnail": {
                                "image": URL_SAFE.encode(jpeg),
                                "mimeType": "image/jpeg"
                            }
                        }
                    })),
            )
            .await
            .map_err(|_| anyhow!("Google Drive could not update the thumbnail hint with the active authorization."))?;
        // Check the returned exact identity. Successful PATCH doesn't promise
        // that Drive has already rendered the thumbnail; fetch later from fresh metadata.
        let _ = decode_video_thumbnail_metadata(response, file_id).await?;
        self.thumbnail_session()?;
        Ok(())
    }

    async fn resolved_parent(&self, folder: &str) -> Result<String> {
        if folder != "root" {
            return Ok(folder.to_owned());
        }
        Ok(self
            .file("root")
            .await?
            .context("Drive root was not accessible")?
            .id)
    }

    /// Display the selected Google account without logging its personal information.
    /// The caller connects explicitly; this method never opens the consent flow.
    pub async fn account_label(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct About {
            user: Account,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Account {
            display_name: Option<String>,
            email_address: Option<String>,
        }
        let response = self
            .authorized(
                self.request(reqwest::Method::GET, "about")
                    .query(&[("fields", "user(displayName,emailAddress)")]),
            )
            .await?;
        let about: About = checked(response, "identify the connected account")?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;
        let name = about
            .user
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let address = about
            .user
            .email_address
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        Ok(match (name, address) {
            (Some(name), Some(email)) if name != email => format!("{name} ({email})"),
            (Some(name), _) | (_, Some(name)) => name.to_owned(),
            (None, None) => "Google Drive account".to_owned(),
        })
    }

    async fn generate_id(&self) -> Result<String> {
        let response = self
            .authorized(
                self.request(reqwest::Method::GET, "files/generateIds")
                    .query(&[("count", "1"), ("space", "drive"), ("type", "files")]),
            )
            .await?;
        let data: GeneratedIds = checked(response, "reserve a file ID")?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;
        let id = data
            .ids
            .into_iter()
            .next()
            .context("Google Drive returned no file ID")?;
        ensure!(valid_id(&id), "Google Drive returned an invalid file ID.");
        Ok(id)
    }

    /// Upload only; no sharing changes. Checkpoint before sending bytes and after completion.
    /// Pre-generated IDs prevent duplicate files when the final response or the app is lost.
    pub async fn upload(
        &self,
        path: &Path,
        folder: &str,
        state: &mut UploadState,
        mut checkpoint: impl FnMut(&UploadState) -> Result<()>,
    ) -> Result<String> {
        ensure!(valid_id(folder), "Invalid destination Drive folder ID.");
        let mut source = File::open(path)
            .await
            .context("Open the saved local clip")?;
        let len = source.metadata().await?.len();
        ensure!(len > 0, "The local clip is empty.");
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("Clip filename is not valid Unicode")?;
        let id = match &state.file_id {
            Some(id) => {
                ensure!(valid_id(id), "Queue contains an invalid Drive file ID.");
                id.clone()
            }
            None => {
                ensure!(
                    !state.uploaded && state.session_url.is_none(),
                    "Incomplete upload checkpoint."
                );
                let id = self.generate_id().await?;
                state.file_id = Some(id.clone());
                checkpoint(state)?;
                id
            }
        };
        let parent = self.resolved_parent(folder).await?;
        if let Some(remote) = self.file(&id).await? {
            verify_remote(&remote, &id, &parent, len)?;
            state.session_url = None;
            state.bytes_done = len;
            state.uploaded = true;
            checkpoint(state)?;
            return Ok(id);
        }
        ensure!(
            !state.uploaded,
            "Previously uploaded Drive clip is no longer accessible; local copy was kept."
        );
        let mut attempt = 0;
        let mut last_issue = UploadIssue::Offline;
        let mut need_probe = state.session_url.is_some();
        let mut next = 0;
        // Retry budgets reset only when acknowledged bytes advance within the
        // current session. A separate cap bounds expired-session restart loops.
        let mut high_water = 0;
        let mut restarts = 0;
        loop {
            if attempt >= MAX_ATTEMPTS || restarts >= MAX_ATTEMPTS {
                return Err(last_issue.into());
            }
            let session = if let Some(session) = &state.session_url {
                self.session(session)?
            } else {
                let request = self.0.http.post(self.upload_endpoint())
                    .query(&[("uploadType", "resumable"), ("fields", FILE_FIELDS)])
                    .header("X-Upload-Content-Type", "video/mp4")
                    .header("X-Upload-Content-Length", len)
                    .json(&json!({"id": id, "name": name, "parents": [parent], "mimeType": "video/mp4"}));
                let response = match self.send_inner(request).await {
                    Ok(r) => r,
                    Err(SendFailure::Auth(error)) => return Err(error),
                    Err(SendFailure::Transport(_)) => {
                        last_issue = UploadIssue::Offline;
                        backoff(attempt, None).await;
                        attempt += 1;
                        continue;
                    }
                };
                if response.status() == StatusCode::CONFLICT {
                    if let Some(remote) = self.file(&id).await? {
                        verify_remote(&remote, &id, &parent, len)?;
                        state.bytes_done = len;
                        state.uploaded = true;
                        checkpoint(state)?;
                        return Ok(id);
                    }
                    bail!(
                        "Drive reserved this file ID but has not exposed the completed upload yet."
                    );
                }
                if retryable(response.status()) {
                    last_issue = classify_drive_reason(response.status(), &[])
                        .unwrap_or(UploadIssue::Offline);
                    backoff(attempt, retry_after(&response)).await;
                    attempt += 1;
                    continue;
                }
                if matches!(
                    response.status(),
                    StatusCode::FORBIDDEN | StatusCode::INSUFFICIENT_STORAGE
                ) {
                    return Err(upload_issue(response)
                        .await
                        .unwrap_or(UploadIssue::Permission)
                        .into());
                }
                let response = checked(response, "start a resumable upload")?;
                let url = response
                    .headers()
                    .get(header::LOCATION)
                    .context("Drive did not return a resumable session URL")?
                    .to_str()?;
                let session = self.session(url)?;
                state.bytes_done = 0;
                state.session_url = Some(session.to_string());
                checkpoint(state)?;
                next = 0;
                high_water = 0;
                need_probe = false;
                session
            };
            let request = if need_probe || next >= len {
                self.0
                    .http
                    .put(session)
                    .header(header::CONTENT_LENGTH, 0)
                    .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            } else {
                let count = (len - next).min(CHUNK);
                let mut bytes = vec![0; usize::try_from(count)?];
                source.seek(std::io::SeekFrom::Start(next)).await?;
                source
                    .read_exact(&mut bytes)
                    .await
                    .context("Read the local clip upload chunk")?;
                self.0
                    .http
                    .put(session)
                    .header(header::CONTENT_TYPE, "video/mp4")
                    .header(header::CONTENT_LENGTH, count)
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {next}-{}/{len}", next + count - 1),
                    )
                    .body(bytes)
            };
            let response = match self.send_inner(request).await {
                Ok(r) => r,
                Err(SendFailure::Auth(error)) => return Err(error),
                Err(SendFailure::Transport(_)) => {
                    last_issue = UploadIssue::Offline;
                    need_probe = true;
                    backoff(attempt, None).await;
                    attempt += 1;
                    continue;
                }
            };
            let status = response.status();
            if status.is_success() {
                let remote: DriveFile =
                    response.json().await.map_err(reqwest::Error::without_url)?;
                verify_remote(&remote, &id, &parent, len)?;
                state.session_url = None;
                state.bytes_done = len;
                state.uploaded = true;
                checkpoint(state)?;
                return Ok(id);
            }
            if status == StatusCode::PERMANENT_REDIRECT {
                let offset = range_offset(
                    response
                        .headers()
                        .get(header::RANGE)
                        .and_then(|h| h.to_str().ok()),
                    len,
                )?;
                if account_resume_progress(&mut high_water, &mut attempt, offset, len, need_probe) {
                    backoff(attempt.saturating_sub(1), retry_after(&response)).await;
                }
                next = offset;
                if state.bytes_done != offset {
                    state.bytes_done = offset;
                    checkpoint(state)?;
                }
                need_probe = false;
            } else if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
                if let Some(remote) = self.file(&id).await? {
                    verify_remote(&remote, &id, &parent, len)?;
                    state.session_url = None;
                    state.bytes_done = len;
                    state.uploaded = true;
                    checkpoint(state)?;
                    return Ok(id);
                }
                state.session_url = None;
                state.bytes_done = 0;
                checkpoint(state)?;
                attempt += 1;
                restarts += 1;
            } else if retryable(status) {
                last_issue = classify_drive_reason(status, &[]).unwrap_or(UploadIssue::Offline);
                need_probe = true;
                backoff(attempt, retry_after(&response)).await;
                attempt += 1;
            } else if matches!(
                status,
                StatusCode::FORBIDDEN | StatusCode::INSUFFICIENT_STORAGE
            ) {
                // Quota/rate/permission failures must not discard a resumable checkpoint.
                return Err(upload_issue(response)
                    .await
                    .unwrap_or(UploadIssue::Permission)
                    .into());
            } else {
                // Invalidate sessions rejected by Drive; future queued runs start a new one.
                if status.is_client_error() {
                    state.session_url = None;
                    state.bytes_done = 0;
                    checkpoint(state)?;
                }
                bail!("Google Drive could not complete upload ({status}). Local clip was kept.");
            }
        }
    }

    /// Re-read provider metadata after upload. Size and a pre-generated ID alone
    /// are not sufficient evidence to remove the only local media copy.
    pub async fn verify_uploaded_sha256(
        &self,
        id: &str,
        folder: &str,
        len: u64,
        expected: &str,
    ) -> Result<String> {
        let parent = self.resolved_parent(folder).await?;
        let file = self
            .file(id)
            .await?
            .ok_or(UploadIssue::VerificationPending)?;
        verify_remote_sha256(&file, id, &parent, len, expected)
            .map_err(|_| UploadIssue::VerificationPending)?;
        file.web_view_link
            .ok_or(UploadIssue::VerificationPending.into())
    }

    /// Read the existing view link, without creating or changing any permission.
    pub async fn link_for(&self, id: &str) -> Result<String> {
        ensure!(valid_id(id), "Invalid Google Drive file ID.");
        let file = self
            .file(id)
            .await?
            .context("Uploaded Drive clip not found")?;
        ensure!(
            !file.trashed.unwrap_or(false),
            "The uploaded Drive clip is in the trash."
        );
        let link = file
            .web_view_link
            .context("Google Drive has not returned a view link yet")?;
        let parsed = Url::parse(&link)?;
        ensure!(
            parsed.scheme() == "https"
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.port().is_none()
                && matches!(
                    parsed.host_str(),
                    Some("drive.google.com" | "docs.google.com")
                ),
            "Google Drive returned an unexpected view URL."
        );
        Ok(link)
    }

    /// New children inherit the folder ACL. Verify every page before sending
    /// clip data, and fail closed on unknown or unreadable access information.
    pub async fn require_non_public_destination(&self, id: &str) -> Result<()> {
        ensure!(valid_id(id), "Invalid destination Drive folder ID.");
        #[derive(Deserialize)]
        struct Permission {
            #[serde(rename = "type")]
            kind: String,
            role: String,
            view: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            permissions: Vec<Permission>,
            next_page_token: Option<String>,
        }
        let mut token: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        let mut verified = false;
        loop {
            let mut req = self
                .request(reqwest::Method::GET, &format!("files/{id}/permissions"))
                .query(&[
                    ("fields", "nextPageToken,permissions(type,role,view)"),
                    ("pageSize", "100"),
                    ("supportsAllDrives", "true"),
                    ("includePermissionsForView", "published"),
                ]);
            if let Some(value) = &token {
                req = req.query(&[("pageToken", value)]);
            }
            let page: Page = checked(self.authorized(req).await?, "read destination permissions")?
                .json()
                .await
                .map_err(reqwest::Error::without_url)?;
            for p in page.permissions {
                ensure!(
                    p.kind != "anyone"
                        && p.view.as_deref() != Some("published")
                        && p.role != "publishedReader",
                    "Drive folder is publicly shared."
                );
                ensure!(
                    matches!(p.kind.as_str(), "user" | "group" | "domain")
                        && matches!(
                            p.role.as_str(),
                            "owner"
                                | "organizer"
                                | "fileOrganizer"
                                | "writer"
                                | "commenter"
                                | "reader"
                        )
                        && matches!(p.view.as_deref(), None | Some("metadata")),
                    "Drive folder has an unknown permission type."
                );
                verified = true;
            }
            match page.next_page_token {
                Some(next)
                    if !next.is_empty()
                        && next.len() <= 4096
                        && !next.chars().any(char::is_control)
                        && seen.insert(next.clone()) =>
                {
                    token = Some(next)
                }
                Some(_) => bail!("Google Drive returned an invalid permission page token."),
                None => break,
            }
            ensure!(
                seen.len() <= 100,
                "Drive folder permissions exceed the verification limit."
            );
        }
        ensure!(
            verified,
            "Google Drive did not return verifiable destination permissions."
        );
        Ok(())
    }
}

enum SendFailure {
    Auth(anyhow::Error),
    Transport(reqwest::Error),
}

pub(crate) fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn checked(response: Response, action: &str) -> Result<Response> {
    let code = response.status();
    ensure!(
        code.is_success(),
        "Google Drive could not {action} ({code})."
    );
    Ok(response)
}

async fn read_thumbnail_response(mut response: Response, max: usize) -> Result<Vec<u8>> {
    ensure!(
        response
            .content_length()
            .is_none_or(|length| length <= max as u64),
        "Google Drive thumbnail response exceeded its permitted size."
    );
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("Google Drive thumbnail response could not be read."))?
    {
        ensure!(
            chunk.len() <= max.saturating_sub(body.len()),
            "Google Drive thumbnail response exceeded its permitted size."
        );
        body.extend_from_slice(&chunk);
    }
    ensure!(
        !body.is_empty(),
        "Google Drive returned an empty thumbnail response."
    );
    Ok(body)
}

async fn decode_video_thumbnail_metadata(
    response: Response,
    file_id: &str,
) -> Result<VideoThumbnailMetadata> {
    let response = checked(response, "read video thumbnail metadata")?;
    let body = read_thumbnail_response(response, MAX_THUMBNAIL_METADATA).await?;
    let metadata: VideoThumbnailMetadata = serde_json::from_slice(&body)
        .map_err(|_| anyhow!("Google Drive returned invalid thumbnail metadata."))?;
    let subtype = metadata.mime_type.strip_prefix("video/").unwrap_or("");
    ensure!(
        metadata.id == file_id
            && !metadata.trashed
            && !subtype.is_empty()
            && subtype.len() <= 100
            && subtype
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+')),
        "Google Drive thumbnail metadata does not identify the expected untrashed video."
    );
    ensure!(
        metadata.has_thumbnail || metadata.thumbnail_link.is_none(),
        "Google Drive returned inconsistent thumbnail metadata."
    );
    Ok(metadata)
}

fn thumbnail_response_format(response: &Response) -> Result<image::ImageFormat> {
    let media = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or("")
        .trim();
    match media.to_ascii_lowercase().as_str() {
        "image/jpeg" => Ok(image::ImageFormat::Jpeg),
        "image/png" => Ok(image::ImageFormat::Png),
        _ => bail!("Google Drive returned an unsupported thumbnail image type."),
    }
}

fn validate_thumbnail_image(
    bytes: &[u8],
    format: image::ImageFormat,
    min_width: u32,
) -> Result<()> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_THUMBNAIL_BYTES,
        "Google Drive thumbnail image exceeded its permitted size or was empty."
    );
    ensure!(
        image::guess_format(bytes).ok() == Some(format),
        "Google Drive thumbnail image did not match its format."
    );
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(24 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|_| {
        anyhow!("Google Drive thumbnail image was malformed or exceeded image limits.")
    })?;
    ensure!(
        decoded.width() >= min_width && decoded.height() > 0,
        "Google Drive thumbnail image dimensions are invalid."
    );
    Ok(())
}

// The Drive API documents the authenticated short-lived URL but does not
// guarantee CDN URL shapes. Fail closed for unrecognized hosts/paths: don't
// send a bearer token to generic user-content, image proxy or arbitrary URLs.
fn validate_thumbnail_url(raw: &str, file_id: &str) -> Result<Url> {
    const INVALID: &str = "Google Drive returned an unrecognized thumbnail URL.";
    ensure!(
        valid_id(file_id)
            && raw.len() <= 8192
            && raw.starts_with("https://")
            && !raw
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '\\'),
        INVALID
    );
    let url = Url::parse(raw).map_err(|_| anyhow!(INVALID))?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.fragment().is_none()
            && url.query().is_none_or(|query| query.len() <= 4096)
            && url.query_pairs().all(|(key, value)| !key.chars().chain(value.chars()).any(char::is_control))
            // Exclude normalized dot-segments and percent-encoded path separators
            // before considering any image endpoint, even if URL parsing normalizes.
            && !raw.split('?').next().unwrap_or("").contains("/../")
            && !raw.split('?').next().unwrap_or("").contains("/./")
            && !raw.split('?').next().unwrap_or("").contains('%'),
        INVALID
    );
    let valid_token = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    let valid_size = |value: &str| {
        value.len() <= 128
            && valid_token(value)
            && (value.starts_with('s') || value.starts_with('w') || value.starts_with('h'))
            && value.bytes().any(|b| b.is_ascii_digit())
    };
    let allowed = match url.host_str() {
        Some(
            "lh3.googleusercontent.com"
            | "lh4.googleusercontent.com"
            | "lh5.googleusercontent.com"
            | "lh6.googleusercontent.com",
        ) => {
            let (path, size) = match url.path().split_once('=') {
                Some((path, size)) => (path, Some(size)),
                None => (url.path(), None),
            };
            let endpoint = path
                .strip_prefix("/drive-storage/")
                .is_some_and(|opaque| opaque.len() <= 4096 && valid_token(opaque))
                || path.strip_prefix("/d/").is_some_and(|id| id == file_id);
            endpoint && size.is_none_or(valid_size)
        }
        Some("drive.google.com") if url.path() == "/thumbnail" => {
            let mut id_count = 0;
            let fields_valid = url.query_pairs().all(|(key, value)| match key.as_ref() {
                "id" => {
                    id_count += 1;
                    value == file_id
                }
                "sz" => valid_size(&value),
                "authuser" => {
                    !value.is_empty()
                        && value.len() <= 10
                        && value.bytes().all(|b| b.is_ascii_digit())
                }
                "resourcekey" => valid_id(&value),
                _ => false,
            });
            fields_valid && id_count == 1
        }
        _ => false,
    };
    ensure!(allowed, INVALID);
    Ok(url)
}

fn verify_remote(file: &DriveFile, id: &str, parent: &str, len: u64) -> Result<()> {
    ensure!(
        file.id == id
            && !file.trashed.unwrap_or(false)
            && file.parents.iter().any(|p| p == parent)
            && file.size.as_deref().and_then(|s| s.parse::<u64>().ok()) == Some(len),
        "Drive file did not match the queued clip, byte length or destination folder."
    );
    Ok(())
}

fn verify_remote_sha256(
    file: &DriveFile,
    id: &str,
    parent: &str,
    len: u64,
    expected: &str,
) -> Result<()> {
    verify_remote(file, id, parent, len)?;
    ensure!(
        expected.len() == 64
            && expected.bytes().all(|b| b.is_ascii_hexdigit())
            && file.trashed == Some(false)
            && file.parents.len() == 1
            && file.mime_type.as_deref() == Some("video/mp4")
            && file
                .sha256_checksum
                .as_deref()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(expected)),
        "Drive did not confirm the MP4 SHA-256 checksum; staging kept."
    );
    Ok(())
}

fn validate_session(s: &str) -> Result<Url> {
    let url = Url::parse(s).map_err(|_| anyhow!("Invalid resumable session URL."))?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.fragment().is_none()
            && matches!(
                url.host_str(),
                Some("www.googleapis.com" | "upload.googleapis.com")
            )
            && url.path() == "/upload/drive/v3/files"
            && url
                .query_pairs()
                .any(|(key, value)| key == "upload_id" && !value.is_empty()),
        "Google Drive returned an unexpected resumable session URL."
    );
    Ok(url)
}

/// Account for a 308 response. Regressions/oscillations must not reset the retry
/// budget; a terminal 308 is never evidence of a finished upload.
fn account_resume_progress(
    high_water: &mut u64,
    attempt: &mut u32,
    offset: u64,
    len: u64,
    probing: bool,
) -> bool {
    if offset == len {
        *attempt += 1;
        return true;
    }
    if offset > *high_water {
        *high_water = offset;
        *attempt = 0;
    } else if !probing {
        *attempt += 1;
        return true;
    }
    false
}

fn range_offset(range: Option<&str>, len: u64) -> Result<u64> {
    let Some(range) = range else {
        return Ok(0);
    };
    let end: u64 = range
        .strip_prefix("bytes=0-")
        .context("Malformed Drive upload range")?
        .parse()?;
    ensure!(
        end < len,
        "Drive acknowledged more data than the clip contains."
    );
    Ok(end + 1)
}

/// Safe, actionable provider failures. Never retain or display Google's arbitrary response body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum UploadIssue {
    StorageQuota,
    RateLimited,
    Permission,
    Offline,
    LocalChanged,
    VerificationPending,
}
impl std::fmt::Display for UploadIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::StorageQuota => "Google Drive storage is full. Free space, then retry; the clip is still local.",
            Self::RateLimited => "Google Drive is temporarily rate-limiting uploads. The clip remains queued.",
            Self::Permission => "Google Drive denied upload access. Check account and folder permissions; the clip is still local.",
            Self::Offline => "Google Drive is temporarily unreachable or did not complete the request. The clip remains queued locally.",
            Self::LocalChanged => "The queued local clip changed. Further upload stopped; review any remote copy and restore the original before retrying.",
            Self::VerificationPending => "Google Drive has not verified the exact uploaded file yet. Temporary video retained; verification will retry.",
        })
    }
}
impl std::error::Error for UploadIssue {}

fn classify_drive_reason(status: StatusCode, reasons: &[&str]) -> Option<UploadIssue> {
    if matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::INSUFFICIENT_STORAGE
    ) && (status == StatusCode::INSUFFICIENT_STORAGE
        || reasons.contains(&"storageQuotaExceeded"))
    {
        Some(UploadIssue::StorageQuota)
    } else if status == StatusCode::TOO_MANY_REQUESTS
        || reasons.iter().any(|r| {
            matches!(
                *r,
                "rateLimitExceeded" | "userRateLimitExceeded" | "dailyLimitExceeded"
            )
        })
    {
        Some(UploadIssue::RateLimited)
    } else if status == StatusCode::FORBIDDEN {
        Some(UploadIssue::Permission)
    } else {
        None
    }
}

/// Bound provider error reads and classify only known machine-readable reason codes.
async fn upload_issue(mut response: Response) -> Option<UploadIssue> {
    let status = response.status();
    if status != StatusCode::FORBIDDEN {
        return classify_drive_reason(status, &[]);
    }
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if chunk.len() > (64 * 1024usize).saturating_sub(body.len()) {
            break;
        }
        body.extend_from_slice(&chunk);
    }
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let reasons: Vec<&str> = json
        .pointer("/error/errors")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.get("reason").and_then(|v| v.as_str()))
        .take(32)
        .collect();
    classify_drive_reason(status, &reasons)
}

fn retryable(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
        )
}

fn retry_after(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

async fn backoff(attempt: u32, asked: Option<u64>) {
    let base = 1u64 << attempt.min(5);
    sleep(Duration::from_secs(asked.unwrap_or(base).clamp(base, 45))).await;
}

enum Callback {
    Code(String, Option<String>),
    Denied,
    Ignore,
}

async fn callback_request(stream: &mut TcpStream, port: u16, expected: &str) -> Result<Callback> {
    let mut buffer = Vec::new();
    let mut block = [0; 1024];
    while buffer.len() < 8192 {
        let n = stream.read(&mut block).await?;
        if n == 0 {
            return Ok(Callback::Ignore);
        }
        buffer.extend_from_slice(&block[..n]);
        if buffer.windows(4).any(|s| s == b"\r\n\r\n") {
            break;
        }
    }
    let parsed = std::str::from_utf8(&buffer).ok();
    let request = parsed
        .and_then(|s| s.lines().next())
        .and_then(|s| s.strip_prefix("GET "))
        .and_then(|s| s.split_once(' '))
        .filter(|(path, version)| {
            path.starts_with("/oauth2callback?") && version.starts_with("HTTP/1.")
        });
    let outcome = if let Some((path, _)) = request {
        parse_callback_path(path, port, expected)?
    } else {
        Callback::Ignore
    };
    let (status, body) = match &outcome {
        Callback::Code(_, _) => (
            "200 OK",
            "Authorization received. You can close this tab and return to the clip utility.",
        ),
        Callback::Denied => ("200 OK", "Sign-in cancelled. You can close this tab."),
        Callback::Ignore => ("400 Bad Request", "Invalid sign-in callback."),
    };
    let body = format!("<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width, initial-scale=1'><title>RustyClip | Google Drive</title><style>body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#11141c;color:#f2f3f5;font:16px Segoe UI,sans-serif}}main{{max-width:450px;margin:24px;padding:36px;border:1px solid #3d4658;border-radius:20px;background:#1b2230}}h1{{color:#ffd47c;font-size:26px}}p{{line-height:1.55}}</style><main><h1>RustyClip</h1><p>{body}</p><p>Check RustyClip for the final connection status.</p></main>");
    let response = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    stream.write_all(response.as_bytes()).await?;
    Ok(outcome)
}

fn parse_callback_path(path: &str, port: u16, expected: &str) -> Result<Callback> {
    if !path.starts_with("/oauth2callback?") {
        return Ok(Callback::Ignore);
    }
    let outcome = {
        let url = Url::parse(&format!("http://127.0.0.1:{port}{path}"))?;
        let mut code = None;
        let mut state = None;
        let mut denied = false;
        let mut picked = None;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "code" if code.is_none() => code = Some(value.into_owned()),
                "state" if state.is_none() => state = Some(value.into_owned()),
                "picked_file_ids" if picked.is_none() && valid_id(&value) => {
                    picked = Some(value.into_owned())
                }
                "error" => denied = true,
                "code" | "state" | "picked_file_ids" => return Ok(Callback::Ignore),
                _ => {}
            }
        }
        if state
            .as_deref()
            .is_some_and(|s| s.as_bytes().ct_eq(expected.as_bytes()).into())
        {
            match (denied, code) {
                (true, _) => Callback::Denied,
                (false, Some(code)) if !code.is_empty() => Callback::Code(code, picked),
                _ => Callback::Ignore,
            }
        } else {
            Callback::Ignore
        }
    };
    Ok(outcome)
}

pub(crate) fn sign_in_message(error: &anyhow::Error) -> &'static str {
    // Whitelist friendly explanations. Never include request URLs, token responses or arbitrary provider messages.
    let message = error.to_string().to_ascii_lowercase();
    if message.contains("cancelled") || message.contains("denied") {
        "Google sign-in cancelled. Click Connect Drive to try again."
    } else if message.contains("expired after") || message.contains("deadline") {
        "Sign-in timed out. Click Connect Drive and finish in your default browser within five minutes."
    } else if message.contains("could not open default browser") {
        "Your default browser could not open. Check Windows browser settings and retry."
    } else if message.contains("callback") {
        "Local sign-in callback could not start. Retry; keep RustyClip open."
    } else if message.contains("different account") {
        "Google Picker selected a different account. Use Switch Account, then choose a folder."
    } else if message.contains("authorization changed") {
        "Google Drive authorization changed. Reconnect and choose the folder again."
    } else if message.contains("did not return a folder") {
        "No Google Drive folder was selected. Try choosing a folder again."
    } else if message.contains("scope") || message.contains("consent") {
        "Google did not grant Drive access. Check the consent screen and test-user setup before retrying."
    } else if message.contains("token exchange") || message.contains("authorization code") {
        "Google rejected this sign-in. Check the Desktop OAuth client and consent settings, then retry."
    } else if error.downcast_ref::<reqwest::Error>().is_some() {
        "Google could not be reached. Check the internet connection and retry."
    } else {
        "Drive sign-in could not finish. Check your Desktop OAuth configuration and retry."
    }
}

fn read_token(path: &Path) -> Result<Option<StoredToken>> {
    match std::fs::read(path) {
        Ok(data) => Ok(Some(
            serde_json::from_slice(&protect::load(&data)?).context("Invalid Drive token store")?,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Could not read the local Drive token store"),
    }
}

fn save_token(path: &Path, token: &StoredToken) -> Result<()> {
    let parent = path
        .parent()
        .context("Drive token store requires a parent directory")?;
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&protect::save(&serde_json::to_vec(token)?)?)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(windows)]
mod protect {
    use anyhow::{ensure, Context, Result};
    use std::{ffi::c_void, ptr, slice};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    };

    pub fn save(data: &[u8]) -> Result<Vec<u8>> {
        transform(data, false)
    }
    pub fn load(data: &[u8]) -> Result<Vec<u8>> {
        transform(data, true)
    }

    fn transform(data: &[u8], decrypt: bool) -> Result<Vec<u8>> {
        ensure!(!data.is_empty(), "The Google token store is empty.");
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len().try_into()?,
            pbData: data.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };
        let status = unsafe {
            // The input remains live throughout the Win32 call; output ownership is returned to us.
            if decrypt {
                CryptUnprotectData(
                    &input,
                    ptr::null_mut(),
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptProtectData(
                    &input,
                    ptr::null(),
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        if status == 0 {
            return Err(std::io::Error::last_os_error())
                .context("Windows could not read or protect the Drive token for this user");
        }
        ensure!(
            !output.pbData.is_null(),
            "Windows returned no protected token data."
        );
        let data = unsafe {
            let owned = slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            if decrypt {
                ptr::write_bytes(output.pbData, 0, output.cbData as usize);
            }
            LocalFree(output.pbData.cast::<c_void>());
            owned
        };
        Ok(data)
    }
}

#[cfg(not(windows))]
mod protect {
    use anyhow::{bail, Result};
    pub fn save(_: &[u8]) -> Result<Vec<u8>> {
        bail!("The Drive token store requires Windows DPAPI.")
    }
    pub fn load(_: &[u8]) -> Result<Vec<u8>> {
        bail!("The Drive token store requires Windows DPAPI.")
    }
}

#[cfg(test)]
mod video_thumbnail_tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE, Engine as _};

    #[test]
    fn thumbnail_url_only_accepts_exact_google_image_endpoints() {
        for good in [
            "https://lh3.googleusercontent.com/drive-storage/opaque-id_123=s220",
            "https://lh4.googleusercontent.com/d/clip-id=w220-h120",
            "https://drive.google.com/thumbnail?id=clip-id&sz=w220",
        ] {
            assert!(validate_thumbnail_url(good, "clip-id").is_ok());
        }
        for bad in [
            "http://lh3.googleusercontent.com/d/clip-id=s220",
            "https://lh3.googleusercontent.com.evil.example/d/clip-id=s220",
            "https://evil.googleusercontent.com/d/clip-id=s220",
            "https://www.googleapis.com/drive/v3/files/clip-id?alt=media",
            "https://lh3.googleusercontent.com/proxy/opaque=s220",
            "https://lh3.googleusercontent.com/d/other-id=s220",
            "https://lh3.googleusercontent.com/d/clip-id%2Fother",
            "https://lh3.googleusercontent.com/other/../d/clip-id",
            "https://lh3.googleusercontent.com/%2e%2e/d/clip-id",
            "https://lh3.googleusercontent.com/d/clip-id=s220#fragment",
            "https://lh3.googleusercontent.com:1234/d/clip-id=s220",
            "https://user@lh3.googleusercontent.com/d/clip-id=s220",
            "https://lh3.googleusercontent.com/drive-storage/../../d/clip-id",
            "https://drive.google.com/thumbnail?id=other-id",
            "https://drive.google.com/thumbnail?id=clip-id&id=clip-id",
            "https://drive.google.com/open?id=clip-id",
            "https://drive.google.com/thumbnail?id=clip-id&redirect=https://evil.example",
        ] {
            assert!(
                validate_thumbnail_url(bad, "clip-id").is_err(),
                "unexpected allowlist match"
            );
        }
        assert!(validate_thumbnail_url(
            "https://lh3.googleusercontent.com/d/clip-id=s220",
            "../clip-id"
        )
        .is_err());
    }

    fn image_bytes(format: image::ImageFormat, width: u32) -> Result<Vec<u8>> {
        let mut writer = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(width, 120).write_to(&mut writer, format)?;
        Ok(writer.into_inner())
    }

    struct Reply {
        request_prefix: &'static str,
        status: &'static str,
        media_type: &'static str,
        body: Vec<u8>,
        headers: String,
        expected_patch: Option<serde_json::Value>,
        declared_length: Option<usize>,
    }

    impl Reply {
        fn metadata(value: serde_json::Value) -> Self {
            Self {
                request_prefix: "GET /drive/v3/files/clip-id?",
                status: "200 OK",
                media_type: "application/json",
                body: serde_json::to_vec(&value).unwrap(),
                headers: String::new(),
                expected_patch: None,
                declared_length: None,
            }
        }

        fn cdn(
            prefix: &'static str,
            status: &'static str,
            media_type: &'static str,
            body: Vec<u8>,
        ) -> Self {
            Self {
                request_prefix: prefix,
                status,
                media_type,
                body,
                headers: String::new(),
                expected_patch: None,
                declared_length: None,
            }
        }

        fn patch(value: serde_json::Value, jpeg: &[u8]) -> Self {
            let mut r = Self::metadata(value);
            r.request_prefix = "PATCH /drive/v3/files/clip-id?";
            r.expected_patch = Some(json!({
                "contentHints": {"thumbnail": {
                    "image": URL_SAFE.encode(jpeg),
                    "mimeType": "image/jpeg"
                }}
            }));
            r
        }
    }

    fn metadata(has: bool, link: Option<&str>) -> serde_json::Value {
        let mut value = json!({
            "id": "clip-id", "mimeType": "video/mp4", "trashed": false, "hasThumbnail": has
        });
        if let Some(link) = link {
            value["thumbnailLink"] = json!(link);
        }
        value
    }

    #[cfg(windows)]
    async fn local_client(
        script: Vec<Reply>,
    ) -> Result<(
        DriveClient,
        tempfile::TempDir,
        tokio::task::JoinHandle<Result<()>>,
    )> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let origin = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move {
            for reply in script {
                let (mut stream, _) = listener.accept().await?;
                let mut packet = Vec::new();
                let mut chunk = [0u8; 8192];
                let end = loop {
                    let count = stream.read(&mut chunk).await?;
                    ensure!(
                        count > 0 && packet.len() <= 4 * 1024 * 1024,
                        "Mock thumbnail request incomplete"
                    );
                    packet.extend_from_slice(&chunk[..count]);
                    if let Some(position) = packet.windows(4).position(|w| w == b"\r\n\r\n") {
                        break position + 4;
                    }
                };
                let head = std::str::from_utf8(&packet[..end])?.to_owned();
                assert!(
                    head.starts_with(reply.request_prefix),
                    "Unexpected thumbnail request"
                );
                assert!(head
                    .to_ascii_lowercase()
                    .contains("authorization: bearer clip-thumbnail-mock"));
                let first = head.lines().next().context("missing request line")?;
                if first.contains("/drive/v3/files/") {
                    let target = first
                        .split_whitespace()
                        .nth(1)
                        .context("missing request target")?;
                    let target = Url::parse(&format!("http://mock{target}"))?;
                    assert!(target
                        .query_pairs()
                        .any(|(key, value)| key == "fields" && value == THUMBNAIL_FIELDS));
                }
                let length: usize = head
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .map_or(Ok(0), |(_, v)| v.trim().parse())?;
                while packet.len() < end + length {
                    let count = stream.read(&mut chunk).await?;
                    ensure!(
                        count > 0 && packet.len() <= 4 * 1024 * 1024,
                        "Mock thumbnail body incomplete"
                    );
                    packet.extend_from_slice(&chunk[..count]);
                }
                if let Some(expected) = reply.expected_patch {
                    let actual: serde_json::Value =
                        serde_json::from_slice(&packet[end..end + length])?;
                    assert_eq!(actual, expected);
                } else {
                    assert_eq!(length, 0);
                }
                let declared = reply.declared_length.unwrap_or(reply.body.len());
                let header_text = format!(
                    "HTTP/1.1 {}\r\nConnection: close\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}\r\n",
                    reply.status, reply.media_type, declared, reply.headers
                );
                stream.write_all(header_text.as_bytes()).await?;
                // For explicit oversize Content-Length tests the response
                // deliberately omits a body; the client must reject the header.
                if reply.declared_length.is_none() {
                    stream.write_all(&reply.body).await?;
                }
            }
            Ok::<(), anyhow::Error>(())
        });
        let dir = tempfile::tempdir()?;
        let token_path = dir.path().join("token");
        let grant = uuid::Uuid::new_v4();
        save_token(
            &token_path,
            &StoredToken {
                client_id: "mock-thumbnail".into(),
                scope: "https://www.googleapis.com/auth/drive.file".into(),
                refresh_token: "mock-thumbnail-refresh".into(),
                session: Some(grant),
            },
        )?;
        let mut client = DriveClient::new("mock-thumbnail", None, "drive.file", token_path)?
            .bind_session(grant)?;
        let inner =
            Arc::get_mut(&mut client.0).context("Mock thumbnail client unexpectedly shared")?;
        inner.test_origin = Some(origin);
        inner.http = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .build()?;
        *inner.access.get_mut() = Some(Access {
            secret: "clip-thumbnail-mock".into(),
            expires_at: Instant::now() + Duration::from_secs(600),
            session: Some(grant),
        });
        Ok((client, dir, server))
    }

    async fn finish(server: tokio::task::JoinHandle<Result<()>>) -> Result<()> {
        timeout(Duration::from_secs(8), server)
            .await
            .context("Mock thumbnail script was not fully consumed")???;
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "private AppData ACL + loopback Drive mock, synthetic thumbnails only"]
    async fn drive_only_preview_scheduler_recovers_and_reuses_after_restart() -> Result<()> {
        use crate::{
            catalog,
            config::{Config, Paths},
            preview_jobs::PreviewJobs,
        };
        let root = crate::ui_ipc::known_local_appdata()?;
        let fixture = crate::ui_ipc::ensure_private_app_dir(
            &root,
            &format!(
                "RustyClip-preview-integration-{}",
                uuid::Uuid::new_v4().simple()
            ),
        )?;
        let paths = Paths {
            config: fixture.join("config.toml"),
            local: fixture.clone(),
        };
        let cfg = Config::default();
        let jpg = image_bytes(image::ImageFormat::Jpeg, 320)?;
        let script = vec![
            Reply::metadata(metadata(
                true,
                Some("https://lh3.googleusercontent.com/d/clip-id=s220"),
            )),
            Reply::cdn("GET /d/clip-id=s220 ", "200 OK", "image/jpeg", jpg),
        ];
        let (client, _token_temp, server) = local_client(script).await?;
        let grant = client.session_id()?.context("missing synthetic grant")?;
        catalog::update(&paths, "remote.mp4", |m| {
            m.uploaded = true;
            m.link = Some("https://drive.google.com/file/d/clip-id/view".into());
            m.drive_file = Some("clip-id".into());
            m.duration_ms = 30000;
            m.bytes = 4000000;
        })?;
        let rows = catalog::index(&paths, &cfg);
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].local && rows[0].thumbnail.is_none());
        async fn resolve(
            manager: &mut PreviewJobs,
            paths: &Paths,
            cfg: &Config,
            rows: &[crate::ui_model::ClipRow],
        ) -> Result<(PathBuf, f64)> {
            let started = Instant::now();
            manager.set_visible(vec!["remote.mp4".into()]);
            loop {
                manager.tick(paths, cfg, rows).await;
                let mut visible = rows.to_vec();
                manager.overlay(&mut visible);
                if let Some(path) = visible[0].thumbnail.take() {
                    return Ok((path, started.elapsed().as_secs_f64() * 1000.));
                }
                anyhow::ensure!(
                    started.elapsed() < Duration::from_secs(8),
                    "No recovered Drive preview"
                );
                sleep(Duration::from_millis(10)).await;
            }
        }
        let mut manager = PreviewJobs::default();
        manager.use_mock_client(grant, client.clone());
        let (thumb, cold_ms) = resolve(&mut manager, &paths, &cfg, &rows).await?;
        finish(server).await?;
        assert!(thumb.is_file());
        assert!(!paths.clips(&cfg).exists());
        manager.close();
        // A refresh retains the verified OAuth grant. The stopped loopback
        // server cannot serve a second request: the disk image must be used.
        let mut token = read_token(&client.0.token_path)?.context("missing synthetic token")?;
        token.refresh_token = "synthetic-refreshed-grant".into();
        save_token(&client.0.token_path, &token)?;
        assert_eq!(client.session_id()?, Some(grant));
        let mut restarted = PreviewJobs::default();
        restarted.use_mock_client(grant, client);
        let (cached, warm_ms) = resolve(&mut restarted, &paths, &cfg, &rows).await?;
        assert_eq!(cached, thumb);
        assert_eq!(
            std::fs::metadata(&cached)?.len(),
            std::fs::metadata(&thumb)?.len()
        );
        let mut overlay = rows.clone();
        restarted.overlay(&mut overlay);
        restarted.set_session(Some(uuid::Uuid::new_v4()));
        restarted.overlay(&mut overlay);
        assert!(overlay[0].thumbnail.is_none());
        let thumbnail_bytes = std::fs::metadata(&thumb)?.len();
        println!("mock_drive_requests=2 cold_recovery_ms={cold_ms:.2} cache_restart_ms={warm_ms:.2} cache_bytes={thumbnail_bytes} video_downloads=0");
        restarted.close();
        // Remove precisely the unique test-owned still and metadata; not user media.
        std::fs::remove_file(&thumb)?;
        std::fs::remove_dir(fixture.join("cloud-thumbnails"))?;
        std::fs::remove_file(fixture.join("catalog").join("remote.mp4.json"))?;
        std::fs::remove_dir(fixture.join("catalog"))?;
        std::fs::remove_dir(fixture)?;
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn thumbnail_fetches_fresh_metadata_and_retries_expired_link() -> Result<()> {
        let jpeg = image_bytes(image::ImageFormat::Jpeg, 320)?;
        let png = image_bytes(image::ImageFormat::Png, 320)?;
        let script = vec![
            Reply::metadata(metadata(
                true,
                Some("https://lh3.googleusercontent.com/drive-storage/old=s220"),
            )),
            Reply::cdn(
                "GET /drive-storage/old=s220 ",
                "404 Not Found",
                "text/plain",
                Vec::new(),
            ),
            Reply::metadata(metadata(
                true,
                Some("https://lh3.googleusercontent.com/drive-storage/fresh=s220"),
            )),
            Reply::cdn(
                "GET /drive-storage/fresh=s220 ",
                "200 OK",
                "image/jpeg",
                jpeg.clone(),
            ),
            Reply::metadata(metadata(
                true,
                Some("https://lh3.googleusercontent.com/d/clip-id=s220"),
            )),
            Reply::cdn("GET /d/clip-id=s220 ", "200 OK", "image/png", png.clone()),
        ];
        let (client, _dir, server) = local_client(script).await?;
        assert_eq!(client.fetch_video_thumbnail("clip-id").await?, Some(jpeg));
        assert_eq!(client.fetch_video_thumbnail("clip-id").await?, Some(png));
        finish(server).await
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn thumbnail_follows_only_one_validated_google_redirect() -> Result<()> {
        let jpeg = image_bytes(image::ImageFormat::Jpeg, 320)?;
        let mut redirect = Reply::cdn(
            "GET /thumbnail?id=clip-id&sz=w220 ",
            "302 Found",
            "image/jpeg",
            Vec::new(),
        );
        redirect.headers = "Location: https://lh3.googleusercontent.com/d/clip-id=s220\r\n".into();
        let script = vec![
            Reply::metadata(metadata(
                true,
                Some("https://drive.google.com/thumbnail?id=clip-id&sz=w220"),
            )),
            redirect,
            Reply::cdn("GET /d/clip-id=s220 ", "200 OK", "image/jpeg", jpeg.clone()),
        ];
        let (client, _dir, server) = local_client(script).await?;
        assert_eq!(client.fetch_video_thumbnail("clip-id").await?, Some(jpeg));
        finish(server).await
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn thumbnail_unavailable_or_missing_link_never_guesses_endpoint() -> Result<()> {
        let script = vec![
            Reply::metadata(metadata(false, None)),
            Reply::metadata(metadata(true, None)),
        ];
        let (client, _dir, server) = local_client(script).await?;
        assert!(client.fetch_video_thumbnail("clip-id").await?.is_none());
        assert!(client.fetch_video_thumbnail("clip-id").await?.is_none());
        finish(server).await
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn thumbnail_invalid_metadata_or_external_host_never_reaches_cdn() -> Result<()> {
        let link = Some("https://lh3.googleusercontent.com/d/clip-id=s220");
        let mut wrong_id = metadata(true, link);
        wrong_id["id"] = json!("wrong-id");
        let mut trashed = metadata(true, link);
        trashed["trashed"] = json!(true);
        let mut non_video = metadata(true, link);
        non_video["mimeType"] = json!("image/jpeg");
        let mut missing = metadata(true, link);
        missing.as_object_mut().unwrap().remove("trashed");
        let bad = vec![
            Reply::metadata(wrong_id),
            Reply::metadata(trashed),
            Reply::metadata(non_video),
            Reply::metadata(missing),
            Reply::metadata(metadata(true, Some("https://evil.example/d/clip-id"))),
            Reply::metadata(metadata(false, link)),
        ];
        let count = bad.len();
        let (client, _dir, server) = local_client(bad).await?;
        for _ in 0..count {
            let error = client.fetch_video_thumbnail("clip-id").await.unwrap_err();
            assert!(!error.to_string().contains("https://"));
        }
        finish(server).await
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn thumbnail_missing_or_revoked_local_grant_stops_before_network() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let missing = DriveClient::new(
            "mock-thumbnail",
            None,
            "drive.file",
            dir.path().join("empty"),
        )?;
        assert!(missing.fetch_video_thumbnail("../clip-id").await.is_err());
        assert!(missing.fetch_video_thumbnail("clip-id").await.is_err());
        let bound = missing.bind_session(uuid::Uuid::new_v4())?;
        assert!(bound.fetch_video_thumbnail("clip-id").await.is_err());
        let (client, _dir, server) = local_client(Vec::new()).await?;
        std::fs::remove_file(&client.0.token_path)?;
        assert!(client.fetch_video_thumbnail("clip-id").await.is_err());
        assert!(client
            .ensure_video_thumbnail_hint("clip-id", &[])
            .await
            .is_err());
        finish(server).await
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn thumbnail_rejects_forbidden_metadata_oversize_redirect_and_wrong_media() -> Result<()>
    {
        let link = Some("https://lh3.googleusercontent.com/d/clip-id=s220");
        let mut forbidden = Reply::metadata(metadata(true, link));
        forbidden.status = "403 Forbidden";
        let mut oversized_metadata = Reply::metadata(metadata(true, link));
        oversized_metadata.declared_length = Some(MAX_THUMBNAIL_METADATA + 1);
        let mut oversized_image =
            Reply::cdn("GET /d/clip-id=s220 ", "200 OK", "image/jpeg", Vec::new());
        oversized_image.declared_length = Some(MAX_THUMBNAIL_BYTES + 1);
        let mut redirect = Reply::cdn(
            "GET /d/clip-id=s220 ",
            "302 Found",
            "image/jpeg",
            Vec::new(),
        );
        redirect.headers =
            "Location: http://127.0.0.1:9/thumbnail-redirect-not-followed\r\n".into();
        let script = vec![
            forbidden,
            oversized_metadata,
            Reply::metadata(metadata(true, link)),
            oversized_image,
            Reply::metadata(metadata(true, link)),
            redirect,
            Reply::metadata(metadata(true, link)),
            Reply::cdn("GET /d/clip-id=s220 ", "200 OK", "video/mp4", vec![0, 1, 2]),
            Reply::metadata(metadata(true, link)),
            Reply::cdn(
                "GET /d/clip-id=s220 ",
                "200 OK",
                "image/jpeg",
                vec![0xff, 0xd8, 0xff, 0],
            ),
        ];
        let (client, _dir, server) = local_client(script).await?;
        for _ in 0..6 {
            assert!(client.fetch_video_thumbnail("clip-id").await.is_err());
        }
        finish(server).await
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn thumbnail_hint_skips_existing_and_patches_only_same_file_metadata() -> Result<()> {
        let jpeg = image_bytes(image::ImageFormat::Jpeg, 320)?;
        let script = vec![
            Reply::metadata(metadata(true, None)),
            Reply::metadata(metadata(false, None)),
            Reply::patch(metadata(false, None), &jpeg),
        ];
        let (client, _dir, server) = local_client(script).await?;
        client.ensure_video_thumbnail_hint("clip-id", &jpeg).await?;
        client.ensure_video_thumbnail_hint("clip-id", &jpeg).await?;
        finish(server).await
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn thumbnail_hint_rejects_invalid_input_without_patch() -> Result<()> {
        let too_small = image_bytes(image::ImageFormat::Jpeg, 120)?;
        let png = image_bytes(image::ImageFormat::Png, 320)?;
        let script = vec![
            Reply::metadata(metadata(false, None)),
            Reply::metadata(metadata(false, None)),
            Reply::metadata(metadata(false, None)),
        ];
        let (client, _dir, server) = local_client(script).await?;
        assert!(client
            .ensure_video_thumbnail_hint("clip-id", &too_small)
            .await
            .is_err());
        assert!(client
            .ensure_video_thumbnail_hint("clip-id", &png)
            .await
            .is_err());
        assert!(client
            .ensure_video_thumbnail_hint("clip-id", &vec![0; MAX_THUMBNAIL_BYTES + 1])
            .await
            .is_err());
        finish(server).await
    }
}

#[cfg(test)]
mod drive_only_verification_tests {
    use super::*;
    #[test]
    fn only_exact_provider_hash_and_file_identity_authorize_cleanup() {
        let expected = "a".repeat(64);
        let mut file: DriveFile = serde_json::from_value(serde_json::json!({
            "id": "clip-id", "parents": ["target"], "size": "123", "trashed": false,
            "mimeType": "video/mp4", "sha256Checksum": expected.clone()
        }))
        .unwrap();
        assert!(verify_remote_sha256(&file, "clip-id", "target", 123, &expected).is_ok());
        assert!(verify_remote_sha256(&file, "other", "target", 123, &expected).is_err());
        assert!(verify_remote_sha256(&file, "clip-id", "other", 123, &expected).is_err());
        assert!(verify_remote_sha256(&file, "clip-id", "target", 124, &expected).is_err());
        file.trashed = Some(true);
        assert!(verify_remote_sha256(&file, "clip-id", "target", 123, &expected).is_err());
        file.trashed = None;
        assert!(verify_remote_sha256(&file, "clip-id", "target", 123, &expected).is_err());
        file.trashed = Some(false);
        file.parents.push("unexpected-parent".into());
        assert!(verify_remote_sha256(&file, "clip-id", "target", 123, &expected).is_err());
        file.parents.pop();
        file.sha256_checksum = None;
        assert!(verify_remote_sha256(&file, "clip-id", "target", 123, &expected).is_err());
        file.sha256_checksum = Some("b".repeat(64));
        assert!(verify_remote_sha256(&file, "clip-id", "target", 123, &expected).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_flow_rejects_broad_drive_scope() {
        assert!(DriveClient::new("mock", None, "drive", PathBuf::from("nonexistent")).is_err());
        assert!(DriveClient::new(
            "mock",
            None,
            "https://www.googleapis.com/auth/drive",
            PathBuf::from("nonexistent")
        )
        .is_err());
        assert!(DriveClient::new("mock", None, "drive.file", PathBuf::from("nonexistent")).is_ok());
    }

    #[test]
    fn picker_callback_requires_original_state_and_single_valid_id() -> Result<()> {
        assert!(
            matches!(parse_callback_path("/oauth2callback?state=nonce&code=sample&picked_file_ids=folder-123", 1234, "nonce")?,
            Callback::Code(_, Some(ref id)) if id == "folder-123")
        );
        for invalid in [
            "/oauth2callback?state=wrong&code=sample&picked_file_ids=folder-123",
            "/oauth2callback?state=nonce&state=nonce&code=sample&picked_file_ids=folder-123",
            "/oauth2callback?state=nonce&code=sample&picked_file_ids=first%2Csecond",
            "/oauth2callback?state=nonce&code=sample&picked_file_ids=first&picked_file_ids=second",
            "/oauth2callback?state=nonce&code=sample&picked_file_ids=bad%2Fpath",
        ] {
            assert!(matches!(
                parse_callback_path(invalid, 1234, "nonce")?,
                Callback::Ignore
            ));
        }
        assert!(matches!(
            parse_callback_path(
                "/oauth2callback?state=nonce&error=access_denied",
                1234,
                "nonce"
            )?,
            Callback::Denied
        ));
        Ok(())
    }

    #[test]
    fn upload_session_uses_only_the_google_api_host_and_upload_endpoint() -> Result<()> {
        let valid =
            "https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&upload_id=test";
        assert!(validate_session(valid).is_ok());
        assert!(validate_session(
            &valid.replace("www.googleapis.com", "www.googleapis.com.evil.example")
        )
        .is_err());
        assert!(validate_session(&valid.replace("https", "http")).is_err());
        assert!(validate_session(
            &valid.replace("www.googleapis.com", "someone@www.googleapis.com")
        )
        .is_err());
        assert!(validate_session(&valid.replace("/upload", "")).is_err());
        Ok(())
    }
    #[test]
    fn drive_ranges_require_the_initial_span() -> Result<()> {
        assert_eq!(range_offset(None, 42)?, 0);
        assert_eq!(range_offset(Some("bytes=0-20"), 42)?, 21);
        assert!(range_offset(Some("bytes=1-20"), 42).is_err());
        assert!(range_offset(Some("bytes=0-60"), 42).is_err());
        Ok(())
    }

    #[test]
    fn resume_retry_budget_is_not_reset_by_oscillating_or_terminal_offsets() {
        let mut high = 0;
        let mut attempt = 0;
        assert!(!account_resume_progress(
            &mut high,
            &mut attempt,
            50,
            100,
            false
        ));
        for (i, offset) in [0, 50, 0, 50, 0, 50].into_iter().enumerate() {
            assert!(account_resume_progress(
                &mut high,
                &mut attempt,
                offset,
                100,
                false
            ));
            assert_eq!(attempt, (i + 1) as u32);
        }
        assert_eq!(attempt, MAX_ATTEMPTS);
        assert!(!account_resume_progress(
            &mut high,
            &mut attempt,
            75,
            100,
            false
        ));
        assert_eq!(attempt, 0);
        assert!(account_resume_progress(
            &mut high,
            &mut attempt,
            100,
            100,
            true
        ));
        assert!(account_resume_progress(
            &mut high,
            &mut attempt,
            100,
            100,
            true
        ));
        assert_eq!(attempt, 2);
    }

    #[tokio::test]
    async fn local_mock_checks_resume_and_checkpoint_recovery_without_live_drive() -> Result<()> {
        timeout(Duration::from_secs(12), async {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
            let origin = Url::parse(&format!("http://{}", listener.local_addr()?))?;
            let session = origin.join("/upload/drive/v3/files?uploadType=resumable&upload_id=mock")?;
            let complete = json!({"id":"clip-id","parents":["clips-parent"],"size":"131072","trashed":false}).to_string();
            let server = tokio::spawn(async move {
                let script = [
                    ("GET /drive/v3/files/generateIds?", "", "200 OK", "", r#"{"ids":["clip-id"]}"#.to_owned()),
                    ("GET /drive/v3/files/clip-id?", "", "404 Not Found", "", String::new()),
                    ("POST /upload/drive/v3/files?", "", "200 OK", "session", String::new()),
                    ("PUT /upload/drive/v3/files?", "bytes 0-131071/131072", "503 Service Unavailable", "", String::new()),
                    ("PUT /upload/drive/v3/files?", "bytes */131072", "308 Resume Incomplete", "Range: bytes=0-65535\r\n", String::new()),
                    ("PUT /upload/drive/v3/files?", "bytes 65536-131071/131072", "200 OK", "", complete.clone()),
                    ("GET /drive/v3/files/clip-id?", "", "200 OK", "", complete),
                    ("GET /drive/v3/about?", "", "200 OK", "", r#"{"user":{"displayName":"Mock Account","emailAddress":"clip-test@example.test"}}"#.to_owned()),
                    ("GET /drive/v3/files?", "", "200 OK", "", r#"{"files":[{"id":"folder-id","name":"Folder 1"}],"nextPageToken":"continue"}"#.to_owned()),
                    ("GET /drive/v3/files?", "", "200 OK", "", r#"{"files":[{"id":"folder-2","name":"Folder 2"}]}"#.to_owned()),
                    ("GET /drive/v3/about?", "", "200 OK", "", r#"{"user":{"permissionId":"mock-account-id"}}"#.to_owned()),
                    ("GET /drive/v3/files/picked-folder?", "", "200 OK", "", r#"{"id":"picked-folder","name":"Picked","mimeType":"application/vnd.google-apps.folder","trashed":false,"capabilities":{"canAddChildren":true}}"#.to_owned()),
                    ("GET /drive/v3/files/picked-folder?", "", "200 OK", "", r#"{"id":"wrong-folder","name":"Wrong","mimeType":"application/vnd.google-apps.folder","trashed":false,"capabilities":{"canAddChildren":true}}"#.to_owned()),
                    ("GET /drive/v3/files/private-folder/permissions?", "", "200 OK", "", r#"{"permissions":[{"type":"user","role":"owner"}],"nextPageToken":"second"}"#.to_owned()),
                    ("GET /drive/v3/files/private-folder/permissions?", "", "200 OK", "", r#"{"permissions":[{"type":"group","role":"reader"}]}"#.to_owned()),
                    ("GET /drive/v3/files/public-folder/permissions?", "", "200 OK", "", r#"{"permissions":[{"type":"user","role":"owner"}],"nextPageToken":"second"}"#.to_owned()),
                    ("GET /drive/v3/files/public-folder/permissions?", "", "200 OK", "", r#"{"permissions":[{"type":"anyone","role":"reader"}]}"#.to_owned()),
                    ("GET /drive/v3/files/unreadable-folder/permissions?", "", "403 Forbidden", "", String::new()),
                    ("GET /drive/v3/files/empty-folder/permissions?", "", "200 OK", "", r#"{"permissions":[]}"#.to_owned()),
                    ("GET /drive/v3/files/unknown-folder/permissions?", "", "200 OK", "", r#"{"permissions":[{"type":"unknown","role":"reader"}]}"#.to_owned()),
                    ("GET /drive/v3/files/malformed-folder/permissions?", "", "200 OK", "", r#"{"permissions":[{"role":"reader"}]}"#.to_owned()),
                    ("GET /drive/v3/files/published-folder/permissions?", "", "200 OK", "", r#"{"permissions":[{"type":"user","role":"publishedReader","view":"published"}]}"#.to_owned()),
                    ("GET /drive/v3/files/repeated-folder/permissions?", "", "200 OK", "", r#"{"permissions":[{"type":"user","role":"owner"}],"nextPageToken":"second"}"#.to_owned()),
                    ("GET /drive/v3/files/repeated-folder/permissions?", "", "200 OK", "", r#"{"permissions":[],"nextPageToken":"second"}"#.to_owned()),
                    ("GET /drive/v3/files/clip-id?", "", "200 OK", "", r#"{"id":"clip-id","parents":["clips-parent"],"size":"131072","trashed":false,"webViewLink":"https://drive.google.com/file/d/clip-id/view"}"#.to_owned()),
                ];
                for (prefix, span, status, extra, body) in script {
                    let (mut stream, _) = listener.accept().await?;
                    let mut request = Vec::new();
                    let mut part = [0; 8192];
                    let header_end = loop {
                        let count = stream.read(&mut part).await?;
                        ensure!(count > 0 && request.len() <= 150_000, "Mock upload request was incomplete.");
                        request.extend_from_slice(&part[..count]);
                        if let Some(position) = request.windows(4).position(|w| w == b"\r\n\r\n") { break position + 4; }
                    };
                    let head = std::str::from_utf8(&request[..header_end])?.to_owned();
                    assert!(head.starts_with(prefix), "Unexpected mock request start");
                    assert!(head.to_ascii_lowercase().contains("authorization: bearer clip-mock-access"));
                    if !span.is_empty() {
                        assert!(head.to_ascii_lowercase().contains(&format!("content-range: {span}")));
                    }
                    let body_len: usize = head.lines().filter_map(|line| line.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .map_or(Ok(0), |(_, v)| v.trim().parse())?;
                    while request.len() < header_end + body_len {
                        let count = stream.read(&mut part).await?;
                        ensure!(count > 0 && request.len() <= 150_000, "Mock upload body was incomplete.");
                        request.extend_from_slice(&part[..count]);
                    }
                    let body_in = &request[header_end..header_end + body_len];
                    if prefix.starts_with("POST") {
                        let meta: serde_json::Value = serde_json::from_slice(body_in)?;
                        assert_eq!(meta["id"], "clip-id");
                        assert_eq!(meta["parents"][0], "clips-parent");
                    }
                    if span == "bytes */131072" { assert!(body_in.is_empty()); }
                    if span == "bytes 65536-131071/131072" {
                        assert_eq!(body_in, &[7u8; 65536]);
                    }
                    let headers = if extra == "session" { format!("Location: {session}\r\n") } else { extra.to_owned() };
                    let reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len());
                    stream.write_all(reply.as_bytes()).await?;
                }
                Ok::<_, anyhow::Error>(())
            });
            let work = tempfile::tempdir()?;
            let mut client = DriveClient::new("mock-desktop", None, "drive.file", work.path().join("token"))?;
            let inner = Arc::get_mut(&mut client.0).context("Mock client unexpectedly shared")?;
            inner.test_origin = Some(origin);
            inner.http = Client::builder().no_proxy().redirect(redirect::Policy::none()).build()?;
            *inner.access.get_mut() = Some(Access { secret: "clip-mock-access".into(), expires_at: Instant::now() + Duration::from_secs(60), session: None });
            let clip = work.path().join("clip.mp4");
            tokio::fs::write(&clip, vec![7u8; 131072]).await?;
            let mut history = Vec::new();
            let mut state = UploadState::default();
            let id = client.upload(&clip, "clips-parent", &mut state, |s| {
                history.push(serde_json::to_string(s)?);
                Ok(())
            }).await?;
            assert_eq!(id, "clip-id");
            assert!(state.uploaded && state.session_url.is_none());
            assert_eq!(state.bytes_done, 131_072);
            assert_eq!(history.len(), 4);
            let earlier: UploadState = serde_json::from_str(&history[0])?;
            assert_eq!(earlier.file_id.as_deref(), Some("clip-id"));
            assert!(earlier.session_url.is_none() && !earlier.uploaded);
            let session: UploadState = serde_json::from_str(&history[1])?;
            assert!(session.session_url.is_some() && !session.uploaded);
            let partial: UploadState = serde_json::from_str(&history[2])?;
            assert_eq!(partial.bytes_done, 65_536);
            assert!(!partial.uploaded && partial.session_url.is_some());
            // Simulate process exit after upload but before marking queue success.
            let mut resumed = partial;
            let resolved = client.upload(&clip, "clips-parent", &mut resumed, |_| Ok(())).await?;
            assert_eq!(resolved, id);
            assert!(resumed.uploaded && resumed.session_url.is_none());
            let account = client.account_label().await?;
            assert_eq!(account, "Mock Account (clip-test@example.test)");
            let first = crate::drive_folders::list_folder_page(&client, "root", "Folder", None).await?;
            assert_eq!(first.folders[0].id, "folder-id");
            assert_eq!(first.next_page_token.as_deref(), Some("continue"));
            let second = crate::drive_folders::list_folder_page(&client, "root", "Folder", first.next_page_token.as_deref()).await?;
            assert_eq!(second.folders[0].id, "folder-2");
            assert!(second.next_page_token.is_none());
            assert_eq!(client.account_permission_id("clip-mock-access").await?, "mock-account-id");
            assert_eq!(crate::drive_folders::folder_metadata(&client, "picked-folder").await?.id, "picked-folder");
            assert!(crate::drive_folders::folder_metadata(&client, "picked-folder").await.is_err());
            client.require_non_public_destination("private-folder").await?;
            for id in ["public-folder", "unreadable-folder", "empty-folder", "unknown-folder", "malformed-folder", "published-folder", "repeated-folder"] {
                assert!(client.require_non_public_destination(id).await.is_err(), "Unverifiable/public destination was accepted: {id}");
            }
            // Link lookup must be only the GET above; the scripted server rejects POST permissions.
            assert_eq!(client.link_for("clip-id").await?, "https://drive.google.com/file/d/clip-id/view");
            server.await??;
            Ok::<_, anyhow::Error>(())
        }).await.context("Mock Drive protocol timed out")??;
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn stale_queued_session_refuses_new_account_before_any_network() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("token.bin");
        let client = DriveClient::new("mock", None, "drive.file", path.clone())?;
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        let make = |session| StoredToken {
            client_id: "mock".into(),
            scope: "https://www.googleapis.com/auth/drive.file".into(),
            refresh_token: "mock-token".into(),
            session: Some(session),
        };
        save_token(&path, &make(first))?;
        let bound = client.bind_session(first)?;
        assert_eq!(bound.session_id()?, Some(first));
        save_token(&path, &make(second))?;
        let error = bound
            .token(false)
            .await
            .err()
            .context("stale authorization unexpectedly accepted")?;
        assert!(error.to_string().contains("authorization changed"));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn refresh_preserves_bound_session_and_migrates_legacy_token() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("token.bin");
        let client = DriveClient::new("mock", None, "drive.file", path.clone())?;
        save_token(
            &path,
            &StoredToken {
                client_id: "mock".into(),
                scope: "https://www.googleapis.com/auth/drive.file".into(),
                refresh_token: "legacy-token".into(),
                session: None,
            },
        )?;
        let issue = |refresh| GoogleToken {
            access_token: "mock-access".into(),
            expires_in: 3600,
            refresh_token: refresh,
            scope: None,
        };
        client.accept_token(issue(None), Some("legacy-token"), None)?;
        let session = client.session_id()?.context("migration failed")?;
        client.accept_token(
            issue(Some("rotated-token".into())),
            Some("legacy-token"),
            Some(session),
        )?;
        assert_eq!(client.session_id()?, Some(session));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn refresh_token_disk_storage_is_dpapi_protected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("token.bin");
        let fixture = StoredToken {
            client_id: "mock".into(),
            scope: "drive.file".into(),
            refresh_token: "mock-test-token".into(),
            session: Some(uuid::Uuid::new_v4()),
        };
        save_token(&path, &fixture)?;
        let raw = std::fs::read(&path)?;
        assert!(!raw
            .windows(fixture.refresh_token.len())
            .any(|part| part == fixture.refresh_token.as_bytes()));
        let read = read_token(&path)?.context("Missing mock token")?;
        assert_eq!(read.refresh_token, fixture.refresh_token);
        Ok(())
    }
}

fn browser_auth_uri(auth: &url::Url) -> anyhow::Result<String> {
    anyhow::ensure!(
        auth.scheme() == "https"
            && auth.host_str() == Some("accounts.google.com")
            && auth.port().is_none()
            && auth.username().is_empty()
            && auth.password().is_none()
            && auth.path() == "/o/oauth2/v2/auth",
        "Unexpected Google sign-in URL."
    );
    Ok(auth.as_str().to_owned())
}
#[cfg(test)]
mod browser_sign_in_tests {
    #[test]
    fn only_google_auth_urls_open_in_default_browser() {
        let valid=url::Url::parse("https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A1234").expect("fixture");
        assert!(super::browser_auth_uri(&valid)
            .expect("edge URL")
            .starts_with("https://accounts.google.com/"));
        let bad = url::Url::parse("https://accounts.google.com.evil.example/o/oauth2/v2/auth")
            .expect("fixture");
        assert!(super::browser_auth_uri(&bad).is_err());
    }
}

fn open_browser_for_auth(auth: &url::Url) -> anyhow::Result<()> {
    use std::ptr::null;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let op: Vec<u16> = "open".encode_utf16().chain([0]).collect();
    let uri: Vec<u16> = browser_auth_uri(auth)?.encode_utf16().chain([0]).collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            uri.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    anyhow::ensure!(
        (result as usize) > 32,
        "Default browser could not handle the sign-in link."
    );
    Ok(())
}

#[cfg(test)]
mod smooth_auth_tests {
    #[test]
    fn sign_in_messages_do_not_leak_provider_payloads() {
        let cases = [
            (
                "Google sign-in expired after 5 minutes secret=abc123",
                "timed out",
            ),
            (
                "Google OAuth token exchange failed (400) secret=abc123",
                "rejected",
            ),
            (
                "Google Drive sign-in was cancelled secret=abc123",
                "cancelled",
            ),
            ("https://example.test/?token=abc123", "could not finish"),
        ];
        for (error, expected) in cases {
            let text = super::sign_in_message(&anyhow::anyhow!(error));
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("abc123"));
        }
    }
}

#[cfg(test)]
#[test]
fn drive_error_reasons_are_typed_and_never_echo_provider_messages() {
    assert_eq!(
        classify_drive_reason(StatusCode::FORBIDDEN, &["storageQuotaExceeded"]),
        Some(UploadIssue::StorageQuota)
    );
    assert_eq!(
        classify_drive_reason(StatusCode::FORBIDDEN, &["userRateLimitExceeded"]),
        Some(UploadIssue::RateLimited)
    );
    assert_eq!(
        classify_drive_reason(StatusCode::FORBIDDEN, &["unknown-private-provider-reason"]),
        Some(UploadIssue::Permission)
    );
    assert_eq!(
        classify_drive_reason(StatusCode::TOO_MANY_REQUESTS, &[]),
        Some(UploadIssue::RateLimited)
    );
}
