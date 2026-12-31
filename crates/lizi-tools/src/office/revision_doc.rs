//! A bounded, source-relative revision of DOCX paragraphs and table cells.
//! Review reopens the result and checks both its text and every package part.
use super::{package::*, word};
use anyhow::{bail, ensure, Context, Result};
use roxmltree::{Document, Node};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Cursor, Read},
    ops::Range,
};
use zip::ZipArchive;

mod empty_fill;
mod layout;
mod run_edits;
#[cfg(test)]
mod table_tests;

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const PART: &str = "word/document.xml";
const MAX_PARAGRAPHS: usize = 100_000;
const MAX_TEXT: usize = 8 * 1024 * 1024;
const MAX_EDITS: usize = 128;
const MAX_OCCURRENCES: usize = 4096;
const MAX_EDIT_BYTES: usize = 8 * 1024;

fn w(node: Node<'_, '_>, name: &str) -> bool {
    ns_tag(node, W, name)
}

fn document(xml: &str) -> Result<Document<'_>> {
    let doc = parse(xml)?;
    ensure!(
        w(doc.root_element(), "document"),
        "请选择有效的 DOCX 文档。"
    );
    Ok(doc)
}

fn paragraphs<'a, 'input>(doc: &'a Document<'input>) -> Result<Vec<Node<'a, 'input>>> {
    let result: Vec<_> = doc
        .descendants()
        .filter(|node| w(*node, "p"))
        .take(MAX_PARAGRAPHS + 1)
        .collect();
    ensure!(result.len() <= MAX_PARAGRAPHS, "文档段落数量超出核对范围。");
    Ok(result)
}

// Match the existing Word reader's 1-based paragraph order and plain text,
// including paragraphs which will later need manual editing (e.g. tables).
fn plain_text(paragraph: Node<'_, '_>) -> String {
    let mut text = String::new();
    for item in paragraph.descendants().filter(|item| {
        item.is_element() && item.ancestors().find(|node| w(*node, "p")) == Some(paragraph)
    }) {
        match item.tag_name().name() {
            "t" => text.push_str(item.text().unwrap_or_default()),
            "tab" => text.push('\t'),
            "br" | "cr" => text.push('\n'),
            _ => {}
        }
    }
    text
}

fn texts(doc: &Document<'_>) -> Result<Vec<String>> {
    // Walk once even if a document includes deeply nested text boxes or
    // malformed nested paragraphs. Each visible fragment goes to the nearest
    // paragraph, and a paragraph's complete text keeps its document order.
    let mut total = 0;
    let mut result: Vec<String> = Vec::new();
    let mut active: Vec<(usize, usize)> = Vec::new();
    for node in doc.descendants().filter(|node| node.is_element()) {
        let range = node.range();
        while active.last().is_some_and(|(_, end)| *end <= range.start) {
            active.pop();
        }
        if w(node, "p") {
            ensure!(result.len() < MAX_PARAGRAPHS, "文档段落数量超出核对范围。");
            active.push((result.len(), range.end));
            result.push(String::new());
        } else if let Some(&(index, _)) = active.last() {
            let text = match node.tag_name().name() {
                "t" => node.text().unwrap_or_default(),
                "tab" => "\t",
                "br" | "cr" => "\n",
                _ => "",
            };
            total += text.len();
            ensure!(total <= MAX_TEXT, "文档正文超出核对范围。");
            result[index].push_str(text);
        }
    }
    Ok(result)
}

pub fn inspect(bytes: &[u8]) -> Result<Vec<String>> {
    let package = Package::open(bytes)?;
    let doc = document(package.xml(PART)?)?;
    texts(&doc)
}

/// Stable source coordinates, in the same paragraph order as inspect.
/// A paragraph whose table coordinates are ambiguous retains its global
/// paragraph ID for reporting, but cannot be edited.
pub fn blocks(bytes: &[u8]) -> Result<Vec<Value>> {
    let package = Package::open(bytes)?;
    let doc = document(package.xml(PART)?)?;
    let paragraphs = paragraphs(&doc)?;
    let text = texts(&doc)?;
    let locations = layout::locations(&doc);
    let ranges = package
        .validate_editable()
        .and_then(|_| protected_ranges(&doc));
    let mut result = Vec::with_capacity(paragraphs.len());
    for (index, (paragraph, text)) in paragraphs.into_iter().zip(text).enumerate() {
        let label = index + 1;
        let location = locations.get(&paragraph.range().start);
        let allowed = layout::editable(paragraph, &locations);
        let editable = ranges
            .as_ref()
            .is_ok_and(|ranges| editable_nodes(paragraph, ranges, label, allowed).is_ok());
        let mut block = json!({
            "id": location.map_or_else(|| format!("p{label}"), |location| location.id()),
            "paragraph": label,
            "text": text,
            "editable": editable
        });
        if let Some(location) = location {
            block["table"] = json!(location.table);
            block["row"] = json!(location.row);
            block["column"] = json!(location.column);
            block["span"] = json!(location.span);
            block["cell_paragraph"] = json!(location.paragraph);
            // Fixed-height rows may visually clip text without losing any XML.
            // Preserve the source layout and expose this separately from edit safety.
            if paragraph
                .ancestors()
                .find(|n| w(*n, "tr"))
                .and_then(|row| row.children().find(|n| w(*n, "trPr")))
                .is_some_and(|props| {
                    props
                        .children()
                        .any(|n| w(n, "trHeight") && n.attribute((W, "hRule")) == Some("exact"))
                })
            {
                block["fixed_row_height"] = json!(true);
            }
        }
        if !editable {
            let reason = if ranges.is_err() {
                "文档包含受保护内容或未闭合的域、范围标记，无法安全修改。"
            } else if location.is_some_and(|location| !location.editable) {
                "该单元格是合并延续格或包含复杂结构，无法安全修改。"
            } else if location.is_none() && paragraph.ancestors().any(|node| w(node, "tbl")) {
                "表格网格或嵌套结构无法可靠定位，无法安全修改。"
            } else {
                "段落包含书签、域、修订、图片或其他复杂结构，无法安全修改。"
            };
            block["reason"] = json!(reason);
        }
        result.push(block);
    }
    Ok(result)
}

