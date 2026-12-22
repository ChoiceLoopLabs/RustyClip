//! Google Drive folder URL routing, paginated My Drive browsing and subfolder creation.
use anyhow::{bail, ensure, Context, Result};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashSet,
    io::{self, Write as _},
};
use url::Url;

use crate::uploader::{checked, valid_id, DriveClient};

const FOLDER: &str = "application/vnd.google-apps.folder";
const PAGE_SIZE: usize = 18;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DriveFolder {
    pub id: String,
    pub name: String,
}

/// Accept a bare folder ID, the My Drive literal 'root' or a Google Drive folder URL.
pub fn parse_folder_id(s: &str) -> Result<String> {
    let s = s.trim();
    if valid_id(s) {
        return Ok(s.to_owned());
    }
    let url = Url::parse(s)
        .map_err(|_| anyhow::anyhow!("Enter a Drive folder ID or HTTPS folder link."))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str() == Some("drive.google.com")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "Only HTTPS drive.google.com folder links are supported."
    );
    let segments: Vec<_> = url
        .path_segments()
        .context("Drive folder link has no path")?
        .collect();
    if let Some(position) = segments.iter().position(|&s| s == "folders") {
        let id = segments
            .get(position + 1)
            .filter(|id| valid_id(id))
            .context("Drive folder link does not contain a valid folder ID")?;
        ensure!(
            segments[position + 2..].iter().all(|s| s.is_empty()),
            "Unexpected Drive folder URL path."
        );
        return Ok((*id).to_owned());
    }
    if url.path() == "/open" {
        let mut ids = url
            .query_pairs()
            .filter_map(|(key, value)| (key == "id").then_some(value));
        let id = ids
            .next()
            .filter(|id| valid_id(id))
            .context("Drive link has no valid ID")?;
        ensure!(ids.next().is_none(), "Drive link has multiple IDs.");
        return Ok(id.into_owned());
    }
    if url.path().trim_end_matches('/').ends_with("/my-drive") {
        return Ok("root".to_owned());
    }
    bail!("This is not a Google Drive folder link.")
}

