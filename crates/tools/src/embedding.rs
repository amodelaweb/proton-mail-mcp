//! `services/embedding-service.ts`: optional semantic search over the local index. The vectors come from an embedding
//! endpoint the user runs (PROTONMAIL_EMBEDDINGS_URL: Ollama's /api/embed or an OpenAI-compatible /v1/embeddings); no
//! model is bundled and nothing here runs while it is unset. They are built in the background, a batch at a time, from
//! each message's subject, sender and the start of its text, and stored next to the index in mail-embeddings.bin. Only
//! the process holding the build lock writes that file; the others read it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use indexmap::IndexMap;
use pmb_core::atomic_write::write_file_atomic;
use pmb_core::embedding::check_embeddings_endpoint;
use pmb_core::file_lock::{FileLockError, acquire_file_lock};
use pmb_core::js::{now_iso, now_millis, utf16_prefix};
use pmb_core::logger::logger;
use pmb_core::types::{EmailSummary, EmbeddingsApi, EmbeddingsConfig, SearchEmailsInput};
use pmb_index::{EmbeddingSource, LocalIndexService};
use serde_json::{Map, Value, json};

use crate::context::AccountBundle;

/// The newest messages that get a vector: brute-force cosine over this many stays in milliseconds.
pub const MAX_VECTORS: usize = 10_000;
const BATCH_SIZE: usize = 16;
const BATCH_PAUSE_MS: u64 = 250;
// Each save rewrites the whole file: often enough to resume, not so often it churns the disk.
const SAVE_EVERY: usize = 1_000;
const BUILD_TIMEOUT_MS: u64 = 60_000;
pub const QUERY_TIMEOUT_MS: u64 = 10_000;
const RETRY_AFTER_FAILURE_MS: i64 = 60_000;
// A finished build is not repeated sooner: every search asks for one.
const REBUILD_AFTER_MS: i64 = 30_000;
const MAX_TEXT_CHARS: usize = 1_000;
const RANK_CHUNK: usize = 500;
const MAGIC: &[u8] = b"PMEMB01\n";
/// What an endpoint may hand back: a hostile or broken one must not make this process read gigabytes.
pub const MAX_DIMENSIONS: usize = 8_192;
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
// A build that sees the vector size change between batches starts over this many times, then stops.
const MAX_DIMENSION_RESTARTS: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct EmbeddingError(pub String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CorruptSidecar(pub String);

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Kept as read: a hash that is not a number never matches (the reference compared `Number(hash)`).
    pub hash: f64,
    pub vector: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Store {
    pub model: String,
    pub dims: usize,
    pub entries: IndexMap<String, Entry>,
}

/// The text a message is embedded from: subject, sender and preview, at most 1000 UTF-16 units.
pub fn text_for(subject: &str, from: &[pmb_core::types::EmailAddress], preview: &str) -> String {
    let sender = from
        .iter()
        .map(
            |entry| match entry.name.as_deref().filter(|n| !n.is_empty()) {
                Some(name) => format!("{name} <{}>", entry.address.as_deref().unwrap_or("")),
                None => entry.address.clone().unwrap_or_default(),
            },
        )
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let sender = if sender.is_empty() {
        String::new()
    } else {
        format!("From: {sender}")
    };
    let joined = [subject, &sender, preview]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let cut = utf16_prefix(&joined, MAX_TEXT_CHARS);
    if cut.is_empty() {
        "(empty)".into()
    } else {
        cut.to_owned()
    }
}

fn source_text(source: &EmbeddingSource) -> String {
    text_for(&source.subject, &source.from, &source.preview)
}

/// FNV-1a over UTF-16 units: whether a message's text changed since its vector was made.
pub fn hash_text(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for unit in text.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn normalize(mut vector: Vec<f32>) -> Vec<f32> {
    let length = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if length > 0.0 {
        vector.iter_mut().for_each(|v| *v /= length);
    }
    vector
}

fn dot(left: &[f32], right: &[f32]) -> f32 {
    left.iter().zip(right).map(|(a, b)| a * b).sum()
}

fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// The file: MAGIC, a u32 header length, a JSON header (model, dims, keys, hashes), padding to 4 bytes, then one
/// little-endian f32 vector per key.
pub fn encode(store: &Store) -> Vec<u8> {
    let keys: Vec<&String> = store.entries.keys().collect();
    let hashes: Vec<Value> = store
        .entries
        .values()
        .map(|entry| number(entry.hash))
        .collect();
    let header =
        json!({ "model": store.model, "dims": store.dims, "keys": keys, "hashes": hashes })
            .to_string();
    let data_start = (MAGIC.len() + 4 + header.len()).div_ceil(4) * 4;
    let mut out = vec![0u8; data_start + keys.len() * store.dims * 4];
    out[..MAGIC.len()].copy_from_slice(MAGIC);
    out[MAGIC.len()..MAGIC.len() + 4].copy_from_slice(&(header.len() as u32).to_le_bytes());
    out[MAGIC.len() + 4..MAGIC.len() + 4 + header.len()].copy_from_slice(header.as_bytes());
    for (index, entry) in store.entries.values().enumerate() {
        let start = data_start + index * store.dims * 4;
        for (offset, value) in entry.vector.iter().take(store.dims).enumerate() {
            out[start + offset * 4..start + offset * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    out
}

pub fn decode(buffer: &[u8]) -> Result<Store, CorruptSidecar> {
    let fail = |text: &str| Err(CorruptSidecar(text.into()));
    if buffer.len() < MAGIC.len() + 4 || &buffer[..MAGIC.len()] != MAGIC {
        return fail("not an embeddings file");
    }
    let mut length = [0u8; 4];
    length.copy_from_slice(&buffer[MAGIC.len()..MAGIC.len() + 4]);
    let header_end = MAGIC.len() + 4 + u32::from_le_bytes(length) as usize;
    if header_end > buffer.len() {
        return fail("header cut off");
    }
    let Ok(header) = serde_json::from_slice::<Value>(&buffer[MAGIC.len() + 4..header_end]) else {
        return fail("header is not JSON");
    };
    let model = header.get("model").and_then(Value::as_str);
    let dims = header
        .get("dims")
        .and_then(Value::as_f64)
        .filter(|d| d.fract() == 0.0 && *d >= 0.0 && *d <= MAX_DIMENSIONS as f64);
    let keys = header
        .get("keys")
        .and_then(Value::as_array)
        .and_then(|keys| {
            keys.iter()
                .map(|key| key.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        });
    let hashes = header.get("hashes").and_then(Value::as_array);
    let (Some(model), Some(dims), Some(keys), Some(hashes)) = (model, dims, keys, hashes) else {
        return fail("header fields are wrong");
    };
    let dims = dims as usize;
    if hashes.len() != keys.len() || (dims == 0 && !keys.is_empty()) {
        return fail("header fields are wrong");
    }
    let size = dims * 4;
    let data_start = header_end.div_ceil(4) * 4;
    if buffer.len() != data_start + keys.len() * size {
        return fail("size does not match the header");
    }
    let mut entries = IndexMap::new();
    for (index, key) in keys.into_iter().enumerate() {
        let start = data_start + index * size;
        let vector: Vec<f32> = buffer[start..start + size]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect();
        // A NaN or infinite value would turn every similarity it touches into NaN.
        if !vector.iter().all(|v| v.is_finite()) {
            return fail("vectors hold values that are not finite");
        }
        let hash = match &hashes[index] {
            Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
            Value::String(text) => pmb_core::js::js_number(text),
            _ => f64::NAN,
        };
        entries.insert(key, Entry { hash, vector });
    }
    Ok(Store {
        model: model.to_owned(),
        dims,
        entries,
    })
}

/// How much of the corpus has a current vector.
#[derive(Debug, Clone, Default)]
pub struct Coverage {
    pub store: Option<Arc<Store>>,
    pub covered: usize,
    pub pending: usize,
    /// More messages than `max_vectors`: only the newest get a vector.
    pub capped: bool,
    pub problem: Option<String>,
}

type Cached = (Option<Arc<Store>>, SystemTime, u64);

#[derive(Default)]
struct State {
    cached: Option<Cached>,
    building: bool,
    retry_at: i64,
    last_error: Option<String>,
    last_built_at: Option<String>,
    other_builder: bool,
    /// A query came back with this many dimensions while the stored vectors have others: the next build starts over.
    reset_for_dims: Option<usize>,
}

pub struct EmbeddingService {
    config: EmbeddingsConfig,
    path: PathBuf,
    config_error: Option<String>,
    endpoint_label: String,
    index: Arc<LocalIndexService>,
    max_vectors: usize,
    state: Mutex<State>,
    idle: tokio::sync::Notify,
}

fn describe(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "The operation was aborted due to timeout".into();
    }
    let mut deepest = None;
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        deepest = Some(inner.to_string());
        source = inner.source();
    }
    deepest.unwrap_or_else(|| error.to_string())
}

impl EmbeddingService {
    pub fn new(
        config: EmbeddingsConfig,
        data_dir: &str,
        index: Arc<LocalIndexService>,
        max_vectors: usize,
    ) -> Self {
        let mut label = config.url.clone();
        // The configuration normally passed this check already; it is repeated so no path sends mail text without it.
        let config_error = match check_embeddings_endpoint(&config.url, config.allow_remote) {
            Ok((url, _)) => {
                if let Ok(parsed) = url::Url::parse(&url) {
                    label = format!("{}{}", parsed.origin().ascii_serialization(), parsed.path());
                }
                None
            }
            Err(error) => Some(error.to_string()),
        };
        Self {
            path: Path::new(data_dir).join("mail-embeddings.bin"),
            config,
            config_error,
            endpoint_label: label,
            index,
            max_vectors,
            state: Mutex::new(State::default()),
            idle: tokio::sync::Notify::new(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn model(&self) -> &str {
        &self.config.model
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Why this endpoint may not be called (e.g. a remote host without PROTONMAIL_EMBEDDINGS_ALLOW_REMOTE).
    pub fn config_problem(&self) -> Option<&str> {
        self.config_error.as_deref()
    }

    /// The stored vectors (normalized to length 1) for the configured model, without calling the endpoint.
    pub fn stored(&self) -> Result<Option<Arc<Store>>, EmbeddingError> {
        self.current()
    }

    /// The endpoint's vectors for `texts`, normalized to length 1.
    pub async fn embed(
        &self,
        texts: &[String],
        timeout_ms: u64,
    ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        if let Some(error) = &self.config_error {
            return Err(EmbeddingError(error.clone()));
        }
        let label = &self.endpoint_label;
        pmb_core::tls::install_default_provider();
        let client = reqwest::Client::builder()
            // A redirect could hand the mail text to another host.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(timeout_ms))
            .build()
            .map_err(|error| EmbeddingError(error.to_string()))?;
        let response = client
            .post(&self.config.url)
            .header("content-type", "application/json")
            .body(json!({ "model": self.config.model, "input": texts }).to_string())
            .send()
            .await
            .map_err(|error| {
                EmbeddingError(format!(
                    "the embedding endpoint {label} did not answer ({})",
                    describe(&error)
                ))
            })?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            let detail = utf16_prefix(&text, 200).trim().to_owned();
            return Err(EmbeddingError(format!(
                "the embedding endpoint {label} answered HTTP {}{}",
                status.as_u16(),
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            )));
        }
        let body = self.read_json(response).await?;
        let raw: Option<Vec<Value>> = match self.config.api {
            EmbeddingsApi::Ollama => body
                .as_ref()
                .and_then(|b| b.get("embeddings"))
                .and_then(Value::as_array)
                .cloned(),
            EmbeddingsApi::Openai => body
                .as_ref()
                .and_then(|b| b.get("data"))
                .and_then(Value::as_array)
                .map(|data| {
                    let mut data = data.clone();
                    let index = |v: &Value| v.get("index").and_then(Value::as_f64).unwrap_or(0.0);
                    data.sort_by(|a, b| index(a).total_cmp(&index(b)));
                    data.into_iter()
                        .map(|entry| entry.get("embedding").cloned().unwrap_or(Value::Null))
                        .collect()
                }),
        };
        let dims = raw
            .as_ref()
            .and_then(|r| r.first())
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if dims > MAX_DIMENSIONS {
            return Err(EmbeddingError(format!(
                "the embedding endpoint {label} returned {dims}-dimensional vectors; more than {MAX_DIMENSIONS} is not accepted"
            )));
        }
        let vectors = raw
            .filter(|raw| raw.len() == texts.len() && dims > 0)
            .and_then(|raw| {
                raw.iter()
                    .map(|vector| {
                        let values = vector.as_array().filter(|v| v.len() == dims)?;
                        values
                            .iter()
                            .map(|v| v.as_f64().filter(|f| f.is_finite()).map(|f| f as f32))
                            .collect::<Option<Vec<f32>>>()
                    })
                    .collect::<Option<Vec<_>>>()
            });
        let Some(vectors) = vectors else {
            return Err(EmbeddingError(format!(
                "the embedding endpoint {label} gave an answer that is not {} vector(s) of numbers (is \"{}\" an embedding model?)",
                texts.len(),
                self.config.model
            )));
        };
        Ok(vectors.into_iter().map(normalize).collect())
    }

    /// The answer as JSON, read with a size cap; `None` when it is not JSON or the read failed.
    async fn read_json(
        &self,
        mut response: reqwest::Response,
    ) -> Result<Option<Value>, EmbeddingError> {
        let too_big = || {
            EmbeddingError(format!(
                "the embedding endpoint {} answered with more than {} MB",
                self.endpoint_label,
                MAX_RESPONSE_BYTES / 1024 / 1024
            ))
        };
        if response
            .content_length()
            .is_some_and(|length| length as usize > MAX_RESPONSE_BYTES)
        {
            return Err(too_big());
        }
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                        return Err(too_big());
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => return Ok(None),
            }
        }
        Ok(serde_json::from_slice(&body).ok())
    }

    /// Starts a background build unless one is running or the last one ended moments ago. Never waits.
    pub fn ensure_building(self: &Arc<Self>) {
        {
            let mut state = self.state();
            if state.building || self.config_error.is_some() || now_millis() < state.retry_at {
                return;
            }
            state.building = true;
        }
        let service = self.clone();
        tokio::spawn(async move {
            if let Err(error) = service.build().await {
                {
                    let mut state = service.state();
                    state.last_error = Some(error.to_string());
                    state.retry_at = now_millis() + RETRY_AFTER_FAILURE_MS;
                }
                logger().warn(
                    "Semantic index build stopped",
                    "EmbeddingService",
                    Some(json!({ "error": error.to_string() })),
                );
            }
            let again = {
                let mut state = service.state();
                state.building = false;
                state.reset_for_dims.is_some()
            };
            service.idle.notify_waiters();
            // A query saw new dimensions while this build ran; the next one starts over.
            if again {
                service.ensure_building();
            }
        });
    }

    /// Resolves when the current background build (if any) has ended.
    pub async fn idle(&self) {
        loop {
            let notified = self.idle.notified();
            if !self.state().building {
                return;
            }
            notified.await;
        }
    }

    async fn sources(&self) -> Result<Vec<EmbeddingSource>, EmbeddingError> {
        let index = self.index.clone();
        let limit = self.max_vectors + 1;
        tokio::task::spawn_blocking(move || index.list_embedding_sources(limit))
            .await
            .map_err(|error| EmbeddingError(error.to_string()))?
            .map_err(|error| EmbeddingError(error.to_string()))
    }

    pub async fn coverage(&self) -> Result<Coverage, EmbeddingError> {
        if let Some(problem) = &self.config_error {
            return Ok(Coverage {
                problem: Some(problem.clone()),
                ..Coverage::default()
            });
        }
        let store = self.current()?;
        let sources = self.sources().await?;
        let corpus = &sources[..sources.len().min(self.max_vectors)];
        let covered = store.as_ref().map_or(0, |store| {
            corpus
                .iter()
                .filter(|source| {
                    store.entries.get(&source.key).is_some_and(|entry| {
                        entry.hash == f64::from(hash_text(&source_text(source)))
                    })
                })
                .count()
        });
        Ok(Coverage {
            store,
            covered,
            pending: corpus.len() - covered,
            capped: sources.len() > self.max_vectors,
            problem: self.state().last_error.clone(),
        })
    }

    pub async fn status(&self) -> Result<Value, EmbeddingError> {
        let coverage = self.coverage().await?;
        let state = self.state();
        let mut status = Map::new();
        status.insert("configured".into(), json!(true));
        status.insert("model".into(), json!(self.config.model));
        status.insert("api".into(), json!(self.config.api));
        status.insert("endpoint".into(), json!(self.endpoint_label));
        status.insert("vectors".into(), json!(coverage.covered));
        status.insert("pending".into(), json!(coverage.pending));
        if let Some(store) = coverage.store.as_ref().filter(|store| store.dims > 0) {
            status.insert("dimensions".into(), json!(store.dims));
        }
        status.insert("building".into(), json!(state.building));
        if state.other_builder {
            status.insert("builtByAnotherProcess".into(), json!(true));
        }
        if coverage.capped {
            status.insert("corpusLimit".into(), json!(self.max_vectors));
            status.insert(
                "note".into(),
                json!(format!(
                    "Only the newest {} messages get a vector; older mail is found by its words only.",
                    self.max_vectors
                )),
            );
        }
        if let Some(at) = &state.last_built_at {
            status.insert("lastBuiltAt".into(), json!(at));
        }
        if let Some(problem) = &coverage.problem {
            status.insert("lastError".into(), json!(problem));
        }
        Ok(Value::Object(status))
    }

    /// The messages most like the query vector, best first, among those the filters allow, with the cosine (3 places).
    pub async fn rank(
        self: &Arc<Self>,
        query: &[f32],
        want: usize,
        filters: &SearchEmailsInput,
    ) -> Result<Vec<(EmailSummary, f64)>, EmbeddingError> {
        let Some(store) = self.current()?.filter(|store| !store.entries.is_empty()) else {
            return Ok(Vec::new());
        };
        if query.len() != store.dims {
            {
                let mut state = self.state();
                state.reset_for_dims = Some(query.len());
                state.retry_at = 0;
            }
            self.ensure_building();
            return Err(EmbeddingError(format!(
                "the embedding model now returns {}-dimensional vectors but the stored ones have {}; the semantic index is being rebuilt",
                query.len(),
                store.dims
            )));
        }
        let mut scored: Vec<(&String, f32)> = store
            .entries
            .iter()
            .map(|(key, entry)| (key, dot(query, &entry.vector)))
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut ranked = Vec::new();
        for chunk in scored.chunks(RANK_CHUNK) {
            if ranked.len() >= want {
                break;
            }
            let similarity: HashMap<&str, f32> = chunk
                .iter()
                .map(|(key, score)| (key.as_str(), *score))
                .collect();
            let keys: Vec<String> = chunk.iter().map(|(key, _)| (*key).clone()).collect();
            let index = self.index.clone();
            let filters = filters.clone();
            let emails =
                tokio::task::spawn_blocking(move || index.get_emails_by_keys(&keys, &filters))
                    .await
                    .map_err(|error| EmbeddingError(error.to_string()))?
                    .map_err(|error| EmbeddingError(error.to_string()))?;
            for email in emails {
                let key = email
                    .message_id
                    .clone()
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| email.id.clone());
                let score = f64::from(similarity.get(key.as_str()).copied().unwrap_or(0.0));
                ranked.push((email, (score * 1000.0).round() / 1000.0));
            }
        }
        ranked.truncate(want);
        Ok(ranked)
    }

    /// The stored vectors for the configured model, re-read when another process has saved since.
    fn current(&self) -> Result<Option<Arc<Store>>, EmbeddingError> {
        Ok(self
            .read_store()?
            .filter(|store| store.model == self.config.model))
    }

    fn read_store(&self) -> Result<Option<Arc<Store>>, EmbeddingError> {
        let metadata = match std::fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(EmbeddingError(error.to_string())),
        };
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if let Some((store, mtime, size)) = &self.state().cached
            && *mtime == modified
            && *size == metadata.len()
        {
            return Ok(store.clone());
        }
        let bytes = pmb_core::regular_file::read_regular_file_bytes(&self.path, None)
            .map_err(|error| EmbeddingError(error.to_string()))?;
        let store = match decode(&bytes) {
            Ok(store) => Some(Arc::new(store)),
            Err(error) => {
                // Derived data: nothing to recover by hand, the next build replaces it.
                logger().warn(
                    &format!(
                        "Unreadable {} ({error}); the semantic index is rebuilt",
                        self.path.display()
                    ),
                    "EmbeddingService",
                    None,
                );
                None
            }
        };
        self.state().cached = Some((store.clone(), modified, metadata.len()));
        Ok(store)
    }

    fn save(&self, store: &Store) -> Result<(), EmbeddingError> {
        let fail = |error: std::io::Error| EmbeddingError(error.to_string());
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(fail)?;
        }
        write_file_atomic(&self.path, encode(store)).map_err(fail)?;
        let metadata = std::fs::metadata(&self.path).map_err(fail)?;
        self.state().cached = Some((
            Some(Arc::new(store.clone())),
            metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            metadata.len(),
        ));
        Ok(())
    }

    async fn build(self: &Arc<Self>) -> Result<(), EmbeddingError> {
        let lock = self.path.with_file_name("mail-embeddings.bin.build");
        let guard = tokio::task::spawn_blocking(move || acquire_file_lock(&lock))
            .await
            .map_err(|error| EmbeddingError(error.to_string()))?;
        match guard {
            Ok(guard) => {
                self.state().other_builder = false;
                let outcome = self.build_locked().await;
                drop(guard);
                outcome
            }
            Err(FileLockError::Timeout { .. }) => {
                // Another server process on this data directory is building; it saves as it goes and this one reads.
                let mut state = self.state();
                state.other_builder = true;
                state.retry_at = now_millis() + RETRY_AFTER_FAILURE_MS;
                Ok(())
            }
            Err(error) => Err(EmbeddingError(error.to_string())),
        }
    }

    async fn build_locked(&self) -> Result<(), EmbeddingError> {
        self.state().cached = None;
        let loaded = self.read_store()?;
        let reset = self.state().reset_for_dims.take();
        let mut store = match loaded {
            Some(loaded)
                if loaded.model == self.config.model
                    && reset.is_none_or(|dims| loaded.dims == dims) =>
            {
                (*loaded).clone()
            }
            _ => Store {
                model: self.config.model.clone(),
                dims: 0,
                entries: IndexMap::new(),
            },
        };
        // Vectors of another model or size stay on disk until the first new vector replaces them.
        let mut dirty = false;
        let sources = self.sources().await?;
        let corpus: Vec<(String, String, u32)> = sources
            .iter()
            .take(self.max_vectors)
            .map(|source| {
                let text = source_text(source);
                let hash = hash_text(&text);
                (source.key.clone(), text, hash)
            })
            .collect();
        let wanted: HashMap<&str, u32> = corpus
            .iter()
            .map(|(key, _, hash)| (key.as_str(), *hash))
            .collect();
        // Messages gone from the index (or past the newest max_vectors), and ones whose text changed.
        let before = store.entries.len();
        store.entries.retain(|key, entry| {
            wanted
                .get(key.as_str())
                .is_some_and(|hash| f64::from(*hash) == entry.hash)
        });
        dirty |= store.entries.len() != before;
        let pending = |store: &Store| -> Vec<(String, String, u32)> {
            corpus
                .iter()
                .filter(|(key, _, _)| !store.entries.contains_key(key))
                .cloned()
                .collect()
        };
        let mut queue = pending(&store);
        let mut unsaved = 0;
        let mut restarts = 0;
        let mut failure = None;
        while !queue.is_empty() {
            let batch: Vec<(String, String, u32)> =
                queue.iter().take(BATCH_SIZE).cloned().collect();
            let texts: Vec<String> = batch.iter().map(|(_, text, _)| text.clone()).collect();
            let vectors = match self.embed(&texts, BUILD_TIMEOUT_MS).await {
                Ok(vectors) => vectors,
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            };
            let dims = vectors.first().map_or(0, Vec::len);
            if dims != store.dims {
                if !store.entries.is_empty() {
                    restarts += 1;
                    if restarts > MAX_DIMENSION_RESTARTS {
                        failure = Some(EmbeddingError(format!(
                            "the embedding endpoint {} keeps changing the vector size ({} and {dims} dimensions); the semantic index build stopped after {MAX_DIMENSION_RESTARTS} restarts",
                            self.endpoint_label, store.dims
                        )));
                        break;
                    }
                    logger().info(
                        &format!(
                            "The embedding model now returns {dims} dimensions instead of {}; rebuilding the semantic index",
                            store.dims
                        ),
                        "EmbeddingService",
                        None,
                    );
                }
                store = Store {
                    model: self.config.model.clone(),
                    dims,
                    entries: IndexMap::new(),
                };
            }
            for ((key, _, hash), vector) in batch.iter().zip(vectors) {
                store.entries.insert(
                    key.clone(),
                    Entry {
                        hash: f64::from(*hash),
                        vector,
                    },
                );
            }
            dirty = true;
            unsaved += batch.len();
            queue = pending(&store);
            if unsaved >= SAVE_EVERY {
                self.save(&store)?;
                dirty = false;
                unsaved = 0;
            }
            if !queue.is_empty() {
                tokio::time::sleep(Duration::from_millis(BATCH_PAUSE_MS)).await;
            }
        }
        // Progress so far survives an endpoint that went away mid-build: the next build resumes from here.
        if dirty && let Err(error) = self.save(&store) {
            logger().warn(
                "Could not save the semantic index",
                "EmbeddingService",
                Some(json!({ "error": error.to_string() })),
            );
        }
        if let Some(error) = failure {
            return Err(error);
        }
        let mut state = self.state();
        state.last_error = None;
        state.last_built_at = Some(now_iso());
        state.retry_at = if state.reset_for_dims.is_none() {
            now_millis() + REBUILD_AFTER_MS
        } else {
            0
        };
        Ok(())
    }
}

/// One embedding service per account index in this process.
#[derive(Default)]
pub struct EmbeddingRegistry {
    services: Mutex<HashMap<String, Arc<EmbeddingService>>>,
}

impl EmbeddingRegistry {
    /// `embeddingsFor(bundle)`: the account's service, or `None` while PROTONMAIL_EMBEDDINGS_URL is unset.
    pub fn for_bundle(&self, bundle: &AccountBundle) -> Option<Arc<EmbeddingService>> {
        let config = bundle.config.runtime.embeddings.clone()?;
        Some(
            self.services
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(bundle.config.data_dir.clone())
                .or_insert_with(|| {
                    Arc::new(EmbeddingService::new(
                        config,
                        &bundle.config.data_dir,
                        bundle.index.clone(),
                        MAX_VECTORS,
                    ))
                })
                .clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_round_trips_and_damage_is_detected() {
        let mut entries = IndexMap::new();
        entries.insert(
            "<a@x>".to_owned(),
            Entry {
                hash: 1.0,
                vector: vec![0.6, 0.8],
            },
        );
        entries.insert(
            "INBOX::2".to_owned(),
            Entry {
                hash: 4_294_967_295.0,
                vector: vec![1.0, 0.0],
            },
        );
        let store = Store {
            model: "m".into(),
            dims: 2,
            entries,
        };
        let bytes = encode(&store);
        assert_eq!(&bytes[..8], b"PMEMB01\n");
        assert_eq!(bytes.len() % 4, 0);
        assert_eq!(decode(&bytes).unwrap(), store);
        assert_eq!(
            decode(&bytes[..bytes.len() - 1]).unwrap_err().0,
            "size does not match the header"
        );
        assert_eq!(decode(b"nope").unwrap_err().0, "not an embeddings file");
        let mut bad = bytes.clone();
        let last = bad.len() - 4;
        bad[last..].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(
            decode(&bad).unwrap_err().0,
            "vectors hold values that are not finite"
        );
    }

    #[test]
    fn text_and_hash_follow_the_reference() {
        let from = [pmb_core::types::EmailAddress {
            name: Some("Ann".into()),
            address: Some("a@x".into()),
        }];
        assert_eq!(text_for("Hi", &from, "body"), "Hi\nFrom: Ann <a@x>\nbody");
        assert_eq!(text_for("", &[], ""), "(empty)");
        // FNV-1a of "" and "a" (UTF-16 units).
        assert_eq!(hash_text(""), 0x811c_9dc5);
        assert_eq!(hash_text("a"), 0xe40c_292c);
        assert_eq!(normalize(vec![3.0, 4.0]), vec![0.6, 0.8]);
    }
}