// A field or bookmark can start in one paragraph and end in another.
// Checking only the descendants of a target would miss such a range.
fn protected_ranges(doc: &Document<'_>) -> Result<Vec<Range<usize>>> {
    let mut ranges = Vec::new();
    let mut fields = Vec::new();
    let mut marked = BTreeMap::new();
    for node in doc
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().namespace() == Some(W))
    {
        let name = node.tag_name().name();
        if name == "fldChar" {
            match node.attribute((W, "fldCharType")) {
                Some("begin") => fields.push(node.range().start),
                Some("separate") => ensure!(!fields.is_empty(), "文档域的起止位置不完整。"),
                Some("end") => {
                    let start = fields.pop().context("文档域的起止位置不完整。")?;
                    ranges.push(start..node.range().end);
                }
                _ => bail!("暂不支持该文档域标记。"),
            }
            continue;
        }
        let marker = match name {
            "bookmarkStart" => Some(("bookmark", true)),
            "bookmarkEnd" => Some(("bookmark", false)),
            "permStart" => Some(("permission", true)),
            "permEnd" => Some(("permission", false)),
            _ => name
                .strip_suffix("RangeStart")
                .map(|kind| (kind, true))
                .or_else(|| name.strip_suffix("RangeEnd").map(|kind| (kind, false))),
        };
        if let Some((kind, start)) = marker {
            let id = node
                .attribute((W, "id"))
                .context("文档范围标记缺少编号。")?;
            if start {
                ensure!(
                    marked.insert((kind, id), node.range().start).is_none(),
                    "文档范围标记编号重复。"
                );
            } else {
                let start = marked
                    .remove(&(kind, id))
                    .context("文档范围标记的起止位置不完整。")?;
                ranges.push(start..node.range().end);
            }
        }
    }
    ensure!(
        fields.is_empty() && marked.is_empty(),
        "文档域或范围标记未闭合，请先在 Word 中核对。"
    );
    // The number of paragraphs can be large; union the protected intervals
    // once so checking an individual paragraph needs only a binary search.
    ranges.sort_by_key(|range| range.start);
    let mut union: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(previous) = union
            .last_mut()
            .filter(|previous| previous.end >= range.start)
        {
            previous.end = previous.end.max(range.end);
        } else {
            union.push(range);
        }
    }
    Ok(union)
}

/// A well-formed input can still contain a paragraph we cannot safely edit.
/// Keep this separate from malformed or protected documents.
#[derive(Debug)]
pub struct UnsupportedParagraph(pub usize);

impl std::fmt::Display for UnsupportedParagraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "第 {} 段的表格位置、书签、域、修订、图片或其他结构无法安全修改，请在 Word 中手动核对。",
            self.0
        )
    }
}

impl std::error::Error for UnsupportedParagraph {}

fn editable_nodes<'a, 'input>(
    paragraph: Node<'a, 'input>,
    ranges: &[Range<usize>],
    label: usize,
    location_editable: bool,
) -> Result<Vec<Node<'a, 'input>>> {
    let unsupported = || UnsupportedParagraph(label);
    ensure!(location_editable, unsupported());
    let extent = paragraph.range();
    let first = ranges.partition_point(|range| range.end <= extent.start);
    ensure!(
        ranges
            .get(first)
            .is_none_or(|range| range.start >= extent.end),
        unsupported()
    );
    ensure!(
        !paragraph.descendants().skip(1).any(|node| {
            node.is_element()
                && node.tag_name().namespace() == Some(W)
                && (node.tag_name().name().ends_with("Change")
                    || matches!(
                        node.tag_name().name(),
                        "ins"
                            | "del"
                            | "moveFrom"
                            | "moveTo"
                            | "sdt"
                            | "fldSimple"
                            | "drawing"
                            | "pict"
                            | "object"
                            | "oMath"
                            | "sectPr"
                            | "hyperlink"
                            | "p"
                            | "tbl"
                            | "tc"
                            | "tr"
                    ))
        }),
        unsupported()
    );

    // Reject malformed direct content and misplaced or duplicate property
    // elements. This also makes insertion into a truly empty container safe.
    let direct_content = |node: Node<'_, '_>| {
        node.children().all(|child| {
            !child.is_text() || child.text().is_some_and(|text| text.trim().is_empty())
        })
    };
    ensure!(direct_content(paragraph), unsupported());
    let mut children = paragraph
        .children()
        .filter(|node| node.is_element())
        .peekable();
    if children.peek().is_some_and(|child| w(*child, "pPr")) {
        children.next();
    }
    let mut nodes = Vec::new();
    for child in children {
        ensure!(w(child, "r") && direct_content(child), unsupported());
        let mut items = child.children().filter(|node| node.is_element()).peekable();
        if items.peek().is_some_and(|item| w(*item, "rPr")) {
            items.next();
        }
        for item in items {
            ensure!(
                w(item, "t")
                    && item.children().all(|node| node.is_text())
                    && item.children().count() <= 1
                    && item
                        .attributes()
                        .all(|attribute| attribute.namespace() == Some(XML)
                            && attribute.name() == "space"),
                unsupported()
            );
            nodes.push(item);
        }
    }
    ensure!(
        nodes
            .iter()
            .map(|node| node.text().unwrap_or_default())
            .collect::<String>()
            == plain_text(paragraph),
        unsupported()
    );
    Ok(nodes)
}

