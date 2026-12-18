//! Download links (ADR-028): how a caller gets an attachment or an exported file it cannot take inline. The file goes
//! to the configured store, PROTONMAIL_DOWNLOAD_STORE:
//! - `local`: the download directory. `mcp --http` serves it under `<public URL's directory>/files/<token>`, a
//!   single-use capability URL bound to the subject that asked; the stdio server names the file's path instead.
//! - `s3`: an S3-compatible bucket. The object is uploaded (in parts past [`S3_PART_SIZE`]) and the link is a
//!   presigned GET URL.
//!
//! Every link lives [`DOWNLOAD_LINK_TTL`]. Files and objects made only for a link are swept after that, at start and
//! every [`SWEEP_INTERVAL`]; a file a tool saved on request stays.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pmb_core::helpers::sanitize_file_name;
use pmb_core::js::{encode_uri_component, iso_string, now_iso};
use pmb_core::logger::logger;
use pmb_core::types::{AuditEntry, AuditStatus, DownloadStoreConfig, S3StoreConfig};
use rusty_s3::actions::{CompleteMultipartUploadResponse, CreateMultipartUpload, ListObjectsV2};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use crate::audit::sanitize_audit_value;
use crate::context::{Bundle, ToolContext};
use crate::error::{ToolError, ToolResult};

/// How long a link stays valid after it is issued; files and objects made for a link are swept after it.
pub const DOWNLOAD_LINK_TTL: Duration = Duration::from_secs(10 * 60);
/// How often the sweep runs while the server does.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// The path segment, below the MCP endpoint's directory, the HTTP server serves local links under.
pub const FILES_SEGMENT: &str = "files/";
/// The folder of the download directory that holds what was made only for a link. The sweep touches nothing else.
pub const LINKS_FOLDER: &str = ".download-links";
/// The same, as a key segment below PROTONMAIL_S3_PREFIX.
const S3_LINKS_SEGMENT: &str = "download-links/";
/// Uploads larger than this go in parts of this size, so at most one part is in memory. S3's minimum part is 5 MiB.
pub const S3_PART_SIZE: usize = 8 * 1024 * 1024;
/// A token is 256 bits, as 64 lowercase hex digits.
const TOKEN_BYTES: usize = 32;
/// An S3 request (one part, a listing, a delete) that takes longer than this fails.
const S3_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

type PartFuture<'f> = Pin<Box<dyn Future<Output = ToolResult<Option<Vec<u8>>>> + Send + 'f>>;

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    // INFALLIBLE in practice: the OS generator only fails on a broken platform, where no link is safe to issue.
    #[allow(clippy::expect_used)]
    getrandom::fill(&mut buffer).expect("the operating system's random generator works");
    hex::encode(buffer)
}

fn io_failure(error: std::io::Error) -> ToolError {
    ToolError::message(error.to_string())
}

fn make_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

fn expiry(ttl: Duration) -> String {
    iso_string(
        chrono::Utc::now() + chrono::Duration::from_std(ttl).unwrap_or(chrono::Duration::zero()),
    )
}

/// What a tool result says about a file: where to get it, until when, and what it is.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadOffer {
    /// A URL to GET: `mcp --http` with the local store, or the S3 store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    /// The file's absolute path: the stdio server with the local store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_path: Option<String>,
    /// When the link stops working, or the file made for it is swept. None: a saved file that stays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub filename: String,
    pub content_type: String,
    pub size: u64,
}

impl DownloadOffer {
    /// Adds the offer's fields to a JSON object result.
    pub fn add_to(&self, result: &mut Value) {
        if let (Value::Object(map), Ok(Value::Object(fields))) =
            (result, serde_json::to_value(self))
        {
            map.extend(fields);
        }
    }
}

/// What a link is made from.
pub enum Source<'a> {
    /// Bytes in hand (an attachment): written to the store only for the link.
    Bytes(&'a [u8]),
    /// A file a tool has just saved on request (save_attachment, export_email): it stays where it is.
    SavedFile(&'a Path),
}

/// The process's store, shared by every tool context (it lives in the account manager).
pub struct DownloadStore {
    s3: Option<S3Store>,
    ttl: Duration,
    stopped: AtomicBool,
}

impl std::fmt::Debug for DownloadStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadStore")
            .field(
                "s3",
                &self.s3.as_ref().map(|s3| s3.bucket.name().to_owned()),
            )
            .finish_non_exhaustive()
    }
}

struct S3Store {
    bucket: Bucket,
    credentials: Credentials,
    /// `<prefix>download-links/`.
    root: String,
    client: reqwest::Client,
}

