use anyhow::{ensure, Context, Result};
use flate2::read::ZlibDecoder;
use lopdf::{Document, Object};
use serde_json::{json, Value};
use std::io::Read;

/// Conservative PDF text extraction. Never execute document actions, visit links, render,
/// open attachments, or accept compressed cross-reference/object streams.
pub fn read(bytes: &[u8]) -> Result<Value> {
    ensure!(
        bytes.starts_with(b"%PDF-") && bytes.len() <= 8 * 1024 * 1024,
        "unsupported or oversized PDF (maximum 8 MiB)"
    );
    let has = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
    for needle in [b"/ObjStm".as_slice(), b"/XRef", b"/Prev", b"/Encrypt"] {
        ensure!(
            !has(needle),
            "PDF uses unsupported object streams, incremental revisions or encryption"
        );
    }
    // PDF names can hide special tokens using #xx escapes. Reject escaped names in this bounded reader.
    let escaped = regex::bytes::Regex::new(r"/[^\s<>{}\[\]()/]*#[0-9A-Fa-f]{2}")?;
    ensure!(
        !escaped.is_match(bytes),
        "escaped PDF names are unsupported"
    );
    let sizes = regex::bytes::Regex::new(r"/(?:Size|Count)\s+([0-9]+)")?;
    for capture in sizes.captures_iter(bytes) {
        let count = std::str::from_utf8(&capture[1])?.parse::<usize>()?;
        ensure!(
            count <= 10000,
            "PDF object or page tree count exceeds limit"
        );
    }
    let mut document = Document::load_mem(bytes).context("cannot parse PDF")?;
    ensure!(
        document.objects.len() <= 10000,
        "PDF contains too many objects"
    );
    let mut total = 0usize;
    for object in document.objects.values_mut() {
        if let Object::Stream(stream) = object {
            if stream.dict.get(b"Filter").is_ok() {
                let filters = stream.filters()?;
                let image = stream
                    .dict
                    .get(b"Subtype")
                    .and_then(Object::as_name_str)
                    .ok()
                    == Some("Image");
                if image {
                    // Images are never needed for text extraction, and their decoders are not invoked.
                    stream.set_plain_content(Vec::new());
                    continue;
                }
                ensure!(
                    filters.len() == 1
                        && filters[0] == "FlateDecode"
                        && stream.dict.get(b"DecodeParms").is_err(),
                    "unsupported PDF stream filter or predictor"
                );
                let mut plain = Vec::new();
                ZlibDecoder::new(stream.content.as_slice())
                    .take(4 * 1024 * 1024 + 1)
                    .read_to_end(&mut plain)?;
                ensure!(
                    plain.len() <= 4 * 1024 * 1024,
                    "expanded PDF stream exceeds limit"
                );
                stream.set_plain_content(plain);
            }
            total = total
                .checked_add(stream.content.len())
                .context("PDF stream size overflow")?;
            ensure!(
                total <= 24 * 1024 * 1024,
                "expanded PDF streams exceed limit"
            );
        }
    }
    let mut numbers = Vec::new();
    for page in document.page_iter().take(201) {
        numbers.push(page);
    }
    ensure!(numbers.len() <= 200, "PDF contains too many pages");
    let mut pages = Vec::new();
    let mut text_bytes = 0usize;
    for index in 1..=numbers.len() {
        let contents = document.get_page_contents(numbers[index - 1]);
        ensure!(
            contents.len() <= 64,
            "PDF page contains too many content streams"
        );
        let mut page_size = 0usize;
        for id in &contents {
            if let Ok(stream) = document.get_object(*id).and_then(Object::as_stream) {
                page_size += stream.content.len();
                ensure!(
                    page_size <= 8 * 1024 * 1024,
                    "PDF page content exceeds limit"
                );
            }
        }
        let result = document.extract_text(&[index as u32]);
        let (text, error) = match result {
            Ok(text) => (text, None),
            Err(err) => (String::new(), Some(err.to_string())),
        };
        text_bytes += text.len();
        ensure!(text_bytes <= 8 * 1024 * 1024, "PDF text exceeds limit");
        pages.push(json!({"page":index,"text":text,"error":error}));
    }
    Ok(
        json!({"format":"pdf","pages":pages,"note":"Best-effort text extraction only; scanned pages and some encodings may not yield text."}),
    )
}