#[derive(Debug)]
struct Edit<'a> {
    range: Range<usize>,
    replacement: &'a str,
}

struct Plan<'a> {
    edits: BTreeMap<usize, Vec<Edit<'a>>>,
    removed: BTreeSet<usize>,
    expected_text: Vec<String>,
}

fn valid_replacement(value: &str) -> bool {
    value.chars().all(|c| {
        matches!(c,
            '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}'
        )
    })
}

/// Every match belongs to the original paragraph. Start the next search one
/// character after a match, rather than after the match, to detect ambiguities
/// such as replacing "aa" inside "aaa".
fn locate<'a>(
    source: &str,
    target: &str,
    replacement: &'a str,
    all: bool,
) -> Result<Vec<Edit<'a>>> {
    let first_char = target
        .chars()
        .next()
        .context("修改目标不能为空。")?
        .len_utf8();
    let mut result: Vec<Edit<'_>> = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = source[cursor..].find(target) {
        let start = cursor + offset;
        let range = start..start + target.len();
        if let Some(previous) = result.last() {
            ensure!(
                all,
                "同一段落有多处匹配，请明确要修改的位置或确认全部修改。"
            );
            ensure!(
                previous.range.end <= start,
                "修改目标存在重叠匹配，请缩小范围。"
            );
        }
        result.push(Edit { range, replacement });
        ensure!(
            result.len() <= MAX_OCCURRENCES,
            "匹配数量超出单次核对范围。"
        );
        cursor = start + first_char;
    }
    ensure!(
        !result.is_empty(),
        "在原始段落中找不到修改目标，请重新核对原稿。"
    );
    Ok(result)
}

// Retain unchanged leading text in its existing runs. If the entire first
// paragraph survives, anchor any added text in its last nonempty run.
fn merge_edit<'a>(source: &str, replacement: &'a str) -> Edit<'a> {
    let prefix = source
        .chars()
        .zip(replacement.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let start = prefix.min(source.char_indices().next_back().unwrap().0);
    Edit {
        range: start..source.len(),
        replacement: &replacement[start..],
    }
}