impl DownloadStore {
    pub fn new(config: &DownloadStoreConfig) -> Result<Self, String> {
        Self::with_ttl(config, DOWNLOAD_LINK_TTL)
    }

    pub fn with_ttl(config: &DownloadStoreConfig, ttl: Duration) -> Result<Self, String> {
        let s3 = match config {
            DownloadStoreConfig::Local => None,
            DownloadStoreConfig::S3(s3) => Some(S3Store::new(s3)?),
        };
        Ok(Self {
            s3,
            ttl,
            stopped: AtomicBool::new(false),
        })
    }

    pub fn is_s3(&self) -> bool {
        self.s3.is_some()
    }

    /// The link to `source` for `bundle`'s account, recorded in its audit log as `download_link_created`. `tool` names
    /// the tool that asked. With the local store and no HTTP server, a file saved on request is offered by its path
    /// with no expiry.
    pub async fn offer(
        &self,
        ctx: &ToolContext,
        bundle: &Bundle,
        source: Source<'_>,
        filename: Option<&str>,
        content_type: &str,
        tool: &str,
    ) -> ToolResult<DownloadOffer> {
        let filename = sanitize_file_name(filename, "download");
        let subject = ctx
            .links
            .as_ref()
            .map_or("", |links| links.subject.as_str());
        let outcome = self
            .place(ctx, bundle, source, &filename, content_type)
            .await;
        // A path handed to a local stdio client is no link: nothing to audit.
        if outcome
            .as_ref()
            .is_ok_and(|offer| offer.download_url.is_none())
        {
            return outcome;
        }
        let store = if self.is_s3() { "s3" } else { "local" };
        record(
            bundle,
            "download_link_created",
            json!({ "tool": tool, "filename": filename, "store": store, "subject": subject }),
            outcome.as_ref().map(|offer| {
                json!({ "size": offer.size, "expiresAt": offer.expires_at, "link": offer.download_url.is_some() })
            }),
        );
        outcome
    }

    async fn place(
        &self,
        ctx: &ToolContext,
        bundle: &Bundle,
        source: Source<'_>,
        filename: &str,
        content_type: &str,
    ) -> ToolResult<DownloadOffer> {
        let offer = |size: u64| DownloadOffer {
            download_url: None,
            download_path: None,
            expires_at: None,
            filename: filename.to_owned(),
            content_type: content_type.to_owned(),
            size,
        };
        if let Some(s3) = &self.s3 {
            let key = format!("{}{}-{}/{filename}", s3.root, unix_now(), random_hex(8));
            let size = match source {
                Source::Bytes(bytes) => {
                    s3.upload_bytes(&key, bytes, content_type).await?;
                    bytes.len() as u64
                }
                Source::SavedFile(path) => s3.upload_file(&key, path, content_type).await?,
            };
            return Ok(DownloadOffer {
                download_url: Some(s3.presign_get(&key, filename, content_type, self.ttl)),
                expires_at: Some(expiry(self.ttl)),
                ..offer(size)
            });
        }
        let (path, size, made_for_link) = match source {
            Source::Bytes(bytes) => {
                let folder = links_dir(&bundle.config).join(random_hex(16));
                make_private_dir(&folder).map_err(io_failure)?;
                let path = folder.join(filename);
                pmb_core::safe_write::write_file_no_follow(&path, bytes)
                    .map_err(|error| ToolError::message(error.to_string()))?;
                (path, bytes.len() as u64, true)
            }
            Source::SavedFile(path) => {
                let size = tokio::fs::metadata(path).await.map_err(io_failure)?.len();
                (path.to_path_buf(), size, false)
            }
        };
        if let Some(links) = &ctx.links {
            let link = links
                .links
                .issue(&links.subject, bundle, &path, content_type);
            return Ok(DownloadOffer {
                download_url: Some(link.url),
                expires_at: Some(link.expires_at),
                ..offer(size)
            });
        }
        Ok(DownloadOffer {
            download_path: Some(path.to_string_lossy().into_owned()),
            expires_at: made_for_link.then(|| expiry(self.ttl)),
            ..offer(size)
        })
    }

    /// Deletes what was made only for a link and is older than the TTL: `.download-links` entries in each download
    /// directory, and the objects below the S3 links prefix.
    pub async fn sweep(&self, download_dirs: &[PathBuf]) {
        let ttl = self.ttl;
        let dirs: Vec<PathBuf> = download_dirs.iter().map(|d| d.join(LINKS_FOLDER)).collect();
        let removed = tokio::task::spawn_blocking(move || {
            dirs.iter().map(|dir| sweep_dir(dir, ttl)).sum::<usize>()
        })
        .await
        .unwrap_or(0);
        if removed > 0 {
            logger().debug(
                "Swept expired download files",
                "Downloads",
                Some(json!({ "removed": removed })),
            );
        }
        if let Some(s3) = &self.s3
            && let Err(error) = s3.sweep(ttl).await
        {
            logger().warn(
                "Could not sweep expired download objects",
                "Downloads",
                Some(json!({ "error": error.to_string() })),
            );
        }
    }

