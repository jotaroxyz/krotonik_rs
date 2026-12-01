//! Google Drive integration.
//!
//! Port of `src/modules/google/index.ts` onto a small Drive REST client. A generated Drive
//! crate would add indirection without improving on what this module needs: bounded requests,
//! cancellation on shutdown, a recursively discovered snapshot, streaming media and resumable
//! uploads.
//!
//! The root folder is a source constant, exactly like the TypeScript bot.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use indexmap::{IndexMap, IndexSet};
use serde::Deserialize;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;

use crate::logger::root;
use crate::modules::{BotContext, Module};

pub const FOLDER_ID: &str = "136-UCoinRP_qsKiESt_u6iki7GwJIbGu";
const API: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD_API: &str = "https://www.googleapis.com/upload/drive/v3/files";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SCAN_TIMEOUT: Duration = Duration::from_secs(120);
const SYNC_INTERVAL: Duration = Duration::from_secs(30 * 60);
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const SHORTCUT_MIME: &str = "application/vnd.google-apps.shortcut";

#[derive(Deserialize)]
struct ApiFile {
    id: Option<String>,
    name: Option<String>,
    #[serde(rename = "mimeType")]
    mime_type: Option<String>,
}

#[derive(Deserialize)]
struct ListResponse {
    #[serde(default)]
    files: Vec<ApiFile>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct UploadedFile {
    id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriveFile {
    pub id: String,
    pub name: String,
}

#[derive(Default, Clone)]
struct Folder {
    files: Vec<DriveFile>,
    /// insertion order keeps scan and subtree output deterministic
    children: IndexSet<String>,
}

#[derive(Default, Clone)]
struct Snapshot {
    files: Vec<DriveFile>,
    folders: HashMap<String, Folder>,
}

/// Upload failure after the file exists: the caller must report the orphan rather than retry.
#[derive(Debug, Clone)]
pub struct PublicationError {
    pub file_id: String,
    pub cause: String,
}

impl std::fmt::Display for PublicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "File uploaded but public sharing failed: {}", self.cause)
    }
}

impl std::error::Error for PublicationError {}

type RefreshOutcome = Option<Result<(), String>>;
type RefreshReceiver = watch::Receiver<RefreshOutcome>;

