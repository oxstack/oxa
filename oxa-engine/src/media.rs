//! OpenAI media endpoints share the configured HTTP origin, transport and authentication.
use crate::{HttpRequest, Url};
use oxa_proto::CancelToken;
use serde_json::Value;

#[derive(Clone)]
pub struct Media {
    pub url: Url,
    key: Option<String>,
}
impl Media {
    pub fn new(base: &str, key: Option<String>) -> Result<Self, String> {
        let mut url = Url::parse(base).map_err(|e| e.to_string())?;
        if url.base_path.is_empty() {
            url.base_path = "/v1".into()
        }
        Ok(Self { url, key })
    }
    pub fn send(&self, path: &str, kind: &str, body: &[u8]) -> Result<Vec<u8>, String> {
        self.send_with_cancel(path, kind, body, &CancelToken::new())
    }
    pub fn send_with_cancel(
        &self,
        path: &str,
        kind: &str,
        body: &[u8],
        cancel: &CancelToken,
    ) -> Result<Vec<u8>, String> {
        if oxa_proto::offline() && !oxa_proto::is_loopback_host(&self.url.host) {
            return Err("Offline mode".into());
        }
        let mut headers = vec![("Content-Type", kind.to_string())];
        if let Some(key) = &self.key {
            headers.push(("Authorization", format!("Bearer {key}")))
        }
        let r = crate::http::request_with_cancel(
            &HttpRequest {
                url: &self.url,
                method: if path == "/models" { "GET" } else { "POST" },
                path,
                headers: &headers,
                body,
                timeout_ms: 600_000,
            },
            cancel,
        )
        .map_err(|e| e.to_string())?;
        if !(200..300).contains(&r.status) {
            return Err(format!("Media endpoint {path} returned HTTP {}", r.status));
        }
        Ok(r.body)
    }
    pub fn model(&self, kinds: &[&str]) -> Result<String, String> {
        let data: Value = serde_json::from_slice(&self.send("/models", "application/json", &[])?)
            .map_err(|e| e.to_string())?;
        select_model(&data, kinds)
            .ok_or_else(|| format!("No {} model listed. Specify a model explicitly.", kinds.join("/")))
    }
}

pub fn multipart(
    fields: &[(&str, &str)],
    name: &str,
    filename: &str,
    mime: &str,
    data: &[u8],
) -> (String, Vec<u8>) {
    let boundary = format!("oxa-{}", crate::new_idem_key());
    let mut body = Vec::new();
    for (key, value) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes());
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}
pub(crate) fn select_model(data: &Value, kinds: &[&str]) -> Option<String> {
    if kinds == ["image"] {
        return image_models(data).into_iter().next();
    }
    data["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["kind"].as_str().is_some_and(|k| kinds.contains(&k)))
        .filter_map(|r| r["id"].as_str())
        .min_by_key(|id| id.ends_with(":fast") || id.ends_with(":turbo"))
        .map(String::from)
}

/// Prefer fast over reference, keeping turbo as a fallback for turbo-only families.
pub(crate) fn image_models(data: &Value) -> Vec<String> {
    let mut families = std::collections::BTreeMap::new();
    for row in data["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["kind"] == "image")
    {
        let Some(id) = row["id"].as_str() else { continue };
        let (family, rank) = match id.rsplit_once(':') {
            Some((family, "fast")) => (family, 0),
            Some((family, "turbo")) => (family, 2),
            _ => (id, 1),
        };
        let choice = families.entry(family).or_insert((rank, id));
        *choice = (*choice).min((rank, id));
    }
    let mut choices: Vec<_> = families.into_values().collect();
    choices.sort_unstable();
    choices.into_iter().map(|(_, id)| id.to_owned()).collect()
}

#[test]
fn image_tiers_are_independent_of_catalog_order() {
    let mut rows = ["flux2-klein", "flux2-klein:fast", "flux2-klein:turbo"]
        .map(|id| serde_json::json!({"kind":"image","id":id}));
    for _ in 0..3 {
        let data = serde_json::json!({"data": rows});
        assert_eq!(
            select_model(&data, &["image"]).as_deref(),
            Some("flux2-klein:fast")
        );
        rows.rotate_left(1);
    }
}