    /// Sweeps now and every [`SWEEP_INTERVAL`] until [`DownloadStore::stop`] or the store is dropped.
    pub fn start_sweeping(self: &Arc<Self>, download_dirs: Vec<PathBuf>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(store) = weak.upgrade() else { break };
                if store.stopped.load(Ordering::Relaxed) {
                    break;
                }
                store.sweep(&download_dirs).await;
                drop(store);
                tokio::time::sleep(SWEEP_INTERVAL).await;
            }
        });
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `<download dir>/.download-links`.
pub fn links_dir(config: &pmb_core::types::ProtonMailConfig) -> PathBuf {
    config.download_dir().join(LINKS_FOLDER)
}

/// Removes the entries of `dir` last modified at least `ttl` ago; returns how many.
fn sweep_dir(dir: &Path, ttl: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let expired = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= ttl);
        if !expired {
            continue;
        }
        let path = entry.path();
        // Never follows a link: a symbolic link planted here is removed, not what it points to.
        let gone = match entry.file_type() {
            Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(&path),
            _ => std::fs::remove_file(&path),
        };
        removed += usize::from(gone.is_ok());
    }
    removed
}

/// One audit entry in `bundle`'s log. Writing it is bookkeeping: a failure is logged, never returned.
fn record(bundle: &Bundle, tool: &str, input: Value, outcome: Result<Value, &ToolError>) {
    let entry = AuditEntry {
        timestamp: now_iso(),
        tool: tool.into(),
        status: if outcome.is_ok() {
            AuditStatus::Success
        } else {
            AuditStatus::Error
        },
        duration_ms: None,
        input: Some(sanitize_audit_value(&input)),
        result: outcome.as_ref().ok().cloned(),
        error: outcome.err().map(ToString::to_string),
        seq: None,
        prev_hash: None,
        hash: None,
        chain_start: None,
    };
    if let Err(error) = bundle.audit.record(&entry) {
        logger().error(
            "Could not write the audit entry",
            "Downloads",
            Some(json!({ "tool": tool, "error": error.to_string() })),
        );
    }
}

