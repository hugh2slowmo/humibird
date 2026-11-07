//! Embedding requests are independent of chat requests and conversation prompts.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use futures::{AsyncReadExt as _, future::BoxFuture};
use http_client::{
    AsyncBody, HttpClient, HttpRequestExt as _, Method, RedirectPolicy, Request, Url,
};
use serde::Deserialize;
use serde_json::json;

const MAX_BATCH: usize = 32;
const MAX_INPUT_BYTES: usize = 512 * 1024;
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DIMENSIONS: usize = 65_536;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbeddingPurpose {
    Document,
    Query,
}

pub trait EmbeddingProvider: Send + Sync {
    /// Stable pipeline identity, excluding credentials. Changing it requires
    /// re-embedding rather than mixing incompatible vectors in one index.
    fn identity(&self) -> String;

    fn embed(
        &self,
        texts: Vec<String>,
        purpose: EmbeddingPurpose,
    ) -> BoxFuture<'static, Result<Vec<Vec<f32>>>>;
}

#[derive(Clone)]
pub struct OpenAiEmbeddings {
    client: Arc<dyn HttpClient>,
    endpoint: String,
    model: String,
    api_key: Option<String>,
    document_prefix: String,
    query_prefix: String,
}

impl OpenAiEmbeddings {
    pub fn new(
        client: Arc<dyn HttpClient>,
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
    ) -> Result<Self> {
        let base_url = base_url.into();
        let url = Url::parse(base_url.trim())
            .map_err(|_| anyhow::anyhow!("invalid embedding base URL"))?;
        ensure!(
            matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
            "embedding base URL must use HTTP or HTTPS and include a host"
        );
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "embedding base URL must not contain credentials, a query, or a fragment"
        );
        let model = model.into().trim().to_owned();
        ensure!(!model.is_empty(), "embedding model is required");
        let api_key = api_key
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty());
        ensure!(
            api_key
                .as_ref()
                .is_none_or(|key| !key.contains(['\r', '\n'])),
            "invalid embedding API key"
        );
        Ok(Self {
            client,
            endpoint: format!("{}/embeddings", url.as_str().trim_end_matches('/')),
            model,
            api_key,
            document_prefix: String::new(),
            query_prefix: String::new(),
        })
    }

    pub fn with_prefixes(mut self, document: String, query: String) -> Self {
        self.document_prefix = document;
        self.query_prefix = query;
        self
    }

    async fn request(
        &self,
        texts: Vec<String>,
        purpose: EmbeddingPurpose,
    ) -> Result<Vec<Vec<f32>>> {
        ensure!(
            !texts.is_empty() && texts.len() <= MAX_BATCH,
            "embedding batch must contain between 1 and 32 texts"
        );
        ensure!(
            texts.iter().all(|text| !text.trim().is_empty()),
            "embedding input must not be blank"
        );
        let prefix = match purpose {
            EmbeddingPurpose::Document => &self.document_prefix,
            EmbeddingPurpose::Query => &self.query_prefix,
        };
        let size = texts
            .iter()
            .map(|text| text.len().saturating_add(prefix.len()))
            .try_fold(0usize, |sum, size| sum.checked_add(size));
        ensure!(
            size.is_some_and(|size| size <= MAX_INPUT_BYTES),
            "embedding batch exceeds 512 KiB of input text"
        );
        let input: Vec<_> = texts
            .into_iter()
            .map(|text| format!("{prefix}{text}"))
            .collect();
        let count = input.len();
        let body = json!({"model": self.model, "input": input, "encoding_format": "float"});
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(&self.endpoint)
            .header("Content-Type", "application/json")
            .follow_redirects(RedirectPolicy::NoFollow)
            .timeout(TIMEOUT);
        if let Some(key) = &self.api_key {
            builder = builder.header("Authorization", format!("Bearer {key}"));
        }
        let request = builder
            .body(AsyncBody::from(body.to_string()))
            .map_err(|_| anyhow::anyhow!("embedding request could not be built"))?;
        let mut response = self
            .client
            .send(request)
            .await
            .map_err(|_| anyhow::anyhow!("embedding service could not be reached"))?;
        ensure!(
            response.status().is_success(),
            "embedding service answered HTTP {}",
            response.status()
        );
        let mut body = Vec::new();
        response
            .body_mut()
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut body)
            .await
            .map_err(|_| anyhow::anyhow!("embedding response could not be read"))?;
        ensure!(
            body.len() as u64 <= MAX_RESPONSE_BYTES,
            "embedding response exceeds 8 MiB"
        );
        let response: EmbeddingsResponse = serde_json::from_slice(&body)
            .map_err(|_| anyhow::anyhow!("embedding service returned an invalid response"))?;
        validate(response, count)
    }
}

impl EmbeddingProvider for OpenAiEmbeddings {
    fn identity(&self) -> String {
        json!({
            "version": 1,
            "endpoint": self.endpoint,
            "model": self.model,
            "document_prefix": self.document_prefix,
            "query_prefix": self.query_prefix,
        })
        .to_string()
    }

