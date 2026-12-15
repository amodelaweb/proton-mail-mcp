//! Semantic search over a fake local embedding endpoint (reference test/semantic-search): never a real one.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{Rig, inbox, message, runtime};
use pmb_core::types::{EmbeddingsApi, EmbeddingsConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Vectors by topic: invoice and payment are close, anything else is far.
fn vector(text: &str) -> Value {
    let lower = text.to_lowercase();
    if lower.contains("invoice") {
        json!([1.0, 0.0])
    } else if lower.contains("payment") {
        json!([0.9, 0.1])
    } else {
        json!([0.0, 1.0])
    }
}

/// An Ollama-like `/api/embed`; counts the requests.
async fn endpoint(requests: Arc<AtomicUsize>, status: u16) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let body = loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buffer).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|l| {
                                l.to_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if buffer.len() >= end + 4 + length {
                            break buffer[end + 4..end + 4 + length].to_vec();
                        }
                    }
                };
                requests.fetch_add(1, Ordering::SeqCst);
                let request: Value = serde_json::from_slice(&body).unwrap();
                let embeddings: Vec<Value> = request["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| vector(t.as_str().unwrap()))
                    .collect();
                let answer = if status == 200 {
                    json!({ "embeddings": embeddings }).to_string()
                } else {
                    "model not found".into()
                };
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

async fn rig_with_endpoint(port: u16) -> Rig {
    let mut settings = runtime();
    settings.embeddings = Some(EmbeddingsConfig {
        url: format!("http://127.0.0.1:{port}/api/embed"),
        api: EmbeddingsApi::Ollama,
        model: "test-embed".into(),
        allow_remote: false,
    });
    Rig::start_with(
        vec![(
            "owner@example.com",
            inbox(vec![
                message(1, "Your invoice", "a@x.com"),
                message(2, "Payment due", "b@x.com"),
                message(3, "Lunch", "c@x.com"),
            ]),
        )],
        settings,
    )
    .await
}

#[tokio::test]
async fn semantic_search_finds_mail_by_meaning_once_the_vectors_are_built() {
    let requests = Arc::new(AtomicUsize::new(0));
    let rig = rig_with_endpoint(endpoint(requests.clone(), 200).await).await;
    // The first search starts the build in the background and answers by words.
    let first = rig
        .call("search_indexed_emails", json!({ "query": "payment" }))
        .await
        .json
        .unwrap();
    assert!(first["total"].as_u64().unwrap() >= 1);
    let service = rig
        .dispatcher
        .context()
        .embeddings
        .for_bundle(rig.dispatcher.context().primary())
        .unwrap();
    service.idle().await;
    let status = service.status().await.unwrap();
    assert_eq!(status["vectors"], 3, "{status}");
    assert_eq!(status["dimensions"], 2);
    assert!(rig.dirs[0].path().join("mail-embeddings.bin").exists());

    let semantic = rig
        .call(
            "search_indexed_emails",
            json!({ "query": "payment", "mode": "semantic" }),
        )
        .await
        .json
        .unwrap();
    assert_eq!(semantic["mode"], "semantic");
    let subjects: Vec<&str> = semantic["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["subject"].as_str().unwrap())
        .collect();
    assert_eq!(
        &subjects[..2],
        &["Payment due", "Your invoice"],
        "{semantic}"
    );
    assert_eq!(semantic["emails"][0]["similarity"], 1.0);
    // Hybrid is the default once vectors exist.
    let hybrid = rig
        .call("search_indexed_emails", json!({ "query": "payment" }))
        .await
        .json
        .unwrap();
    assert_eq!(hybrid["mode"], "hybrid");
    assert_eq!(hybrid["emails"][0]["subject"], "Payment due");
    let lexical = rig
        .call(
            "search_indexed_emails",
            json!({ "query": "payment", "mode": "lexical" }),
        )
        .await
        .json
        .unwrap();
    assert!(lexical.get("mode").is_none());
    assert_eq!(lexical["total"], 1);
}

#[tokio::test]
async fn an_endpoint_that_fails_leaves_a_words_only_result_with_a_note() {
    let rig = rig_with_endpoint(endpoint(Arc::new(AtomicUsize::new(0)), 404).await).await;
    rig.call("search_indexed_emails", json!({ "query": "payment" }))
        .await;
    let service = rig
        .dispatcher
        .context()
        .embeddings
        .for_bundle(rig.dispatcher.context().primary())
        .unwrap();
    service.idle().await;
    let answer = rig
        .call(
            "search_indexed_emails",
            json!({ "query": "payment", "mode": "semantic" }),
        )
        .await
        .json
        .unwrap();
    assert_eq!(answer["mode"], "lexical");
    let note = answer["semanticNotes"][0].as_str().unwrap();
    assert!(
        note.starts_with(
            "Semantic search is unavailable (the embedding endpoint http://127.0.0.1:"
        ),
        "{note}"
    );
    assert!(
        note.contains("answered HTTP 404: model not found"),
        "{note}"
    );
}

#[tokio::test]
async fn a_remote_endpoint_is_refused_without_the_opt_in() {
    let mut settings = runtime();
    settings.embeddings = Some(EmbeddingsConfig {
        url: "http://example.com/api/embed".into(),
        api: EmbeddingsApi::Ollama,
        model: "m".into(),
        allow_remote: false,
    });
    let rig = Rig::start_with(
        vec![("owner@example.com", inbox(vec![message(1, "x", "a@x.com")]))],
        settings,
    )
    .await;
    let answer = rig
        .call(
            "search_indexed_emails",
            json!({ "query": "x", "mode": "semantic" }),
        )
        .await
        .json
        .unwrap();
    assert_eq!(answer["mode"], "lexical");
    assert!(
        answer["semanticNotes"][0]
            .as_str()
            .unwrap()
            .contains("which is not this computer"),
        "{answer}"
    );
}