/// `attachment` with an ASCII `filename` and the exact name as RFC 5987 `filename*`.
pub fn content_disposition(filename: &str) -> String {
    let ascii: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = encode_uri_component(filename)
        .replace('\'', "%27")
        .replace('(', "%28")
        .replace(')', "%29")
        .replace('*', "%2A");
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

impl S3Store {
    fn new(config: &S3StoreConfig) -> Result<Self, String> {
        let endpoint = url::Url::parse(&config.endpoint)
            .map_err(|error| format!("PROTONMAIL_S3_ENDPOINT is not a URL: {error}"))?;
        let style = if config.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let bucket = Bucket::new(endpoint, style, config.bucket.clone(), config.region.clone()).map_err(
            |error| {
                format!(
                    "The S3 bucket cannot be addressed ({error}); an IP address or a local host needs PROTONMAIL_S3_PATH_STYLE=true."
                )
            },
        )?;
        pmb_core::tls::install_default_provider();
        let client = reqwest::Client::builder()
            // A presigned request goes to the bucket and nowhere else.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(S3_REQUEST_TIMEOUT)
            .build()
            .map_err(|error| error.to_string())?;
        let mut prefix = config.prefix.trim_start_matches('/').to_owned();
        if !prefix.is_empty() && !prefix.ends_with('/') {
            prefix.push('/');
        }
        Ok(Self {
            bucket,
            credentials: Credentials::new(
                config.access_key_id.clone(),
                config.secret_access_key.clone(),
            ),
            root: format!("{prefix}{S3_LINKS_SEGMENT}"),
            client,
        })
    }

    /// The URL of a request this server makes now: one minute is plenty.
    fn sign<'a>(action: &impl S3Action<'a>) -> url::Url {
        action.sign(Duration::from_secs(60))
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        what: &str,
    ) -> ToolResult<reqwest::Response> {
        let response = request.send().await.map_err(|error| {
            ToolError::message(format!(
                "The S3 store did not answer the {what}: {}",
                error.without_url()
            ))
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(ToolError::message(format!(
                "The S3 store refused the {what} ({status}): {}",
                body.chars().take(300).collect::<String>()
            )));
        }
        Ok(response)
    }

    async fn upload_bytes(&self, key: &str, bytes: &[u8], content_type: &str) -> ToolResult<()> {
        if bytes.len() <= S3_PART_SIZE {
            let mut put = self.bucket.put_object(Some(&self.credentials), key);
            put.headers_mut()
                .insert("content-type", content_type.to_owned());
            self.send(
                self.client
                    .put(Self::sign(&put))
                    .header("content-type", content_type)
                    .body(bytes.to_vec()),
                "upload",
            )
            .await?;
            return Ok(());
        }
        let mut chunks = bytes.chunks(S3_PART_SIZE);
        self.multipart(key, content_type, move || -> PartFuture<'_> {
            Box::pin(std::future::ready(Ok(chunks.next().map(<[u8]>::to_vec))))
        })
        .await
    }

    /// Streams `path` to the bucket: one PUT for a small file, else parts of [`S3_PART_SIZE`]. Returns the size.
    async fn upload_file(&self, key: &str, path: &Path, content_type: &str) -> ToolResult<u64> {
        let size = tokio::fs::metadata(path).await.map_err(io_failure)?.len();
        let mut file = tokio::fs::File::open(path).await.map_err(io_failure)?;
        if size <= S3_PART_SIZE as u64 {
            let mut bytes = Vec::with_capacity(size as usize);
            file.read_to_end(&mut bytes).await.map_err(io_failure)?;
            self.upload_bytes(key, &bytes, content_type).await?;
            return Ok(size);
        }
        let file = Arc::new(tokio::sync::Mutex::new(file));
        self.multipart(key, content_type, move || -> PartFuture<'static> {
            let file = Arc::clone(&file);
            Box::pin(async move {
                let mut part = vec![0u8; S3_PART_SIZE];
                let mut filled = 0;
                let mut file = file.lock().await;
                while filled < part.len() {
                    let read = file.read(&mut part[filled..]).await.map_err(io_failure)?;
                    if read == 0 {
                        break;
                    }
                    filled += read;
                }
                part.truncate(filled);
                Ok((!part.is_empty()).then_some(part))
            })
        })
        .await?;
        Ok(size)
    }

    /// A multipart upload of the parts `next_part` yields, aborted when one fails.
    async fn multipart<'f, F>(
        &self,
        key: &str,
        content_type: &str,
        mut next_part: F,
    ) -> ToolResult<()>
    where
        F: FnMut() -> PartFuture<'f>,
    {
        let mut create = self
            .bucket
            .create_multipart_upload(Some(&self.credentials), key);
        create
            .headers_mut()
            .insert("content-type", content_type.to_owned());
        let response = self
            .send(
                self.client
                    .post(Self::sign(&create))
                    .header("content-type", content_type),
                "multipart upload",
            )
            .await?;
        let body = response
            .text()
            .await
            .map_err(|error| ToolError::message(error.to_string()))?;
        let created = CreateMultipartUpload::parse_response(&body).map_err(|error| {
            ToolError::message(format!("The S3 store's answer is not understood: {error}"))
        })?;
        let upload_id = created.upload_id().to_owned();
        let uploaded: ToolResult<()> = async {
            let mut etags = Vec::new();
            let mut number: u16 = 1;
            while let Some(part) = next_part().await? {
                let url = Self::sign(&self.bucket.upload_part(
                    Some(&self.credentials),
                    key,
                    number,
                    &upload_id,
                ));
                let response = self
                    .send(self.client.put(url).body(part), "part upload")
                    .await?;
                let etag = response
                    .headers()
                    .get("etag")
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| ToolError::message("The S3 store gave a part no ETag."))?
                    .to_owned();
                etags.push(etag);
                number = number.checked_add(1).ok_or_else(|| {
                    ToolError::message("The file needs more parts than S3 allows.")
                })?;
            }
            let complete = self.bucket.complete_multipart_upload(
                Some(&self.credentials),
                key,
                &upload_id,
                etags.iter().map(String::as_str),
            );
            let url = Self::sign(&complete);
            let response = self
                .send(
                    self.client.post(url).body(complete.body()),
                    "upload completion",
                )
                .await?;
            // S3 can answer 200 with an Error document, which does not parse as the result.
            let text = response.text().await.unwrap_or_default();
            CompleteMultipartUploadResponse::parse(&text).map_err(|_| {
                ToolError::message(format!(
                    "The S3 store could not complete the upload: {}",
                    text.chars().take(300).collect::<String>()
                ))
            })?;
            Ok(())
        }
        .await;
        if uploaded.is_err() {
            let abort = Self::sign(&self.bucket.abort_multipart_upload(
                Some(&self.credentials),
                key,
                &upload_id,
            ));
            let _ = self.client.delete(abort).send().await;
        }
        uploaded
    }

    /// A GET valid for `ttl`, naming the file and its type for the browser. The signature is the only credential in
    /// it: the secret never is.
    fn presign_get(&self, key: &str, filename: &str, content_type: &str, ttl: Duration) -> String {
        let mut get = self.bucket.get_object(Some(&self.credentials), key);
        get.query_mut().insert(
            "response-content-disposition",
            content_disposition(filename),
        );
        get.query_mut()
            .insert("response-content-type", content_type.to_owned());
        get.sign(ttl).to_string()
    }

    /// Deletes the objects below the links prefix whose key says they were made at least `ttl` ago.
    async fn sweep(&self, ttl: Duration) -> ToolResult<()> {
        let cutoff = unix_now().saturating_sub(ttl.as_secs());
        let mut token: Option<String> = None;
        loop {
            let mut list = self.bucket.list_objects_v2(Some(&self.credentials));
            list.with_prefix(self.root.as_str());
            if let Some(token) = &token {
                list.with_continuation_token(token.clone());
            }
            let response = self
                .send(self.client.get(Self::sign(&list)), "listing")
                .await?;
            let text = response
                .text()
                .await
                .map_err(|error| ToolError::message(error.to_string()))?;
            let listed = ListObjectsV2::parse_response(&text).map_err(|error| {
                ToolError::message(format!("The S3 listing is not understood: {error}"))
            })?;
            for object in &listed.contents {
                let made = object
                    .key
                    .strip_prefix(&self.root)
                    .and_then(|rest| rest.split('-').next())
                    .and_then(|secs| secs.parse::<u64>().ok());
                if made.is_some_and(|made| made <= cutoff) {
                    let url = Self::sign(
                        &self
                            .bucket
                            .delete_object(Some(&self.credentials), &object.key),
                    );
                    self.send(self.client.delete(url), "delete").await?;
                }
            }
            match listed.next_continuation_token {
                Some(next) => token = Some(next),
                None => return Ok(()),
            }
        }
    }
}

