use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::Url;
use ring::hmac;
use serde_json::json;
use std::{net::IpAddr, time::Duration};

use super::{Channel, ChannelKind, Receipt, ReceiptKind, ReceiptStatus};

pub(crate) const SIGNATURE_HEADER: &str = "x-lizi-signature";
const NETWORK_TIMEOUT: Duration = Duration::from_secs(10);

fn is_literal_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
}

pub(super) fn validate_url(kind: ChannelKind, raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| anyhow!("Webhook 地址格式无效"))?;
    if raw.len() > 2048
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(anyhow!("Webhook 地址不能包含登录信息或片段"));
    }
    let valid = match kind {
        ChannelKind::Dingtalk => {
            official_url(&url, "oapi.dingtalk.com", "/robot/send", "access_token")
        }
        ChannelKind::Wecom => {
            official_url(&url, "qyapi.weixin.qq.com", "/cgi-bin/webhook/send", "key")
        }
        ChannelKind::Webhook => {
            if is_literal_loopback(&url) {
                matches!(url.scheme(), "http" | "https")
            } else {
                url.scheme() == "https"
                    && lizi_tools::validate_public_http_url(url.as_str()).is_ok()
            }
        }
    };
    if !valid {
        return Err(anyhow!(
            "Webhook 地址必须使用所选厂商的官方 HTTPS 地址，或通用渠道的 HTTPS 地址/本机回环地址"
        ));
    }
    Ok(url)
}

fn official_url(url: &Url, host: &str, path: &str, token_name: &str) -> bool {
    let params: Vec<_> = url.query_pairs().collect();
    url.scheme() == "https"
        && url.host_str() == Some(host)
        && url.port_or_known_default() == Some(443)
        && url.path() == path
        && params.len() == 1
        && params[0].0 == token_name
        && !params[0].1.is_empty()
}

pub(super) fn signature(secret: &str, channel_id: &str, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, &signed_bytes(channel_id, body));
    let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={hex}")
}

pub(super) fn verify_signature(
    secret: &str,
    channel_id: &str,
    body: &[u8],
    supplied: &str,
) -> bool {
    let Some(hex) = supplied.strip_prefix("sha256=") else {
        return false;
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let expected: Vec<u8> = (0..64)
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("validated hexadecimal"))
        .collect();
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    hmac::verify(&key, &signed_bytes(channel_id, body), &expected).is_ok()
}

fn signed_bytes(channel_id: &str, body: &[u8]) -> Vec<u8> {
    let mut signed = channel_id.as_bytes().to_vec();
    signed.push(b'\n');
    signed.extend_from_slice(body);
    signed
}

fn sign_dingtalk(url: &mut Url, secret: &str, timestamp: u64) {
    if secret.is_empty() {
        return;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let source = format!("{timestamp}\n{secret}");
    let sign = STANDARD.encode(hmac::sign(&key, source.as_bytes()).as_ref());
    url.query_pairs_mut()
        .append_pair("timestamp", &timestamp.to_string())
        .append_pair("sign", &sign);
}

pub(super) struct Outcome {
    pub status: ReceiptStatus,
    pub code: Option<String>,
}

impl Outcome {
    fn failed(code: impl Into<String>) -> Self {
        Self {
            status: ReceiptStatus::Failed,
            code: Some(code.into()),
        }
    }
    fn unknown(code: impl Into<String>) -> Self {
        Self {
            status: ReceiptStatus::Unknown,
            code: Some(code.into()),
        }
    }
    fn delivered() -> Self {
        Self {
            status: ReceiptStatus::Delivered,
            code: None,
        }
    }
}

pub(super) async fn client_for(url: &Url) -> Option<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(NETWORK_TIMEOUT);
    if !is_literal_loopback(url) {
        let host = url.host_str()?;
        let port = url.port_or_known_default()?;
        let addresses = tokio::time::timeout(
            NETWORK_TIMEOUT,
            tokio::net::lookup_host((host.trim_matches(['[', ']']), port)),
        )
        .await
        .ok()?
        .ok()?
        .collect::<Vec<_>>();
        if addresses.is_empty() || addresses.iter().any(|address| blocked_ip(address.ip())) {
            return None;
        }
        // Pin the checked addresses, so reqwest does not perform a second DNS lookup.
        builder = builder.resolve_to_addrs(host, &addresses);
    }
    builder.build().ok()
}

fn blocked_ip(ip: IpAddr) -> bool {
    lizi_tools::is_forbidden_ip(ip)
}