fn escape_query(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

fn folder_name(name: &str) -> Result<&str> {
    let name = name.trim();
    ensure!(
        !name.is_empty() && name.chars().count() <= 150 && !name.chars().any(unsafe_for_console),
        "Choose a folder name of 1–150 characters with no control characters."
    );
    Ok(name)
}

fn unsafe_for_console(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn display_name(name: &str) -> String {
    name.chars()
        .map(|c| if unsafe_for_console(c) { '�' } else { c })
        .take(180)
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FolderPage {
    #[serde(default)]
    files: Vec<DriveFolder>,
    next_page_token: Option<String>,
    #[serde(default)]
    incomplete_search: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct FolderListing {
    pub folders: Vec<DriveFolder>,
    pub next_page_token: Option<String>,
}

fn listing_query(parent: &str, name: Option<(&str, bool)>) -> Result<String> {
    ensure!(valid_id(parent), "Invalid Google Drive parent folder ID.");
    let mut query = format!(
        "mimeType = '{FOLDER}' and trashed = false and '{}' in parents",
        escape_query(parent)
    );
    if let Some((name, exact)) = name {
        let operator = if exact { "=" } else { "contains" };
        query.push_str(&format!(" and name {operator} '{}'", escape_query(name)));
    }
    Ok(query)
}

async fn fetch_page(
    client: &DriveClient,
    query: &str,
    page_token: Option<&str>,
) -> Result<FolderListing> {
    let mut req = client.request(Method::GET, "files").query(&[
        ("q", query),
        ("fields", "nextPageToken,incompleteSearch,files(id,name)"),
        ("orderBy", "name_natural"),
        ("pageSize", "100"),
        ("spaces", "drive"),
        ("corpora", "user"),
    ]);
    if let Some(token) = page_token {
        ensure!(
            !token.is_empty() && token.len() <= 4096 && !token.chars().any(unsafe_for_console),
            "This Drive page token is invalid; go back to the first page."
        );
        req = req.query(&[("pageToken", token)]);
    }
    let response = client.authorized(req).await?;
    let page: FolderPage = checked(response, "list My Drive folders")?
        .json()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        !page.incomplete_search,
        "Google Drive returned an incomplete folder listing."
    );
    ensure!(
        page.files.iter().all(|f| valid_id(&f.id)),
        "Google Drive returned an invalid folder ID."
    );
    ensure!(
        page.next_page_token.as_deref().is_none() || page.next_page_token.as_deref() != page_token,
        "Google Drive repeated a folder page token."
    );
    Ok(FolderListing {
        folders: page.files,
        next_page_token: page.next_page_token.filter(|token| !token.is_empty()),
    })
}

/// Return one page of immediate subfolders. Drive's name filter is a prefix search.
/// This requests no new consent; the user explicitly connects the Drive account first.
pub async fn list_folder_page(
    client: &DriveClient,
    parent: &str,
    search: &str,
    page_token: Option<&str>,
) -> Result<FolderListing> {
    let search = search.trim();
    let name = if search.is_empty() {
        None
    } else {
        Some((folder_name(search)?, false))
    };
    let query = listing_query(parent, name)?;
    fetch_page(client, &query, page_token).await
}

async fn children(
    client: &DriveClient,
    parent: &str,
    name: Option<&str>,
) -> Result<Vec<DriveFolder>> {
    let query = listing_query(parent, name.map(|n| (n, true)))?;
    let mut token: Option<String> = None;
    let mut used = HashSet::new();
    let mut output = Vec::new();
    // Bound pagination just as the destination ACL checker does. A provider
    // returning endlessly distinct page tokens must not trap the upload worker.
    for _ in 0..100 {
        let page = fetch_page(client, &query, token.as_deref()).await?;
        output.extend(page.folders);
        if let Some(next) = page.next_page_token {
            ensure!(
                used.insert(next.clone()),
                "Google Drive repeated a folder page token."
            );
            token = Some(next);
        } else {
            return Ok(output);
        }
    }
    bail!("Google Drive folder listing exceeds the verification limit.")
}

pub async fn create_subfolder(
    client: &DriveClient,
    parent: &str,
    name: &str,
) -> Result<DriveFolder> {
    ensure!(valid_id(parent), "Invalid Google Drive parent folder ID.");
    let name = folder_name(name)?;
    let response = client
        .authorized(
            client
                .request(Method::POST, "files")
                .query(&[("fields", "id,name")])
                .json(&json!({"mimeType": FOLDER, "name": name, "parents": [parent]})),
        )
        .await?;
    let folder: DriveFolder = checked(response, "create a subfolder")?
        .json()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        valid_id(&folder.id),
        "Google Drive returned an invalid new folder ID."
    );
    Ok(folder)
}

/// Reuse a matching folder or create it once when a routing worker needs it.
/// Deliberately never changes the destination folder's own sharing.
pub async fn resolve_subfolder(
    client: &DriveClient,
    parent: &str,
    name: &str,
) -> Result<DriveFolder> {
    let name = folder_name(name)?;
    let existing = children(client, parent, Some(name)).await?;
    if let Some(found) = existing.into_iter().min_by(|a, b| a.id.cmp(&b.id)) {
        return Ok(found);
    }
    create_subfolder(client, parent, name).await
}

pub async fn folder_metadata(client: &DriveClient, id: &str) -> Result<DriveFolder> {
    ensure!(valid_id(id), "Invalid Google Drive folder ID.");
    let response = client
        .authorized(
            client
                .request(Method::GET, &format!("files/{id}"))
                .query(&[(
                    "fields",
                    "id,name,mimeType,trashed,capabilities(canAddChildren)",
                )]),
        )
        .await?;
    decode_folder_metadata(response, id).await
}

pub(crate) async fn decode_folder_metadata(
    response: reqwest::Response,
    requested: &str,
) -> Result<DriveFolder> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Info {
        id: String,
        name: String,
        mime_type: String,
        #[serde(default)]
        trashed: bool,
        capabilities: Capabilities,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Capabilities {
        #[serde(default)]
        can_add_children: bool,
    }
    let data: Info = checked(response, "open the selected folder")?
        .json()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        data.mime_type == FOLDER && !data.trashed && data.capabilities.can_add_children,
        "That ID must refer to a writable Google Drive folder that isn't in the trash."
    );
    ensure!(
        valid_id(&data.id) && (requested == "root" || data.id == requested),
        "Google Drive returned an invalid folder ID."
    );
    Ok(DriveFolder {
        id: data.id,
        name: data.name,
    })
}

/// Open Google's official Desktop Picker and preserve the current grant unless
/// the selected folder is verified writable under the same Google account.
pub async fn pick_existing_folder(client: &DriveClient) -> Result<Option<DriveFolder>> {
    client.pick_folder().await
}

/// Standalone console picker. EOF or Q cancels without changing the saved destination.
/// Sign-in happens only after the user deliberately opens this picker.
pub async fn browse(client: &DriveClient) -> Result<Option<DriveFolder>> {
    println!("Connecting to Google Drive. Complete browser sign-in if prompted.");
    client.sign_in().await?;
    let mut trail = vec![DriveFolder {
        id: "root".to_owned(),
        name: "My Drive".to_owned(),
    }];
    'directory: loop {
        let current = trail
            .last()
            .cloned()
            .context("Folder picker has no active directory")?;
        let folders = children(client, &current.id, None).await?;
        let last_page = folders.len().saturating_sub(1) / PAGE_SIZE;
        let mut page = 0;
        loop {
            let location = trail
                .iter()
                .map(|f| display_name(&f.name))
                .collect::<Vec<_>>()
                .join(" / ");
            println!("\n{location} (page {}/{})", page + 1, last_page + 1);
            let low = page * PAGE_SIZE;
            let high = (low + PAGE_SIZE).min(folders.len());
            if high == 0 {
                println!("  No visible subfolders.");
            }
            for (index, folder) in folders[low..high].iter().enumerate() {
                println!("  {:>2}. {}", index + 1, display_name(&folder.name));
            }
            println!("S = use this folder   U = parent   C = create   L = paste link/ID");
            println!("N / P = next / previous page   Q = cancel");
            let Some(answer) = prompt("Choose: ").await? else {
                return Ok(None);
            };
            match answer.trim().to_ascii_lowercase().as_str() {
                "s" => match folder_metadata(client, &current.id).await {
                    Ok(folder) => return Ok(Some(folder)),
                    Err(error) => println!("{error:#}"),
                },
                "u" if trail.len() > 1 => {
                    trail.pop();
                    continue 'directory;
                }
                "n" if page < last_page => page += 1,
                "p" if page > 0 => page -= 1,
                "q" => return Ok(None),
                "c" => {
                    let Some(name) = prompt("Subfolder name (blank cancels): ").await? else {
                        return Ok(None);
                    };
                    if !name.trim().is_empty() {
                        match resolve_subfolder(client, &current.id, &name).await {
                            Ok(folder) => {
                                trail.push(folder);
                                continue 'directory;
                            }
                            Err(error) => println!("{error:#}"),
                        }
                    }
                }
                "l" => {
                    let Some(link) = prompt("Google Drive folder ID or URL: ").await? else {
                        return Ok(None);
                    };
                    match parse_folder_id(&link) {
                        Ok(id) => match folder_metadata(client, &id).await {
                            Ok(folder) => return Ok(Some(folder)),
                            Err(error) => println!("{error:#}"),
                        },
                        Err(error) => println!("{error:#}"),
                    }
                }
                "u" | "n" | "p" => println!("No further entries in that direction."),
                numeric => {
                    if let Some(index) = numeric
                        .parse::<usize>()
                        .ok()
                        .filter(|i| (1..=high - low).contains(i))
                    {
                        trail.push(folders[low + index - 1].clone());
                        continue 'directory;
                    }
                    println!("Enter a visible folder number or one of the shortcuts.");
                }
            }
        }
    }
}