    fn embed(
        &self,
        texts: Vec<String>,
        purpose: EmbeddingPurpose,
    ) -> BoxFuture<'static, Result<Vec<Vec<f32>>>> {
        let provider = self.clone();
        Box::pin(async move { provider.request(texts, purpose).await })
    }
}

#[derive(Deserialize)]
struct EmbeddingsResponse {
    data: Vec<Embedding>,
}

#[derive(Deserialize)]
struct Embedding {
    index: usize,
    embedding: Vec<f32>,
}

fn validate(response: EmbeddingsResponse, count: usize) -> Result<Vec<Vec<f32>>> {
    ensure!(
        response.data.len() == count,
        "embedding response count does not match the input batch"
    );
    let dimensions = response.data.first().map_or(0, |item| item.embedding.len());
    ensure!(
        (1..=MAX_DIMENSIONS).contains(&dimensions),
        "embedding response has invalid dimensions"
    );
    let mut ordered = vec![None; count];
    for item in response.data {
        ensure!(
            item.index < count && ordered[item.index].is_none(),
            "embedding response has duplicate or out-of-range indices"
        );
        ensure!(
            item.embedding.len() == dimensions,
            "embedding response has inconsistent dimensions"
        );
        ensure!(
            item.embedding.iter().all(|value| value.is_finite())
                && item.embedding.iter().any(|value| *value != 0.0),
            "embedding vectors must be finite and nonzero"
        );
        ordered[item.index] = Some(item.embedding);
    }
    ordered
        .into_iter()
        .map(|vector| vector.context("embedding response is missing an input index"))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use futures::executor::block_on;
    use http_client::{Inner, Response, http};
    use serde_json::Value;

    use super::*;

    struct Captured {
        method: Method,
        uri: String,
        authorization: Option<String>,
        body: Value,
    }

    struct FakeClient {
        responses: Mutex<VecDeque<Response<AsyncBody>>>,
        requests: Mutex<Vec<Captured>>,
    }

    impl FakeClient {
        fn new(responses: Vec<(u16, String)>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(
                    responses
                        .into_iter()
                        .map(|(status, body)| {
                            http::Response::builder()
                                .status(status)
                                .body(AsyncBody::from(body))
                                .unwrap()
                        })
                        .collect(),
                ),
                requests: Mutex::new(Vec::new()),
            })
        }
    }

    impl HttpClient for FakeClient {
        fn user_agent(&self) -> Option<&http::HeaderValue> {
            None
        }
        fn proxy(&self) -> Option<&Url> {
            None
        }
        fn send(
            &self,
            request: Request<AsyncBody>,
        ) -> BoxFuture<'static, Result<Response<AsyncBody>>> {
            let body = match &request.body().0 {
                Inner::Bytes(cursor) => serde_json::from_slice(cursor.get_ref()).unwrap(),
                _ => Value::Null,
            };
            self.requests.lock().unwrap().push(Captured {
                method: request.method().clone(),
                uri: request.uri().to_string(),
                authorization: request
                    .headers()
                    .get("authorization")
                    .map(|header| header.to_str().unwrap().to_owned()),
                body,
            });
            let response = self.responses.lock().unwrap().pop_front();
            Box::pin(async move { response.context("no scripted response") })
        }
    }

    fn one() -> String {
        r#"{"data":[{"index":0,"embedding":[1.0,0.5]}]}"#.into()
    }

    #[test]
    fn embeddings_send_prefixed_batches_and_restore_response_order() {
        let client = FakeClient::new(vec![
            (
                200,
                r#"{"data":[{"index":1,"embedding":[0.0,1.0]},{"index":0,"embedding":[1.0,0.0]}]}"#
                    .into(),
            ),
            (200, one()),
        ]);
        let provider = OpenAiEmbeddings::new(
            client.clone(),
            "http://localhost:11434/v1/",
            "model",
            Some("secret-key".into()),
        )
        .unwrap()
        .with_prefixes("passage: ".into(), "query: ".into());
        assert_eq!(
            block_on(provider.embed(
                vec!["first".into(), "第二段".into()],
                EmbeddingPurpose::Document
            ))
            .unwrap(),
            vec![vec![1.0, 0.0], vec![0.0, 1.0]]
        );
        block_on(provider.embed(vec!["question".into()], EmbeddingPurpose::Query)).unwrap();
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests[0].method, Method::POST);
        assert_eq!(requests[0].uri, "http://localhost:11434/v1/embeddings");
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer secret-key")
        );
        assert_eq!(
            requests[0].body,
            json!({"model":"model","input":["passage: first","passage: 第二段"],"encoding_format":"float"})
        );
        assert_eq!(requests[1].body["input"], json!(["query: question"]));
        assert!(!provider.identity().contains("secret-key"));
        assert!(provider.identity().contains("passage: "));
    }

    #[test]
    fn local_embeddings_need_no_key_and_pipeline_identity_tracks_configuration() {
        let client = FakeClient::new(vec![(200, one())]);
        let provider =
            OpenAiEmbeddings::new(client.clone(), "http://localhost:8080/v1", "model", None)
                .unwrap();
        block_on(provider.embed(vec!["text".into()], EmbeddingPurpose::Document)).unwrap();
        assert!(client.requests.lock().unwrap()[0].authorization.is_none());
        let rotated = OpenAiEmbeddings::new(
            client.clone(),
            "http://localhost:8080/v1/",
            "model",
            Some("new-key".into()),
        )
        .unwrap();
        assert_eq!(provider.identity(), rotated.identity());
        assert_ne!(
            provider.identity(),
            rotated
                .with_prefixes("document: ".into(), String::new())
                .identity()
        );
        assert_ne!(
            provider.identity(),
            OpenAiEmbeddings::new(
                client.clone(),
                "http://localhost:8080/v1",
                "other-model",
                None
            )
            .unwrap()
            .identity()
        );
        assert_ne!(
            provider.identity(),
            OpenAiEmbeddings::new(client, "http://localhost:8081/v1", "model", None)
                .unwrap()
                .identity()
        );
    }

    #[test]
    fn invalid_inputs_are_rejected_before_sending() {
        let client = FakeClient::new(Vec::new());
        for url in [
            "file:///tmp/model",
            "not-a-url",
            "https://user:secret@example.com/v1",
            "https://example.com/v1?key=secret",
            "https://example.com/v1#fragment",
        ] {
            assert!(OpenAiEmbeddings::new(client.clone(), url, "model", None).is_err());
        }
        assert!(OpenAiEmbeddings::new(client.clone(), "http://localhost/v1", " ", None).is_err());
        let provider =
            OpenAiEmbeddings::new(client.clone(), "http://localhost/v1", "model", None).unwrap();
        for texts in [
            vec![],
            vec![" ".into()],
            vec!["x".into(); 33],
            vec!["x".repeat(MAX_INPUT_BYTES + 1)],
        ] {
            assert!(block_on(provider.embed(texts, EmbeddingPurpose::Document)).is_err());
        }
        assert!(
            block_on(
                provider
                    .with_prefixes("x".repeat(MAX_INPUT_BYTES), String::new())
                    .embed(vec!["x".into()], EmbeddingPurpose::Document)
            )
            .is_err()
        );
        assert!(client.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn malformed_vectors_and_indices_are_rejected() {
        for body in [
            "not json",
            r#"{"data":[]}"#,
            r#"{"data":[{"index":0,"embedding":[]},{"index":1,"embedding":[] }]}"#,
            r#"{"data":[{"index":0,"embedding":[1]},{"index":0,"embedding":[2]}]}"#,
            r#"{"data":[{"index":0,"embedding":[1]},{"index":2,"embedding":[2]}]}"#,
            r#"{"data":[{"index":0,"embedding":[1]},{"index":1,"embedding":[1,2]}]}"#,
            r#"{"data":[{"index":0,"embedding":[0,0]},{"index":1,"embedding":[1,2]}]}"#,
            r#"{"data":[{"index":0,"embedding":[1e100]},{"index":1,"embedding":[1]}]}"#,
        ] {
            let client = FakeClient::new(vec![(200, body.into())]);
            let provider =
                OpenAiEmbeddings::new(client, "http://localhost/v1", "model", None).unwrap();
            assert!(
                block_on(
                    provider.embed(vec!["one".into(), "two".into()], EmbeddingPurpose::Document)
                )
                .is_err(),
                "{body}"
            );
        }
        assert!(
            validate(
                EmbeddingsResponse {
                    data: vec![Embedding {
                        index: 0,
                        embedding: vec![1.0; MAX_DIMENSIONS + 1]
                    }]
                },
                1
            )
            .is_err()
        );
        assert!(
            validate(
                EmbeddingsResponse {
                    data: vec![Embedding {
                        index: 0,
                        embedding: vec![f32::NAN]
                    }]
                },
                1
            )
            .is_err()
        );
    }

    #[test]
    fn failures_and_oversized_responses_do_not_expose_provider_bodies() {
        for status in [302, 401, 429, 500] {
            let client = FakeClient::new(vec![(status, "secret-key private-input".into())]);
            let provider = OpenAiEmbeddings::new(
                client,
                "http://localhost/v1",
                "model",
                Some("secret-key".into()),
            )
            .unwrap();
            let error =
                block_on(provider.embed(vec!["private-input".into()], EmbeddingPurpose::Document))
                    .unwrap_err()
                    .to_string();
            assert!(error.contains(&status.to_string()));
            assert!(!error.contains("secret-key") && !error.contains("private-input"));
        }
        let client = FakeClient::new(vec![(200, " ".repeat(MAX_RESPONSE_BYTES as usize + 1))]);
        let provider = OpenAiEmbeddings::new(client, "http://localhost/v1", "model", None).unwrap();
        assert!(
            block_on(provider.embed(vec!["text".into()], EmbeddingPurpose::Query))
                .unwrap_err()
                .to_string()
                .contains("8 MiB")
        );
        let provider = OpenAiEmbeddings::new(
            FakeClient::new(Vec::new()),
            "http://localhost/v1",
            "model",
            None,
        )
        .unwrap();
        assert_eq!(
            block_on(provider.embed(vec!["text".into()], EmbeddingPurpose::Query))
                .unwrap_err()
                .to_string(),
            "embedding service could not be reached"
        );
    }
}