pub(super) async fn deliver(channel: &Channel, receipt: &Receipt) -> Outcome {
    let Ok(mut url) = validate_url(channel.kind, &channel.webhook_url) else {
        return Outcome::failed("invalid_endpoint");
    };
    let Some(client) = client_for(&url).await else {
        return Outcome::failed("endpoint_unreachable_or_blocked");
    };
    let timestamp = super::now_ms();
    if channel.kind == ChannelKind::Dingtalk {
        sign_dingtalk(&mut url, &channel.secret, timestamp);
    }
    let text = if receipt.kind == ReceiptKind::Test {
        format!("栗子消息渠道测试（编号 {}）", receipt.id)
    } else {
        let status = match receipt.task_status.as_deref() {
            Some("succeeded") => "已完成",
            Some("failed") => "失败",
            Some("interrupted") => "已中断",
            Some("cancelled") => "已取消",
            _ => "状态更新",
        };
        format!(
            "栗子任务通知：{}\n任务：{}\n运行：{}\n回执：{}",
            status,
            receipt.job_id.as_deref().unwrap_or_default(),
            receipt.run_id.as_deref().unwrap_or_default(),
            receipt.id
        )
    };
    let body = if channel.kind == ChannelKind::Webhook {
        json!({ "event_id":receipt.event_id, "delivery_id":receipt.id, "kind":receipt.kind,
            "channel_id":channel.id, "job_id":receipt.job_id, "run_id":receipt.run_id,
            "status":receipt.task_status, "timestamp_ms":timestamp })
    } else {
        json!({ "msgtype":"text", "text": { "content":text } })
    };
    let body = serde_json::to_vec(&body).expect("serializable notification");
    let mut request = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json");
    if channel.kind == ChannelKind::Webhook {
        request = request.header(
            SIGNATURE_HEADER,
            signature(&channel.secret, &channel.id, &body),
        );
    }
    let response = request.body(body).send().await;
    let Ok(mut response) = response else {
        // Even a network error can happen after the server receives the POST.
        return Outcome::unknown("network_error");
    };
    let status = response.status();
    if status.is_client_error() {
        return Outcome::failed(format!("http_{}", status.as_u16()));
    }
    if !status.is_success() {
        return Outcome::unknown(format!("http_{}", status.as_u16()));
    }
    if channel.kind == ChannelKind::Webhook {
        return Outcome::delivered();
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= 8192 => bytes.extend_from_slice(&chunk),
            Ok(None) => break,
            _ => return Outcome::unknown("invalid_provider_response"),
        }
    }
    // A successful HTTP status alone is insufficient for these providers.
    provider_outcome(&bytes)
}

fn provider_outcome(bytes: &[u8]) -> Outcome {
    let code = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|value| value.get("errcode")?.as_i64());
    match code {
        Some(0) => Outcome::delivered(),
        Some(value) => Outcome::failed(format!("provider_{value}")),
        None => Outcome::unknown("invalid_provider_response"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_endpoints_are_strict_and_secrets_do_not_escape_to_other_hosts() {
        assert!(validate_url(
            ChannelKind::Dingtalk,
            "https://oapi.dingtalk.com/robot/send?access_token=test"
        )
        .is_ok());
        assert!(validate_url(
            ChannelKind::Wecom,
            "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=test"
        )
        .is_ok());
        for url in [
            "https://oapi.dingtalk.com.evil.invalid/robot/send?access_token=test",
            "https://oapi.dingtalk.com/robot/send?access_token=test&sign=bad",
            "http://oapi.dingtalk.com/robot/send?access_token=test",
            "https://attacker@oapi.dingtalk.com/robot/send?access_token=test",
        ] {
            assert!(validate_url(ChannelKind::Dingtalk, url).is_err());
        }
        assert!(validate_url(ChannelKind::Webhook, "https://169.254.169.254/test").is_err());
        assert!(validate_url(ChannelKind::Webhook, "https://192.168.1.1/test").is_err());
        assert!(validate_url(ChannelKind::Webhook, "http://127.0.0.1:54321/test").is_ok());
    }

    #[test]
    fn ding_signature_matches_hmac_sha256_reference() {
        let mut url =
            Url::parse("https://oapi.dingtalk.com/robot/send?access_token=fixture").unwrap();
        sign_dingtalk(&mut url, "synthetic-signing-secret", 1_700_000_000_000);
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(pairs["timestamp"], "1700000000000");
        assert_eq!(
            pairs["sign"],
            "e/jozhAuLP/Ze/d6gP/BH6XRMBZ7b0PZwGnHfEJoC+E="
        );
    }

    #[test]
    fn signed_body_is_bound_to_channel() {
        let body = br#"{"event_id":"test","timestamp_ms":1}"#;
        let secret = "synthetic-key-32-characters-long";
        let signed = signature(secret, "channel_one", body);
        assert!(verify_signature(secret, "channel_one", body, &signed));
        assert!(!verify_signature(secret, "channel_two", body, &signed));
        assert!(!verify_signature(
            secret,
            "channel_one",
            b"tampered",
            &signed
        ));
    }

    #[test]
    fn provider_business_response_must_confirm_success() {
        assert!(
            provider_outcome(br#"{"errcode":0,"errmsg":"ok"}"#).status == ReceiptStatus::Delivered
        );
        let rejected = provider_outcome(br#"{"errcode":45009,"errmsg":"synthetic detail"}"#);
        assert!(rejected.status == ReceiptStatus::Failed);
        assert_eq!(rejected.code.as_deref(), Some("provider_45009"));
        assert!(provider_outcome(b"malformed").status == ReceiptStatus::Unknown);
        assert!(provider_outcome(br#"{"errmsg":"ok"}"#).status == ReceiptStatus::Unknown);
    }
}