/// Local links issued by one HTTP server, in memory only.
pub struct DownloadLinks {
    /// `<public URL's directory>/files/`: a token is appended.
    files_url: url::Url,
    ttl: Duration,
    pending: Mutex<HashMap<String, Pending>>,
}

struct Pending {
    download: Download,
    expires: Instant,
}

/// A redeemed link: who asked for it, for which account, and the one file it serves.
pub struct Download {
    pub subject: String,
    pub bundle: Bundle,
    pub path: PathBuf,
    pub content_type: String,
}

/// A link as a tool result names it.
pub struct IssuedLink {
    pub url: String,
    pub expires_at: String,
}

impl DownloadLinks {
    pub fn new(files_url: url::Url, ttl: Duration) -> Self {
        Self {
            files_url,
            ttl,
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// The path the HTTP server serves links under (ends in `/`).
    pub fn path_prefix(&self) -> &str {
        self.files_url.path()
    }

    pub fn issue(
        &self,
        subject: &str,
        bundle: &Bundle,
        path: &Path,
        content_type: &str,
    ) -> IssuedLink {
        let token = random_hex(TOKEN_BYTES);
        let now = Instant::now();
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.retain(|_, link| link.expires > now);
        pending.insert(
            token.clone(),
            Pending {
                download: Download {
                    subject: subject.to_owned(),
                    bundle: Arc::clone(bundle),
                    path: path.to_path_buf(),
                    content_type: content_type.to_owned(),
                },
                expires: now + self.ttl,
            },
        );
        IssuedLink {
            url: format!("{}{token}", self.files_url),
            expires_at: expiry(self.ttl),
        }
    }

    /// The download behind `token`, used up. `None` (the caller answers 404) when the token is unknown, used, expired,
    /// or `subject` (the bearer sent with the request, if any) is not the one that issued it; such a request does not
    /// use the link up.
    pub fn redeem(&self, token: &str, subject: Option<&str>) -> Option<Download> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let link = pending.get(token)?;
        if link.expires <= Instant::now() {
            pending.remove(token);
            return None;
        }
        if subject.is_some_and(|subject| subject != link.download.subject) {
            return None;
        }
        pending.remove(token).map(|link| link.download)
    }
}

/// What a tool context issues local links as: the HTTP server's links and the subject of the request.
#[derive(Clone)]
pub struct DownloadIssuer {
    pub links: Arc<DownloadLinks>,
    pub subject: String,
}

/// An opened download: the file to stream and how to describe it.
pub struct OpenedDownload {
    pub file: tokio::fs::File,
    pub size: u64,
    pub filename: String,
    pub content_type: String,
}

impl Download {
    /// Opens the file for streaming and records the fetch as `download_link` in the account's audit log. A file made
    /// only for the link is unlinked once open: the stream still reads it, nothing else can.
    pub async fn open(&self) -> ToolResult<OpenedDownload> {
        let outcome = async {
            let file = tokio::fs::File::open(&self.path)
                .await
                .map_err(io_failure)?;
            let size = file.metadata().await.map_err(io_failure)?.len();
            Ok(OpenedDownload {
                file,
                size,
                filename: sanitize_file_name(
                    self.path.file_name().and_then(|n| n.to_str()),
                    "download",
                ),
                content_type: self.content_type.clone(),
            })
        }
        .await;
        record(
            &self.bundle,
            "download_link",
            json!({ "file": self.path.file_name().map(|n| n.to_string_lossy().into_owned()), "subject": self.subject }),
            outcome
                .as_ref()
                .map(|opened| json!({ "filename": opened.filename, "bytes": opened.size })),
        );
        if outcome.is_ok() && self.path.starts_with(links_dir(&self.bundle.config)) {
            let _ = std::fs::remove_file(&self.path);
            if let Some(folder) = self.path.parent() {
                let _ = std::fs::remove_dir(folder);
            }
        }
        outcome
    }
}

/// The content type of a file a tool saved, from its extension.
pub fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("eml") => "message/rfc822",
        Some("html") => "text/html",
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn bundle(home: &Path) -> Bundle {
        let data = home.join("data").to_string_lossy().into_owned();
        let config = pmb_core::config::build_config(&HashMap::from([
            ("PROTONMAIL_USERNAME", "owner@example.com"),
            ("PROTONMAIL_PASSWORD", "x"),
            ("PROTONMAIL_DATA_DIR", data.as_str()),
        ]))
        .unwrap();
        let accounts = crate::account_manager::AccountManager::new(&config).unwrap();
        Arc::clone(accounts.primary())
    }

