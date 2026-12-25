use super::package::*;
use anyhow::{ensure, Context, Result};
use roxmltree::Node;
use serde_json::{json, Value};

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const PART: &str = "word/document.xml";

fn paragraphs<'a, 'input>(doc: &'a roxmltree::Document<'input>) -> Vec<Node<'a, 'input>> {
    doc.descendants()
        .filter(|node| ns_tag(*node, W, "p"))
        .collect()
}

fn text_nodes<'a, 'input>(paragraph: Node<'a, 'input>) -> Vec<Node<'a, 'input>> {
    paragraph
        .descendants()
        .filter(|node| {
            ns_tag(*node, W, "t")
                && node.ancestors().find(|ancestor| ns_tag(*ancestor, W, "p")) == Some(paragraph)
        })
        .collect()
}

fn plain(node: Node<'_, '_>) -> String {
    let mut text = String::new();
    for element in node.descendants().filter(|item| {
        item.is_element() && item.ancestors().find(|parent| ns_tag(*parent, W, "p")) == Some(node)
    }) {
        match element.tag_name().name() {
            "t" => text.push_str(element.text().unwrap_or_default()),
            "tab" => text.push('\t'),
            "br" | "cr" => text.push('\n'),
            _ => {}
        }
    }
    text
}

pub fn read(package: &Package) -> Result<Value> {
    let doc = parse(package.xml(PART)?)?;
    ensure!(
        ns_tag(doc.root_element(), W, "document"),
        "file is not a supported DOCX document"
    );
    let mut values = Vec::new();
    let paragraphs = paragraphs(&doc);
    ensure!(paragraphs.len() <= 100000, "too many DOCX paragraphs");
    for (index, node) in paragraphs.into_iter().enumerate() {
        let style = node
            .children()
            .find(|child| ns_tag(*child, W, "pPr"))
            .and_then(|pr| pr.children().find(|child| ns_tag(*child, W, "pStyle")))
            .and_then(|style| style.attribute((W, "val")));
        let table = node.ancestors().any(|ancestor| ns_tag(ancestor, W, "tbl"));
        values.push(
            json!({"paragraph": index + 1, "text": plain(node), "style": style, "in_table":table}),
        );
    }
    let mut tables = Vec::new();
    for table in doc.descendants().filter(|node| ns_tag(*node, W, "tbl")) {
        let rows: Vec<_> = table
            .children()
            .filter(|node| ns_tag(*node, W, "tr"))
            .map(|row| {
                row.children()
                    .filter(|node| ns_tag(*node, W, "tc"))
                    .map(|cell| {
                        cell.children()
                            .filter(|node| ns_tag(*node, W, "p"))
                            .map(plain)
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        tables.push(rows);
    }
    Ok(json!({"format":"docx", "paragraphs":values,"tables":tables}))
}

pub fn edit(package: &mut Package, edits: &[Value]) -> Result<()> {
    let mut xml = package.xml(PART)?.to_string();
    for edit in edits {
        let target = edit["target"]
            .as_str()
            .context("DOCX edit requires target")?;
        let replacement = edit["replacement"]
            .as_str()
            .context("DOCX edit requires replacement")?;
        ensure!(!target.is_empty(), "empty DOCX target");
        let doc = parse(&xml)?;
        let all = paragraphs(&doc);
        let chosen: Vec<_> = all
            .iter()
            .enumerate()
            .filter(|(index, node)| {
                edit["paragraph"]
                    .as_u64()
                    .is_none_or(|id| id == *index as u64 + 1)
                    && plain(**node).contains(target)
            })
            .map(|(_, node)| *node)
            .collect();
        ensure!(
            chosen.len() == 1,
            "DOCX target must identify one paragraph, found {}",
            chosen.len()
        );
        let paragraph = chosen[0];
        let nodes = text_nodes(paragraph);
        let run_text: String = nodes
            .iter()
            .map(|node| node.text().unwrap_or_default())
            .collect();
        ensure!(
            run_text == plain(paragraph),
            "DOCX edit across a tab, field or line break is unsupported"
        );
        let updated = paragraph_replace(&xml, &nodes, target, replacement)?;
        xml = updated;
    }
    package.put(PART, xml);
    Ok(())
}

fn run(text: &str) -> String {
    let mut result = String::new();
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            result.push_str("<w:r><w:br/></w:r>");
        }
        let pieces: Vec<_> = line.split('\t').collect();
        for (index, piece) in pieces.iter().enumerate() {
            if index > 0 {
                result.push_str("<w:r><w:tab/></w:r>");
            }
            result.push_str(&format!(
                "<w:r><w:t xml:space=\"preserve\">{}</w:t></w:r>",
                escape(piece)
            ));
        }
    }
    result
}

fn paragraph(text: &str, style: &str) -> String {
    format!(
        "<w:p><w:pPr><w:pStyle w:val=\"{style}\"/></w:pPr>{}</w:p>",
        run(text)
    )
}

fn table(rows: &[Value]) -> Result<String> {
    ensure!(!rows.is_empty(), "DOCX table must contain rows");
    let columns = rows[0]
        .as_array()
        .context("table row must be an array")?
        .len();
    ensure!(
        (1..=32).contains(&columns) && rows.len() <= 2000,
        "DOCX table exceeds size limit"
    );
    let width = 9000 / columns;
    let mut out = String::from("<w:tbl><w:tblPr><w:tblStyle w:val=\"TableGrid\"/><w:tblW w:w=\"0\" w:type=\"auto\"/><w:tblBorders><w:top w:val=\"single\" w:sz=\"4\"/><w:left w:val=\"single\" w:sz=\"4\"/><w:bottom w:val=\"single\" w:sz=\"4\"/><w:right w:val=\"single\" w:sz=\"4\"/><w:insideH w:val=\"single\" w:sz=\"4\"/><w:insideV w:val=\"single\" w:sz=\"4\"/></w:tblBorders></w:tblPr><w:tblGrid>");
    for _ in 0..columns {
        out.push_str(&format!("<w:gridCol w:w=\"{width}\"/>"));
    }
    out.push_str("</w:tblGrid>");
    for row in rows {
        let cells = row.as_array().context("table row must be array")?;
        ensure!(
            cells.len() == columns,
            "DOCX table rows must have equal width"
        );
        out.push_str("<w:tr>");
        for cell in cells {
            let text = cell.as_str().map(str::to_owned).unwrap_or_else(|| {
                if cell.is_null() {
                    String::new()
                } else {
                    cell.to_string()
                }
            });
            out.push_str(&format!(
                "<w:tc><w:tcPr><w:tcW w:w=\"{width}\" w:type=\"dxa\"/></w:tcPr>{}</w:tc>",
                paragraph(&text, "Normal")
            ));
        }
        out.push_str("</w:tr>");
    }
    out.push_str("</w:tbl>");
    Ok(out)
}

pub fn create(content: &Value) -> Result<Package> {
    let mut package = Package::default();
    let blocks = content["blocks"]
        .as_array()
        .context("DOCX content requires blocks array")?;
    ensure!(blocks.len() <= 10000, "too many DOCX blocks");
    let mut body = String::new();
    for block in blocks {
        if let Some(text) = block.as_str() {
            body.push_str(&paragraph(text, "Normal"));
            continue;
        }
        let kind = block["type"].as_str().unwrap_or("paragraph");
        if kind == "table" {
            body.push_str(&table(
                block["rows"].as_array().context("table requires rows")?,
            )?);
            continue;
        }
        let text = block["text"].as_str().context("DOCX block requires text")?;
        let style = match kind {
            "title" => "Title",
            "heading1" => "Heading1",
            "heading2" => "Heading2",
            "heading3" => "Heading3",
            "paragraph" => "Normal",
            "caption" => "Caption",
            _ => anyhow::bail!("unknown DOCX block type {kind}"),
        };
        body.push_str(&paragraph(text, style));
    }
    package.put(PART,format!("{XML_DECL}<w:document xmlns:w=\"{W}\"><w:body>{body}<w:sectPr><w:pgSz w:w=\"11906\" w:h=\"16838\"/><w:pgMar w:top=\"1440\" w:right=\"1440\" w:bottom=\"1440\" w:left=\"1440\"/></w:sectPr></w:body></w:document>"));
    package.put(
        "[Content_Types].xml",
        content_types(&[
            (PART, "wordprocessingml.document.main"),
            ("word/styles.xml", "wordprocessingml.styles"),
        ]),
    );
    package.put(
        "_rels/.rels",
        relationships(&[("rId1", "officeDocument", PART)]),
    );
    package.put(
        "word/_rels/document.xml.rels",
        relationships(&[("rId1", "styles", "styles.xml")]),
    );
    let fonts = "<w:rFonts w:ascii=\"宋体\" w:hAnsi=\"宋体\" w:eastAsia=\"宋体\" w:cs=\"宋体\"/>";
    let mut styles = format!("{XML_DECL}<w:styles xmlns:w=\"{W}\"><w:docDefaults><w:rPrDefault><w:rPr>{fonts}<w:sz w:val=\"21\"/><w:szCs w:val=\"21\"/></w:rPr></w:rPrDefault></w:docDefaults>");
    for (id, name, size, bold, spacing) in [
        ("Normal", "Normal", 21, false, 120),
        ("Title", "Title", 36, true, 240),
        ("Heading1", "Heading 1", 30, true, 180),
        ("Heading2", "Heading 2", 26, true, 150),
        ("Heading3", "Heading 3", 23, true, 120),
        ("Caption", "Caption", 21, false, 100),
    ] {
        let default = if id == "Normal" {
            " w:default=\"1\""
        } else {
            ""
        };
        let bold = if bold { "<w:b/>" } else { "" };
        let outline = match id {
            "Heading1" => "<w:outlineLvl w:val=\"0\"/>",
            "Heading2" => "<w:outlineLvl w:val=\"1\"/>",
            "Heading3" => "<w:outlineLvl w:val=\"2\"/>",
            _ => "",
        };
        styles.push_str(&format!("<w:style w:type=\"paragraph\" w:styleId=\"{id}\"{default}><w:name w:val=\"{name}\"/><w:pPr><w:spacing w:after=\"{spacing}\" w:line=\"300\" w:lineRule=\"auto\"/>{outline}</w:pPr><w:rPr>{fonts}{bold}<w:sz w:val=\"{size}\"/><w:szCs w:val=\"{size}\"/></w:rPr></w:style>"));
    }
    styles.push_str("<w:style w:type=\"table\" w:styleId=\"TableGrid\"><w:name w:val=\"Table Grid\"/></w:style></w:styles>");
    package.put("word/styles.xml", styles);
    Ok(package)
}