fn plan<'a>(original: Vec<String>, edits: &'a [Value]) -> Result<Plan<'a>> {
    ensure!(
        !edits.is_empty() && edits.len() <= MAX_EDITS,
        "请选择 1 至 {MAX_EDITS} 项明确修改。"
    );
    let mut grouped: BTreeMap<usize, Vec<Edit<'_>>> = BTreeMap::new();
    let mut removed = BTreeSet::new();
    let mut occurrences = 0;
    let mut replacement_bytes = 0usize;
    for (index, edit) in edits.iter().enumerate() {
        let n = index + 1;
        let object = edit
            .as_object()
            .with_context(|| format!("第 {n} 项修改格式无效。"))?;
        ensure!(
            object.keys().all(|key| matches!(
                key.as_str(),
                "paragraph" | "target" | "replacement" | "all" | "merge_next" | "fill_empty"
            )),
            "第 {n} 项修改含未知字段。"
        );
        let label = usize::try_from(
            edit["paragraph"]
                .as_u64()
                .context("请提供明确的段落编号。")?,
        )?;
        ensure!(
            (1..=original.len()).contains(&label),
            "段落编号超出原稿范围。"
        );
        let target = edit["target"].as_str().context("缺少修改目标。")?;
        let replacement = edit["replacement"].as_str().context("缺少替换文字。")?;
        let all = match edit.get("all") {
            None => false,
            Some(value) => value.as_bool().context("all 必须是布尔值。")?,
        };
        let fill_empty = match edit.get("fill_empty") {
            None => false,
            Some(value) => value.as_bool().context("fill_empty 必须是布尔值。")?,
        };
        ensure!(
            (fill_empty || !target.is_empty())
                && target.len() <= MAX_EDIT_BYTES
                && replacement.len() <= MAX_EDIT_BYTES,
            "单项修改目标不能为空（明确填写原始空段落除外），目标及替换文字不能超过 {MAX_EDIT_BYTES} 字节。"
        );
        ensure!(
            valid_replacement(replacement),
            "替换文字包含控制字符、换行或制表符。首版请在一个段落内修改普通文字。"
        );
        let index = label - 1;
        ensure!(
            !removed.contains(&index) && !removed.contains(&(index + 1)),
            "第 {label} 段已经被其他合并修改选中。"
        );
        let found = if fill_empty {
            ensure!(
                target.is_empty()
                    && original[index].is_empty()
                    && !replacement.is_empty()
                    && edit
                        .get("all")
                        .is_some_and(|value| value.as_bool() == Some(false))
                    && edit.get("merge_next").is_none(),
                "第 {label} 段仅能在原文严格为空且明确填写时使用 fill_empty。"
            );
            ensure!(
                !grouped.contains_key(&index),
                "第 {label} 段已有其他修改，请明确唯一填写内容。"
            );
            vec![Edit {
                range: 0..0,
                replacement,
            }]
        } else if let Some(next) = edit.get("merge_next") {
            let next = next
                .as_str()
                .context("merge_next 必须是下一段的完整原文。")?;
            ensure!(!all, "合并段落时 all 必须为 false。");
            ensure!(
                !target.trim().is_empty()
                    && !next.trim().is_empty()
                    && !replacement.trim().is_empty()
                    && next.len() <= MAX_EDIT_BYTES,
                "合并段落需要两个非空原段落和非空的最终合并文字。"
            );
            ensure!(
                original[index] == target
                    && original.get(index + 1).is_some_and(|text| text == next),
                "合并段落必须完整匹配原稿中连续的两个段落。"
            );
            ensure!(
                !grouped.contains_key(&index)
                    && !grouped.contains_key(&(index + 1))
                    && !removed.contains(&(index + 1)),
                "合并段落不能与其他修改重复或重叠。"
            );
            removed.insert(index + 1);
            vec![merge_edit(target, replacement)]
        } else {
            locate(&original[index], target, replacement, all)
                .with_context(|| format!("第 {label} 段的第 {n} 项修改无法确认。"))?
        };
        occurrences += found.len();
        replacement_bytes += found.len() * replacement.len();
        ensure!(
            occurrences <= MAX_OCCURRENCES && replacement_bytes <= MAX_TEXT,
            "匹配数量或替换内容超出核对范围。"
        );
        grouped.entry(index).or_default().extend(found);
    }

    // This text-only calculation is independent from the OOXML run edits.
    let mut expected = original;
    let mut total = expected
        .iter()
        .enumerate()
        .filter(|(index, _)| !removed.contains(index))
        .map(|(_, text)| text.len())
        .sum::<usize>();
    for (index, edits) in &mut grouped {
        edits.sort_by_key(|edit| edit.range.start);
        ensure!(
            edits
                .windows(2)
                .all(|pair| pair[0].range.end <= pair[1].range.start),
            "第 {} 段的多项修改互相重叠，请先明确修改范围。",
            index + 1
        );
        let previous = &expected[*index];
        let new = replace_ranges(
            previous,
            edits
                .iter()
                .map(|edit| (edit.range.clone(), edit.replacement.to_string()))
                .collect(),
        )?;
        total = total - previous.len() + new.len();
        ensure!(total <= MAX_TEXT, "修改后的正文超出核对范围。");
        expected[*index] = new;
    }

    Ok(Plan {
        edits: grouped,
        expected_text: expected
            .into_iter()
            .enumerate()
            .filter_map(|(index, text)| (!removed.contains(&index)).then_some(text))
            .collect(),
        removed,
    })
}

fn opening_tag_end(original: &str) -> Result<usize> {
    // Find the first unquoted end of the opening tag. Namespace declarations
    // and escaped attributes must not be mistaken for text content.
    let mut quote = None;
    let mut opening_end = None;
    for (index, ch) in original.char_indices() {
        match (quote, ch) {
            (Some(active), _) if active == ch => quote = None,
            (None, '\'' | '"') => quote = Some(ch),
            (None, '>') => {
                opening_end = Some(index);
                break;
            }
            _ => {}
        }
    }
    opening_end.context("文档文字标记无效。")
}

/// Read the original qualified name rather than introducing an assumed "w"
/// prefix. An OOXML document may use another prefix or a default namespace.
fn qualified_name(original: &str) -> Result<&str> {
    let name = original.strip_prefix('<').context("文档文字标记无效。")?;
    let end = name
        .find(|ch: char| ch.is_whitespace() || matches!(ch, '/' | '>'))
        .context("文档文字标记无效。")?;
    ensure!(end > 0, "文档文字标记无效。");
    Ok(&name[..end])
}

fn rewrite_text_node(xml: &str, node: Node<'_, '_>, new_text: &str) -> Result<String> {
    let original = &xml[node.range()];
    let end = opening_tag_end(original)?;
    let opening = &original[..end];
    let self_closing = opening.ends_with('/');
    let close = if self_closing {
        format!("</{}>", qualified_name(original)?)
    } else {
        let close = original.rfind("</").context("文档文字标记没有闭合。")?;
        ensure!(end < close, "文档文字标记无效。");
        original[close..].to_string()
    };
    let mut opening = opening.strip_suffix('/').unwrap_or(opening).to_string();
    if new_text.starts_with(char::is_whitespace) || new_text.ends_with(char::is_whitespace) {
        match node.attribute((XML, "space")) {
            None => opening.push_str(" xml:space=\"preserve\""),
            Some("preserve") => {}
            _ => bail!("文字节点限制首尾空格，暂不能安全替换，请在 Word 中确认。"),
        }
    }
    Ok(format!("{opening}>{}{close}", escape(new_text)))
}

