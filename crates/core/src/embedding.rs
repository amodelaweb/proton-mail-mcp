//! The check on PROTONMAIL_EMBEDDINGS_URL (reference `checkEmbeddingsEndpoint` in `services/embedding-service.ts`;
//! the client itself lives in pmb-tools).

use crate::helpers::trim_slashes;
use crate::tls::is_local_bridge_host;
use crate::types::EmbeddingsApi;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct EmbeddingsEndpointError(pub String);

/// The endpoint with its trailing slashes removed, and which API it speaks (by path: `/api/embed` is Ollama,
/// `.../embeddings` OpenAI-compatible). A host other than this machine is refused unless `allow_remote`, since every
/// indexed message's text goes there.
pub fn check_embeddings_endpoint(
    raw: &str,
    allow_remote: bool,
) -> Result<(String, EmbeddingsApi), EmbeddingsEndpointError> {
    let fail = |message: String| Err(EmbeddingsEndpointError(message));
    let Ok(mut url) = url::Url::parse(raw) else {
        return fail(format!(
            "PROTONMAIL_EMBEDDINGS_URL is not a valid URL: {raw}"
        ));
    };
    if url.scheme() != "http" && url.scheme() != "https" {
        return fail(format!(
            "PROTONMAIL_EMBEDDINGS_URL must be an http:// or https:// URL, got: {raw}"
        ));
    }
    let path = trim_slashes(url.path(), false).to_owned();
    url.set_path(&path);
    let api = if url.path().ends_with("/api/embed") {
        EmbeddingsApi::Ollama
    } else if url.path().ends_with("/embeddings") {
        EmbeddingsApi::Openai
    } else {
        return fail(format!(
            "PROTONMAIL_EMBEDDINGS_URL must end with /api/embed (Ollama) or /v1/embeddings (OpenAI-compatible), got: {raw}"
        ));
    };
    let host = url
        .host_str()
        .unwrap_or("")
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    if !allow_remote && !is_local_bridge_host(&host) {
        return fail(format!(
            "PROTONMAIL_EMBEDDINGS_URL points to {}, which is not this computer. Semantic search sends the subject, sender and first lines of your messages to that endpoint, so your mail text would leave this machine. Use an endpoint on localhost, 127.0.0.1 or [::1], or set PROTONMAIL_EMBEDDINGS_ALLOW_REMOTE=true if you accept that.",
            url.host_str().unwrap_or("")
        ));
    }
    Ok((url.to_string(), api))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_checked_by_scheme_path_and_host() {
        assert_eq!(
            check_embeddings_endpoint("http://localhost:11434/api/embed/", false),
            Ok((
                "http://localhost:11434/api/embed".into(),
                EmbeddingsApi::Ollama
            ))
        );
        assert_eq!(
            check_embeddings_endpoint("http://[::1]:8080/v1/embeddings", false).map(|(_, api)| api),
            Ok(EmbeddingsApi::Openai)
        );
        let error = |raw: &str, remote| check_embeddings_endpoint(raw, remote).unwrap_err().0;
        assert_eq!(
            error("not a url", false),
            "PROTONMAIL_EMBEDDINGS_URL is not a valid URL: not a url"
        );
        assert!(
            error("ftp://localhost/api/embed", false)
                .contains("must be an http:// or https:// URL")
        );
        assert!(error("http://localhost/v1/models", false).contains("must end with /api/embed"));
        assert!(
            error("https://api.example.com/v1/embeddings", false)
                .starts_with("PROTONMAIL_EMBEDDINGS_URL points to api.example.com,")
        );
        assert!(check_embeddings_endpoint("https://api.example.com/v1/embeddings", true).is_ok());
        for refused in [
            "http://evil.com#@127.0.0.1/api/embed",
            "http://0.0.0.0:11434/api/embed",
            "http://[::ffff:127.0.0.1]:11434/api/embed",
            "http://[::]:11434/api/embed",
            "http://localhost./api/embed",
            "http://127.0.0.2/api/embed",
            "http://[::1].evil.com/api/embed",
            "http://localtest.me/api/embed",
            "http://169.254.169.254/api/embed",
            "https://example.com/v1/embeddings",
        ] {
            assert!(
                check_embeddings_endpoint(refused, false).is_err(),
                "{refused}"
            );
        }
        for accepted in [
            "http://localhost:11434/api/embed",
            "http://127.0.0.1:11434/api/embed/",
            "http://[::1]:11434/api/embed",
            "http://LOCALHOST/v1/embeddings",
            "http://2130706433/api/embed",
            "http://127.1/api/embed",
        ] {
            assert!(
                check_embeddings_endpoint(accepted, false).is_ok(),
                "{accepted}"
            );
        }
    }
}