async fn prompt(label: &'static str) -> Result<Option<String>> {
    tokio::task::spawn_blocking(move || {
        print!("{label}");
        io::stdout().flush()?;
        let mut s = String::new();
        if io::stdin().read_line(&mut s)? == 0 {
            Ok(None)
        } else {
            Ok(Some(s.trim().to_owned()))
        }
    })
    .await
    .context("The folder picker's console closed unexpectedly")?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_canonical_folder_links_and_id() -> Result<()> {
        assert_eq!(parse_folder_id("abc_-123")?, "abc_-123");
        assert_eq!(
            parse_folder_id("https://drive.google.com/drive/u/0/folders/abc_123?usp=sharing")?,
            "abc_123"
        );
        assert_eq!(
            parse_folder_id("https://drive.google.com/open?id=abc_123")?,
            "abc_123"
        );
        assert_eq!(
            parse_folder_id("https://drive.google.com/drive/u/0/my-drive")?,
            "root"
        );
        assert!(parse_folder_id("https://drive.google.com.evil.example/folders/a").is_err());
        assert!(parse_folder_id("https://drive.google.com@evil.example/folders/a").is_err());
        assert!(parse_folder_id("https://drive.google.com/file/d/a/view").is_err());
        assert!(parse_folder_id("https://drive.google.com/folders/bad%20id").is_err());
        assert!(parse_folder_id("https://drive.google.com/open?id=a&id=b").is_err());
        Ok(())
    }
    #[test]
    fn quoted_folder_names_are_escaped_for_drive_queries() {
        assert_eq!(escape_query("Dubs's \\ Clips"), "Dubs\\'s \\\\ Clips");
        assert!(folder_name("abc\u{202e}").is_err());
        assert!(folder_name("   ").is_err());
    }
}
