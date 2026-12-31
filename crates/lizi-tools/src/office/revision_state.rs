//! Source-relative, in-memory Word revision transaction.
//! The caller decides which text to address; this layer only accepts literal
//! locations, preserves constraints and verifies the serialized DOCX.
use super::revision_doc;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

const MAX_EDITS: usize = 128;
const MAX_HISTORY: usize = 256;
const MAX_CONSTRAINTS: usize = 128;
const MAX_PENDING: usize = 256;
const MAX_LITERAL: usize = 8 * 1024;
const MAX_ID: usize = 256;
const PAGE_BYTES: usize = 48 * 1024;
const DIFF_PAGE_BYTES: usize = 24 * 1024;
const CHECK_BYTES: usize = 12 * 1024;
const EXCERPT_BYTES: usize = 4 * 1024;

#[derive(Clone)]
struct Edit {
    index: usize,
    old: String,
    new: String,
    all: bool,
}

impl Edit {
    fn value(&self) -> Value {
        let mut value = json!({"paragraph": self.index + 1, "target": self.old, "replacement": self.new, "all": self.all});
        if self.old.is_empty() {
            value["fill_empty"] = json!(true);
        }
        value
    }
}

struct Candidate {
    bytes: Vec<u8>,
    texts: Vec<String>,
    version: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct Guard {
    index: usize,
    quote: Option<String>,
    anchor: Option<Range<usize>>,
}

#[derive(Clone, PartialEq, Eq)]
struct Expectation {
    index: usize,
    contains: Option<String>,
    absent: Option<String>,
}

#[derive(Clone)]
struct Failure {
    serial: u64,
    tool: String,
    id: Option<String>,
    first: Option<String>,
    second: Option<String>,
    problem: Value,
}

enum History {
    Rejected(u64),
    Edited {
        position: usize,
        previous: Option<Edit>,
        cleared: Vec<Failure>,
    },
}

/// All package bytes stay in this object. History contains only edit deltas,
/// never previous copies of the package.
pub struct RevisionState {
    source: Vec<u8>,
    blocks: Vec<Value>,
    indices: BTreeMap<String, usize>,
    candidate: Option<Candidate>,
    edits: Vec<Edit>,
    guards: Vec<Guard>,
    expectations: Vec<Expectation>,
    failures: Vec<Failure>,
    history: Vec<History>,
    version: u64,
    failure_serial: u64,
    history_limit: bool,
    constraint_limit: bool,
}

fn error(code: &str, detail: impl AsRef<str>) -> Value {
    json!({"ok": false, "code": code, "detail": detail.as_ref()})
}

fn block_error(code: &str, detail: impl AsRef<str>, id: &str) -> Value {
    let mut problem = error(code, detail);
    problem["id"] = json!(id);
    problem
}

fn fields(args: &Value, allowed: &[&str]) -> std::result::Result<(), Value> {
    let Some(object) = args.as_object() else {
        return Err(error("invalid_arguments", "请使用 JSON 对象传递参数。"));
    };
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(error(
            "invalid_arguments",
            format!("未知参数 {}。", excerpt(key, None).0),
        ));
    }
    Ok(())
}

fn optional_text<'a>(
    args: &'a Value,
    key: &str,
    max: usize,
) -> std::result::Result<Option<&'a str>, Value> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let Some(text) = value.as_str() else {
        return Err(error("invalid_arguments", format!("{key} 必须是字符串。")));
    };
    if text.len() > max {
        return Err(error("limit", format!("{key} 超过 {max} 字节。")));
    }
    Ok(Some(text))
}

fn required_text<'a>(
    args: &'a Value,
    key: &str,
    max: usize,
) -> std::result::Result<&'a str, Value> {
    optional_text(args, key, max)?
        .ok_or_else(|| error("invalid_arguments", format!("缺少参数 {key}。")))
}

fn match_count(text: &str, target: &str) -> usize {
    if target.is_empty() {
        return 0;
    }
    // Count overlapping matches too. An "aa" target in "aaa" is ambiguous.
    let step = target.chars().next().unwrap().len_utf8();
    let mut cursor = 0;
    let mut count = 0;
    while let Some(offset) = text[cursor..].find(target) {
        count += 1;
        cursor += offset + step;
    }
    count
}

/// All matches are located in the unmodified source, just as the XML editor
/// does. Count overlapping matches here as well; the XML editor rejects them.
fn match_ranges<'a>(source: &'a str, target: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
    let mut cursor = 0;
    let step = target.chars().next().map_or(0, char::len_utf8);
    std::iter::from_fn(move || {
        if step == 0 {
            return None;
        }
        let start = cursor + source[cursor..].find(target)?;
        cursor = start + step;
        Some(start..start + target.len())
    })
}

/// Preserve the longest common prefix, then the longest non-overlapping
/// common suffix. Only the remaining old bytes are affected. The boundaries
/// are Unicode scalar boundaries even when the replacement uses a different
/// number of bytes. An empty affected range represents an insertion.
fn affected_range(old: &str, new: &str) -> Range<usize> {
    let prefix = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let suffix = old[prefix..]
        .chars()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    prefix..old.len() - suffix
}

/// Limit each block's preview and expose the byte range if it is incomplete.
/// Long passages can be located literally with query, including near the end.
fn excerpt<'a>(text: &'a str, query: Option<&str>) -> (&'a str, usize, bool) {
    if text.len() <= EXCERPT_BYTES {
        return (text, 0, false);
    }
    let hit = query.and_then(|needle| text.find(needle)).unwrap_or(0);
    let mut start = hit.saturating_sub(EXCERPT_BYTES / 2);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (start + EXCERPT_BYTES).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[start..end], start, true)
}

fn part(text: &str, start: usize) -> (&str, usize, bool) {
    let mut from = start.min(text.len());
    while !text.is_char_boundary(from) {
        from -= 1;
    }
    let mut end = (from + EXCERPT_BYTES).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[from..end], from, from > 0 || end < text.len())
}