fn merge_paragraph(
    paragraph: Node<'_, '_>,
    ranges: &[Range<usize>],
    label: usize,
    locations: &layout::Locations,
) -> Result<()> {
    editable_nodes(
        paragraph,
        ranges,
        label,
        layout::editable(paragraph, locations),
    )?;
    let unsupported = || UnsupportedParagraph(label);
    for node in paragraph.descendants() {
        if node.is_element() {
            ensure!(node.tag_name().namespace() == Some(W), unsupported());
            let name = node.tag_name().name();
            ensure!(
                matches!(
                    name,
                    "p" | "pPr"
                        | "r"
                        | "rPr"
                        | "t"
                        | "pStyle"
                        | "keepNext"
                        | "keepLines"
                        | "pageBreakBefore"
                        | "widowControl"
                        | "spacing"
                        | "ind"
                        | "jc"
                        | "contextualSpacing"
                        | "bidi"
                        | "mirrorIndents"
                        | "outlineLvl"
                        | "textAlignment"
                        | "shd"
                        | "pBdr"
                        | "top"
                        | "left"
                        | "bottom"
                        | "right"
                        | "between"
                        | "start"
                        | "end"
                        | "bar"
                        | "rStyle"
                        | "rFonts"
                        | "b"
                        | "bCs"
                        | "i"
                        | "iCs"
                        | "caps"
                        | "smallCaps"
                        | "strike"
                        | "dstrike"
                        | "outline"
                        | "shadow"
                        | "emboss"
                        | "imprint"
                        | "noProof"
                        | "snapToGrid"
                        | "color"
                        | "w"
                        | "kern"
                        | "position"
                        | "sz"
                        | "szCs"
                        | "highlight"
                        | "u"
                        | "effect"
                        | "bdr"
                        | "fitText"
                        | "vertAlign"
                        | "rtl"
                        | "cs"
                        | "lang"
                        | "eastAsianLayout"
                        | "specVanish"
                ),
                unsupported()
            );
            if matches!(name, "p" | "pPr" | "r" | "rPr" | "t") {
                ensure!(
                    node == paragraph
                        || match name {
                            "pPr" | "r" => node.parent() == Some(paragraph),
                            "rPr" => node
                                .parent()
                                .is_some_and(|parent| w(parent, "r") || w(parent, "pPr")),
                            "t" => node.parent().is_some_and(|parent| w(parent, "r")),
                            _ => false,
                        },
                    unsupported()
                );
            } else {
                ensure!(
                    node.ancestors()
                        .skip(1)
                        .any(|ancestor| w(ancestor, "pPr") || w(ancestor, "rPr")),
                    unsupported()
                );
            }
        } else {
            ensure!(
                node.is_text()
                    && (node.parent().is_some_and(|parent| w(parent, "t"))
                        || node.text().is_some_and(|text| text.trim().is_empty())),
                unsupported()
            );
        }
    }
    Ok(())
}

fn render(
    xml: &str,
    paragraphs: &[Node<'_, '_>],
    ranges: &[Range<usize>],
    locations: &layout::Locations,
    plan: &Plan<'_>,
) -> Result<String> {
    let mut changes = Vec::new();
    let mut diff_budget = run_edits::DIFF_BUDGET;
    for &index in &plan.removed {
        let previous = paragraphs[index - 1];
        let next = paragraphs[index];
        merge_paragraph(previous, ranges, index, locations)?;
        merge_paragraph(next, ranges, index + 1, locations)?;
        ensure!(
            previous.parent() == next.parent()
                && previous.range().end <= next.range().start
                && xml[previous.range().end..next.range().start]
                    .trim()
                    .is_empty(),
            UnsupportedParagraph(index)
        );
        changes.push((next.range(), String::new()));
    }
    for (&index, edits) in &plan.edits {
        let paragraph = paragraphs[index];
        let nodes = editable_nodes(
            paragraph,
            ranges,
            index + 1,
            layout::editable(paragraph, locations),
        )?;
        if let [edit] = edits.as_slice() {
            if edit.range.is_empty() {
                changes.push(empty_fill::render(
                    xml,
                    paragraph,
                    &nodes,
                    edit.replacement,
                )?);
                continue;
            }
        }
        changes.extend(
            run_edits::render(
                xml,
                &nodes,
                edits,
                plan.removed.contains(&(index + 1)),
                &mut diff_budget,
            )
            .with_context(|| {
                format!(
                    "第 {} 段的原有格式无法确认，请将修改拆成更小的原文片段。",
                    index + 1
                )
            })?,
        );
    }
    replace_ranges(xml, changes)
}

fn check_result(package: &Package, plan: &Plan<'_>) -> Result<()> {
    let doc = document(package.xml(PART)?)?;
    let result = texts(&doc)?;
    ensure!(
        result == plan.expected_text,
        "回读结果与已确认的逐段修改范围不一致。"
    );
    Ok(())
}

pub fn apply(bytes: &[u8], edits: &[Value]) -> Result<Vec<u8>> {
    let mut package = Package::open(bytes)?;
    package
        .validate_editable()
        .context("文档包含受保护或活动内容，无法安全生成副本。")?;
    let xml = package.xml(PART)?;
    let doc = document(xml)?;
    let paragraphs = paragraphs(&doc)?;
    let plan = plan(texts(&doc)?, edits)?;
    let updated = render(
        xml,
        &paragraphs,
        &protected_ranges(&doc)?,
        &layout::locations(&doc),
        &plan,
    )?;
    package.put(PART, updated);
    // Inspect the actual archive produced, rather than a model response or
    // only the in-memory modified paragraph.
    let result = package.finish()?;
    let structural_change = !plan.removed.is_empty()
        || plan
            .edits
            .values()
            .flatten()
            .any(|edit| edit.range.is_empty());
    if structural_change {
        verify(bytes, &result, edits)?;
    } else {
        let reopened = Package::open(&result)?;
        reopened.validate_editable()?;
        check_result(&reopened, &plan)?;
    }
    Ok(result)
}

