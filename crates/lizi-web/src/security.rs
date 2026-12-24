use crate::api_error;
use anyhow::{anyhow, Result};
use axum::{
    extract::Request,
    http::{header, StatusCode},
    middleware::Next,
    response::Response,
};
use lizi_store::{HarnessConfig, ModelProfile};

const API_KEY_MASK_MARKER: &str = "••••";

/// Mask an API key before exposing config over HTTP so secrets are never leaked in plaintext.
pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return format!("{}{}", API_KEY_MASK_MARKER, API_KEY_MASK_MARKER);
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{}{}{}", head, API_KEY_MASK_MARKER, tail)
}

pub fn is_masked_api_key(key: &str) -> bool {
    key.contains(API_KEY_MASK_MARKER)
}

pub(crate) fn redact_config(cfg: &HarnessConfig) -> HarnessConfig {
    let mut redacted = cfg.clone();
    for p in &mut redacted.profiles {
        if !p.api_key.trim().is_empty() {
            p.api_key = mask_api_key(&p.api_key);
        }
    }
    redacted
}

pub(crate) fn restore_masked_keys(
    incoming: &mut HarnessConfig,
    existing: &HarnessConfig,
) -> Result<()> {
    for p in &mut incoming.profiles {
        if is_masked_api_key(&p.api_key) {
            if let Some(saved) = existing.profiles.iter().find(|ep| ep.id == p.id) {
                if !same_model_endpoint(saved, &p.provider, &p.api_base) {
                    return Err(changed_endpoint());
                }
                p.api_key.clone_from(&saved.api_key);
            } else {
                p.api_key.clear();
            }
        }
    }
    Ok(())
}

fn same_model_endpoint(saved: &ModelProfile, provider: &str, api_base: &str) -> bool {
    saved.provider.eq_ignore_ascii_case(provider)
        && saved.api_base.trim().trim_end_matches('/') == api_base.trim().trim_end_matches('/')
}

fn changed_endpoint() -> anyhow::Error {
    anyhow!("供应商或 API 地址已更改，请重新填写该地址的 API Key，或清空密钥以保存不需要认证的本地模型。")
}

pub(crate) fn resolve_request_key(
    existing: &HarnessConfig,
    profile_id: Option<&str>,
    provider: &str,
    api_base: &str,
) -> Result<String> {
    existing
        .profiles
        .iter()
        .find(|saved| {
            profile_id.is_none_or(|id| saved.id == id)
                && same_model_endpoint(saved, provider, api_base)
        })
        .map(|saved| saved.api_key.clone())
        .ok_or_else(changed_endpoint)
}

pub(crate) fn is_loopback_host(host_header: &str) -> bool {
    let trimmed = host_header.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return false;
    }
    let host_only = if trimmed.starts_with('[') {
        trimmed.find(']').map(|end| &trimmed[1..end]).unwrap_or("")
    } else {
        trimmed.split(':').next().unwrap_or("")
    };
    matches!(host_only, "127.0.0.1" | "localhost" | "::1")
}

pub(crate) fn is_loopback_origin(origin_header: &str) -> bool {
    let trimmed = origin_header.trim().to_ascii_lowercase();
    let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    is_loopback_host(authority)
}

/// Localhost defense middleware: blocks DNS Rebinding (`Host`) and cross-site browser requests
/// (`Origin` / `Sec-Fetch-Site`) from invoking local Studio APIs.
pub(crate) async fn local_origin_guard(req: Request, next: Next) -> Response {
    if let Some(host) = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    {
        if !is_loopback_host(host) {
            return api_error(
                StatusCode::FORBIDDEN,
                "forbidden host header: local Studio accepts loopback hosts only",
            );
        }
    }
    if let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        if !is_loopback_origin(origin) {
            return api_error(
                StatusCode::FORBIDDEN,
                "forbidden cross-origin request to local Studio API",
            );
        }
    }
    if let Some(sfs) = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
    {
        if sfs.eq_ignore_ascii_case("cross-site") {
            return api_error(
                StatusCode::FORBIDDEN,
                "forbidden cross-site request to local Studio API",
            );
        }
    }
    next.run(req).await
}