pub struct Google {
    http: reqwest::Client,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    token: AsyncMutex<Option<(String, Instant)>>,
    snapshot: Mutex<Option<Snapshot>>,
    refreshing: Mutex<Option<RefreshReceiver>>,
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Google {
    pub fn new(client_id: String, client_secret: String, refresh_token: String) -> Self {
        let (stop_tx, stop_rx) = watch::channel(false);
        Self {
            http: reqwest::Client::new(),
            client_id,
            client_secret,
            refresh_token,
            token: AsyncMutex::new(None),
            snapshot: Mutex::new(None),
            refreshing: Mutex::new(None),
            stop_tx,
            stop_rx,
            tasks: Mutex::new(Vec::new()),
        }
    }

    fn closed(&self) -> bool {
        *self.stop_rx.borrow()
    }

    async fn stopping(&self) {
        let mut rx = self.stop_rx.clone();
        if *rx.borrow() {
            return;
        }
        let _ = rx.wait_for(|stopped| *stopped).await;
    }

    async fn access_token(&self) -> Result<String> {
        {
            let guard = self.token.lock().await;
            if let Some((token, expires)) = guard.as_ref()
                && Instant::now() < *expires
            {
                return Ok(token.clone());
            }
        }
        let response = tokio::select! {
            _ = self.stopping() => bail!("Google request cancelled"),
            result = tokio::time::timeout(
                REQUEST_TIMEOUT,
                self.http
                    .post(TOKEN_URL)
                    .form(&[
                        ("client_id", self.client_id.as_str()),
                        ("client_secret", self.client_secret.as_str()),
                        ("refresh_token", self.refresh_token.as_str()),
                        ("grant_type", "refresh_token"),
                    ])
                    .send(),
            ) => result.map_err(|_| anyhow!("Google token refresh timed out"))?,
        }
        .map_err(|error| anyhow!("Google token refresh failed: {error}"))?;
        // credential-safe: never surface the response body.
        if !response.status().is_success() {
            bail!("Google token refresh was rejected");
        }
        #[derive(Deserialize)]
        struct TokenResponse {
            access_token: String,
            expires_in: u64,
        }
        let payload: TokenResponse = response
            .json()
            .await
            .map_err(|_| anyhow!("Google token response was invalid"))?;
        let expires =
            Instant::now() + Duration::from_secs(payload.expires_in.saturating_sub(60).max(1));
        *self.token.lock().await = Some((payload.access_token.clone(), expires));
        Ok(payload.access_token)
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        deadline: Duration,
    ) -> Result<reqwest::Response> {
        let token = self.access_token().await?;
        tokio::select! {
            _ = self.stopping() => bail!("Google request cancelled"),
            result = tokio::time::timeout(deadline, request.bearer_auth(token).send()) => {
                result
                    .map_err(|_| anyhow!("Google request deadline exceeded"))?
                    .map_err(|error| anyhow!("Google request failed: {error}"))
            }
        }
    }

    async fn list_page(&self, folder_id: &str, page_token: Option<&str>) -> Result<ListResponse> {
        let mut request = self.http.get(format!("{API}/files")).query(&[
            ("q", format!("'{folder_id}' in parents and trashed = false")),
            (
                "fields",
                "nextPageToken, files(id, name, mimeType)".to_string(),
            ),
            ("pageSize", "1000".to_string()),
        ]);
        if let Some(token) = page_token {
            request = request.query(&[("pageToken", token.to_string())]);
        }
        let response = self.send(request, REQUEST_TIMEOUT).await?;
        if !response.status().is_success() {
            bail!("Google Drive listing failed with {}", response.status());
        }
        response
            .json()
            .await
            .map_err(|error| anyhow!("Google Drive listing was invalid: {error}"))
    }

    /// Recursively scans the configured root; publishes files and folders only on success.
    async fn scan(&self) -> Result<()> {
        let deadline = Instant::now() + SCAN_TIMEOUT;
        let mut folders: HashMap<String, Folder> = HashMap::new();
        folders.insert(FOLDER_ID.to_string(), Folder::default());
        let mut queue: VecDeque<String> = VecDeque::from([FOLDER_ID.to_string()]);
        let mut files: IndexMap<String, DriveFile> = IndexMap::new();

        while let Some(folder_id) = queue.pop_front() {
            let mut page_token: Option<String> = None;
            let mut seen_tokens: HashSet<String> = HashSet::new();
            let mut seen_files: HashSet<String> = HashSet::new();
            loop {
                if Instant::now() > deadline || self.closed() {
                    bail!("Google scan cancelled");
                }
                let page = self.list_page(&folder_id, page_token.as_deref()).await?;
                for entry in page.files {
                    let Some(id) = entry.id else {
                        continue;
                    };
                    match entry.mime_type.as_deref() {
                        Some(FOLDER_MIME) => {
                            folders
                                .entry(folder_id.clone())
                                .or_default()
                                .children
                                .insert(id.clone());
                            if !folders.contains_key(&id) {
                                folders.insert(id.clone(), Folder::default());
                                queue.push_back(id);
                            }
                        }
                        Some(SHORTCUT_MIME) => {}
                        _ => {
                            if let Some(name) = entry.name
                                && seen_files.insert(id.clone())
                            {
                                files.entry(id.clone()).or_insert_with(|| DriveFile {
                                    id: id.clone(),
                                    name,
                                });
                                let file = files.get(&id).cloned().expect("inserted above");
                                folders
                                    .entry(folder_id.clone())
                                    .or_default()
                                    .files
                                    .push(file);
                            }
                        }
                    }
                }
                page_token = page.next_page_token;
                match &page_token {
                    Some(token) if !seen_tokens.insert(token.clone()) => {
                        bail!("Google Drive returned a repeated page token")
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }

        if self.closed() {
            bail!("Google scan cancelled");
        }
        let snapshot = Snapshot {
            files: files.into_values().collect(),
            folders,
        };
        root().scope("google").info(format!(
            "Google Drive synchronized: {} files",
            snapshot.files.len()
        ));
        *self
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
        Ok(())
    }

    /// Coalesces concurrent scans: callers share the in-flight result.
    pub async fn refresh_files(&self) -> Result<()> {
        if self.closed() {
            bail!("Google module is closed");
        }
        let existing = self
            .refreshing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(mut rx) = existing {
            loop {
                if let Some(outcome) = rx.borrow().clone() {
                    return outcome.map_err(|error| anyhow!(error));
                }
                if rx.changed().await.is_err() {
                    bail!("Google scan cancelled");
                }
            }
        }

        let (tx, rx) = watch::channel(None);
        self.refreshing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(rx);
        let result = match self.scan().await {
            Ok(()) => Ok(()),
            Err(error) => {
                root()
                    .scope("google")
                    .error(format!("Failed to synchronize Google Drive: {error:#}"));
                Err(error)
            }
        };
        let outcome = result
            .as_ref()
            .map(|_| ())
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(Some(outcome));
        self.refreshing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        result
    }

    async fn current_snapshot(&self) -> Result<Snapshot> {
        if self.closed() {
            bail!("Google module is closed");
        }
        if let Some(snapshot) = self
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return Ok(snapshot);
        }
        self.refresh_files().await?;
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| anyhow!("Google Drive snapshot is unavailable"))
    }

    /// Files in the root or a discovered subfolder, including descendants.
    pub async fn list_files(&self, folder_id: Option<&str>) -> Result<Vec<DriveFile>> {
        let folder_id = folder_id.unwrap_or(FOLDER_ID);
        let snapshot = self.current_snapshot().await?;
        if folder_id == FOLDER_ID {
            return Ok(snapshot.files.clone());
        }
        collect_subtree(&snapshot, folder_id)
            .ok_or_else(|| anyhow!("Google Drive folder is outside the configured root tree"))
    }

    /// Checks the folder is valid and inside the discovered tree. Files are not verified here.
    async fn folder(&self, folder_id: &str) -> Result<String> {
        if !is_valid_folder_id(folder_id) {
            bail!("Invalid Google Drive folderId");
        }
        if folder_id != FOLDER_ID
            && !self
                .current_snapshot()
                .await?
                .folders
                .contains_key(folder_id)
        {
            bail!("Google Drive folder is outside the configured root tree");
        }
        Ok(folder_id.to_string())
    }

    async fn ensure_known_file(&self, file_id: &str) -> Result<()> {
        if !self
            .current_snapshot()
            .await?
            .files
            .iter()
            .any(|file| file.id == file_id)
        {
            bail!("Google Drive file is outside the configured root tree");
        }
        Ok(())
    }

    /// Media download for a discovered file. Callers pull chunks until `None` and drop the
    /// download to release the body.
    pub async fn stream_file(&self, file_id: &str) -> Result<MediaDownload> {
        self.ensure_known_file(file_id).await?;
        let response = self
            .send(
                self.http
                    .get(format!("{API}/files/{file_id}"))
                    .query(&[("alt", "media")]),
                REQUEST_TIMEOUT,
            )
            .await?;
        if !response.status().is_success() {
            bail!("Google Drive download failed with {}", response.status());
        }
        Ok(MediaDownload { response })
    }

    async fn start_upload(
        &self,
        name: &str,
        mime: &str,
        folder: &str,
        size: Option<u64>,
    ) -> Result<String> {
        let body = serde_json::json!({ "name": name, "parents": [folder] });
        let mut request = self
            .http
            .post(UPLOAD_API)
            .query(&[("uploadType", "resumable"), ("fields", "id")])
            .header("X-Upload-Content-Type", mime)
            .header("Content-Type", "application/json; charset=UTF-8")
            .body(body.to_string());
        if let Some(size) = size {
            request = request.header("X-Upload-Content-Length", size.to_string());
        }
        let response = self.send(request, REQUEST_TIMEOUT).await?;
        if !response.status().is_success() {
            bail!(
                "Google Drive upload was rejected with {}",
                response.status()
            );
        }
        response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string)
            .ok_or_else(|| anyhow!("Google Drive did not return an upload session"))
    }

    async fn finish_upload(
        &self,
        session: &str,
        mime: &str,
        body: reqwest::Body,
        size: Option<u64>,
    ) -> Result<String> {
        let request = self
            .http
            .put(session)
            .header("Content-Type", mime)
            .body(body);
        let request = match size {
            Some(size) => request.header("Content-Length", size.to_string()),
            None => request,
        };
        let response = self.send(request, REQUEST_TIMEOUT).await?;
        if !response.status().is_success() {
            bail!("Google Drive upload failed with {}", response.status());
        }
        let uploaded: UploadedFile = response
            .json()
            .await
            .map_err(|error| anyhow!("Google Drive upload response was invalid: {error}"))?;
        uploaded
            .id
            .ok_or_else(|| anyhow!("upload succeeded but no file id came back"))
    }

    pub async fn upload_buffer(
        &self,
        buffer: Vec<u8>,
        file_name: &str,
        mime_type: &str,
        folder_id: Option<&str>,
    ) -> Result<String> {
        let folder = self.folder(folder_id.unwrap_or(FOLDER_ID)).await?;
        let session = self
            .start_upload(file_name, mime_type, &folder, Some(buffer.len() as u64))
            .await?;
        self.finish_upload(&session, mime_type, reqwest::Body::from(buffer), None)
            .await
    }

    pub async fn make_public(&self, file_id: &str) -> Result<()> {
        let response = self
            .send(
                self.http
                    .post(format!("{API}/files/{file_id}/permissions"))
                    .json(&serde_json::json!({ "role": "reader", "type": "anyone" })),
                REQUEST_TIMEOUT,
            )
            .await?;
        if !response.status().is_success() {
            bail!("Google Drive sharing failed with {}", response.status());
        }
        Ok(())
    }

    pub async fn upload_and_publish(
        &self,
        buffer: Vec<u8>,
        file_name: &str,
        mime_type: &str,
        folder_id: Option<&str>,
    ) -> Result<String> {
        let file_id = self
            .upload_buffer(buffer, file_name, mime_type, folder_id)
            .await?;
        if let Err(cause) = self.make_public(&file_id).await {
            return Err(anyhow!(PublicationError {
                file_id,
                cause: format!("{cause:#}"),
            }));
        }
        Ok(get_file_link(&file_id))
    }

    pub async fn initialize(self: &Arc<Self>, ctx: &BotContext) -> Result<()> {
        let _ = ctx;
        // a temporary Drive failure must not stop unrelated bot functionality.
        if let Err(error) = self.refresh_files().await {
            root()
                .scope("google")
                .warn(format!("Initial Google Drive sync failed: {error:#}"));
        }
        let service = self.clone();
        let task = tokio::spawn(async move {
            loop {
                let mut rx = service.stop_rx.clone();
                tokio::select! {
                    _ = tokio::time::sleep(SYNC_INTERVAL) => {}
                    _ = rx.wait_for(|stopped| *stopped) => return,
                }
                let _ = service.refresh_files().await;
            }
        });
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(task);
        root().scope("google").info("Google module initialized");
        Ok(())
    }

    pub async fn shutdown(&self) {
        let _ = self.stop_tx.send(true);
        let handles: Vec<JoinHandle<()>> = {
            let mut tasks = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *tasks)
        };
        for handle in handles {
            handle.abort();
        }
        *self
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        root().scope("google").info("Google module shut down");
    }
}

