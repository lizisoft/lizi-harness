use anyhow::{bail, ensure, Context, Result};
use roxmltree::{Document, Node};
use std::collections::{BTreeMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::ops::Range;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

pub const MAX_INPUT: usize = 32 * 1024 * 1024;
const MAX_EXPANDED: usize = 96 * 1024 * 1024;
const MAX_MEMBER: usize = 16 * 1024 * 1024;
const MAX_MEMBERS: usize = 2048;
pub const XML_DECL: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>";
pub const REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
pub const PKG_REL_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";

#[derive(Default)]
pub struct Package {
    parts: BTreeMap<String, Vec<u8>>,
}

impl Package {
    pub fn open(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_INPUT,
            "Office archive exceeds input limit"
        );
        let mut archive =
            ZipArchive::new(Cursor::new(bytes)).context("invalid Office ZIP package")?;
        ensure!(
            archive.len() <= MAX_MEMBERS,
            "too many Office package entries"
        );
        let mut parts = BTreeMap::new();
        let mut total = 0usize;
        let mut names = HashSet::new();
        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            let name = file.name().to_string();
            let path = name.trim_end_matches('/');
            ensure!(safe_part(path), "unsafe Office ZIP member name");
            ensure!(
                names.insert(path.to_ascii_lowercase()),
                "duplicate Office ZIP member"
            );
            ensure!(
                file.unix_mode()
                    .is_none_or(|mode| mode & 0o170000 != 0o120000),
                "symbolic link in Office ZIP"
            );
            if file.is_dir() {
                continue;
            }
            let size = usize::try_from(file.size()).context("Office ZIP member too large")?;
            total = total
                .checked_add(size)
                .context("Office ZIP size overflow")?;
            ensure!(
                size <= MAX_MEMBER && total <= MAX_EXPANDED,
                "expanded Office package exceeds safety limit"
            );
            let mut data = Vec::with_capacity(size.min(65536));
            file.by_ref().take(size as u64 + 1).read_to_end(&mut data)?;
            ensure!(data.len() == size, "invalid Office ZIP member size");
            parts.insert(name, data);
        }
        ensure!(
            parts.contains_key("[Content_Types].xml") && parts.contains_key("_rels/.rels"),
            "missing Office package metadata"
        );
        Ok(Self { parts })
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.parts.keys().map(String::as_str)
    }

    pub fn xml(&self, part: &str) -> Result<&str> {
        std::str::from_utf8(
            self.parts
                .get(part)
                .with_context(|| format!("missing Office part {part}"))?,
        )
        .with_context(|| format!("Office XML is not UTF-8: {part}"))
    }

    pub fn contains(&self, part: &str) -> bool {
        self.parts.contains_key(part)
    }

    pub fn put(&mut self, part: &str, xml: impl Into<String>) {
        self.parts.insert(part.to_string(), xml.into().into_bytes());
    }

    pub fn finish(&self) -> Result<Vec<u8>> {
        ensure!(self.parts.len() <= MAX_MEMBERS, "too many Office parts");
        let mut total = 0usize;
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        // Fixed default DOS timestamp and sorted names make approval candidates reproducible.
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, bytes) in &self.parts {
            total += bytes.len();
            ensure!(
                bytes.len() <= MAX_MEMBER && total <= MAX_EXPANDED,
                "Office output exceeds package size limit"
            );
            writer.start_file(name, options)?;
            writer.write_all(bytes)?;
        }
        let bytes = writer.finish()?.into_inner();
        ensure!(
            bytes.len() <= MAX_INPUT,
            "Office archive exceeds output limit"
        );
        Ok(bytes)
    }

    /// A copy-edit must never publish packages carrying active content or external relationships.
    pub fn validate_editable(&self) -> Result<()> {
        let metadata = parse(self.xml("[Content_Types].xml")?)?;
        for part in metadata.descendants().filter(|node| node.is_element()) {
            let kind = part
                .attribute("ContentType")
                .unwrap_or_default()
                .to_ascii_lowercase();
            ensure!(
                ![
                    "macroenabled",
                    "vbaproject",
                    "activex",
                    "oleobject",
                    "digital-signature"
                ]
                .iter()
                .any(|part| kind.contains(part)),
                "Office package declares active or signed content"
            );
        }
        for name in self.names() {
            let lower = name.to_ascii_lowercase();
            ensure!(
                ![
                    "vbaproject",
                    "activex",
                    "embeddings/",
                    "externallinks/",
                    "querytables/",
                    "connections.xml",
                    "customui/",
                    "oleobject",
                    "_xmlsignatures/"
                ]
                .iter()
                .any(|part| lower.contains(part)),
                "Office package contains active or signed content: {name}"
            );
            if lower.ends_with(".rels") {
                let document = parse(self.xml(name)?)?;
                for rel in document
                    .descendants()
                    .filter(|node| tag(*node, "Relationship"))
                {
                    ensure!(
                        !rel.attribute("TargetMode")
                            .is_some_and(|value| value.eq_ignore_ascii_case("External")),
                        "Office copy edit cannot publish external relationship in {name}"
                    );
                    let target = rel
                        .attribute("Target")
                        .context("Office relationship has no target")?;
                    ensure!(
                        !target.contains([':', '\\', '\0']),
                        "unsafe Office relationship target"
                    );
                    let kind = rel
                        .attribute("Type")
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    ensure!(
                        ![
                            "vbaproject",
                            "activex",
                            "oleobject",
                            "attachedtemplate",
                            "externallink",
                            "connections",
                            "digital-signature"
                        ]
                        .iter()
                        .any(|part| kind.contains(part)),
                        "active Office relationship in {name}"
                    );
                }
            }
            if lower.starts_with("word/") && lower.ends_with(".xml") {
                let document = parse(self.xml(name)?)?;
                for node in document
                    .descendants()
                    .filter(|node| tag(*node, "instrText") || tag(*node, "fldSimple"))
                {
                    let field = node
                        .text()
                        .or_else(|| {
                            node.attributes()
                                .find(|attr| attr.name() == "instr")
                                .map(|attr| attr.value())
                        })
                        .unwrap_or_default()
                        .to_ascii_uppercase();
                    ensure!(
                        !["DDE", "INCLUDETEXT", "INCLUDEPICTURE", "LINK", "DATABASE"]
                            .iter()
                            .any(|kind| field
                                .split_whitespace()
                                .any(|token| token == *kind || token == format!("{kind}AUTO"))),
                        "external or active Word field in {name}"
                    );
                }
            }
        }
        Ok(())
    }

    pub fn relationships(&self, part: &str) -> Result<BTreeMap<String, String>> {
        let (base, filename) = part.rsplit_once('/').unwrap_or(("", part));
        let rel_path = if base.is_empty() {
            format!("_rels/{filename}.rels")
        } else {
            format!("{base}/_rels/{filename}.rels")
        };
        let doc = parse(self.xml(&rel_path)?)?;
        let mut result = BTreeMap::new();
        for rel in doc.descendants().filter(|node| tag(*node, "Relationship")) {
            if rel
                .attribute("TargetMode")
                .is_some_and(|mode| mode.eq_ignore_ascii_case("External"))
            {
                continue;
            }
            let id = rel.attribute("Id").context("relationship missing Id")?;
            let target = rel
                .attribute("Target")
                .context("relationship missing Target")?;
            let resolved = resolve_part(base, target)?;
            ensure!(
                result.insert(id.to_string(), resolved).is_none(),
                "duplicate Office relationship ID"
            );
        }
        Ok(result)
    }
}