fn same_other_parts(before: &[u8], after: &[u8], names: &[&str]) -> Result<()> {
    // Package::open has already checked ZIP bounds, paths and duplicate names
    // for both archives. Compare the raw component bytes, including binary media.
    let mut original = ZipArchive::new(Cursor::new(before))?;
    let mut candidate = ZipArchive::new(Cursor::new(after))?;
    let mut a = [0; 8192];
    let mut b = [0; 8192];
    for part in names.iter().copied().filter(|part| *part != PART) {
        let mut old = original.by_name(part)?;
        let mut new = candidate.by_name(part)?;
        ensure!(old.size() == new.size(), "未授权的文档部件被修改：{part}");
        let mut left = old.size();
        while left > 0 {
            let n = left.min(a.len() as u64) as usize;
            old.read_exact(&mut a[..n])?;
            new.read_exact(&mut b[..n])?;
            ensure!(a[..n] == b[..n], "未授权的文档部件被修改：{part}");
            left -= n as u64;
        }
    }
    Ok(())
}

pub fn verify(before: &[u8], after: &[u8], edits: &[Value]) -> Result<()> {
    let source = Package::open(before)?;
    let candidate = Package::open(after)?;
    source.validate_editable()?;
    candidate.validate_editable()?;
    let names: Vec<_> = source.names().collect();
    ensure!(
        names == candidate.names().collect::<Vec<_>>(),
        "文档部件列表发生了未授权的变化。"
    );
    let xml = source.xml(PART)?;
    let doc = document(xml)?;
    let paragraphs = paragraphs(&doc)?;
    let plan = plan(texts(&doc)?, edits)?;
    check_result(&candidate, &plan)?;
    // Reject changes to run formatting, layout markup and unselected content,
    // even if they would produce the same extracted paragraph text.
    let authorized_xml = render(
        xml,
        &paragraphs,
        &protected_ranges(&doc)?,
        &layout::locations(&doc),
        &plan,
    )?;
    ensure!(
        candidate.xml(PART)? == authorized_xml,
        "正文结构或未授权内容发生了变化。"
    );
    same_other_parts(before, after, &names)
}