    fn links(ttl: Duration) -> DownloadLinks {
        DownloadLinks::new(url::Url::parse("https://mail.example/files/").unwrap(), ttl)
    }

    fn token(url: &str) -> &str {
        url.rsplit('/').next().unwrap()
    }

    #[test]
    fn a_link_is_single_use_bound_to_its_subject_and_random() {
        let home = tempfile::tempdir().unwrap();
        let bundle = bundle(home.path());
        let links = links(DOWNLOAD_LINK_TTL);
        let path = Path::new("/nowhere/a.eml");
        let first = links.issue("alice", &bundle, path, "message/rfc822");
        let second = links.issue("alice", &bundle, path, "message/rfc822");
        assert!(first.url.starts_with("https://mail.example/files/"));
        let token = token(&first.url);
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(token, self::token(&second.url));
        // Another subject's bearer neither gets it nor uses it up.
        assert!(links.redeem(token, Some("carol")).is_none());
        assert_eq!(links.redeem(token, Some("alice")).unwrap().subject, "alice");
        assert!(links.redeem(token, None).is_none(), "used up");
        assert!(links.redeem("", None).is_none());
        assert!(links.redeem("../", None).is_none());
    }

    #[test]
    fn an_expired_link_is_gone() {
        let home = tempfile::tempdir().unwrap();
        let links = links(Duration::ZERO);
        let issued = links.issue("alice", &bundle(home.path()), Path::new("/x"), "text/plain");
        assert!(links.redeem(token(&issued.url), Some("alice")).is_none());
    }

    #[test]
    fn the_file_name_header_is_safe() {
        assert_eq!(
            content_disposition("Fac\"tura (1)\u{e9}.pdf"),
            "attachment; filename=\"Fac_tura (1)_.pdf\"; filename*=UTF-8''Fac%22tura%20%281%29%C3%A9.pdf"
        );
    }