fn safe_part(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && name.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn resolve_part(base: &str, target: &str) -> Result<String> {
    ensure!(
        !target.contains(['\\', ':', '\0', '?', '#', '%']),
        "unsafe Office relationship target"
    );
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        base.split('/').filter(|p| !p.is_empty()).collect()
    };
    for part in target.trim_start_matches('/').split('/') {
        match part {
            ".." => {
                ensure!(parts.pop().is_some(), "Office relationship escapes package");
            }
            "" | "." => bail!("invalid Office relationship path"),
            _ => parts.push(part),
        }
    }
    let name = parts.join("/");
    ensure!(safe_part(&name), "invalid Office relationship path");
    Ok(name)
}

pub fn parse(xml: &str) -> Result<Document<'_>> {
    // roxmltree forbids DTD by default; never interpret external XML entities.
    let options = roxmltree::ParsingOptions {
        allow_dtd: false,
        nodes_limit: 500_000,
        ..Default::default()
    };
    Document::parse_with_options(xml, options).context("invalid or oversized Office XML")
}

pub fn tag(node: Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

pub fn ns_tag(node: Node<'_, '_>, ns: &str, name: &str) -> bool {
    tag(node, name) && node.tag_name().namespace() == Some(ns)
}

pub fn escape(text: &str) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' | '\n' | '\r' => escaped.push(ch),
            '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}' => {
                escaped.push(ch)
            }
            _ => escaped.push('\u{fffd}'),
        }
    }
    escaped
}

