use super::package::*;
use anyhow::{bail, ensure, Context, Result};
use regex::Regex;
use roxmltree::Node;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

const S: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const WORKBOOK: &str = "xl/workbook.xml";

fn sheets(package: &Package) -> Result<Vec<(String, String)>> {
    let doc = parse(package.xml(WORKBOOK)?)?;
    ensure!(
        ns_tag(doc.root_element(), S, "workbook"),
        "unsupported XLSX workbook"
    );
    let relationships = package.relationships(WORKBOOK)?;
    doc.descendants()
        .filter(|node| ns_tag(*node, S, "sheet"))
        .map(|node| {
            let name = node.attribute("name").context("worksheet has no name")?;
            let id = node
                .attribute((REL_NS, "id"))
                .context("worksheet has no relationship")?;
            let path = relationships
                .get(id)
                .context("worksheet relationship missing")?;
            ensure!(
                path.starts_with("xl/worksheets/"),
                "unsupported worksheet target"
            );
            Ok((name.to_string(), path.clone()))
        })
        .collect()
}

fn shared(package: &Package) -> Result<Vec<String>> {
    if !package.contains("xl/sharedStrings.xml") {
        return Ok(Vec::new());
    }
    let doc = parse(package.xml("xl/sharedStrings.xml")?)?;
    Ok(doc
        .descendants()
        .filter(|node| ns_tag(*node, S, "si"))
        .map(|node| {
            node.descendants()
                .filter(|child| ns_tag(*child, S, "t"))
                .map(|child| child.text().unwrap_or_default())
                .collect()
        })
        .collect())
}

fn child_text<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|child| ns_tag(*child, S, name))
        .and_then(|child| child.text())
}

fn read_cell(node: Node<'_, '_>, strings: &[String]) -> Result<Value> {
    let addr = node
        .attribute("r")
        .context("worksheet cell missing coordinate")?;
    coordinate(addr)?;
    let raw = child_text(node, "v").unwrap_or_default();
    let kind = node.attribute("t").unwrap_or("n");
    let value = match kind {
        "s" => json!(strings
            .get(
                raw.parse::<usize>()
                    .context("invalid shared string index")?
            )
            .context("shared string index outside table")?),
        "inlineStr" => json!(node
            .descendants()
            .filter(|child| ns_tag(*child, S, "t"))
            .map(|child| child.text().unwrap_or_default())
            .collect::<String>()),
        "b" => json!(raw == "1"),
        "n" => {
            if raw.is_empty() {
                Value::Null
            } else {
                serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!(raw))
            }
        }
        _ => json!(raw),
    };
    let formula = node.children().find(|child| ns_tag(*child,S,"f")).map(|child| json!({"text":child.text().unwrap_or_default(),"type":child.attribute("t"),"shared_index":child.attribute("si")}));
    Ok(
        json!({"cell":addr,"value":value,"type":kind,"formula":formula,"style_index":node.attribute("s").unwrap_or("0").parse::<usize>().unwrap_or(0)}),
    )
}