/// Open media body; each `next_chunk` call reads the next transport chunk.
pub struct MediaDownload {
    response: reqwest::Response,
}

impl MediaDownload {
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.response.chunk().await?.map(|chunk| chunk.to_vec()))
    }
}

pub fn get_file_link(file_id: &str) -> String {
    format!("https://drive.google.com/uc?export=view&id={file_id}")
}

pub fn is_valid_folder_id(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn collect_subtree(snapshot: &Snapshot, folder_id: &str) -> Option<Vec<DriveFile>> {
    snapshot.folders.get(folder_id)?;
    let mut files: IndexMap<String, DriveFile> = IndexMap::new();
    let mut folders: HashSet<String> = HashSet::from([folder_id.to_string()]);
    let mut queue: VecDeque<String> = VecDeque::from([folder_id.to_string()]);
    while let Some(id) = queue.pop_front() {
        let folder = snapshot.folders.get(&id)?;
        for file in &folder.files {
            files.insert(file.id.clone(), file.clone());
        }
        for child in &folder.children {
            if folders.insert(child.clone()) {
                queue.push_back(child.clone());
            }
        }
    }
    Some(files.into_values().collect())
}

pub struct GoogleModule {
    pub service: Arc<Google>,
}

#[serenity::async_trait]
impl Module for GoogleModule {
    fn name(&self) -> &'static str {
        "google"
    }

    fn version(&self) -> Option<&'static str> {
        Some("1.0.0")
    }

    async fn initialize(&self, ctx: &BotContext) -> Result<()> {
        self.service.initialize(ctx).await?;
        ctx.app.provide(self.service.clone()).await;
        Ok(())
    }

    async fn shutdown(&self, _ctx: &BotContext) -> Result<()> {
        self.service.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_new_without_process_tls_provider() {
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        let _google = Google::new("id".into(), "secret".into(), "token".into());
    }

    fn file(id: &str, name: &str) -> DriveFile {
        DriveFile {
            id: id.into(),
            name: name.into(),
        }
    }

    fn snapshot() -> Snapshot {
        let mut folders = HashMap::new();
        folders.insert(
            FOLDER_ID.to_string(),
            Folder {
                files: vec![file("1", "root")],
                children: IndexSet::from(["a".to_string()]),
            },
        );
        folders.insert(
            "a".to_string(),
            Folder {
                files: vec![file("2", "child")],
                children: IndexSet::from(["b".to_string()]),
            },
        );
        folders.insert(
            "b".to_string(),
            Folder {
                files: vec![file("2", "child"), file("3", "grandchild")],
                children: IndexSet::new(),
            },
        );
        Snapshot {
            files: vec![
                file("1", "root"),
                file("2", "child"),
                file("3", "grandchild"),
            ],
            folders,
        }
    }

    #[test]
    fn subtree_walks_descendants_and_dedupes() {
        let snapshot = snapshot();
        let files = collect_subtree(&snapshot, "a").expect("known folder");
        assert_eq!(
            files.into_iter().map(|file| file.id).collect::<Vec<_>>(),
            ["2", "3"]
        );
        assert_eq!(collect_subtree(&snapshot, "missing"), None);
        assert_eq!(
            collect_subtree(&snapshot, FOLDER_ID).expect("root").len(),
            3
        );
    }

    #[test]
    fn folder_ids_are_drive_safe() {
        assert!(is_valid_folder_id("1P-koRxhyCWyurjsh1w4jIeNCAxW-Nk70"));
        assert!(!is_valid_folder_id(""));
        assert!(!is_valid_folder_id("../etc"));
        assert!(!is_valid_folder_id("a b"));
    }

    #[test]
    fn links_match_the_typescript_format() {
        assert_eq!(
            get_file_link("abc"),
            "https://drive.google.com/uc?export=view&id=abc"
        );
    }
}
