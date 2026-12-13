//! Thin client for the public HuggingFace Hub API.

use crate::error::{AppError, AppResult};
use serde::{Deserialize, Serialize};

pub const HF_ENDPOINT: &str = "https://huggingface.co";

/// The two runtimes we care about, and therefore the two file flavours.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    /// `*.safetensors` weights + configs, laid out as vLLM expects.
    Safetensors,
    /// One or more `*.gguf` shards for llama.cpp.
    Gguf,
    /// A HuggingFace dataset repo, downloaded as-is into the datasets folder.
    Dataset,
}

impl ModelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelKind::Safetensors => "safetensors",
            ModelKind::Gguf => "gguf",
            ModelKind::Dataset => "dataset",
        }
    }

    /// Hub API/URL namespace: models live at `/api/models`, datasets at `/api/datasets`.
    fn api_segment(self) -> &'static str {
        match self {
            ModelKind::Dataset => "datasets",
            _ => "models",
        }
    }

    /// Hub search filter that narrows results to repos containing this flavour.
    fn search_filter(self) -> Option<&'static str> {
        match self {
            ModelKind::Safetensors => Some("safetensors"),
            ModelKind::Gguf => Some("gguf"),
            ModelKind::Dataset => None,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "safetensors" | "vllm" => Some(ModelKind::Safetensors),
            "gguf" | "llamacpp" | "llama.cpp" => Some(ModelKind::Gguf),
            "dataset" | "datasets" => Some(ModelKind::Dataset),
            _ => None,
        }
    }

    /// Does this file belong to a download of this kind?
    pub fn wants(self, path: &str) -> bool {
        let lower = path.to_ascii_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        match self {
            ModelKind::Dataset => name != ".gitattributes",
            ModelKind::Gguf => lower.ends_with(".gguf"),
            ModelKind::Safetensors => {
                let root_auto_map_py = !lower.contains('/')
                    && lower.ends_with(".py")
                    && (name.starts_with("configuration_")
                        || name.starts_with("modeling_")
                        || name.starts_with("tokenization_")
                        || name.starts_with("processing_"));
                lower.ends_with(".safetensors")
                    || lower.ends_with(".safetensors.index.json")
                    || root_auto_map_py
                    || matches!(
                        name,
                        "config.json"
                            | "generation_config.json"
                            | "tokenizer.json"
                            | "tokenizer.model"
                            | "tokenizer_config.json"
                            | "special_tokens_map.json"
                            | "added_tokens.json"
                            | "preprocessor_config.json"
                            | "video_preprocessor_config.json"
                            | "processor_config.json"
                            | "chat_template.jinja"
                            | "chat_template.json"
                            | "quantize_config.json"
                            | "hf_quant_config.json"
                            | "params.json"
                            | "tekken.json"
                            | "vocab.json"
                            | "merges.txt"
                    )
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelSummary {
    pub id: String,
    pub downloads: u64,
    pub likes: u64,
    pub pipeline_tag: Option<String>,
    pub last_modified: Option<String>,
    pub gated: bool,
    pub tags: Vec<String>,
    /// Short blurb (Kaggle title/subtitle, GitHub description); the Hub search has none.
    pub description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawModel {
    id: String,
    #[serde(default)]
    downloads: u64,
    #[serde(default)]
    likes: u64,
    #[serde(default)]
    pipeline_tag: Option<String>,
    #[serde(default, rename = "lastModified")]
    last_modified: Option<String>,
    #[serde(default)]
    gated: serde_json::Value,
    #[serde(default)]
    tags: Vec<String>,
}

impl From<RawModel> for ModelSummary {
    fn from(r: RawModel) -> Self {
        ModelSummary {
            id: r.id,
            downloads: r.downloads,
            likes: r.likes,
            pipeline_tag: r.pipeline_tag,
            last_modified: r.last_modified,
            // `gated` is `false` or one of "auto" / "manual".
            gated: !matches!(r.gated, serde_json::Value::Bool(false) | serde_json::Value::Null),
            tags: r.tags,
            description: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RepoFile {
    pub path: String,
    pub size: u64,
    /// True when the file is one this `ModelKind` actually needs.
    pub relevant: bool,
}

#[derive(Debug, Deserialize)]
struct RawTreeEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    lfs: Option<RawLfs>,
}

#[derive(Debug, Deserialize)]
struct RawLfs {
    #[serde(default)]
    size: u64,
}

#[derive(Clone)]
pub struct HfClient {
    http: reqwest::Client,
    token: Option<String>,
}

impl HfClient {
    pub fn new(http: reqwest::Client, token: Option<String>) -> Self {
        Self { http, token }
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn authorize(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> AppResult<T> {
        Ok(self.get_json_with_next(url).await?.0)
    }

    async fn get_json_with_next<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
    ) -> AppResult<(T, Option<String>)> {
        let resp = self.authorize(self.http.get(url)).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(300).collect();
            return Err(match status.as_u16() {
                404 => AppError::NotFound(format!("not found on the Hub ({url})")),
                401 | 403 => AppError::Upstream(format!(
                    "{status} — the repo is gated or private; set HF_TOKEN and restart"
                )),
                _ => AppError::Upstream(format!("{status}: {snippet}")),
            });
        }
        let next = next_link(resp.headers());
        Ok((resp.json::<T>().await?, next))
    }

    /// Full-text search, restricted to repos that carry the requested flavour.
    pub async fn search(
        &self,
        query: &str,
        kind: ModelKind,
        limit: usize,
    ) -> AppResult<Vec<ModelSummary>> {
        let filter = kind.search_filter().map(|f| format!("&filter={f}")).unwrap_or_default();
        let url = format!(
            "{HF_ENDPOINT}/api/{}?search={}{filter}&sort=downloads&direction=-1&limit={}",
            kind.api_segment(),
            urlencoding::encode(query.trim()),
            limit.clamp(1, 100),
        );
        let raw: Vec<RawModel> = self.get_json(&url).await?;
        Ok(raw.into_iter().map(ModelSummary::from).collect())
    }

    pub async fn model_info(
        &self,
        repo_id: &str,
        revision: &str,
        kind: ModelKind,
    ) -> AppResult<ModelSummary> {
        let url = format!(
            "{HF_ENDPOINT}/api/{}/{}/revision/{}",
            kind.api_segment(),
            repo_id,
            urlencoding::encode(revision)
        );
        let raw: RawModel = self.get_json(&url).await?;
        Ok(raw.into())
    }

    /// Recursive file listing with real (LFS-aware) sizes, following Hub pagination.
    pub async fn list_files(
        &self,
        repo_id: &str,
        revision: &str,
        kind: ModelKind,
    ) -> AppResult<Vec<RepoFile>> {
        let mut next = Some(format!(
            "{HF_ENDPOINT}/api/{}/{}/tree/{}?recursive=true",
            kind.api_segment(),
            repo_id,
            urlencoding::encode(revision)
        ));
        let mut raw = Vec::new();
        for _ in 0..500 {
            let Some(url) = next else { break };
            let (page, next_url): (Vec<RawTreeEntry>, _) = self.get_json_with_next(&url).await?;
            raw.extend(page);
            next = next_url;
        }
        let mut files: Vec<RepoFile> = raw
            .into_iter()
            .filter(|e| e.kind == "file")
            .map(|e| RepoFile {
                relevant: kind.wants(&e.path),
                size: e.lfs.as_ref().map(|l| l.size).filter(|s| *s > 0).unwrap_or(e.size),
                path: e.path,
            })
            .collect();
        files.sort_by(|a, b| b.relevant.cmp(&a.relevant).then_with(|| a.path.cmp(&b.path)));
        Ok(files)
    }

    pub fn resolve_url(
        &self,
        kind: ModelKind,
        repo_id: &str,
        revision: &str,
        path: &str,
    ) -> String {
        let prefix = if kind == ModelKind::Dataset { "/datasets" } else { "" };
        let encoded_path = path
            .split('/')
            .map(|seg| urlencoding::encode(seg).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        format!(
            "{HF_ENDPOINT}{prefix}/{}/resolve/{}/{}",
            repo_id,
            urlencoding::encode(revision),
            encoded_path
        )
    }
}

/// Extract the `rel="next"` URL from RFC 8288 `Link` headers, restricted to `HF_ENDPOINT`
/// so `HF_TOKEN` is never forwarded off-origin.
fn next_link(headers: &reqwest::header::HeaderMap) -> Option<String> {
    for value in headers.get_all(reqwest::header::LINK) {
        let Ok(mut rest) = value.to_str() else { continue };
        while let Some((_, after_open)) = rest.split_once('<') {
            let Some((raw_url, after_close)) = after_open.split_once('>') else { break };
            let params_end = after_close.find(',').unwrap_or(after_close.len());
            let params = &after_close[..params_end];
            rest = &after_close[params_end..];
            let is_next = params.split(';').skip(1).map(str::trim).any(|p| {
                p.eq_ignore_ascii_case("rel=\"next\"") || p.eq_ignore_ascii_case("rel=next")
            });
            if is_next {
                let url = raw_url.trim();
                if url.starts_with(HF_ENDPOINT) && url[HF_ENDPOINT.len()..].starts_with('/') {
                    return Some(url.to_string());
                }
                if url.starts_with('/') && !url.starts_with("//") {
                    return Some(format!("{HF_ENDPOINT}{url}"));
                }
            }
        }
    }
    None
}

/// Reject anything that is not a plain `owner/name` (or bare `name`) repo id.
pub fn validate_repo_id(repo_id: &str) -> AppResult<()> {
    let ok = !repo_id.is_empty()
        && repo_id.len() <= 200
        && repo_id.matches('/').count() <= 1
        && !repo_id.starts_with('/')
        && !repo_id.ends_with('/')
        && repo_id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
        && !repo_id.contains("..");
    ok.then_some(()).ok_or_else(|| AppError::BadRequest(format!("invalid repo id: {repo_id:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue, LINK};

    #[test]
    fn parses_next_link_and_rejects_off_origin() {
        let mut h = HeaderMap::new();
        h.insert(
            LINK,
            HeaderValue::from_static(
                "<https://huggingface.co/api/models/a/b/tree/main?cursor=prev>; rel=\"prev\", \
                 <https://huggingface.co/api/models/a/b/tree/main?cursor=abc%3D>; rel=\"next\"",
            ),
        );
        assert_eq!(
            next_link(&h).as_deref(),
            Some("https://huggingface.co/api/models/a/b/tree/main?cursor=abc%3D")
        );

        let mut rel = HeaderMap::new();
        rel.insert(LINK, HeaderValue::from_static("</api/models/a/b/tree/main?c=1>; rel=next"));
        assert_eq!(
            next_link(&rel).as_deref(),
            Some("https://huggingface.co/api/models/a/b/tree/main?c=1")
        );

        for bad in [
            "<https://evil.example/api>; rel=\"next\"",
            "<https://huggingface.co.evil.example/api>; rel=\"next\"",
            "<//evil.example/api>; rel=\"next\"",
            "<https://huggingface.co/api/models/a/b>; rel=\"prev\"",
        ] {
            let mut m = HeaderMap::new();
            m.insert(LINK, HeaderValue::from_static(bad));
            assert_eq!(next_link(&m), None, "{bad}");
        }
    }

    #[test]
    fn safetensors_wants_weights_configs_and_root_custom_code() {
        for wanted in [
            "config.json",
            "added_tokens.json",
            "generation_config.json",
            "tokenizer.json",
            "tokenizer_config.json",
            "special_tokens_map.json",
            "vocab.json",
            "merges.txt",
            "model.safetensors.index.json",
            "consolidated.safetensors.index.json",
            "model-00001-of-00006.safetensors",
            "hf_quant_config.json",
            "quantize_config.json",
            "modeling_nemotron.py",
            "configuration_nemotron.py",
        ] {
            assert!(ModelKind::Safetensors.wants(wanted), "{wanted}");
        }

        for extra in [
            ".gitattributes",
            "README.md",
            "pytorch_model.bin",
            "evaluation/arguments.py",
            "evaluation/modeling_helper.py",
            "evaluation/data/gpqa/gpqa_test.json",
        ] {
            assert!(!ModelKind::Safetensors.wants(extra), "{extra}");
        }
    }
}