pub fn read(package: &Package) -> Result<Value> {
    let strings = shared(package)?;
    let mut result = Vec::new();
    let mut total_cells = 0usize;
    let mut extracted_bytes = 0usize;
    for (name, path) in sheets(package)? {
        let doc = parse(package.xml(&path)?)?;
        let mut cells = Vec::new();
        for node in doc.descendants().filter(|node| ns_tag(*node, S, "c")) {
            total_cells += 1;
            ensure!(total_cells <= 200000, "XLSX extraction exceeds cell limit");
            let cell = read_cell(node, &strings)?;
            extracted_bytes += serde_json::to_vec(&cell)?.len();
            ensure!(
                extracted_bytes <= 8 * 1024 * 1024,
                "XLSX extracted cells exceed content limit"
            );
            cells.push(cell);
        }
        let mut charts = Vec::new();
        if let Some(drawing) = doc.descendants().find(|node| ns_tag(*node, S, "drawing")) {
            if let Some(id) = drawing.attribute((REL_NS, "id")) {
                if let Some(drawing_path) = package.relationships(&path)?.get(id) {
                    let drawing_doc = parse(package.xml(drawing_path)?)?;
                    let drawing_rels = package.relationships(drawing_path)?;
                    for chart in drawing_doc.descendants().filter(|node| tag(*node, "chart")) {
                        if let Some(chart_path) = chart
                            .attribute((REL_NS, "id"))
                            .and_then(|id| drawing_rels.get(id))
                        {
                            let chart_doc = parse(package.xml(chart_path)?)?;
                            let chart_types: Vec<_> = chart_doc
                                .descendants()
                                .filter(|node| {
                                    node.is_element() && node.tag_name().name().ends_with("Chart")
                                })
                                .map(|node| node.tag_name().name())
                                .collect();
                            let title: String = chart_doc
                                .descendants()
                                .find(|node| tag(*node, "title"))
                                .map(|title| {
                                    title
                                        .descendants()
                                        .filter(|node| tag(*node, "t"))
                                        .map(|node| node.text().unwrap_or_default())
                                        .collect()
                                })
                                .unwrap_or_default();
                            let references: Vec<_> = chart_doc
                                .descendants()
                                .filter(|node| tag(*node, "f"))
                                .filter_map(|node| node.text())
                                .collect();
                            charts.push(
                                json!({"title":title,"types":chart_types,"references":references}),
                            );
                        }
                    }
                }
            }
        }
        result.push(json!({"name":name,"cells":cells,"charts":charts}));
    }
    let styles = if package.contains("xl/styles.xml") {
        let doc = parse(package.xml("xl/styles.xml")?)?;
        doc.descendants()
            .find(|node| ns_tag(*node, S, "cellXfs"))
            .map(|node| {
                node.children()
                    .filter(|child| ns_tag(*child, S, "xf"))
                    .count()
            })
            .unwrap_or(0)
    } else {
        0
    };
    Ok(
        json!({"format":"xlsx","sheets":result,"style_count":styles,"formula_note":"Formula text and cached values only; formulas are not evaluated."}),
    )
}

pub fn coordinate(addr: &str) -> Result<(usize, usize)> {
    let split = addr
        .find(|ch: char| ch.is_ascii_digit())
        .context("invalid cell reference")?;
    let (letters, digits) = addr.split_at(split);
    ensure!(
        !letters.is_empty()
            && letters.len() <= 3
            && letters.bytes().all(|b| b.is_ascii_uppercase())
            && !digits.is_empty()
            && digits.len() <= 7
            && digits.bytes().all(|b| b.is_ascii_digit()),
        "invalid cell reference {addr}"
    );
    let col = letters
        .bytes()
        .fold(0usize, |total, b| total * 26 + usize::from(b - b'A' + 1));
    let row = digits.parse::<usize>()?;
    ensure!(
        (1..=16384).contains(&col) && (1..=1048576).contains(&row),
        "cell reference outside worksheet {addr}"
    );
    Ok((row, col))
}

pub fn address(row: usize, mut col: usize) -> String {
    let mut letters = Vec::new();
    while col > 0 {
        col -= 1;
        letters.push((b'A' + (col % 26) as u8) as char);
        col /= 26;
    }
    format!("{}{row}", letters.iter().rev().collect::<String>())
}

fn formula_check(formula: &str) -> Result<()> {
    ensure!(
        !formula.is_empty()
            && formula.len() <= 8192
            && !formula.contains(['[', ']', '|', '\\', '@', '\0', '\r', '\n']),
        "unsafe or oversized spreadsheet formula"
    );
    static FUNC: OnceLock<Regex> = OnceLock::new();
    let functions = FUNC.get_or_init(|| Regex::new(r"(?i)([A-Z_][A-Z0-9_.]*)\s*\(").unwrap());
    const SAFE: &[&str] = &[
        "SUM",
        "SUMIF",
        "SUMIFS",
        "AVERAGE",
        "AVERAGEIF",
        "AVERAGEIFS",
        "COUNT",
        "COUNTA",
        "COUNTIF",
        "COUNTIFS",
        "COUNTBLANK",
        "MAX",
        "MIN",
        "MEDIAN",
        "ROUND",
        "ROUNDUP",
        "ROUNDDOWN",
        "ABS",
        "IF",
        "IFS",
        "IFERROR",
        "IFNA",
        "AND",
        "OR",
        "NOT",
        "TRUE",
        "FALSE",
        "PRODUCT",
        "SUBTOTAL",
        "LEN",
        "LEFT",
        "RIGHT",
        "MID",
        "TRIM",
        "UPPER",
        "LOWER",
        "CONCAT",
        "CONCATENATE",
        "TEXT",
        "VALUE",
        "DATE",
        "YEAR",
        "MONTH",
        "DAY",
        "TODAY",
        "NOW",
        "VLOOKUP",
        "HLOOKUP",
        "INDEX",
        "MATCH",
        "XLOOKUP",
        "RANK",
        "RANK.EQ",
        "MOD",
        "INT",
        "CEILING",
        "FLOOR",
        "SQRT",
        "POWER",
        "SUMPRODUCT",
    ];
    for cap in functions.captures_iter(formula) {
        ensure!(
            SAFE.contains(&cap[1].to_ascii_uppercase().as_str()),
            "spreadsheet function is not permitted for publication: {}",
            &cap[1]
        );
    }
    Ok(())
}

