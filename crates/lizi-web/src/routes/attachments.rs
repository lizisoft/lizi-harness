//! Read a user-selected Office attachment in memory. The request never identifies a
//! local filesystem path and no temporary upload, document action or model is used.
use crate::{api_error, state::AppState};
use anyhow::{ensure, Context, Result};
use axum::{
    extract::DefaultBodyLimit,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use tokio::sync::Semaphore;

const MAX_OFFICE_BYTES: usize = 32 * 1024 * 1024;
const MAX_PDF_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONTENT_BYTES: usize = 256 * 1024;
const MAX_BODY_BYTES: usize = 44 * 1024 * 1024;
static PARSER_SLOT: Semaphore = Semaphore::const_new(1);

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/attachments/extract", post(extract))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtractAttachment {
    name: String,
    content_base64: String,
}

async fn extract(Json(req): Json<ExtractAttachment>) -> Response {
    let permit = match PARSER_SLOT.try_acquire() {
        Ok(permit) => permit,
        Err(_) => {
            return api_error(
                StatusCode::TOO_MANY_REQUESTS,
                "本机正在解析其他文档，请稍后重新选择此文件。",
            )
        }
    };
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        extract_document(req)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => api_error(
            StatusCode::BAD_REQUEST,
            format!("无法读取该附件。{error:#}"),
        ),
        Err(_) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "文档解析中断，请重新选择文件。",
        ),
    }
}

fn extract_document(req: ExtractAttachment) -> Result<Value> {
    let name = &req.name;
    ensure!(
        !name.trim().is_empty()
            && name.chars().count() <= 255
            && !name
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':')),
        "请提供文件名。"
    );
    let format = Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let limit = match format.as_str() {
        "docx" | "xlsx" | "pptx" => MAX_OFFICE_BYTES,
        "pdf" => MAX_PDF_BYTES,
        _ => anyhow::bail!("请使用 .docx、.xlsx、.pptx 或 .pdf 文件。"),
    };
    ensure!(
        req.content_base64.len() <= limit.div_ceil(3) * 4,
        "文件超过 {} MiB 解析上限。请选较小的文档副本或分拆后再添加。",
        limit / (1024 * 1024)
    );
    let bytes = STANDARD
        .decode(req.content_base64)
        .context("附件编码无效，请重新选择文件。")?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= limit,
        "空文件或文件超过 {} MiB 解析上限。",
        limit / (1024 * 1024)
    );
    let document = lizi_tools::office::extract_document(Path::new(name), &bytes)
        .context("格式损坏、加密、特性不受支持或超过本机安全读取上限。")?;

    let mut warnings = match format.as_str() {
        "docx" => vec!["读取正文和表格文字。图片、版式和域值等复杂元素可能无法读取。".to_owned()],
        "xlsx" => vec![
            "读取工作表单元格、公式原文与缓存值，以及可读的图表信息。公式不会重新计算。".to_owned(),
        ],
        "pptx" => vec!["读取各页文字。图片、动画、版式和嵌入对象内容可能无法读取。".to_owned()],
        _ => vec!["PDF 仅提取可读取文字，扫描图片及部分编码可能无法解析。".to_owned()],
    };
    if format == "pdf" {
        let pages = document["pages"].as_array().context("PDF 页结构无效。")?;
        let unreadable: Vec<String> = pages
            .iter()
            .filter(|page| {
                !page["error"].is_null()
                    || page["text"].as_str().unwrap_or_default().trim().is_empty()
            })
            .filter_map(|page| page["page"].as_u64().map(|n| n.to_string()))
            .collect();
        ensure!(
            !pages.is_empty() && unreadable.len() < pages.len(),
            "PDF 未提取到可用文字。请使用有可选中文字的 PDF，或先进行 OCR。"
        );
        if !unreadable.is_empty() {
            warnings.push(format!(
                "以下 PDF 页未提取到文字或读取报错：{}。",
                unreadable.join("、")
            ));
        }
    }
    if format == "docx" {
        let paragraphs = document["paragraphs"]
            .as_array()
            .context("Word 段落结构无效。")?;
        if !paragraphs.iter().any(has_text) {
            warnings.push(
                "未提取到正文或表格文字；请确认文档是否主要由图片或其他嵌入内容组成。".to_owned(),
            );
        }
    } else if format == "pptx" {
        let slides = document["slides"].as_array().context("PPT 页结构无效。")?;
        let unreadable: Vec<String> = slides
            .iter()
            .filter(|slide| {
                !slide["paragraphs"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(has_text))
            })
            .filter_map(|slide| slide["slide"].as_u64().map(|n| n.to_string()))
            .collect();
        if !unreadable.is_empty() {
            warnings.push(format!(
                "以下幻灯片未提取到文字：{}。",
                unreadable.join("、")
            ));
        }
    } else if format == "xlsx" {
        let sheets = document["sheets"]
            .as_array()
            .context("Excel 工作表结构无效。")?;
        let uncached = sheets
            .iter()
            .filter_map(|sheet| sheet["cells"].as_array())
            .flatten()
            .filter(|cell| !cell["formula"].is_null() && cell["value"].is_null())
            .count();
        if uncached > 0 {
            warnings.push(format!(
                "有 {uncached} 个公式没有可读取的缓存结果，请根据公式或源表核对。"
            ));
        }
    }

    // Include extraction caveats in the exact material reviewed and sent. The full
    // structured result is accepted or rejected as one unit, never silently clipped.
    let content = serde_json::to_string(&json!({"warnings":warnings,"document":document}))?;
    ensure!(
        content.len() <= MAX_CONTENT_BYTES,
        "已提取内容为 {:.1} KiB，超过单份 256 KiB 发送上限。请分拆文档或选较小的副本后重新添加。",
        content.len() as f64 / 1024.0
    );
    Ok(json!({
        "name":name,
        "format":format,
        "bytes":bytes.len(),
        "extracted_bytes":content.len(),
        "content":content,
        "warnings":warnings,
    }))
}

fn has_text(record: &Value) -> bool {
    record["text"]
        .as_str()
        .is_some_and(|text| !text.trim().is_empty())
}