fn brief(text: &str) -> &str {
    let mut end = text.len().min(1024);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn compact_issue(value: &Value) -> Value {
    match value {
        Value::String(text) if text.len() > 1024 => {
            json!(format!("{}… [原文 {} 字节]", brief(text), text.len()))
        }
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| (key.clone(), compact_issue(value)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn page(args: &Value) -> std::result::Result<(usize, usize), Value> {
    let integer = |key, default| match args.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| error("invalid_arguments", format!("{key} 必须是非负整数。"))),
    };
    let offset = integer("offset", 0)?;
    let limit = integer("limit", 20)?;
    if !(1..=100).contains(&limit) {
        return Err(error("limit", "limit 必须在 1 至 100 之间。"));
    }
    Ok((offset, limit))
}

fn bounded_page(
    values: impl Iterator<Item = Value>,
    total: usize,
    offset: usize,
    limit: usize,
    budget: usize,
) -> (Vec<Value>, Option<usize>) {
    let mut rows = Vec::new();
    let mut bytes = 0;
    for row in values.skip(offset).take(limit) {
        let size = row.to_string().len();
        if !rows.is_empty() && bytes + size > budget {
            break;
        }
        bytes += size;
        rows.push(row);
    }
    let next = offset.saturating_add(rows.len());
    (rows, (next < total).then_some(next))
}

impl RevisionState {
    pub fn new(bytes: Vec<u8>) -> Result<Self> {
        let blocks = revision_doc::blocks(&bytes)?;
        let mut indices = BTreeMap::new();
        for (index, block) in blocks.iter().enumerate() {
            let id = block["id"].as_str().context("缺少稳定文档编号。")?;
            ensure!(!id.is_empty() && id.len() <= MAX_ID, "文档编号无效。");
            ensure!(
                block["paragraph"].as_u64() == Some(index as u64 + 1)
                    && block["text"].is_string()
                    && block["editable"].is_boolean()
                    && indices.insert(id.to_owned(), index).is_none(),
                "文档段落编号不一致。"
            );
        }
        Ok(Self {
            source: bytes,
            blocks,
            indices,
            candidate: None,
            edits: Vec::new(),
            guards: Vec::new(),
            expectations: Vec::new(),
            failures: Vec::new(),
            history: Vec::new(),
            version: 0,
            failure_serial: 0,
            history_limit: false,
            constraint_limit: false,
        })
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn candidate(&self) -> Option<&[u8]> {
        self.candidate
            .as_ref()
            .map(|candidate| candidate.bytes.as_slice())
    }

    fn id(&self, index: usize) -> &str {
        self.blocks[index]["id"].as_str().unwrap()
    }

    fn original(&self, index: usize) -> &str {
        self.blocks[index]["text"].as_str().unwrap()
    }

    fn current(&self, index: usize) -> &str {
        self.candidate
            .as_ref()
            .map_or_else(|| self.original(index), |candidate| &candidate.texts[index])
    }

    fn index(&self, args: &Value) -> std::result::Result<usize, Value> {
        let id = required_text(args, "id", MAX_ID)?;
        self.indices.get(id).copied().ok_or_else(|| {
            block_error("unknown_id", "未找到此原稿编号，请使用 doc_read 定位。", id)
        })
    }

    pub fn guards(&self) -> Value {
        json!(self
            .guards
            .iter()
            .map(|guard| {
                json!({
                    "id": self.id(guard.index),
                    "paragraph": guard.index + 1,
                    "quote": guard.quote.as_deref().unwrap_or_else(|| self.original(guard.index)),
                    "whole": guard.quote.is_none()
                })
            })
            .collect::<Vec<_>>())
    }

    pub(super) fn source_evidence(&self) -> Value {
        json!((0..self.blocks.len())
            .map(|index| { json!({"id": self.id(index), "text": self.original(index)}) })
            .collect::<Vec<_>>())
    }

    fn changed_indices(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.blocks.len()).filter(|&index| self.original(index) != self.current(index))
    }

    fn difference(&self, index: usize, preview: bool) -> Value {
        let original = self.original(index);
        let current = self.current(index);
        // A long paragraph may change at the end. A prefix-only "diff"
        // could otherwise show two identical snippets after a real change.
        let start = if preview {
            affected_range(original, current)
                .start
                .saturating_sub(EXCERPT_BYTES / 2)
        } else {
            0
        };
        let (before, from, before_truncated) = if preview {
            part(original, start)
        } else {
            (original, 0, false)
        };
        let (after, to, after_truncated) = if preview {
            part(current, start)
        } else {
            (current, 0, false)
        };
        let mut row = json!({
            "id": self.id(index), "paragraph": index + 1,
            "before": before, "after": after
        });
        if before_truncated || after_truncated {
            row["before_truncated"] = json!(before_truncated);
            row["before_bytes"] = json!(original.len());
            row["before_offset"] = json!(from);
            row["after_truncated"] = json!(after_truncated);
            row["after_bytes"] = json!(current.len());
            row["after_offset"] = json!(to);
        }
        row
    }

    pub fn diff(&self) -> Value {
        json!(self
            .changed_indices()
            .map(|index| self.difference(index, false))
            .collect::<Vec<_>>())
    }

    fn read(&self, args: &Value) -> std::result::Result<Value, Value> {
        fields(args, &["ids", "query", "offset", "limit", "start_byte"])?;
        let (offset, limit) = page(args)?;
        let query = optional_text(args, "query", MAX_LITERAL)?;
        let mut ids = BTreeSet::new();
        if let Some(request) = args.get("ids") {
            let Some(requested) = request.as_array() else {
                return Err(error("invalid_arguments", "ids 必须是编号数组。"));
            };
            if requested.len() > 100 {
                return Err(error("limit", "每次最多指定 100 个编号。"));
            }
            for item in requested {
                let Some(id) = item.as_str().filter(|id| id.len() <= MAX_ID) else {
                    return Err(error("invalid_arguments", "ids 必须由有效字符串编号构成。"));
                };
                let index = self
                    .indices
                    .get(id)
                    .ok_or_else(|| block_error("unknown_id", "未找到此原稿编号。", id))?;
                ids.insert(*index);
            }
        }
        let cursor = match args.get("start_byte") {
            None => None,
            Some(value) => {
                let n = value
                    .as_u64()
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or_else(|| error("invalid_arguments", "start_byte 必须是非负整数。"))?;
                if ids.len() != 1 || query.is_some() || offset != 0 {
                    return Err(error(
                        "invalid_arguments",
                        "段内续读请仅指定一个 id 和 start_byte。",
                    ));
                }
                let index = *ids.first().unwrap();
                if n > self.original(index).len().max(self.current(index).len()) {
                    return Err(error("invalid_arguments", "段内续读位置超出正文。"));
                }
                Some(n)
            }
        };
        let selected: Vec<_> = (0..self.blocks.len())
            .filter(|&index| {
                (args.get("ids").is_none() || ids.contains(&index))
                    && query.is_none_or(|q| {
                        self.original(index).contains(q) || self.current(index).contains(q)
                    })
            })
            .collect();
        let total = selected.len();
        let (rows, next) = bounded_page(
            selected.into_iter().map(|index| {
                let original = self.original(index);
                let current = self.current(index);
                let (before, before_offset, before_truncated) =
                    cursor.map_or_else(|| excerpt(original, query), |n| part(original, n));
                let (after, after_offset, after_truncated) =
                    cursor.map_or_else(|| excerpt(current, query), |n| part(current, n));
                let mut row = self.blocks[index].clone();
                row["text"] = json!(before);
                row["original"] = json!(before);
                row["current"] = json!(after);
                if before_truncated || after_truncated {
                    row["text_truncated"] = json!(before_truncated);
                    row["text_bytes"] = json!(original.len());
                    row["text_offset"] = json!(before_offset);
                    row["current_truncated"] = json!(after_truncated);
                    row["current_bytes"] = json!(current.len());
                    row["current_offset"] = json!(after_offset);
                    let original_end = before_offset + before.len();
                    let current_end = after_offset + after.len();
                    row["next_start_byte"] = json!([
                        (original_end < original.len()).then_some(original_end),
                        (current_end < current.len()).then_some(current_end)
                    ]
                    .into_iter()
                    .flatten()
                    .min());
                }
                row
            }),
            total,
            offset,
            limit,
            PAGE_BYTES,
        );
        Ok(json!({"ok": true, "version": self.version, "total": total,
            "offset": offset, "next_offset": next, "blocks": rows}))
    }

    fn guard_problem(&self, guard: &Guard, text: &str, edits: &[Edit]) -> Option<Value> {
        let original = self.original(guard.index);
        let expected = guard.quote.as_deref().unwrap_or(original);
        let mut conflict = None;
        let satisfied = if let Some(anchor) = &guard.anchor {
            // The protected text must survive at its source-relative position.
            // A same-named fragment newly inserted elsewhere cannot satisfy it.
            let mut shift = 0isize;
            for edit in edits.iter().filter(|edit| edit.index == guard.index) {
                let affected = affected_range(&edit.old, &edit.new);
                for occurrence in match_ranges(original, &edit.old) {
                    let changed =
                        occurrence.start + affected.start..occurrence.start + affected.end;
                    let overlaps = if changed.is_empty() {
                        anchor.start < changed.start && changed.start < anchor.end
                    } else {
                        changed.start < anchor.end && anchor.start < changed.end
                    };
                    if overlaps {
                        conflict = Some(changed);
                        break;
                    }
                    if changed.end <= anchor.start {
                        shift += edit.new.len() as isize - edit.old.len() as isize;
                    }
                }
                if conflict.is_some() {
                    break;
                }
            }
            let mapped = anchor
                .start
                .checked_add_signed(shift)
                .zip(anchor.end.checked_add_signed(shift));
            conflict.is_none()
                && original.get(anchor.clone()) == Some(expected)
                && mapped.is_some_and(|(start, end)| text.get(start..end) == Some(expected))
        } else {
            text == original
        };
        (!satisfied).then(|| {
            let mut problem = block_error(
                "guard_conflict",
                "修改触及受保护的原文位置，请将修改拆为保护范围外的片段。",
                self.id(guard.index),
            );
            problem["expected"] = json!(excerpt(expected, None).0);
            problem["actual"] = json!(excerpt(text, Some(expected)).0);
            problem["whole"] = json!(guard.quote.is_none());
            if let Some(anchor) = &guard.anchor {
                problem["protected_range"] = json!({"start":anchor.start,"end":anchor.end});
            }
            if let Some(changed) = conflict {
                problem["changed_range"] = json!({"start":changed.start,"end":changed.end});
            }
            problem
        })
    }

    fn expectation_problem(&self, expect: &Expectation, text: &str) -> Option<Value> {
        let original = self.original(expect.index);
        let satisfied = expect
            .contains
            .as_ref()
            .is_none_or(|quote| text.contains(quote))
            && expect
                .absent
                .as_ref()
                .is_none_or(|quote| !text.contains(quote))
            && (expect.contains.is_some() || expect.absent.is_some() || text != original);
        (!satisfied).then(|| {
            let mut problem = block_error(
                "expectation_unsatisfied",
                "候选稿尚未满足已登记的修改要求。",
                self.id(expect.index),
            );
            problem["expected"] = json!({"contains": expect.contains, "absent": expect.absent,
                "changed": expect.contains.is_none() && expect.absent.is_none()});
            problem["actual"] = json!(
                excerpt(
                    text,
                    expect.contains.as_deref().or(expect.absent.as_deref())
                )
                .0
            );
            problem
        })
    }

    fn guard(&mut self, args: &Value) -> std::result::Result<Value, Value> {
        fields(args, &["id", "quote"])?;
        let index = self.index(args)?;
        let quote = optional_text(args, "quote", MAX_LITERAL)?;
        if let Some(quote) = quote {
            let count = match_count(self.original(index), quote);
            if count != 1 {
                let mut problem = block_error(
                    "guard_target",
                    "保护片段必须在原稿该块中恰好出现一次。",
                    self.id(index),
                );
                problem["expected"] = json!(quote);
                problem["matches"] = json!(count);
                return Err(problem);
            }
        }
        let anchor = quote.and_then(|quote| {
            self.original(index)
                .find(quote)
                .map(|start| start..start + quote.len())
        });
        let guard = Guard {
            index,
            quote: quote.map(str::to_owned),
            anchor,
        };
        if !self.guards.contains(&guard) {
            if self.guards.len() >= MAX_CONSTRAINTS {
                return Err(error("limit", "保护项数量达到上限。"));
            }
            self.guards.push(guard.clone());
        }
        let problem = self.guard_problem(&guard, self.current(index), &self.edits);
        self.clear_failures("doc_guard", args, index, None, false);
        Ok(
            json!({"ok":true, "version":self.version, "id":self.id(index),
            "whole":quote.is_none(), "satisfied":problem.is_none(), "problem":problem}),
        )
    }

    fn expect(&mut self, args: &Value) -> std::result::Result<Value, Value> {
        fields(args, &["id", "contains", "absent"])?;
        let index = self.index(args)?;
        let contains = optional_text(args, "contains", MAX_LITERAL)?;
        let absent = optional_text(args, "absent", MAX_LITERAL)?;
        if contains == Some("") || absent == Some("") {
            return Err(block_error(
                "invalid_expectation",
                "断言内容不能为空字符串；省略两个字段要求本块发生变化。",
                self.id(index),
            ));
        }
        if contains
            .zip(absent)
            .is_some_and(|(part, forbidden)| part.contains(forbidden))
        {
            return Err(block_error(
                "invalid_expectation",
                "同一项断言的 contains 与 absent 互相冲突。",
                self.id(index),
            ));
        }
        let expect = Expectation {
            index,
            contains: contains.map(str::to_owned),
            absent: absent.map(str::to_owned),
        };
        if !self.expectations.contains(&expect) {
            if self.expectations.len() >= MAX_CONSTRAINTS {
                return Err(error("limit", "修改断言数量达到上限。"));
            }
            self.expectations.push(expect.clone());
        }
        let problem = self.expectation_problem(&expect, self.current(index));
        self.clear_failures("doc_expect", args, index, None, false);
        Ok(json!({"ok":true,"version":self.version,"id":self.id(index),
            "satisfied":problem.is_none(),"problem":problem}))
    }

    fn edits_values(edits: &[Edit]) -> Vec<Value> {
        edits.iter().map(Edit::value).collect()
    }

    fn read_candidate(&self, bytes: &[u8]) -> Result<Vec<String>> {
        let blocks = revision_doc::blocks(bytes)?;
        ensure!(
            blocks.len() == self.blocks.len(),
            "候选稿的段落数量发生变化。"
        );
        blocks
            .into_iter()
            .zip(&self.blocks)
            .map(|(new, old)| {
                ensure!(
                    new["id"] == old["id"] && new["paragraph"] == old["paragraph"],
                    "候选稿的稳定段落编号发生变化。"
                );
                Ok(new["text"].as_str().context("候选稿正文缺失。")?.to_owned())
            })
            .collect()
    }

    fn build(
        &self,
        edits: &[Edit],
        version: u64,
        enforce_guards: bool,
    ) -> std::result::Result<Option<Candidate>, Value> {
        if edits.is_empty() {
            return Ok(None);
        }
        let values = Self::edits_values(edits);
        let result = revision_doc::apply(&self.source, &values)
            .and_then(|bytes| {
                revision_doc::verify(&self.source, &bytes, &values)?;
                let texts = self.read_candidate(&bytes)?;
                Ok(Candidate {
                    bytes,
                    texts,
                    version,
                })
            })
            .map_err(|err| error("edit_rejected", format!("{err:#}")))?;
        for edit in edits {
            if result.texts[edit.index] == self.original(edit.index) {
                return Err(block_error(
                    "no_change",
                    "该块修改后的文字与原稿一致，请核对修改范围。",
                    self.id(edit.index),
                ));
            }
        }
        if enforce_guards {
            for guard in &self.guards {
                if let Some(problem) = self.guard_problem(guard, &result.texts[guard.index], edits)
                {
                    return Err(problem);
                }
            }
        }
        Ok(Some(result))
    }

    fn edit(&mut self, args: &Value) -> std::result::Result<Value, Value> {
        fields(args, &["id", "old", "new", "all"])?;
        let index = self.index(args)?;
        let requested_old = optional_text(args, "old", MAX_LITERAL)?;
        let source_target = requested_old.unwrap_or_else(|| self.original(index));
        if source_target.len() > MAX_LITERAL {
            return Err(block_error(
                "invalid_target",
                "原文目标不能超过 8192 字节，请选定较短片段。",
                self.id(index),
            ));
        }
        let target = source_target.to_owned();
        let old = target.as_str();
        let new = required_text(args, "new", MAX_LITERAL)?;
        let all = match args.get("all") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| error("invalid_arguments", "all 必须是布尔值。"))?,
        };
        if !self.blocks[index]["editable"].as_bool().unwrap() {
            return Err(block_error(
                "not_editable",
                "该块含不支持编辑的结构，请核对原稿。",
                self.id(index),
            ));
        }
        let fill_empty = requested_old.is_none() && old.is_empty() && !all && !new.is_empty();
        if (old.is_empty() && !fill_empty) || old.len() > MAX_LITERAL {
            return Err(block_error(
                "invalid_target",
                "原文目标不能为空且不能超过 8192 字节；填入空白原文时需省略 old、提供非空 new 且 all 为 false。",
                self.id(index),
            ));
        }
        if old == new {
            return Err(block_error(
                "no_change",
                "替换内容与原文目标完全相同。",
                self.id(index),
            ));
        }
        let count = if fill_empty {
            1
        } else {
            match_count(self.original(index), old)
        };
        if count == 0 || (count != 1 && !all) {
            let mut problem = block_error(
                if count == 0 {
                    "old_not_found"
                } else {
                    "ambiguous_old"
                },
                if count == 0 {
                    "该目标不在原文中，请重新读取原稿。"
                } else {
                    "该目标在原块中多次出现，请扩大原文目标或确认 all。"
                },
                self.id(index),
            );
            problem["expected"] = json!(old);
            problem["actual"] = json!(excerpt(self.original(index), Some(old)).0);
            problem["matches"] = json!(count);
            return Err(problem);
        }
        let position = self
            .edits
            .iter()
            .position(|edit| edit.index == index && edit.old == old);
        if let Some(position) = position {
            let previous = &self.edits[position];
            if previous.new == new && previous.all == all {
                self.clear_failures(
                    "doc_edit",
                    args,
                    index,
                    requested_old,
                    requested_old.is_none(),
                );
                return Ok(
                    json!({"ok":true,"version":self.version,"id":self.id(index),"unchanged":true}),
                );
            }
        } else if self.edits.len() >= MAX_EDITS {
            return Err(error("limit", "修改项数量达到上限。"));
        }
        if self.history.len() >= MAX_HISTORY {
            return Err(error("limit", "候选历史达到上限，请撤销上一项再继续。"));
        }
        let edit = Edit {
            index,
            old: old.to_owned(),
            new: new.to_owned(),
            all,
        };
        let mut edits = self.edits.clone();
        let position = position.unwrap_or(edits.len());
        let previous = if position == edits.len() {
            edits.push(edit);
            None
        } else {
            Some(std::mem::replace(&mut edits[position], edit))
        };
        let version = self.version + 1;
        let candidate = self.build(&edits, version, true).map_err(|mut problem| {
            if problem.get("id").is_none() {
                problem["id"] = json!(self.id(index));
            }
            problem["target"] = json!(old);
            problem
        })?;
        self.edits = edits;
        self.candidate = candidate;
        self.version = version;
        let cleared = self.clear_failures(
            "doc_edit",
            args,
            index,
            requested_old,
            requested_old.is_none(),
        );
        self.history.push(History::Edited {
            position,
            previous,
            cleared,
        });
        Ok(
            json!({"ok": true, "version": self.version, "id": self.id(index),
            "before": excerpt(self.original(index), Some(old)).0,
            "after": excerpt(self.current(index), Some(new)).0}),
        )
    }

    fn failure_values(tool: &str, args: &Value) -> (Option<String>, Option<String>) {
        let read = |key| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|s| s.len() <= MAX_LITERAL)
                .map(str::to_owned)
        };
        match tool {
            "doc_edit" => (read("old"), read("new")),
            "doc_guard" => (read("quote"), None),
            "doc_expect" => (read("contains"), read("absent")),
            _ => (None, None),
        }
    }

    fn clear_failures(
        &mut self,
        tool: &str,
        args: &Value,
        index: usize,
        old: Option<&str>,
        whole: bool,
    ) -> Vec<Failure> {
        let (first, second) = Self::failure_values(tool, args);
        let id = self.id(index).to_owned();
        let normalized_target = old.unwrap_or_else(|| self.original(index)).to_owned();
        let mut cleared = Vec::new();
        self.failures.retain(|failure| {
            if failure.tool != tool {
                return true;
            }
            let same_id = failure.id.as_deref() == Some(id.as_str());
            let unknown_id = failure
                .id
                .as_ref()
                .is_none_or(|id| !self.indices.contains_key(id));
            let same_constraint = first == failure.first && second == failure.second;
            // A malformed call can omit or mistype a field. Retrying with the
            // same valid parts and repaired missing parts satisfies that
            // failure, without clearing a failure anchored to another block.
            let repaired_arguments = failure.problem["code"] == "invalid_arguments"
                && (same_id || unknown_id)
                && failure
                    .first
                    .as_ref()
                    .is_none_or(|part| first.as_ref() == Some(part))
                && failure
                    .second
                    .as_ref()
                    .is_none_or(|part| second.as_ref() == Some(part));
            let matching = repaired_arguments
                || if tool == "doc_edit" {
                    let same_target = failure.first.as_deref() == Some(normalized_target.as_str())
                        || (failure.first.is_none() && whole);
                    let corrected_extent = failure.first.as_deref().is_some_and(|old| {
                        !old.is_empty()
                            && !normalized_target.is_empty()
                            && (normalized_target.contains(old)
                                || old.contains(normalized_target.as_str()))
                    });
                    (same_id
                        && (same_target
                            || corrected_extent
                            || whole
                            || second.is_some() && second == failure.second))
                        || (unknown_id && same_constraint)
                } else {
                    let same_fields = first.is_some() == failure.first.is_some()
                        && second.is_some() == failure.second.is_some();
                    (same_id && (tool == "doc_guard" || same_fields))
                        || (unknown_id && same_constraint)
                };
            if matching {
                cleared.push(failure.clone());
            }
            !matching
        });
        cleared
    }

    fn remember_failure(&mut self, tool: &str, args: &Value, problem: &Value) {
        let edit = tool == "doc_edit";
        if self.failures.len() >= MAX_PENDING || (edit && self.history.len() >= MAX_HISTORY) {
            if edit {
                self.history_limit = true;
            } else {
                self.constraint_limit = true;
            }
            return;
        }
        self.failure_serial += 1;
        let (first, second) = Self::failure_values(tool, args);
        self.failures.push(Failure {
            serial: self.failure_serial,
            tool: tool.to_owned(),
            id: args
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| s.len() <= MAX_ID)
                .map(str::to_owned),
            first,
            second,
            problem: problem.clone(),
        });
        if edit {
            self.history.push(History::Rejected(self.failure_serial));
        }
    }

    fn undo(&mut self, args: &Value) -> std::result::Result<Value, Value> {
        fields(args, &[])?;
        if self.history_limit {
            self.history_limit = false;
            return Ok(json!({"ok":true,"version":self.version,"discarded_failure":true}));
        }
        while let Some(event) = self.history.pop() {
            match event {
                History::Rejected(serial) => {
                    let count = self.failures.len();
                    self.failures.retain(|failure| failure.serial != serial);
                    if self.failures.len() != count {
                        return Ok(
                            json!({"ok":true,"version":self.version,"discarded_failure":true}),
                        );
                    }
                }
                History::Edited {
                    position,
                    previous,
                    cleared,
                } => {
                    let mut edits = self.edits.clone();
                    if let Some(old) = &previous {
                        edits[position] = old.clone();
                    } else {
                        edits.remove(position);
                    }
                    let version = self.version + 1;
                    // Undo may restore a prior edit which now conflicts with a
                    // newly registered guard; it is still ineligible for delivery.
                    match self.build(&edits, version, false) {
                        Ok(candidate) => {
                            self.edits = edits;
                            self.candidate = candidate;
                            self.version = version;
                            self.failures.extend(cleared);
                            return Ok(json!({"ok":true,"version":self.version}));
                        }
                        Err(problem) => {
                            self.history.push(History::Edited {
                                position,
                                previous,
                                cleared,
                            });
                            return Err(problem);
                        }
                    }
                }
            }
        }
        Err(error("nothing_to_undo", "没有可撤销的候选修改。"))
    }

    pub fn validate(&self) -> Value {
        let mut problems: Vec<Value> = self
            .failures
            .iter()
            .map(|failure| {
                let mut problem = failure.problem.clone();
                problem["tool"] = json!(failure.tool);
                problem
            })
            .collect();
        if self.history_limit || self.constraint_limit {
            problems.push(error("limit", "存在尚未解决的事务容量错误。"));
        }
        match &self.candidate {
            None => problems.push(error("no_candidate", "尚无已生成的修改候选。")),
            Some(candidate) => {
                if candidate.version != self.version {
                    problems.push(error(
                        "version_mismatch",
                        "候选稿版本与当前编辑版本不一致。",
                    ));
                }
                let verified = (|| -> Result<()> {
                    ensure!(
                        revision_doc::blocks(&self.source)? == self.blocks,
                        "原件与初始读取内容不一致。"
                    );
                    revision_doc::verify(
                        &self.source,
                        &candidate.bytes,
                        &Self::edits_values(&self.edits),
                    )?;
                    ensure!(
                        self.read_candidate(&candidate.bytes)? == candidate.texts,
                        "候选稿回读与当前版本不一致。"
                    );
                    Ok(())
                })();
                if let Err(problem) = verified {
                    problems.push(error("verification_failed", format!("{problem:#}")));
                }
                if self.changed_indices().next().is_none() {
                    problems.push(error("no_change", "候选稿没有任何正文变化。"));
                }
                for edit in &self.edits {
                    if self.current(edit.index) == self.original(edit.index) {
                        problems.push(block_error(
                            "no_change",
                            "该项编辑未在候选回读中形成变化。",
                            self.id(edit.index),
                        ));
                    }
                }
            }
        }
        for guard in &self.guards {
            if let Some(problem) = self.guard_problem(guard, self.current(guard.index), &self.edits)
            {
                problems.push(problem);
            }
        }
        for expect in &self.expectations {
            if let Some(problem) = self.expectation_problem(expect, self.current(expect.index)) {
                problems.push(problem);
            }
        }
        if problems.is_empty() {
            json!({"ok":true,"version":self.version,"changes":self.changed_indices().count()})
        } else {
            let issue_count = problems.len();
            let mut result = compact_issue(&problems[0]);
            result["version"] = json!(self.version);
            let (issues, _) = bounded_page(
                problems.iter().map(compact_issue),
                issue_count,
                0,
                24,
                CHECK_BYTES,
            );
            result["issues"] = json!(issues);
            result["issue_count"] = json!(issue_count);
            result
        }
    }

    fn diff_page(&self, args: &Value) -> std::result::Result<Value, Value> {
        fields(args, &["offset", "limit"])?;
        let (offset, limit) = page(args)?;
        let total = self.changed_indices().count();
        let (rows, next) = bounded_page(
            self.changed_indices()
                .map(|index| self.difference(index, true)),
            total,
            offset,
            limit,
            DIFF_PAGE_BYTES,
        );
        let guard_count = self.guards.len();
        let (guards, _) = bounded_page(self.guards.iter().map(|guard| {
            let quote = guard.quote.as_deref().unwrap_or_else(|| self.original(guard.index));
            json!({"id":self.id(guard.index),"paragraph":guard.index+1,"quote":brief(quote),"whole":guard.quote.is_none(),"truncated":quote.len()>1024})
        }),guard_count,0,16,4096);
        let expectation_count = self.expectations.len();
        let (expectations, _) = bounded_page(self.expectations.iter().map(|expect| {
            json!({"id":self.id(expect.index),"paragraph":expect.index+1,
                "contains":expect.contains.as_deref().map(brief),"absent":expect.absent.as_deref().map(brief),
                "truncated":expect.contains.as_ref().is_some_and(|text| text.len()>1024) || expect.absent.as_ref().is_some_and(|text|text.len()>1024)})
        }),expectation_count,0,16,4096);
        Ok(
            json!({"ok":true,"version":self.version,"total":total,"offset":offset,"next_offset":next,
            "diff":rows,"checks":self.validate(),"guards":guards,"guard_count":guard_count,
            "expectations":expectations,"expectation_count":expectation_count}),
        )
    }

    /// Tool schema validation occurs before ordinary invocation. Preserve
    /// those failures in the same transaction ledger as domain rejections.
    pub(super) fn reject_arguments(&mut self, name: &str, args: &Value, detail: &str) -> Value {
        let mut problem = error("invalid_arguments", brief(detail));
        if let Some(id) = args
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| id.len() <= MAX_ID)
        {
            problem["id"] = json!(id);
        }
        problem["version"] = json!(self.version);
        if matches!(name, "doc_edit" | "doc_guard" | "doc_expect") {
            self.remember_failure(name, args, &problem);
        }
        problem
    }

    pub fn invoke(&mut self, name: &str, args: &Value) -> Value {
        let result = match name {
            "doc_read" => self.read(args),
            "doc_guard" => self.guard(args),
            "doc_expect" => self.expect(args),
            "doc_edit" => self.edit(args),
            "doc_diff" => self.diff_page(args),
            "doc_undo" => self.undo(args),
            _ => Err(error("unknown_tool", "未知的文档事务工具。")),
        };
        match result {
            Ok(value) => value,
            Err(mut problem) => {
                problem["version"] = json!(self.version);
                if matches!(name, "doc_edit" | "doc_guard" | "doc_expect") {
                    self.remember_failure(name, args, &problem);
                }
                problem
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::word;

    fn run(state: &mut RevisionState, name: &str, args: Value) -> Value {
        let result = state.invoke(name, &args);
        assert_eq!(result["ok"], true, "{name}: {result}");
        result
    }

    #[test]
    fn fragment_guard_rejects_relocated_same_named_text_and_all_matches() -> Result<()> {
        let source = word::create(&json!({"blocks":["甲组负责交付，乙组负责验收"]}))?.finish()?;
        let mut state = RevisionState::new(source)?;
        run(&mut state, "doc_guard", json!({"id":"p1","quote":"甲组"}));
        let swap = state.invoke(
            "doc_edit",
            &json!({"id":"p1","new":"乙组负责交付，甲组负责验收"}),
        );
        assert_eq!(swap["code"], "guard_conflict");
        assert_eq!(swap["protected_range"], json!({"start":0,"end":6}));
        assert!(state.candidate().is_none());
        run(&mut state, "doc_undo", json!({}));
        let all = state.invoke(
            "doc_edit",
            &json!({"id":"p1","old":"组","new":"队","all":true}),
        );
        assert_eq!(all["code"], "guard_conflict");
        run(&mut state, "doc_undo", json!({}));
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p1","old":"甲组","new":"说明：甲组"}),
        );
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p1","old":"负责","new":"承担","all":true}),
        );
        assert_eq!(state.diff()[0]["after"], "说明：甲组承担交付，乙组承担验收");
        assert_eq!(state.validate()["ok"], true);
        Ok(())
    }

    #[test]
    fn late_guard_rechecks_existing_edits_and_maps_unchanged_prefix_suffix() -> Result<()> {
        let source = word::create(&json!({"blocks":["前甲组后，乙组"]}))?.finish()?;
        let mut state = RevisionState::new(source)?;
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p1","new":"前乙组后，甲组"}),
        );
        assert_eq!(state.validate()["ok"], true);
        let guard = run(&mut state, "doc_guard", json!({"id":"p1","quote":"甲组"}));
        assert_eq!(guard["satisfied"], false);
        assert_eq!(state.validate()["code"], "guard_conflict");
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p1","new":"另加：前甲组后，乙组"}),
        );
        assert_eq!(state.validate()["ok"], true);
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p1","new":"前甲组后，乙组（补充）"}),
        );
        assert_eq!(state.validate()["ok"], true);
        let conflict = state.invoke("doc_edit", &json!({"id":"p1","new":"新前甲组新后，乙组"}));
        assert_eq!(conflict["code"], "guard_conflict");
        assert_eq!(state.diff()[0]["after"], "前甲组后，乙组（补充）");
        run(&mut state, "doc_undo", json!({}));
        assert_eq!(state.validate()["ok"], true);
        Ok(())
    }

    #[test]
    fn schema_rejection_blocks_prior_success_until_targeted_retry() -> Result<()> {
        let mut state = RevisionState::new(revision_doc::sample()?)?;
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p2","old":"6月14日","new":"6月21日"}),
        );
        let version = state.version();
        let failure = state.reject_arguments(
            "doc_edit",
            &json!({"id":"p3","old":42,"new":"下午"}),
            "old 必须是字符串",
        );
        assert_eq!(failure["code"], "invalid_arguments");
        assert_eq!(failure["id"], "p3");
        assert_eq!(state.version(), version);
        assert_eq!(state.validate()["ok"], false);
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p5","old":"299元","new":"199元"}),
        );
        assert_eq!(state.validate()["id"], "p3");
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p3","old":"上午","new":"下午"}),
        );
        assert_eq!(state.validate()["ok"], true);
        state.reject_arguments("doc_edit", &json!({"id":"p4"}), "缺少必填 new");
        assert_eq!(state.validate()["code"], "invalid_arguments");
        // old was absent, and remains optional. Retrying a precise original
        // subrange can also repair the call without replacing the whole block.
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p4","old":"20人","new":"16人"}),
        );
        assert_eq!(state.validate()["ok"], true);
        state.reject_arguments(
            "doc_guard",
            &json!({"id":9,"quote":"299元"}),
            "id 必须是字符串",
        );
        assert_eq!(state.validate()["code"], "invalid_arguments");
        // Correcting the target ID is allowed; another guard does not erase it.
        run(&mut state, "doc_guard", json!({"id":"p6"}));
        assert_eq!(state.validate()["code"], "invalid_arguments");
        let late_guard = run(&mut state, "doc_guard", json!({"id":"p5","quote":"299元"}));
        assert_eq!(late_guard["satisfied"], false);
        assert_eq!(state.validate()["code"], "guard_conflict");
        Ok(())
    }

    #[test]
    fn invalid_expected_value_and_missing_edit_target_repair_without_losing_guards() -> Result<()> {
        let mut state = RevisionState::new(revision_doc::sample()?)?;
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p2","new":"开课日期：6月21日"}),
        );
        state.reject_arguments(
            "doc_expect",
            &json!({"id":"p2","contains":99}),
            "contains 必须是字符串",
        );
        assert_eq!(state.validate()["ok"], false);
        run(
            &mut state,
            "doc_expect",
            json!({"id":"p2","contains":"6月21日"}),
        );
        assert_eq!(state.validate()["ok"], true);
        state.reject_arguments(
            "doc_edit",
            &json!({"old":"上午","new":"下午"}),
            "缺少必填 id",
        );
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p3","old":"上午","new":"下午"}),
        );
        assert_eq!(state.validate()["ok"], true);
        let evidence = state.source_evidence();
        assert_eq!(evidence[1], json!({"id":"p2","text":"开课日期：6月14日"}));
        Ok(())
    }

    #[test]
    fn long_blocks_allow_utf8_continuation_and_show_the_actual_difference() -> Result<()> {
        let text = format!("{}终点", "资料".repeat(1550));
        let doc = word::create(&json!({"blocks":[text]}))?.finish()?;
        let mut s = RevisionState::new(doc)?;
        let mut cursor = 0;
        let mut collected = String::new();
        loop {
            let page = run(
                &mut s,
                "doc_read",
                json!({"ids":["p1"],"start_byte":cursor}),
            );
            let row = &page["blocks"][0];
            collected.push_str(row["text"].as_str().unwrap());
            let Some(next) = row["next_start_byte"].as_u64() else {
                break;
            };
            assert!(next > cursor);
            cursor = next;
        }
        assert_eq!(collected, text);
        run(
            &mut s,
            "doc_edit",
            json!({"id":"p1","old":"终点","new":"站台"}),
        );
        let delta = run(&mut s, "doc_diff", json!({}));
        assert!(delta["diff"][0]["after"]
            .as_str()
            .unwrap()
            .ends_with("站台"));
        assert!(s.validate()["ok"] == true);
        Ok(())
    }

    #[test]
    fn source_relative_edits_correct_and_undo_without_mutating_source() -> Result<()> {
        let source = revision_doc::sample()?;
        let mut state = RevisionState::new(source.clone())?;
        assert_eq!(state.validate()["ok"], false);
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p3","old":"上午","new":"下午"}),
        );
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p3","old":"10点","new":"2点"}),
        );
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p3","old":"10点","new":"3点"}),
        );
        assert_eq!(state.version(), 3);
        assert_eq!(state.diff()[0]["after"], "开始时间：下午3点");
        let read = run(&mut state, "doc_read", json!({"ids":["p3"]}));
        assert_eq!(read["blocks"][0]["text"], "开始时间：上午10点");
        assert_eq!(read["blocks"][0]["current"], "开始时间：下午3点");
        run(&mut state, "doc_undo", json!({}));
        assert_eq!(state.version(), 4);
        assert_eq!(state.diff()[0]["after"], "开始时间：下午2点");
        assert_eq!(state.validate()["ok"], true);
        assert_eq!(state.source, source);
        run(&mut state, "doc_undo", json!({}));
        run(&mut state, "doc_undo", json!({}));
        assert!(state.candidate().is_none());
        assert_eq!(state.validate()["ok"], false);
        Ok(())
    }

    #[test]
    fn table_and_same_named_body_fields_have_distinct_locations() -> Result<()> {
        let source = word::create(&json!({"blocks":["名称：甲",
            {"type":"table","rows":[["名称：甲","名称：甲"],["名称：甲","名称：甲"]]},
            "名称：甲"]}))?
        .finish()?;
        let mut state = RevisionState::new(source)?;
        let first_page = run(&mut state, "doc_read", json!({"query":"名称","limit":2}));
        assert_eq!(first_page["total"], 6);
        assert_eq!(first_page["next_offset"], 2);
        assert_eq!(first_page["blocks"][0]["id"], "p1");
        assert_eq!(first_page["blocks"][1]["id"], "t1r1c1p1");
        run(&mut state, "doc_guard", json!({"id":"t1r1c1p1"}));
        run(
            &mut state,
            "doc_expect",
            json!({"id":"t1r2c2p1","contains":"乙","absent":"甲"}),
        );
        run(
            &mut state,
            "doc_edit",
            json!({"id":"t1r2c2p1","old":"甲","new":"乙"}),
        );
        assert_eq!(
            state.diff(),
            json!([{"id":"t1r2c2p1","paragraph":5,"before":"名称：甲","after":"名称：乙"}])
        );
        assert_eq!(state.validate()["ok"], true);
        Ok(())
    }

    #[test]
    fn explicitly_located_empty_cells_fill_and_undo_while_guards_survive() -> Result<()> {
        let source = word::create(&json!({"blocks":[
            {"type":"table","rows":[["","  ",""," "]]}
        ]}))?
        .finish()?;
        let mut state = RevisionState::new(source.clone())?;
        let read = run(&mut state, "doc_read", json!({"limit":4}));
        assert_eq!(read["blocks"][0]["id"], "t1r1c1p1");
        assert_eq!(read["blocks"][0]["editable"], true);
        assert_eq!(read["blocks"][0]["text"], "");
        assert_eq!(read["blocks"][1]["text"], "  ");
        run(&mut state, "doc_guard", json!({"id":"t1r1c3p1"}));
        run(&mut state, "doc_guard", json!({"id":"t1r1c4p1"}));
        for args in [
            json!({"id":"t1r1c1p1","old":"","new":"已填写"}),
            json!({"id":"t1r1c1p1","all":true,"new":"已填写"}),
            json!({"id":"t1r1c1p1","new":""}),
        ] {
            assert_eq!(state.invoke("doc_edit", &args)["code"], "invalid_target");
            assert!(state.candidate().is_none());
        }
        run(
            &mut state,
            "doc_edit",
            json!({"id":"t1r1c1p1","new":"已填写"}),
        );
        run(
            &mut state,
            "doc_edit",
            json!({"id":"t1r1c2p1","new":"已替换空格"}),
        );
        assert_eq!(state.validate()["ok"], true);
        assert_eq!(
            revision_doc::inspect(state.candidate().unwrap())?,
            ["已填写", "已替换空格", "", " "]
        );
        assert_eq!(
            state.diff(),
            json!([
                {"id":"t1r1c1p1","paragraph":1,"before":"","after":"已填写"},
                {"id":"t1r1c2p1","paragraph":2,"before":"  ","after":"已替换空格"}
            ])
        );
        for id in ["t1r1c3p1", "t1r1c4p1"] {
            assert_eq!(
                state.invoke("doc_edit", &json!({"id":id,"new":"禁止填写"}))["code"],
                "guard_conflict"
            );
            assert_eq!(state.validate()["ok"], false);
            assert_eq!(
                run(&mut state, "doc_undo", json!({}))["discarded_failure"],
                true
            );
            assert_eq!(state.validate()["ok"], true);
        }
        run(&mut state, "doc_undo", json!({}));
        assert_eq!(
            revision_doc::inspect(state.candidate().unwrap())?,
            ["已填写", "  ", "", " "]
        );
        run(&mut state, "doc_undo", json!({}));
        assert!(state.candidate().is_none());
        assert_eq!(state.source, source);
        assert_eq!(state.guards().as_array().unwrap().len(), 2);
        Ok(())
    }

    #[test]
    fn constraints_survive_rejected_edit_and_undo() -> Result<()> {
        let mut state = RevisionState::new(revision_doc::sample()?)?;
        run(&mut state, "doc_guard", json!({"id":"p3","quote":"上午"}));
        run(
            &mut state,
            "doc_expect",
            json!({"id":"p3","contains":"2点","absent":"10点"}),
        );
        assert_eq!(state.validate()["ok"], false);
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p3","old":"10点","new":"2点"}),
        );
        let original_candidate = state.candidate().unwrap().to_vec();
        assert_eq!(state.validate()["ok"], true);
        let violation = state.invoke("doc_edit", &json!({"id":"p3","old":"上午","new":"下午"}));
        assert_eq!(violation["code"], "guard_conflict");
        assert_eq!(state.version(), 1);
        assert_eq!(state.candidate(), Some(original_candidate.as_slice()));
        assert_eq!(state.validate()["ok"], false);
        assert_eq!(
            run(&mut state, "doc_undo", json!({}))["discarded_failure"],
            true
        );
        assert_eq!(state.validate()["ok"], true);
        run(&mut state, "doc_undo", json!({}));
        assert_eq!(state.guards()[0]["quote"], "上午");
        assert_eq!(
            state.validate()["issues"][1]["code"],
            "expectation_unsatisfied"
        );
        Ok(())
    }

    #[test]
    fn corrected_literal_and_corrected_id_clear_only_their_failures() -> Result<()> {
        let mut state = RevisionState::new(revision_doc::sample()?)?;
        assert_eq!(
            state.invoke(
                "doc_edit",
                &json!({"id":"p2","old":"6月13日","new":"6月21日"})
            )["code"],
            "old_not_found"
        );
        assert_eq!(
            state.invoke("doc_edit", &json!({"id":"px","old":"299元","new":"199元"}))["code"],
            "unknown_id"
        );
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p2","old":"6月14日","new":"6月21日"}),
        );
        assert_eq!(state.validate()["code"], "unknown_id");
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p5","old":"299元","new":"199元"}),
        );
        assert_eq!(state.validate()["ok"], true);
        run(&mut state, "doc_expect", json!({"id":"p7"}));
        assert_eq!(state.validate()["code"], "expectation_unsatisfied");
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p7","old":"6月14日","new":"6月21日"}),
        );
        assert_eq!(state.validate()["ok"], true);
        Ok(())
    }

    #[test]
    fn independent_verification_checks_actual_bytes_and_version() -> Result<()> {
        let source = revision_doc::sample()?;
        let mut state = RevisionState::new(source.clone())?;
        run(
            &mut state,
            "doc_edit",
            json!({"id":"p2","old":"6月14日","new":"6月21日"}),
        );
        assert_eq!(state.validate()["ok"], true);
        state.candidate.as_mut().unwrap().version = 0;
        assert_eq!(state.validate()["code"], "version_mismatch");
        let candidate = state.candidate.as_mut().unwrap();
        candidate.version = 1;
        candidate.bytes = source;
        assert_eq!(state.validate()["code"], "verification_failed");
        Ok(())
    }
}