fn style(value: &Value) -> Result<Option<usize>> {
    if value.is_null() {
        return Ok(None);
    }
    if let Some(index) = value.as_u64() {
        return Ok(Some(usize::try_from(index)?));
    }
    Ok(Some(
        match value
            .as_str()
            .context("style must be a style name or index")?
        {
            "normal" => 0,
            "header" => 1,
            "decimal" => 2,
            "percent" => 3,
            "date" => 4,
            "title" => 5,
            _ => bail!("unknown spreadsheet style"),
        },
    ))
}

fn cell_body(value: &Value, prefix: &str) -> Result<(&'static str, String)> {
    if let Some(formula) = value.get("formula") {
        let formula = formula
            .as_str()
            .context("formula must be text")?
            .trim_start_matches('=');
        formula_check(formula)?;
        return Ok(("n", format!("<{prefix}f>{}</{prefix}f>", escape(formula))));
    }
    let value = value.get("value").unwrap_or(value);
    Ok(match value {
        Value::Null => ("n", String::new()),
        Value::Bool(v) => (
            "b",
            format!("<{prefix}v>{}</{prefix}v>", if *v { 1 } else { 0 }),
        ),
        Value::Number(v) => ("n", format!("<{prefix}v>{v}</{prefix}v>")),
        Value::String(v) => (
            "inlineStr",
            format!(
                "<{prefix}is><{prefix}t xml:space=\"preserve\">{}</{prefix}t></{prefix}is>",
                escape(v)
            ),
        ),
        _ => bail!("spreadsheet cell value must be text, number, boolean or null"),
    })
}

fn cell_xml(addr: &str, value: &Value, style: Option<usize>, prefix: &str) -> Result<String> {
    coordinate(addr)?;
    let (typ, body) = cell_body(value, prefix)?;
    let s = style.map(|s| format!(" s=\"{s}\"")).unwrap_or_default();
    Ok(format!(
        "<{prefix}c r=\"{addr}\"{s} t=\"{typ}\">{body}</{prefix}c>"
    ))
}

fn validate_existing_formulas(package: &Package) -> Result<()> {
    for (_, path) in sheets(package)? {
        let doc = parse(package.xml(&path)?)?;
        for node in doc.descendants().filter(|node| ns_tag(*node, S, "f")) {
            if let Some(formula) = node.text() {
                formula_check(formula)?;
            }
        }
    }
    let doc = parse(package.xml(WORKBOOK)?)?;
    for node in doc
        .descendants()
        .filter(|node| ns_tag(*node, S, "definedName"))
    {
        if let Some(formula) = node.text() {
            formula_check(formula)?;
        }
    }
    Ok(())
}

