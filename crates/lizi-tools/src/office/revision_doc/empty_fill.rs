use super::{escape, opening_tag_end, qualified_name, rewrite_text_node, w};

use anyhow::{ensure, Context, Result};
use roxmltree::Node;
use std::ops::Range;

/// Use the original namespace prefix of the parent for its new Word child.
fn child_name(xml: &str, parent: Node<'_, '_>, name: &str) -> Result<String> {
    let original = &xml[parent.range()];
    Ok(match qualified_name(original)?.rsplit_once(':') {
        Some((prefix, _)) => format!("{prefix}:{name}"),
        None => name.to_string(),
    })
}

fn text_element(name: &str, value: &str) -> String {
    let space = if value.starts_with(char::is_whitespace) || value.ends_with(char::is_whitespace) {
        " xml:space=\"preserve\""
    } else {
        ""
    };
    format!("<{name}{space}>{}</{name}>", escape(value))
}

/// Insert a new child without serializing any of the existing markup.
/// For a self-closing parent, retain its original qualified name and opening
/// attributes while expanding only the empty tag.
fn append_child(xml: &str, parent: Node<'_, '_>, child: String) -> Result<(Range<usize>, String)> {
    let extent = parent.range();
    let original = &xml[extent.clone()];
    let end = opening_tag_end(original)?;
    if let Some(opening) = original[..end].strip_suffix('/') {
        let name = qualified_name(original)?;
        Ok((extent, format!("{opening}>{child}</{name}>")))
    } else {
        let close = original.rfind("</").context("文档文字标记没有闭合。")?;
        ensure!(end < close, "文档文字标记无效。");
        let position = extent.start + close;
        Ok((position..position, child))
    }
}

/// Called only for a source paragraph whose text was confirmed strictly empty
/// and whose structure passed the same editability check as a replacement.
pub(super) fn render(
    xml: &str,
    paragraph: Node<'_, '_>,
    nodes: &[Node<'_, '_>],
    value: &str,
) -> Result<(Range<usize>, String)> {
    ensure!(
        !value.is_empty()
            && nodes
                .iter()
                .all(|node| node.text().unwrap_or_default().is_empty()),
        "填写位置并非空段落。"
    );
    // Prefer an existing text node, then an existing run. Its formatting
    // stays attached and all other empty nodes remain intact.
    if let Some(node) = nodes.first().copied() {
        return Ok((node.range(), rewrite_text_node(xml, node, value)?));
    }
    if let Some(run) = paragraph.children().find(|node| w(*node, "r")) {
        let name = child_name(xml, run, "t")?;
        return append_child(xml, run, text_element(&name, value));
    }
    // With no runs, add the minimum markup after the paragraph properties.
    let run = child_name(xml, paragraph, "r")?;
    let text = child_name(xml, paragraph, "t")?;
    append_child(
        xml,
        paragraph,
        format!("<{run}>{}</{run}>", text_element(&text, value)),
    )
}