pub fn relationships(items: &[(&str, &str, &str)]) -> String {
    let mut xml = format!("{XML_DECL}<Relationships xmlns=\"{PKG_REL_NS}\">");
    for (id, typ, target) in items {
        xml.push_str(&format!(
            "<Relationship Id=\"{}\" Type=\"{REL_NS}/{}\" Target=\"{}\"/>",
            escape(id),
            escape(typ),
            escape(target)
        ));
    }
    xml.push_str("</Relationships>");
    xml
}

pub fn content_types(overrides: &[(&str, &str)]) -> String {
    let mut xml = format!("{XML_DECL}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/>");
    for (name, kind) in overrides {
        xml.push_str(&format!("<Override PartName=\"/{}\" ContentType=\"application/vnd.openxmlformats-officedocument.{}+xml\"/>", escape(name), escape(kind)));
    }
    xml.push_str("</Types>");
    xml
}

pub fn replace_ranges(xml: &str, mut changes: Vec<(Range<usize>, String)>) -> Result<String> {
    changes.sort_by_key(|(range, _)| range.start);
    let mut result = String::new();
    let mut offset = 0;
    for (range, replacement) in changes {
        ensure!(
            offset <= range.start && range.end <= xml.len(),
            "overlapping Office edits"
        );
        result.push_str(&xml[offset..range.start]);
        result.push_str(&replacement);
        offset = range.end;
    }
    result.push_str(&xml[offset..]);
    Ok(result)
}

/// Patch across runs, retaining each run and its formatting. Replacement inherits the first run.
pub fn paragraph_replace(
    xml: &str,
    nodes: &[Node<'_, '_>],
    target: &str,
    replacement: &str,
) -> Result<String> {
    ensure!(!target.is_empty(), "target must be nonempty");
    let text: String = nodes
        .iter()
        .map(|node| node.text().unwrap_or_default())
        .collect();
    let matches: Vec<_> = text
        .char_indices()
        .filter_map(|(position, _)| text[position..].starts_with(target).then_some(position))
        .take(2)
        .collect();
    ensure!(
        matches.len() == 1,
        "target must occur exactly once in selected paragraph, found {}",
        matches.len()
    );
    let start = matches[0];
    let end = start + target.len();
    let mut cursor = 0;
    let mut changes = Vec::new();
    for node in nodes {
        let old = node.text().unwrap_or_default();
        let next = cursor + old.len();
        if cursor < end && next > start {
            let left = start.saturating_sub(cursor).min(old.len());
            let right = end.saturating_sub(cursor).min(old.len());
            let middle = if cursor <= start { replacement } else { "" };
            let new = format!("{}{middle}{}", &old[..left], &old[right..]);
            let range = node.range();
            let original = &xml[range.clone()];
            let open_end = original.find('>').context("invalid Office text node")?;
            let close_start = original.rfind("</").context("invalid Office text node")?;
            let mut opening = original[..open_end].to_string();
            if !opening.contains("xml:space=")
                && (new.starts_with(char::is_whitespace) || new.ends_with(char::is_whitespace))
            {
                opening.push_str(" xml:space=\"preserve\"");
            }
            changes.push((
                range,
                format!("{opening}>{}{}", escape(&new), &original[close_start..]),
            ));
        }
        cursor = next;
    }
    replace_ranges(xml, changes)
}