    #[test]
    fn the_sweep_removes_only_expired_link_files() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(LINKS_FOLDER);
        std::fs::create_dir_all(dir.join("old")).unwrap();
        std::fs::write(dir.join("old/a.pdf"), "x").unwrap();
        assert_eq!(sweep_dir(&dir, Duration::from_secs(3600)), 0, "too young");
        assert_eq!(sweep_dir(&dir, Duration::ZERO), 1);
        assert!(!dir.join("old").exists());
        assert_eq!(sweep_dir(&home.path().join("missing"), Duration::ZERO), 0);
    }

    fn s3_config(path_style: bool) -> S3StoreConfig {
        S3StoreConfig {
            endpoint: "http://127.0.0.1:9000".into(),
            bucket: "mail".into(),
            region: "eu-west-1".into(),
            prefix: "pmm".into(),
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI-very-secret".into(),
            path_style,
        }
    }

    #[test]
    fn a_presigned_url_carries_a_signature_and_never_the_secret() {
        let store = S3Store::new(&s3_config(true)).unwrap();
        assert_eq!(store.root, "pmm/download-links/");
        let url = store.presign_get(
            "pmm/download-links/1-ab/Factura 3.pdf",
            "Factura 3.pdf",
            "application/pdf",
            DOWNLOAD_LINK_TTL,
        );
        assert!(
            url.starts_with("http://127.0.0.1:9000/mail/pmm/download-links/1-ab/Factura%203.pdf?"),
            "{url}"
        );
        assert!(url.contains("X-Amz-Signature="), "{url}");
        assert!(url.contains("X-Amz-Expires=600"), "{url}");
        assert!(url.contains("X-Amz-Credential=AKIDEXAMPLE"), "{url}");
        assert!(
            url.contains("response-content-disposition=attachment"),
            "{url}"
        );
        assert!(!url.contains("very-secret"), "{url}");
        // Virtual-host style cannot address a bucket on an IP address: the error says what to set.
        let error = S3Store::new(&s3_config(false)).err().unwrap();
        assert!(error.contains("PROTONMAIL_S3_PATH_STYLE=true"), "{error}");
    }

    /// A minimal S3 endpoint for the tests: path-style PUT, multipart, GET, list and DELETE kept in memory. It checks
    /// that every request is presigned (and carries no secret) but not the signature itself.
    #[derive(Clone, Default)]
    struct MockS3 {
        objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        parts: Arc<Mutex<HashMap<u16, Vec<u8>>>>,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl MockS3 {
        async fn start() -> (Self, String) {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let mock = Self::default();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let state = mock.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let state = state.clone();
                    tokio::spawn(async move {
                        let (read, mut write) = stream.into_split();
                        let mut reader = BufReader::new(read);
                        let mut line = String::new();
                        reader.read_line(&mut line).await.unwrap();
                        let mut words = line.split_whitespace();
                        let (method, target) = (
                            words.next().unwrap().to_owned(),
                            words.next().unwrap().to_owned(),
                        );
                        let mut length = 0usize;
                        loop {
                            let mut header = String::new();
                            reader.read_line(&mut header).await.unwrap();
                            if header.trim().is_empty() {
                                break;
                            }
                            if let Some((name, value)) = header.split_once(':')
                                && name.eq_ignore_ascii_case("content-length")
                            {
                                length = value.trim().parse().unwrap();
                            }
                        }
                        let mut body = vec![0u8; length];
                        reader.read_exact(&mut body).await.unwrap();
                        let (status, headers, reply) = state.answer(&method, &target, body);
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
                            reply.len()
                        );
                        write.write_all(head.as_bytes()).await.unwrap();
                        write.write_all(&reply).await.unwrap();
                        write.shutdown().await.unwrap();
                    });
                }
            });
            (mock, url)
        }

        fn answer(
            &self,
            method: &str,
            target: &str,
            body: Vec<u8>,
        ) -> (&'static str, String, Vec<u8>) {
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            assert!(
                query.contains("X-Amz-Signature="),
                "unsigned: {method} {target}"
            );
            assert!(!target.contains("very-secret"), "{target}");
            self.log.lock().unwrap().push(format!("{method} {path}"));
            let key = percent_encoding::percent_decode_str(path.trim_start_matches("/mail/"))
                .decode_utf8()
                .unwrap()
                .into_owned();
            let param = |name: &str| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                    .map(str::to_owned)
            };
            let ok = |reply: &str| ("200 OK", String::new(), reply.as_bytes().to_vec());
            match method {
                "POST"
                    if query.starts_with("uploads")
                        || query.contains("&uploads")
                        || query.contains("uploads=") =>
                {
                    self.parts.lock().unwrap().clear();
                    ok(
                        r#"<InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><UploadId>up-1</UploadId></InitiateMultipartUploadResult>"#,
                    )
                }
                "PUT" if param("partNumber").is_some() => {
                    let number: u16 = param("partNumber").unwrap().parse().unwrap();
                    self.parts.lock().unwrap().insert(number, body);
                    ("200 OK", format!("ETag: \"etag-{number}\"\r\n"), Vec::new())
                }
                "POST" if param("uploadId").is_some() => {
                    let parts = self.parts.lock().unwrap();
                    let mut numbers: Vec<_> = parts.keys().copied().collect();
                    numbers.sort_unstable();
                    let whole: Vec<u8> = numbers.iter().flat_map(|n| parts[n].clone()).collect();
                    self.objects.lock().unwrap().insert(key, whole);
                    ok(
                        r#"<CompleteMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><ETag>"whole"</ETag></CompleteMultipartUploadResult>"#,
                    )
                }
                "PUT" => {
                    self.objects.lock().unwrap().insert(key, body);
                    ok("")
                }
                "GET" if param("list-type").is_some() => {
                    let prefix =
                        percent_encoding::percent_decode_str(&param("prefix").unwrap_or_default())
                            .decode_utf8()
                            .unwrap()
                            .into_owned();
                    let contents: String = self
                        .objects
                        .lock()
                        .unwrap()
                        .keys()
                        .filter(|k| k.starts_with(&prefix))
                        .map(|k| format!("<Contents><Key>{k}</Key><Size>1</Size></Contents>"))
                        .collect();
                    ok(&format!(
                        r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>mail</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"#
                    ))
                }
                "GET" => match self.objects.lock().unwrap().get(&key) {
                    Some(object) => ("200 OK", String::new(), object.clone()),
                    None => ("404 Not Found", String::new(), Vec::new()),
                },
                "DELETE" => {
                    self.objects.lock().unwrap().remove(&key);
                    ("204 No Content", String::new(), Vec::new())
                }
                _ => ("400 Bad Request", String::new(), Vec::new()),
            }
        }
    }

    fn s3_at(url: &str) -> DownloadStoreConfig {
        DownloadStoreConfig::S3(S3StoreConfig {
            endpoint: url.into(),
            ..s3_config(true)
        })
    }

    #[tokio::test]
    async fn the_s3_store_uploads_in_one_put_or_in_parts_and_links_with_a_presigned_get() {
        let (mock, url) = MockS3::start().await;
        let home = tempfile::tempdir().unwrap();
        let bundle = bundle(home.path());
        let ctx = ToolContext::new(bundle.config.clone(), {
            let config = bundle.config.clone();
            Arc::new(crate::account_manager::AccountManager::new(&config).unwrap())
        });
        let store = DownloadStore::new(&s3_at(&url)).unwrap();
        let small: Vec<u8> = (0..500 * 1024).map(|i| (i % 251) as u8).collect();
        let large: Vec<u8> = (0..S3_PART_SIZE * 2 + 1234)
            .map(|i| (i % 241) as u8)
            .collect();
        for (bytes, name) in [(&small, "Factura 3.pdf"), (&large, "big.bin")] {
            let offer = store
                .offer(
                    &ctx,
                    &bundle,
                    Source::Bytes(bytes),
                    Some(name),
                    "application/pdf",
                    "test",
                )
                .await
                .unwrap();
            assert_eq!(offer.size, bytes.len() as u64);
            assert!(offer.download_path.is_none() && offer.expires_at.is_some());
            let link = offer.download_url.unwrap();
            assert!(
                link.starts_with(&format!("{url}/mail/pmm/download-links/")),
                "{link}"
            );
            assert!(!link.contains("very-secret"));
            let fetched = reqwest::get(&link).await.unwrap().bytes().await.unwrap();
            assert_eq!(fetched.as_ref(), bytes.as_slice(), "{name}");
        }
        let log = mock.log.lock().unwrap().clone();
        assert_eq!(
            log.iter().filter(|l| l.starts_with("PUT")).count(),
            1 + 3,
            "{log:?}"
        );
        assert_eq!(
            log.iter().filter(|l| l.starts_with("POST")).count(),
            2,
            "{log:?}"
        );
        // A saved file streams in parts too.
        let saved = home.path().join("saved.bin");
        std::fs::write(&saved, &large).unwrap();
        let offer = store
            .offer(
                &ctx,
                &bundle,
                Source::SavedFile(&saved),
                Some("saved.bin"),
                "application/octet-stream",
                "test",
            )
            .await
            .unwrap();
        let fetched = reqwest::get(offer.download_url.unwrap())
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(fetched.len(), large.len());
        assert!(saved.exists(), "a saved file stays");
        // The sweep deletes what is older than the TTL, and only below the links prefix.
        mock.objects
            .lock()
            .unwrap()
            .insert("pmm/other/keep.txt".into(), b"x".to_vec());
        DownloadStore::with_ttl(&s3_at(&url), Duration::from_secs(3600))
            .unwrap()
            .sweep(&[])
            .await;
        assert_eq!(mock.objects.lock().unwrap().len(), 4, "too young to sweep");
        DownloadStore::with_ttl(&s3_at(&url), Duration::ZERO)
            .unwrap()
            .sweep(&[])
            .await;
        let left: Vec<String> = mock.objects.lock().unwrap().keys().cloned().collect();
        assert_eq!(left, ["pmm/other/keep.txt"]);
        // The audit log has an entry per link.
        let audit =
            std::fs::read_to_string(Path::new(&bundle.config.data_dir).join("audit.log")).unwrap();
        assert_eq!(audit.matches("download_link_created").count(), 3, "{audit}");
    }
}