pub fn edit(package: &mut Package, edits: &[Value]) -> Result<()> {
    validate_existing_formulas(package)?;
    let list: BTreeMap<_, _> = sheets(package)?.into_iter().collect();
    let style_count = read(package)?["style_count"].as_u64().unwrap_or(0).max(1);
    for edit in edits {
        let sheet = edit["sheet"].as_str().context("XLSX edit requires sheet")?;
        let addr = edit["cell"].as_str().context("XLSX edit requires cell")?;
        coordinate(addr)?;
        ensure!(
            edit.get("value").is_some()
                || edit.get("formula").is_some()
                || edit.get("style_index").is_some(),
            "XLSX edit requires value, formula or style_index"
        );
        let path = list.get(sheet).context("worksheet not found")?;
        let xml = package.xml(path)?;
        let doc = parse(xml)?;
        let matches: Vec<_> = doc
            .descendants()
            .filter(|node| ns_tag(*node, S, "c") && node.attribute("r") == Some(addr))
            .collect();
        ensure!(
            matches.len() == 1,
            "XLSX point edit requires an existing cell at {sheet}!{addr}; found {}",
            matches.len()
        );
        let cell = matches[0];
        ensure!(
            !cell
                .children()
                .any(|child| ns_tag(child, S, "f") && child.attribute("t").is_some()),
            "changing array/shared formula cells is unsupported"
        );
        let old = &xml[cell.range()];
        let end = old.find('>').context("invalid cell tag")?;
        let name = old[1..]
            .split(|ch: char| ch.is_whitespace() || ch == '>' || ch == '/')
            .next()
            .context("invalid cell tag")?;
        let prefix = name
            .rsplit_once(':')
            .map(|(prefix, _)| format!("{prefix}:"))
            .unwrap_or_default();
        let opening = old[..end].trim_end_matches('/');
        let mut new_open = opening.to_string();
        let style_index = style(&edit["style_index"])?;
        if let Some(style_index) = style_index {
            ensure!(
                (style_index as u64) < style_count,
                "style index is not defined in existing workbook"
            );
            let re = Regex::new(r#"\s+s\s*=\s*(?:"[^"]*"|'[^']*')"#)?;
            new_open = re.replace(&new_open, "").into_owned();
            new_open.push_str(&format!(" s=\"{style_index}\""));
        }
        let replacement = if edit.get("value").is_some() || edit.get("formula").is_some() {
            let (typ, body) = cell_body(edit, &prefix)?;
            let re = Regex::new(r#"\s+t\s*=\s*(?:"[^"]*"|'[^']*')"#)?;
            new_open = re.replace(&new_open, "").into_owned();
            format!("{new_open} t=\"{typ}\">{body}</{name}>")
        } else if old[..end].ends_with('/') {
            format!("{new_open}/>")
        } else {
            format!("{new_open}{}", &old[end..])
        };
        let changed = replace_ranges(xml, vec![(cell.range(), replacement)])?;
        package.put(path, changed);
    }
    Ok(())
}

fn styles() -> String {
    format!("{XML_DECL}<styleSheet xmlns=\"{S}\"><fonts count=\"3\"><font><sz val=\"10.5\"/><name val=\"宋体\"/></font><font><b/><sz val=\"10.5\"/><name val=\"宋体\"/><color rgb=\"FFFFFFFF\"/></font><font><b/><sz val=\"16\"/><name val=\"宋体\"/></font></fonts><fills count=\"3\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill><fill><patternFill patternType=\"solid\"><fgColor rgb=\"FF244061\"/><bgColor indexed=\"64\"/></patternFill></fill></fills><borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs><cellXfs count=\"6\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/><xf numFmtId=\"0\" fontId=\"1\" fillId=\"2\" borderId=\"0\" xfId=\"0\" applyFont=\"1\" applyFill=\"1\"/><xf numFmtId=\"2\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/><xf numFmtId=\"10\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/><xf numFmtId=\"14\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/><xf numFmtId=\"0\" fontId=\"2\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyFont=\"1\"/></cellXfs><cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles></styleSheet>")
}

pub fn create(content: &Value) -> Result<Package> {
    let sheets = content["sheets"]
        .as_array()
        .context("XLSX content requires sheets")?;
    ensure!(
        (1..=64).contains(&sheets.len()),
        "XLSX requires 1-64 worksheets"
    );
    let mut package = Package::default();
    let mut sheet_names = HashSet::new();
    let mut workbook = format!("{XML_DECL}<workbook xmlns=\"{S}\" xmlns:r=\"{REL_NS}\"><sheets>");
    let mut overrides: Vec<(String, &str)> = vec![
        (WORKBOOK.to_owned(), "spreadsheetml.sheet.main"),
        ("xl/styles.xml".into(), "spreadsheetml.styles"),
    ];
    let mut rels: Vec<(String, &str, String)> = Vec::new();
    for (index, sheet) in sheets.iter().enumerate() {
        let n = index + 1;
        let name = sheet["name"].as_str().context("worksheet requires name")?;
        ensure!(
            !name.is_empty()
                && name.chars().count() <= 31
                && !name.contains(['[', ']', ':', '*', '?', '/', '\\'])
                && !name.starts_with('\'')
                && !name.ends_with('\'')
                && sheet_names.insert(name.to_lowercase()),
            "invalid or duplicate worksheet name"
        );
        workbook.push_str(&format!(
            "<sheet name=\"{}\" sheetId=\"{n}\" r:id=\"rId{n}\"/>",
            escape(name)
        ));
        let path = format!("xl/worksheets/sheet{n}.xml");
        overrides.push((path.clone(), "spreadsheetml.worksheet"));
        rels.push((
            format!("rId{n}"),
            "worksheet",
            format!("worksheets/sheet{n}.xml"),
        ));
        let rows = sheet["rows"]
            .as_array()
            .context("worksheet requires rows array")?;
        ensure!(rows.len() <= 10000, "worksheet has too many rows");
        let max_col = rows
            .iter()
            .filter_map(Value::as_array)
            .map(Vec::len)
            .max()
            .unwrap_or(0);
        ensure!(
            max_col <= 256 && rows.len().saturating_mul(max_col) <= 200000,
            "worksheet exceeds cell limit"
        );
        let mut xml =
            format!("{XML_DECL}<worksheet xmlns=\"{S}\" xmlns:r=\"{REL_NS}\"><sheetData>");
        for (r, row) in rows.iter().enumerate() {
            let row = row.as_array().context("worksheet row must be array")?;
            xml.push_str(&format!("<row r=\"{}\">", r + 1));
            for (c, value) in row.iter().enumerate() {
                let idx = style(&value["style"])?
                    .or_else(|| (r == 0 && sheet["header"].as_bool() == Some(true)).then_some(1));
                ensure!(idx.is_none_or(|idx| idx < 6), "undefined spreadsheet style");
                xml.push_str(&cell_xml(&address(r + 1, c + 1), value, idx, "")?);
            }
            xml.push_str("</row>");
        }
        xml.push_str("</sheetData>");
        if !sheet["chart"].is_null() {
            add_chart(
                &mut package,
                &mut overrides,
                n,
                name,
                &sheet["chart"],
                rows.len(),
                max_col,
            )?;
            xml.push_str("<drawing r:id=\"rId1\"/>");
        }
        xml.push_str("</worksheet>");
        package.put(&path, xml);
    }
    workbook.push_str("</sheets><calcPr calcId=\"191029\" fullCalcOnLoad=\"1\"/></workbook>");
    rels.push((
        format!("rId{}", sheets.len() + 1),
        "styles",
        "styles.xml".into(),
    ));
    let rel_refs: Vec<_> = rels
        .iter()
        .map(|(id, typ, path)| (id.as_str(), *typ, path.as_str()))
        .collect();
    let override_refs: Vec<_> = overrides
        .iter()
        .map(|(path, kind)| (path.as_str(), *kind))
        .collect();
    package.put(WORKBOOK, workbook);
    package.put("xl/styles.xml", styles());
    package.put("xl/_rels/workbook.xml.rels", relationships(&rel_refs));
    package.put(
        "_rels/.rels",
        relationships(&[("rId1", "officeDocument", WORKBOOK)]),
    );
    package.put("[Content_Types].xml", content_types(&override_refs));
    Ok(package)
}

fn range_ref(sheet: &str, range: &str, rows: usize, columns: usize) -> Result<String> {
    let (first, last) = range.split_once(':').context("chart range must be A1:A5")?;
    let (r1, c1) = coordinate(first)?;
    let (r2, c2) = coordinate(last)?;
    ensure!(
        r1 <= r2 && c1 == c2 && r2 <= rows && c2 <= columns,
        "chart range must select one populated column"
    );
    let abs = |row: usize, col: usize| {
        let addr = address(row, col);
        let split = addr.find(|ch: char| ch.is_ascii_digit()).unwrap();
        format!("${}${}", &addr[..split], &addr[split..])
    };
    Ok(escape(&format!(
        "'{}'!{}:{}",
        sheet.replace('\'', "''"),
        abs(r1, c1),
        abs(r2, c2)
    )))
}

fn add_chart(
    package: &mut Package,
    overrides: &mut Vec<(String, &str)>,
    n: usize,
    sheet: &str,
    chart: &Value,
    rows: usize,
    columns: usize,
) -> Result<()> {
    let typ = chart["type"].as_str().unwrap_or("column");
    ensure!(
        matches!(typ, "column" | "line"),
        "chart type must be column or line"
    );
    let categories = chart["categories"]
        .as_str()
        .context("chart requires categories range")?;
    let values = chart["values"]
        .as_str()
        .context("chart requires values range")?;
    let title = escape(chart["title"].as_str().unwrap_or("图表"));
    let label = escape(chart["series_name"].as_str().unwrap_or("数值"));
    let cat = range_ref(sheet, categories, rows, columns)?;
    let val = range_ref(sheet, values, rows, columns)?;
    let cat_bounds = categories.split_once(':').unwrap();
    let val_bounds = values.split_once(':').unwrap();
    ensure!(
        coordinate(cat_bounds.1)?.0 - coordinate(cat_bounds.0)?.0
            == coordinate(val_bounds.1)?.0 - coordinate(val_bounds.0)?.0,
        "chart categories and values require equal-length ranges"
    );
    let drawing = format!("xl/drawings/drawing{n}.xml");
    let chart_path = format!("xl/charts/chart{n}.xml");
    overrides.push((drawing.clone(), "drawingml.drawing"));
    overrides.push((chart_path.clone(), "drawingml.chart"));
    package.put(
        &format!("xl/worksheets/_rels/sheet{n}.xml.rels"),
        relationships(&[("rId1", "drawing", &format!("../drawings/drawing{n}.xml"))]),
    );
    package.put(
        &format!("xl/drawings/_rels/drawing{n}.xml.rels"),
        relationships(&[("rId1", "chart", &format!("../charts/chart{n}.xml"))]),
    );
    package.put(&drawing,format!("{XML_DECL}<xdr:wsDr xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" xmlns:r=\"{REL_NS}\"><xdr:twoCellAnchor><xdr:from><xdr:col>{columns}</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>{}</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>18</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:graphicFrame macro=\"\"><xdr:nvGraphicFramePr><xdr:cNvPr id=\"1\" name=\"Chart 1\"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr><xdr:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/></xdr:xfrm><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/chart\"><c:chart r:id=\"rId1\"/></a:graphicData></a:graphic></xdr:graphicFrame><xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>",columns+8));
    let (chart_tag, options) = if typ == "column" {
        (
            "barChart",
            "<c:barDir val=\"col\"/><c:grouping val=\"clustered\"/>",
        )
    } else {
        ("lineChart", "<c:grouping val=\"standard\"/>")
    };
    let series=format!("<c:ser><c:idx val=\"0\"/><c:order val=\"0\"/><c:tx><c:v>{label}</c:v></c:tx><c:cat><c:strRef><c:f>{cat}</c:f></c:strRef></c:cat><c:val><c:numRef><c:f>{val}</c:f></c:numRef></c:val></c:ser>");
    package.put(&chart_path,format!("{XML_DECL}<c:chartSpace xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\"><c:chart><c:title><c:tx><c:rich><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang=\"zh-CN\"><a:latin typeface=\"宋体\"/><a:ea typeface=\"宋体\"/></a:rPr><a:t>{title}</a:t></a:r></a:p></c:rich></c:tx><c:overlay val=\"0\"/></c:title><c:plotArea><c:layout/><c:{chart_tag}>{options}{series}<c:axId val=\"10\"/><c:axId val=\"20\"/></c:{chart_tag}><c:catAx><c:axId val=\"10\"/><c:scaling><c:orientation val=\"minMax\"/></c:scaling><c:axPos val=\"b\"/><c:crossAx val=\"20\"/><c:crosses val=\"autoZero\"/></c:catAx><c:valAx><c:axId val=\"20\"/><c:scaling><c:orientation val=\"minMax\"/></c:scaling><c:axPos val=\"l\"/><c:crossAx val=\"10\"/><c:crosses val=\"autoZero\"/></c:valAx></c:plotArea><c:plotVisOnly val=\"1\"/></c:chart></c:chartSpace>"));
    Ok(())
}
