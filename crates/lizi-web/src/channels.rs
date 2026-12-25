//! Local notification channels. Credentials never leave this module except in a
//! request to the explicitly configured endpoint, and receipts contain metadata only.
mod delivery;
mod persistence;
pub(crate) mod remote;

use anyhow::{anyhow, bail, Result};
use lizi_protocol::new_id;
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) use delivery::SIGNATURE_HEADER;
const MAX_RECEIPTS: usize = 100_000;
const MAX_CHANNELS: usize = 100;
const INBOUND_WINDOW_MS: u64 = 5 * 60 * 1000;

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChannelKind {
    Dingtalk,
    Wecom,
    Webhook,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChannelInput {
    name: String,
    kind: ChannelKind,
    enabled: bool,
    webhook_url: Option<String>,
    secret: Option<String>,
    trigger_job_id: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Channel {
    id: String,
    name: String,
    kind: ChannelKind,
    enabled: bool,
    webhook_url: String,
    secret: String,
    trigger_job_id: Option<String>,
    outbound_verified: bool,
    inbound_verified: bool,
    last_test_at: Option<u64>,
}

#[derive(Serialize)]
pub(crate) struct ChannelView {
    id: String,
    name: String,
    kind: ChannelKind,
    enabled: bool,
    verified: bool,
    outbound_verified: bool,
    inbound_verified: bool,
    has_webhook: bool,
    has_secret: bool,
    trigger_job_id: Option<String>,
    last_test_at: Option<u64>,
}

impl Channel {
    fn verified(&self) -> bool {
        (self.webhook_url.is_empty() || self.outbound_verified)
            && (self.trigger_job_id.is_none() || self.inbound_verified)
    }

    fn view(&self) -> ChannelView {
        ChannelView {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            enabled: self.enabled,
            verified: self.verified(),
            outbound_verified: self.outbound_verified,
            inbound_verified: self.inbound_verified,
            has_webhook: !self.webhook_url.is_empty(),
            has_secret: !self.secret.is_empty(),
            trigger_job_id: self.trigger_job_id.clone(),
            last_test_at: self.last_test_at,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReceiptKind {
    Test,
    Notification,
    Trigger,
    Verify,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReceiptStatus {
    Pending,
    Delivered,
    Failed,
    Unknown,
    Accepted,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Receipt {
    id: String,
    channel_id: String,
    pub(crate) event_id: String,
    kind: ReceiptKind,
    status: ReceiptStatus,
    code: Option<String>,
    created_at: u64,
    updated_at: u64,
    job_id: Option<String>,
    run_id: Option<String>,
    task_status: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ChannelData {
    version: u32,
    channels: Vec<Channel>,
    receipts: Vec<Receipt>,
}

impl Default for ChannelData {
    fn default() -> Self {
        Self {
            version: 1,
            channels: Vec::new(),
            receipts: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ChannelStore {
    path: PathBuf,
    data: Arc<Mutex<Option<ChannelData>>>,
    pub(crate) remote: remote::RemoteStore,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IncomingEvent {
    event_id: String,
    timestamp_ms: u64,
    #[serde(default)]
    action: IncomingAction,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum IncomingAction {
    #[default]
    Trigger,
    Verify,
}

pub(crate) enum IncomingReservation {
    Complete(Receipt),
    Trigger { receipt: Receipt, job_id: String },
}

enum OutgoingReservation {
    Existing(Receipt),
    New(Channel, Receipt),
}

struct PendingDelivery<'a> {
    store: &'a ChannelStore,
    receipt: &'a Receipt,
    completed: bool,
}

impl Drop for PendingDelivery<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.store.finish(
                self.receipt,
                ReceiptStatus::Unknown,
                Some("interrupted".into()),
                None,
            );
        }
    }
}

impl ChannelStore {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            remote: remote::RemoteStore::new(path.with_file_name("remote.json")),
            path,
            data: Arc::new(Mutex::new(None)),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Option<ChannelData>>> {
        let mut data = self.data.lock().map_err(|_| anyhow!("消息渠道暂不可用"))?;
        if data.is_none() {
            *data = Some(persistence::load(&self.path)?);
        }
        Ok(data)
    }

    fn change<T>(&self, f: impl FnOnce(&mut ChannelData) -> Result<T>) -> Result<T> {
        let mut guard = self.lock()?;
        let mut updated = guard.as_ref().expect("loaded channel data").clone();
        let result = f(&mut updated)?;
        persistence::save(&self.path, &updated)?;
        *guard = Some(updated);
        Ok(result)
    }

    pub(crate) fn list(&self) -> Result<Vec<ChannelView>> {
        let guard = self.lock()?;
        Ok(guard
            .as_ref()
            .expect("loaded channel data")
            .channels
            .iter()
            .map(Channel::view)
            .collect())
    }

    pub(crate) fn save_channel(
        &self,
        id: Option<&str>,
        input: ChannelInput,
        validate_binding: impl FnOnce(&str) -> Result<()>,
    ) -> Result<ChannelView> {
        self.change(|data| {
            let previous = match id {
                Some(id) => {
                    ensure_idle(data, id)?;
                    Some(data.channel(id)?.clone())
                }
                None => {
                    if data.channels.len() >= MAX_CHANNELS {
                        bail!("已达到消息渠道数量上限");
                    }
                    None
                }
            };
            let previous_same_kind = previous
                .as_ref()
                .filter(|channel| channel.kind == input.kind);
            let webhook_url = input.webhook_url.unwrap_or_else(|| {
                previous_same_kind
                    .map(|c| c.webhook_url.clone())
                    .unwrap_or_default()
            });
            let webhook_url = webhook_url.trim().to_string();
            let secret = input.secret.unwrap_or_else(|| {
                previous_same_kind
                    .map(|c| c.secret.clone())
                    .unwrap_or_default()
            });
            let trigger_job_id = input.trigger_job_id.filter(|id| !id.is_empty());
            let name = input.name.trim();
            if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
                bail!("消息渠道名称须为 1 至 80 个有效字符");
            }
            if !webhook_url.is_empty() {
                delivery::validate_url(input.kind, &webhook_url)?;
            }
            if secret.len() > 1024 || secret.chars().any(char::is_control) {
                bail!("签名密钥格式无效");
            }
            if input.kind == ChannelKind::Webhook && secret.trim().len() < 32 {
                bail!("通用 Webhook 的签名密钥须至少 32 字节");
            }
            if input.kind == ChannelKind::Wecom && !secret.is_empty() {
                bail!("企业微信群机器人使用 Webhook 地址中的 Key，请清空额外密钥");
            }
            if trigger_job_id.is_some() && input.kind != ChannelKind::Webhook {
                bail!("只有本机签名 Webhook 可以绑定入站任务");
            }
            if let Some(job_id) = &trigger_job_id {
                validate_id(job_id)?;
                if previous.as_ref().is_none_or(|p| {
                    p.trigger_job_id.as_ref() != Some(job_id) || (input.enabled && !p.enabled)
                }) {
                    validate_binding(job_id)?;
                }
            }
            if webhook_url.is_empty() && trigger_job_id.is_none() {
                bail!("请至少配置出站地址或入站任务");
            }
            let outbound_same = previous_same_kind
                .is_some_and(|p| p.webhook_url == webhook_url && p.secret == secret);
            let inbound_same = previous_same_kind
                .is_some_and(|p| p.secret == secret && p.trigger_job_id == trigger_job_id);
            let channel = Channel {
                id: previous
                    .as_ref()
                    .map(|c| c.id.clone())
                    .unwrap_or_else(|| new_id("channel")),
                name: name.to_string(),
                kind: input.kind,
                enabled: input.enabled,
                webhook_url,
                secret,
                trigger_job_id,
                outbound_verified: outbound_same
                    && previous_same_kind.is_some_and(|p| p.outbound_verified),
                inbound_verified: inbound_same
                    && previous_same_kind.is_some_and(|p| p.inbound_verified),
                last_test_at: previous_same_kind
                    .filter(|_| outbound_same)
                    .and_then(|p| p.last_test_at),
            };
            if channel.enabled && !channel.verified() {
                bail!("请先停用并保存配置，验证所有已配置方向后再启用");
            }
            let result = channel.view();
            if let Some(previous) = previous {
                *data.channel_mut(&previous.id)? = channel;
            } else {
                data.channels.push(channel);
            }
            Ok(result)
        })
    }

    pub(crate) fn remove(&self, id: &str) -> Result<()> {
        self.change(|data| {
            data.channel(id)?;
            ensure_idle(data, id)?;
            data.channels.retain(|channel| channel.id != id);
            Ok(())
        })
    }

    pub(crate) fn receipts(&self, id: &str) -> Result<Vec<Receipt>> {
        let guard = self.lock()?;
        // Keep receipts queryable even after removal of the channel configuration.
        Ok(guard
            .as_ref()
            .expect("loaded channel data")
            .receipts
            .iter()
            .rev()
            .filter(|receipt| receipt.channel_id == id)
            .cloned()
            .collect())
    }

    pub(crate) fn validate_notification_channel(&self, id: &str) -> Result<()> {
        let guard = self.lock()?;
        let channel = guard.as_ref().expect("loaded channel data").channel(id)?;
        if channel.webhook_url.is_empty() {
            bail!("该消息渠道未配置出站地址");
        }
        Ok(())
    }

    pub(crate) async fn test(&self, id: &str, request_id: &str) -> Result<Receipt> {
        validate_id(request_id)?;
        self.send(id, ReceiptKind::Test, request_id, None, None, None)
            .await
    }

    pub(crate) async fn notify(
        &self,
        id: &str,
        job_id: &str,
        run_id: &str,
        status: &str,
    ) -> Result<Receipt> {
        validate_id(job_id)?;
        validate_id(run_id)?;
        if !matches!(status, "succeeded" | "failed" | "interrupted" | "cancelled") {
            bail!("不支持的任务通知状态");
        }
        self.send(
            id,
            ReceiptKind::Notification,
            &format!("{run_id}_{status}"),
            Some(job_id),
            Some(run_id),
            Some(status),
        )
        .await
    }

    async fn send(
        &self,
        id: &str,
        kind: ReceiptKind,
        event_id: &str,
        job_id: Option<&str>,
        run_id: Option<&str>,
        task_status: Option<&str>,
    ) -> Result<Receipt> {
        let reservation = self.change(|data| {
            if let Some(receipt) = data.receipt(id, kind, event_id) {
                return Ok(OutgoingReservation::Existing(receipt.clone()));
            }
            let channel = data.channel(id)?.clone();
            if channel.webhook_url.is_empty() {
                bail!("该消息渠道未配置出站地址");
            }
            if kind == ReceiptKind::Notification && (!channel.enabled || !channel.verified()) {
                bail!("消息渠道未启用或未验证");
            }
            let mut receipt = data.new_receipt(id, kind, event_id)?;
            receipt.job_id = job_id.map(str::to_string);
            receipt.run_id = run_id.map(str::to_string);
            receipt.task_status = task_status.map(str::to_string);
            data.receipts.push(receipt.clone());
            Ok(OutgoingReservation::New(channel, receipt))
        })?;
        let (channel, receipt) = match reservation {
            OutgoingReservation::Existing(receipt) => return Ok(receipt),
            OutgoingReservation::New(channel, receipt) => (channel, receipt),
        };
        let mut pending = PendingDelivery {
            store: self,
            receipt: &receipt,
            completed: false,
        };
        let outcome = delivery::deliver(&channel, &receipt).await;
        let result = self.finish(&receipt, outcome.status, outcome.code, None);
        pending.completed = true;
        result
    }

    pub(crate) fn reserve_incoming(
        &self,
        id: &str,
        signature: &str,
        body: &[u8],
        validate_binding: impl FnOnce(&str) -> Result<()>,
    ) -> Result<IncomingReservation> {
        if body.len() > 2048 {
            bail!("入站请求过大");
        }
        self.change(|data| {
            let channel = data
                .channel(id)
                .map_err(|_| anyhow!("入站签名无效"))?
                .clone();
            if channel.kind != ChannelKind::Webhook
                || channel.secret.is_empty()
                || !delivery::verify_signature(&channel.secret, id, body, signature)
            {
                bail!("入站签名无效");
            }
            let event: IncomingEvent =
                serde_json::from_slice(body).map_err(|_| anyhow!("入站请求字段无效"))?;
            validate_id(&event.event_id)?;
            if now_ms().abs_diff(event.timestamp_ms) > INBOUND_WINDOW_MS {
                bail!("入站请求已过期");
            }
            let kind = match event.action {
                IncomingAction::Trigger => ReceiptKind::Trigger,
                IncomingAction::Verify => ReceiptKind::Verify,
            };
            if let Some(receipt) = data.receipt(id, kind, &event.event_id) {
                return Ok(IncomingReservation::Complete(receipt.clone()));
            }
            if kind == ReceiptKind::Trigger && (!channel.enabled || !channel.verified()) {
                bail!("消息渠道未启用或未验证");
            }
            let job_id = channel
                .trigger_job_id
                .ok_or_else(|| anyhow!("未绑定入站任务"))?;
            let mut receipt = data.new_receipt(id, kind, &event.event_id)?;
            receipt.job_id = Some(job_id.clone());
            if kind == ReceiptKind::Verify {
                validate_binding(&job_id)?;
                receipt.status = ReceiptStatus::Accepted;
                data.channel_mut(id)?.inbound_verified = true;
                data.receipts.push(receipt.clone());
                return Ok(IncomingReservation::Complete(receipt));
            }
            data.receipts.push(receipt.clone());
            Ok(IncomingReservation::Trigger { receipt, job_id })
        })
    }

    pub(crate) fn finish_trigger(&self, receipt: &Receipt, run: Result<String>) -> Result<Receipt> {
        match run {
            Ok(run_id) => self.finish(receipt, ReceiptStatus::Accepted, None, Some(run_id)),
            Err(_) => self.finish(
                receipt,
                ReceiptStatus::Failed,
                Some("task_rejected".into()),
                None,
            ),
        }
    }

    fn finish(
        &self,
        original: &Receipt,
        status: ReceiptStatus,
        code: Option<String>,
        run_id: Option<String>,
    ) -> Result<Receipt> {
        let mut guard = self.lock()?;
        let data = guard.as_mut().expect("loaded channel data");
        let mut updated = data.clone();
        let result = updated.finish_receipt(original, status, code, run_id.clone())?;
        if persistence::save(&self.path, &updated).is_ok() {
            *data = updated;
            return Ok(result);
        }
        // The durable reservation predates the request, so resending would be unsafe.
        // Expose the unresolved result immediately, even if the disk is unavailable.
        data.finish_receipt(
            original,
            ReceiptStatus::Unknown,
            Some("receipt_write_failed".into()),
            run_id,
        )
    }
}

impl ChannelData {
    fn channel(&self, id: &str) -> Result<&Channel> {
        self.channels
            .iter()
            .find(|channel| channel.id == id)
            .ok_or_else(|| anyhow!("消息渠道不存在"))
    }

    fn channel_mut(&mut self, id: &str) -> Result<&mut Channel> {
        self.channels
            .iter_mut()
            .find(|channel| channel.id == id)
            .ok_or_else(|| anyhow!("消息渠道不存在"))
    }

    fn receipt(&self, channel_id: &str, kind: ReceiptKind, event_id: &str) -> Option<&Receipt> {
        self.receipts
            .iter()
            .find(|r| r.channel_id == channel_id && r.kind == kind && r.event_id == event_id)
    }

    fn new_receipt(&self, channel_id: &str, kind: ReceiptKind, event_id: &str) -> Result<Receipt> {
        if self.receipts.len() >= MAX_RECEIPTS {
            bail!("消息回执已达到保留上限，无法继续接收或发送消息");
        }
        let created_at = now_ms();
        Ok(Receipt {
            id: new_id("receipt"),
            channel_id: channel_id.to_string(),
            event_id: event_id.to_string(),
            kind,
            status: ReceiptStatus::Pending,
            code: None,
            created_at,
            updated_at: created_at,
            job_id: None,
            run_id: None,
            task_status: None,
        })
    }

    fn finish_receipt(
        &mut self,
        original: &Receipt,
        status: ReceiptStatus,
        code: Option<String>,
        run_id: Option<String>,
    ) -> Result<Receipt> {
        let receipt = self
            .receipts
            .iter_mut()
            .find(|receipt| receipt.id == original.id)
            .ok_or_else(|| anyhow!("找不到原始消息回执"))?;
        receipt.status = status;
        receipt.code = code;
        if run_id.is_some() {
            receipt.run_id = run_id;
        }
        receipt.updated_at = now_ms();
        let result = receipt.clone();
        if result.kind == ReceiptKind::Test {
            let channel = self.channel_mut(&result.channel_id)?;
            channel.last_test_at = Some(result.updated_at);
            channel.outbound_verified = status == ReceiptStatus::Delivered;
            if !channel.verified() {
                channel.enabled = false;
            }
        }
        Ok(result)
    }
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        bail!("编号须为 1 至 128 个字母、数字、下划线或连字符");
    }
    Ok(())
}

fn ensure_idle(data: &ChannelData, id: &str) -> Result<()> {
    if data
        .receipts
        .iter()
        .any(|r| r.channel_id == id && r.status == ReceiptStatus::Pending)
    {
        bail!("该渠道有待确认的发送或触发操作，请稍后修改");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
