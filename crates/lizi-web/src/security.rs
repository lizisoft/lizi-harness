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
    for server in &mut redacted.mcp_servers {
        for value in server.env.values_mut() {
            if !value.is_empty() {
                *value = API_KEY_MASK_MARKER.repeat(2);
            }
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
    for server in &mut incoming.mcp_servers {
        for (name, value) in &mut server.env {
            if !is_masked_api_key(value) {
                continue;
            }
            let Some(previous) = existing
                .mcp_servers
                .iter()
                .find(|s| {
                    s.name == server.name && s.command == server.command && s.args == server.args
                })
                .and_then(|s| s.env.get(name))
            else {
                return Err(anyhow!(
                    "扩展启动方式已变化，请先核对并重新设置该扩展的环境变量。"
                ));
            };
            value.clone_from(previous);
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
    let Ok(host) = trimmed.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    if trimmed.contains('@') || trimmed.ends_with(':') {
        return false;
    }
    let Some(suffix) = trimmed.strip_prefix(host.host()) else {
        return false;
    };
    (suffix.is_empty() || host.port_u16().is_some())
        && matches!(host.host(), "127.0.0.1" | "localhost" | "[::1]")
}

pub(crate) fn is_loopback_origin(origin_header: &str) -> bool {
    let trimmed = origin_header.trim().to_ascii_lowercase();
    let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return false;
    };
    is_loopback_host(rest)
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
        let same_host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|host| origin.eq_ignore_ascii_case(&format!("http://{host}")));
        if !is_loopback_origin(origin) || !same_host {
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
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    response
}