pub fn sample() -> Result<Vec<u8>> {
    word::create(&json!({"blocks":[
        {"type":"title","text":"摄影工作坊"},
        "开课日期：6月14日",
        "开始时间：上午10点",
        "招生名额：20人",
        "学费：299元",
        "讲师简介：用手机拍出好照片。",
        "请于6月14日当天提前签到。"
    ]}))?
    .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docx(body: &str) -> Vec<u8> {
        let mut package = Package::open(&sample().unwrap()).unwrap();
        package.put(
            PART,
            format!("{XML_DECL}<w:document xmlns:w=\"{W}\"><w:body>{body}</w:body></w:document>"),
        );
        package.finish().unwrap()
    }

    fn edit(paragraph: usize, target: &str, replacement: &str, all: bool) -> Value {
        json!({"paragraph":paragraph, "target":target, "replacement":replacement, "all":all})
    }

    #[test]
    fn sample_order_and_same_paragraph_multiple_replacements() -> Result<()> {
        let before = sample()?;
        let original = inspect(&before)?;
        assert_eq!(original.len(), 7);
        assert_eq!(original[0], "摄影工作坊");
        let edits = [
            edit(2, "6月14日", "6月21日", false),
            edit(3, "上午", "下午", false),
            edit(3, "10点", "2点", false),
            edit(4, "20人", "16人", false),
            edit(7, "6月14日", "6月21日", false),
        ];
        let after = apply(&before, &edits)?;
        verify(&before, &after, &edits)?;
        let changed = inspect(&after)?;
        assert_eq!(
            &changed[1..4],
            &["开课日期：6月21日", "开始时间：下午2点", "招生名额：16人"]
        );
        assert_eq!(&changed[4..6], &original[4..6]);
        assert_eq!(changed[6], "请于6月21日当天提前签到。");
        Ok(())
    }

    #[test]
    fn all_occurrences_and_cross_run_text_keep_markup() -> Result<()> {
        let before = docx(
            "<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>改6月</w:t></w:r>\
             <w:r><w:rPr><w:i/></w:rPr><w:t>14日 &amp; 6月14日。</w:t></w:r></w:p>",
        );
        let edits = [edit(1, "6月14日", "6月21日<新>&", true)];
        let after = apply(&before, &edits)?;
        verify(&before, &after, &edits)?;
        assert_eq!(inspect(&after)?, ["改6月21日<新>& & 6月21日<新>&。"]);
        let package = Package::open(&after)?;
        let xml = package.xml(PART)?;
        assert!(xml.contains("<w:rPr><w:b/></w:rPr><w:t>改6月</w:t>"));
        assert!(xml.contains(
            "<w:rPr><w:i/></w:rPr><w:t>21日&lt;新&gt;&amp; &amp; 6月21日&lt;新&gt;&amp;。</w:t>"
        ));
        Ok(())
    }

    #[test]
    fn deletes_only_selected_text() -> Result<()> {
        let before = docx("<w:p><w:r><w:t>保留取消</w:t></w:r></w:p>");
        let edits = [edit(1, "取消", "", false)];
        let after = apply(&before, &edits)?;
        verify(&before, &after, &edits)?;
        assert_eq!(inspect(&after)?, ["保留"]);
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_cascading_targets_and_overlap() -> Result<()> {
        let before = docx("<w:p><w:r><w:t>aaa B 原文</w:t></w:r></w:p>");
        for edits in [
            vec![edit(1, "a", "x", false)],
            vec![edit(1, "aa", "x", false)],
            vec![edit(1, "aa", "x", true)],
            vec![edit(1, "B", "C", false), edit(1, "C", "D", false)],
            vec![edit(1, "原文", "甲", false), edit(1, "文", "乙", false)],
            vec![edit(2, "B", "x", false)],
            vec![edit(1, "", "x", false)],
            vec![edit(1, "B", "x\nz", false)],
            vec![edit(1, "B", "\u{0}", false)],
            vec![json!({"paragraph":1,"target":"B","replacement":"C","all":"true"})],
        ] {
            assert!(apply(&before, &edits).is_err(), "{edits:?}");
        }
        let result = [edit(1, "B", "原文", false), edit(1, "原文", "C", false)];
        let after = apply(&before, &result)?;
        assert_eq!(inspect(&after)?, ["aaa 原文 C"]);
        verify(&before, &after, &result)
    }

    #[test]
    fn complicated_target_fails_but_unrelated_complex_content_is_retained() -> Result<()> {
        let before = docx(
            "<w:p><w:r><w:t>普通段落</w:t></w:r></w:p>\
             <w:tbl><w:tr><w:tc><w:p><w:r><w:t>单元格</w:t></w:r></w:p></w:tc></w:tr></w:tbl>\
             <w:p><w:bookmarkStart w:id=\"1\" w:name=\"ref\"/><w:r><w:t>书签起点</w:t></w:r></w:p>\
             <w:p><w:r><w:t>书签范围内</w:t></w:r></w:p>\
             <w:p><w:r><w:t>终点</w:t></w:r><w:bookmarkEnd w:id=\"1\"/></w:p>\
             <w:p><w:r><w:fldChar w:fldCharType=\"begin\"/></w:r></w:p>\
             <w:p><w:r><w:t>域内文字</w:t></w:r></w:p>\
             <w:p><w:r><w:fldChar w:fldCharType=\"end\"/></w:r></w:p>\
             <w:p><w:ins><w:r><w:t>修订内容</w:t></w:r></w:ins></w:p>\
             <w:p><w:r><w:t>混合</w:t><w:tab/><w:t>制表符</w:t></w:r></w:p>",
        );
        let original = inspect(&before)?;
        for (paragraph, target) in [
            (2, "单元格"),
            (3, "书签起点"),
            (4, "书签范围内"),
            (7, "域内文字"),
            (9, "修订内容"),
            (10, "混合"),
        ] {
            assert!(apply(&before, &[edit(paragraph, target, "改动", false)]).is_err());
        }
        let edits = [edit(1, "普通", "更新", false)];
        let after = apply(&before, &edits)?;
        verify(&before, &after, &edits)?;
        assert_eq!(&inspect(&after)?[1..], &original[1..]);
        Ok(())
    }

    fn merge(paragraph: usize, target: &str, next: &str, replacement: &str) -> Value {
        json!({
            "paragraph": paragraph, "target": target, "merge_next": next,
            "replacement": replacement, "all": false
        })
    }

    #[test]
    fn merge_adjacent_paragraphs_preserves_original_indices_and_remaining_xml() -> Result<()> {
        let before = docx(
            r#"<w:p w:rsidR="AABBCCDD"><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>甲</w:t></w:r><w:r><w:t>乙</w:t></w:r></w:p>
            <w:p><w:r><w:t>丙</w:t></w:r><w:r><w:t>丁</w:t></w:r></w:p>
            <w:p><w:r><w:t>保留 中间</w:t></w:r></w:p>
            <w:p><w:r><w:t>戊</w:t></w:r></w:p><w:p><w:r><w:t>己</w:t></w:r></w:p>
            <w:p><w:r><w:t>末尾</w:t></w:r></w:p>"#,
        );
        let edits = [
            merge(4, "戊", "己", "戊己"),
            edit(6, "末尾", "结尾", false),
            merge(1, "甲乙", "丙丁", "甲乙、丙丁"),
            edit(3, "中间", "中段", false),
        ];
        let after = apply(&before, &edits)?;
        verify(&before, &after, &edits)?;
        assert_eq!(
            inspect(&after)?,
            ["甲乙、丙丁", "保留 中段", "戊己", "结尾"]
        );
        let package = Package::open(&after)?;
        let xml = package.xml(PART)?;
        assert!(xml.contains(r#"<w:p w:rsidR="AABBCCDD"><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>甲</w:t></w:r><w:r><w:t>乙、丙丁</w:t></w:r></w:p>"#));
        assert!(!xml.contains("<w:t>丙</w:t>"));
        Ok(())
    }

    #[test]
    fn merge_refuses_partial_empty_and_overlapping_changes() {
        let before = docx(
            "<w:p><w:r><w:t>甲乙</w:t></w:r></w:p><w:p><w:r><w:t>丙丁</w:t></w:r></w:p><w:p><w:r><w:t>戊己</w:t></w:r></w:p>",
        );
        let a = merge(1, "甲乙", "丙丁", "甲乙丙丁");
        let b = merge(2, "丙丁", "戊己", "丙丁戊己");
        for edits in [
            vec![a.clone(), a.clone()],
            vec![a.clone(), b.clone()],
            vec![b, a.clone()],
            vec![a.clone(), edit(1, "甲", "新", false)],
            vec![edit(1, "甲", "新", false), a.clone()],
            vec![a.clone(), edit(2, "丙", "新", false)],
            vec![edit(2, "丙", "新", false), a],
            vec![merge(1, "甲", "丙丁", "合并")],
            vec![merge(1, "甲乙", "丙", "合并")],
            vec![merge(1, "甲乙", "戊己", "合并")],
            vec![merge(3, "戊己", "未匹配", "合并")],
            vec![merge(1, "甲乙", "丙丁", "")],
            vec![merge(1, "甲乙", "丙丁", " ")],
            vec![
                json!({"paragraph":1,"target":"甲乙","merge_next":"丙丁","replacement":"合并","all":true}),
            ],
        ] {
            assert!(apply(&before, &edits).is_err(), "{edits:?}");
        }
        let before = docx("<w:p><w:r><w:t>甲</w:t></w:r></w:p><w:p/>");
        assert!(apply(&before, &[merge(1, "甲", "", "甲")]).is_err());
    }

    #[test]
    fn merge_refuses_intervening_markup_and_complex_paragraphs() {
        let a = "<w:p><w:r><w:t>甲</w:t></w:r></w:p>";
        let b = "<w:p><w:r><w:t>乙</w:t></w:r></w:p>";
        for intervening in ["<!-- keep -->", "<w:tbl/>", "<w:sectPr/>", "<w:p/>"] {
            let before = docx(&format!("{a}{intervening}{b}"));
            assert!(apply(&before, &[merge(1, "甲", "乙", "甲乙")]).is_err());
        }
        for complex in [
            "<w:p><w:bookmarkStart w:id=\"1\" w:name=\"ref\"/><w:r><w:t>乙</w:t></w:r><w:bookmarkEnd w:id=\"1\"/></w:p>",
            "<w:p><w:r><w:fldChar w:fldCharType=\"begin\"/><w:t>乙</w:t><w:fldChar w:fldCharType=\"end\"/></w:r></w:p>",
            "<w:p><w:r><w:t>乙</w:t><w:drawing/></w:r></w:p>",
            "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>乙</w:t></w:r></w:p></w:tc></w:tr></w:tbl>",
            "<w:p><w:pPr><w:numPr><w:numId w:val=\"1\"/></w:numPr></w:pPr><w:r><w:t>乙</w:t></w:r></w:p>",
            "<w:p><!-- keep --><w:r><w:t>乙</w:t></w:r></w:p>",
        ] {
            let before = docx(&format!("{a}{complex}"));
            let error = apply(&before, &[merge(1, "甲", "乙", "甲乙")]).unwrap_err();
            assert!(error.downcast_ref::<UnsupportedParagraph>().is_some(), "{error}");
        }
    }

    #[test]
    fn merge_verification_rejects_same_text_markup_and_package_tampering() -> Result<()> {
        let before = docx("<w:p><w:r><w:t>甲</w:t></w:r></w:p><w:p><w:r><w:t>乙</w:t></w:r></w:p><w:p><w:r><w:t>丙</w:t></w:r></w:p>");
        let edits = [merge(1, "甲", "乙", "甲乙")];
        let after = apply(&before, &edits)?;
        verify(&before, &after, &edits)?;
        for (part, from, to) in [
            (PART, "<w:t>丙</w:t>", "<w:rPr><w:b/></w:rPr><w:t>丙</w:t>"),
            (PART, "<w:t>丙</w:t>", "<w:t>戊</w:t>"),
            (PART, "</w:body>", "<w:p/></w:body>"),
            ("word/styles.xml", "宋体", "黑体"),
        ] {
            let mut package = Package::open(&after)?;
            let old = package.xml(part)?;
            let changed = old.replace(from, to);
            assert_ne!(old, changed);
            package.put(part, changed);
            assert!(verify(&before, &package.finish()?, &edits).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_tampering_outside_authorized_text_and_parts() -> Result<()> {
        let before = sample()?;
        let edits = [edit(2, "14", "21", false)];
        let after = apply(&before, &edits)?;
        verify(&before, &after, &edits)?;
        for (part, from, to) in [
            (PART, "299元", "199元"),
            (PART, "w:pgMar w:top=\"1440\"", "w:pgMar w:top=\"1000\""),
            ("word/styles.xml", "宋体", "黑体"),
        ] {
            let mut package = Package::open(&after)?;
            let old = package.xml(part)?;
            let changed = old.replace(from, to);
            assert_ne!(old, changed);
            package.put(part, changed);
            assert!(verify(&before, &package.finish()?, &edits).is_err());
        }
        let mut package = Package::open(&after)?;
        package.put("extra.xml", "<secret/>");
        assert!(verify(&before, &package.finish()?, &edits).is_err());
        assert!(verify(&before, &after, &[edit(2, "14", "28", false)]).is_err());
        Ok(())
    }
}
